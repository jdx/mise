//! [experimental] Matrix runs: a task run once per combination of tool versions.
//!
//! A task's `matrix` names tools and the versions to run it with, and `mise run --matrix` does
//! the same for the tasks named on the command line. Each combination, a cell, becomes a copy of
//! the task whose `tools` request the cell's versions. Everything else follows from that: the
//! copy builds its own toolset, `mise run` installs its missing versions as it does for any
//! task's `tools`, and its artifact cache key holds the versions those requests resolved to.
//!
//! A cell also sets [`MATRIX_ENV`] in the task's own `env`. That env is part of a task's
//! identity in the task graph, so the cells of one task are separate nodes that run in parallel
//! under the jobs limit, while the dependencies they share are still one node.
//!
//! Versions are requests the backend resolves. Nothing here sorts, compares or expands them:
//! cells come out in the order the versions were written.

use std::fmt::Write as _;

use indexmap::IndexMap;
use itertools::Itertools;
use jdx_err::{Result, bail};

use crate::args::BackendArg;
use crate::config::Settings;
use crate::config::env_directive::{EnvDirective, Rendered};
use crate::task::{Task, TaskToolValue, TaskToolValueExt, TaskToolValueMap};

/// The env var a cell sets to its label, `node@20 python@3.12`.
pub const MATRIX_ENV: &str = "MISE_TASK_MATRIX";

/// The tools of a matrix and the versions to run each with, in the order they were written.
pub type MatrixAxes = IndexMap<String, Vec<String>>;

/// One combination: a version for each tool of the matrix.
pub type MatrixCell = IndexMap<String, String>;

/// Reads `--matrix` values, each `TOOL=VERSION[,VERSION...]`. Versions of a tool named twice
/// are added to the ones before; a version listed twice counts once.
pub fn parse_matrix_args(args: &[String]) -> Result<MatrixAxes> {
    let mut axes = MatrixAxes::new();
    for arg in args {
        let Some((tool, versions)) = arg.split_once('=') else {
            bail!("invalid --matrix value {arg:?}: expected TOOL=VERSION[,VERSION...]");
        };
        let tool = tool.trim();
        let versions = versions
            .split(',')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .collect_vec();
        if tool.is_empty() || versions.is_empty() {
            bail!("invalid --matrix value {arg:?}: expected TOOL=VERSION[,VERSION...]");
        }
        let axis = axes.entry(tool.to_string()).or_default();
        for version in versions {
            if !axis.iter().any(|v| v == version) {
                axis.push(version.to_string());
            }
        }
    }
    Ok(axes)
}

/// Every combination of `axes`, the first tool varying slowest, as GitHub Actions orders the
/// jobs of a `strategy.matrix`.
fn cells(axes: &MatrixAxes) -> Vec<MatrixCell> {
    axes.iter()
        .fold(vec![MatrixCell::new()], |cells, (tool, versions)| {
            cells
                .iter()
                .flat_map(|cell| {
                    versions.iter().map(move |version| {
                        let mut cell = cell.clone();
                        cell.insert(tool.clone(), version.clone());
                        cell
                    })
                })
                .collect()
        })
}

/// How a cell is shown: `node@20 python@3.12`.
pub fn cell_label(cell: &MatrixCell) -> String {
    let mut label = String::new();
    for (tool, version) in cell {
        if !label.is_empty() {
            label.push(' ');
        }
        let _ = write!(label, "{tool}@{version}");
    }
    label
}

/// The cells as the JSON GitHub Actions' `strategy.matrix` takes:
/// `{"include":[{"node":"20"},{"node":"22"}]}`.
pub fn github_matrix_json(cells: &[MatrixCell]) -> Result<String> {
    Ok(serde_json::to_string(
        &serde_json::json!({ "include": cells }),
    )?)
}

impl Task {
    /// The tools and versions this task runs with: its `matrix`, where `overrides` (the
    /// `--matrix` flags) replace the versions of each tool they name, under whatever name the
    /// matrix gives it, and add the tools it does not have.
    pub fn matrix_axes(&self, overrides: &MatrixAxes) -> MatrixAxes {
        let mut axes = self.matrix.clone();
        for (tool, versions) in overrides {
            let key = tool_key(axes.keys(), tool);
            axes.insert(key, versions.clone());
        }
        axes
    }

    /// The cells this task runs as, or none for a task without a matrix. Fails when matrix
    /// runs are not enabled or a tool of the matrix could not take effect.
    pub fn matrix_cells(&self, overrides: &MatrixAxes) -> Result<Vec<MatrixCell>> {
        let axes = self.matrix_axes(overrides);
        if axes.is_empty() {
            return Ok(vec![]);
        }
        Settings::get().ensure_experimental(mise_config::experimental::TASK_MATRIX.what)?;
        let settings = Settings::get();
        let enable_tools = settings.enable_tools();
        let disable_tools = settings.disable_tools();
        for (i, (tool, versions)) in axes.iter().enumerate() {
            if versions.is_empty() {
                bail!("task {}: matrix tool {tool} lists no versions", self.name);
            }
            // Two names of one tool would write the same entry of each cell's tools, so the
            // label would name versions the cell does not run.
            if let Some(other) = axes.keys().take(i).find(|other| same_tool(other, tool)) {
                bail!(
                    "task {}: matrix tools {other} and {tool} are the same tool; list its \
                     versions under one name",
                    self.name
                );
            }
            // A tool the settings leave out is dropped from the toolset without a word, so every
            // cell would run the same tools under a label that says otherwise. The backend can
            // depend on the version, so each one is checked.
            // The cell writes its version under the name the task's tools already give the
            // tool, and that is the name the settings filter.
            let key = tool_key(self.tools.keys(), tool);
            for version in versions {
                let arg = TaskToolValue::String(version.clone()).to_tool_arg(&key)?;
                if !crate::toolset::tool_enabled_for_backend(
                    enable_tools.as_ref(),
                    &disable_tools,
                    &arg.ba,
                ) {
                    bail!(
                        "task {}: matrix tool {tool} is left out by the enable_tools or \
                         disable_tools setting",
                        self.name
                    );
                }
            }
        }
        Ok(cells(&axes))
    }

    /// One copy of this task per cell of its matrix (see [`Self::matrix_cells`]). A task
    /// without a matrix, and a copy that already is a cell, come back as they are.
    pub fn expand_matrix(self, overrides: &MatrixAxes) -> Result<Vec<Task>> {
        if self.matrix_cell.is_some() {
            return Ok(vec![self]);
        }
        let cells = self.matrix_cells(overrides)?;
        if cells.is_empty() {
            return Ok(vec![self]);
        }
        Ok(cells
            .into_iter()
            .map(|cell| self.with_matrix_cell(cell))
            .collect())
    }

    /// This task with the versions of `cell`. A tool the task already declares, under any of
    /// its names, keeps its options and gets the cell's version in place of its own.
    fn with_matrix_cell(&self, cell: MatrixCell) -> Task {
        let mut task = self.clone();
        for (tool, version) in &cell {
            let key = tool_key(task.tools.keys(), tool);
            let value = match task.tools.get(&key) {
                Some(TaskToolValue::Map(map)) => TaskToolValue::Map(TaskToolValueMap {
                    version: version.clone(),
                    opts: map.opts.clone(),
                }),
                _ => TaskToolValue::String(version.clone()),
            };
            task.tools.insert(key, value);
        }
        task.env.0.push(EnvDirective::rendered(
            MATRIX_ENV.to_string(),
            cell_label(&cell),
            Rendered::Final,
        ));
        task.matrix_cell = Some(cell);
        task
    }

    /// Whether this task's `file` is a remote source not fetched yet.
    pub(crate) fn awaits_fetch(&self) -> bool {
        self.file.as_ref().is_some_and(|f| {
            crate::task::task_fetcher::TaskFetcher::is_remote_source(&f.to_string_lossy())
        })
    }

    /// The label of the cell this copy of the task runs, if it is one.
    pub(crate) fn matrix_label(&self) -> Option<String> {
        self.matrix_cell.as_ref().map(cell_label)
    }
}

/// The key among `keys` that names `tool`: `tool` itself if it is one, else another name of the
/// same tool, else `tool` as a new key.
fn tool_key<'a>(keys: impl Iterator<Item = &'a String> + Clone, tool: &str) -> String {
    keys.clone()
        .find(|key| *key == tool)
        .or_else(|| keys.into_iter().find(|key| same_tool(key, tool)))
        .cloned()
        .unwrap_or_else(|| tool.to_string())
}

/// Whether two tool names, such as `node`, `nodejs` and `core:node`, name the same tool.
fn same_tool(a: &str, b: &str) -> bool {
    a == b
        || matches!(
            (a.parse::<BackendArg>(), b.parse::<BackendArg>()),
            (Ok(a), Ok(b)) if a.full() == b.full()
        )
}

/// [`Task::expand_matrix`] for each of `tasks`, without overrides: what the dependencies and
/// `run` entry tasks of a task run as.
pub(crate) fn expand_all(tasks: Vec<Task>) -> Result<Vec<Task>> {
    let mut expanded = Vec::with_capacity(tasks.len());
    for task in tasks {
        // A remote file task's `#MISE` header can declare its matrix and the options of its
        // tools, so it is expanded once the graph has fetched it.
        if task.awaits_fetch() {
            expanded.push(task);
        } else {
            expanded.extend(task.expand_matrix(&MatrixAxes::new())?);
        }
    }
    Ok(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn axes(pairs: &[(&str, &[&str])]) -> MatrixAxes {
        pairs
            .iter()
            .map(|(tool, versions)| {
                (
                    tool.to_string(),
                    versions.iter().map(|v| v.to_string()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn cells_vary_the_first_tool_slowest() {
        let cells = cells(&axes(&[
            ("node", &["22", "20"]),
            ("python", &["3.12", "3.13"]),
        ]));
        let labels = cells.iter().map(cell_label).collect_vec();
        assert_eq!(
            labels,
            [
                "node@22 python@3.12",
                "node@22 python@3.13",
                "node@20 python@3.12",
                "node@20 python@3.13",
            ]
        );
    }

    #[test]
    fn parse_matrix_args_merges_a_repeated_tool() {
        let parsed = parse_matrix_args(&[
            "node=20, 22".to_string(),
            "python=3.12".to_string(),
            "node=22,lts".to_string(),
        ])
        .unwrap();
        assert_eq!(
            parsed,
            axes(&[("node", &["20", "22", "lts"]), ("python", &["3.12"])])
        );
    }

    #[test]
    fn parse_matrix_args_rejects_a_value_without_versions() {
        for bad in ["node", "node=", "=20", "node=,"] {
            let err = parse_matrix_args(&[bad.to_string()]).unwrap_err();
            assert!(err.to_string().contains("TOOL=VERSION"), "{bad}: {err}");
        }
    }

    #[test]
    fn overrides_replace_and_add_tools() {
        let task = Task {
            matrix: axes(&[("node", &["20", "22"]), ("python", &["3.12"])]),
            ..Default::default()
        };
        let merged = task.matrix_axes(&axes(&[("node", &["24"]), ("go", &["1.22"])]));
        assert_eq!(
            merged,
            axes(&[("node", &["24"]), ("python", &["3.12"]), ("go", &["1.22"])])
        );
    }

    #[test]
    fn a_cell_keeps_the_options_of_a_declared_tool() {
        let mut opts = IndexMap::new();
        opts.insert("os".to_string(), toml::Value::from("linux"));
        let task = Task {
            tools: IndexMap::from([(
                "node".to_string(),
                TaskToolValue::Map(TaskToolValueMap {
                    version: "18".to_string(),
                    opts: opts.clone(),
                }),
            )]),
            ..Default::default()
        };
        let cell = MatrixCell::from([("node".to_string(), "20".to_string())]);
        let task = task.with_matrix_cell(cell);
        match &task.tools["node"] {
            TaskToolValue::Map(map) => {
                assert_eq!(map.version, "20");
                assert_eq!(map.opts, opts);
            }
            other => panic!("expected a table, got {other:?}"),
        }
        assert_eq!(task.matrix_label().as_deref(), Some("node@20"));
    }

    #[test]
    fn a_cell_replaces_a_tool_declared_under_another_name() {
        let task = Task {
            tools: IndexMap::from([(
                "nodejs".to_string(),
                TaskToolValue::String("18".to_string()),
            )]),
            ..Default::default()
        };
        let cell = MatrixCell::from([("node".to_string(), "20".to_string())]);
        let task = task.with_matrix_cell(cell);
        assert_eq!(task.tools.len(), 1, "{:?}", task.tools);
        assert!(matches!(&task.tools["nodejs"], TaskToolValue::String(v) if v == "20"));
    }

    #[test]
    fn a_cell_prefers_the_tool_of_its_own_name() {
        let task = Task {
            tools: IndexMap::from([
                (
                    "nodejs".to_string(),
                    TaskToolValue::String("18".to_string()),
                ),
                ("node".to_string(), TaskToolValue::String("19".to_string())),
            ]),
            ..Default::default()
        };
        let cell = MatrixCell::from([("node".to_string(), "20".to_string())]);
        let task = task.with_matrix_cell(cell);
        assert!(matches!(&task.tools["nodejs"], TaskToolValue::String(v) if v == "18"));
        assert!(matches!(&task.tools["node"], TaskToolValue::String(v) if v == "20"));
    }

    #[test]
    fn an_override_replaces_a_tool_under_another_name() {
        let task = Task {
            matrix: axes(&[("node", &["20", "22"])]),
            ..Default::default()
        };
        let merged = task.matrix_axes(&axes(&[("nodejs", &["24"])]));
        assert_eq!(merged, axes(&[("node", &["24"])]));
    }

    #[test]
    fn github_json_lists_each_cell() {
        let json = github_matrix_json(&cells(&axes(&[("node", &["20", "22"])]))).unwrap();
        assert_eq!(json, r#"{"include":[{"node":"20"},{"node":"22"}]}"#);
    }
}
