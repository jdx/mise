//! The tools tasks declare in their `tools`, for commands that check and upgrade them: which
//! request each makes, which file says so, and how to change the version there.

use super::file_task::HeaderLines;
use super::matching::strip_extension;
use super::{Task, TaskLoadContext};
use crate::args::{BackendArg, ToolArg};
use crate::config::config_file::{self, trust_check};
use crate::config::{Config, ConfigMap, is_global_config};
use crate::dirs;
use crate::file::{self, display_path};
use crate::tera::contains_template_syntax;
use crate::toolset::{ConfigScope, ToolRequest, ToolSource};
use indexmap::{IndexMap, IndexSet};
use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail, err};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use toml_edit::{DocumentMut, Item, TableLike, Value};

/// One entry of a task's `tools`.
#[derive(Debug, Clone)]
pub struct TaskTool {
    /// The name of the task.
    pub task: String,
    /// Locked for the config of the task, as `mise lock` does.
    pub request: ToolRequest,
    /// Where the version is written.
    pub place: Place,
}

/// Where the version of a task's tool is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    Declared(Declaration),
    /// mise can't change it there. `reason` completes "the version ...".
    Fixed {
        file: PathBuf,
        reason: String,
    },
}

impl Place {
    fn file(&self) -> &Path {
        match self {
            Place::Declared(declaration) => &declaration.file,
            Place::Fixed { file, .. } => file,
        }
    }
}

impl TaskTool {
    /// The file that declares the tool.
    pub fn file(&self) -> &Path {
        self.place.file()
    }

    /// What commands show as the source of the tool.
    pub fn source(&self) -> ToolSource {
        ToolSource::Task {
            path: self.file().to_path_buf(),
            task: self.task.clone(),
        }
    }

    pub fn ba(&self) -> &Arc<BackendArg> {
        self.request.ba()
    }
}

/// The tasks whose tools `--include-task-tools` is about. `monorepo` includes those of every
/// project in the monorepo.
pub async fn tasks_with_tools(
    config: &Arc<Config>,
    monorepo: bool,
) -> Result<Arc<BTreeMap<String, Task>>> {
    let context = monorepo.then(TaskLoadContext::all);
    config.tasks_with_context(context.as_ref()).await
}

/// The request `tool` of `task` makes, as one of the config at `config_path`, which it is locked
/// for.
///
/// A task loads without trust because it is inert until it runs, but its tools are resolved here.
/// Their options need the trust they need on a `[tools]` entry of that config. So does a tool key
/// that is a URL off a public forge, which gets the user's logins for its host when it is fetched.
pub fn trusted_request(
    task: &Task,
    tool: &ToolArg,
    request: &ToolRequest,
    config_path: &Path,
) -> Result<ToolRequest> {
    if tool.ba.explicit_opts().is_some_and(|opts| !opts.is_empty())
        || crate::backend::url_logins::tool_key_login_url(&tool.ba.full()).is_some()
    {
        trust_check(config_path)?;
    }
    request
        .declared_in(tool.ba.clone(), ToolSource::MiseToml(config_path.into()))
        .wrap_err_with(|| {
            format!(
                "failed to prepare tool `{}` for task `{}`",
                tool.ba.short, task.name
            )
        })
}

/// The tools of the tasks in `scope`, in the order of the tasks' names. A project's task can get
/// its tools from a global template, and those are in no scope but all.
pub async fn task_tools(config: &Arc<Config>, scope: ConfigScope) -> Result<Vec<TaskTool>> {
    let tasks = tasks_with_tools(config, false).await?;
    let config_paths = config.config_files.keys().cloned().collect_vec();
    let mut files = Files::default();
    let mut tools = vec![];
    for task in tasks.values() {
        let in_scope = |global: bool| match scope {
            ConfigScope::All => true,
            ConfigScope::LocalOnly => !global,
            ConfigScope::GlobalOnly => global,
            ConfigScope::SystemOnly => false,
        };
        if !in_scope(task.global) || task.tools.is_empty() {
            continue;
        }
        let config_path = task
            .tool_lock_config_path(config, &config.config_files, &config_paths)
            .or_else(|| Some(task.config_root.as_ref()?.join("mise.toml")))
            .unwrap_or_else(|| task.config_source.clone());
        let args = task
            .tool_args()
            .wrap_err_with(|| format!("failed to parse tools for task `{}`", task.name))?;
        for ((key, value), tool) in task.tools.iter().zip(args) {
            let Some(request) = &tool.tvr else {
                continue;
            };
            let version = match value {
                super::TaskToolValue::String(version) => version,
                super::TaskToolValue::Map(map) => &map.version,
            };
            let place = find(task, key, version, &config.config_files, &mut files);
            let file = place.file();
            if !in_scope(is_global_config(file) || task.global && file == task.config_source) {
                continue;
            }
            tools.push(TaskTool {
                task: task.name.clone(),
                request: trusted_request(task, &tool, request, &config_path)?,
                place,
            });
        }
    }
    Ok(tools)
}

/// The place a version is written in a file that mise can change.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Declaration {
    file: PathBuf,
    table: Table,
    /// The name of the tool, as written.
    key: String,
    /// The version, as written. A `prefix` key counts as `prefix:<version>`.
    version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Table {
    /// The table at this path of a mise.toml, which has the `tools`.
    Config(Vec<String>),
    /// The same in an included TOML file, which holds nothing but tasks.
    Include(Vec<String>),
    /// The `#MISE` lines of a script.
    Header,
}

/// The files that declare tasks, each read once.
#[derive(Default)]
struct Files(IndexMap<PathBuf, Option<String>>);

impl Files {
    fn read(&mut self, path: &Path) -> Option<&str> {
        self.0
            .entry(path.to_path_buf())
            .or_insert_with(|| file::read_to_string(path).ok())
            .as_deref()
    }
}

/// Finds what declares `version` for the tool `key` of `task`.
fn find(
    task: &Task,
    key: &str,
    version: &str,
    config_files: &ConfigMap,
    files: &mut Files,
) -> Place {
    let fixed = |file: &Path, reason: &str| Place::Fixed {
        file: file.to_path_buf(),
        reason: reason.to_string(),
    };
    let (candidates, templates) = candidates(task, config_files);
    let mut candidates = VecDeque::from(candidates);
    while let Some((file, table)) = candidates.pop_front() {
        // What a table gets from its template comes right after the table itself, which is
        // looked at below.
        if let Some(template) = files.read(&file).and_then(|text| template_of(text, &table)) {
            for file in templates.iter().rev() {
                let table = Table::Config(vec!["task_templates".into(), template.clone()]);
                candidates.push_front((file.clone(), table));
            }
        }
        let Some(written) = files
            .read(&file)
            .and_then(|text| written_version(text, &table, key))
        else {
            continue;
        };
        if contains_template_syntax(&written) {
            return fixed(&file, "comes from a template");
        }
        if written != version {
            continue;
        }
        if task.remote_include.is_some() && file == task.config_source
            || file.starts_with(*dirs::CACHE)
        {
            return fixed(&file, "comes from a remote file");
        }
        return Place::Declared(Declaration {
            file,
            table,
            key: key.to_string(),
            version: written,
        });
    }
    fixed(&task.config_source, "is not written where mise can find it")
}

/// The places that can declare a tool of `task`, the one that wins first: a `[tasks.<name>]`
/// table about a script or an included task, the task itself, the template it extends, and the
/// monorepo's defaults for tasks of its name. Also the configs that can have a template.
fn candidates(task: &Task, config_files: &ConfigMap) -> (Vec<(PathBuf, Table)>, Vec<PathBuf>) {
    let name = task_name(&task.name);
    let names: IndexSet<&str> = [name, strip_extension(name)].into_iter().collect();
    let path = |keys: &[&str]| keys.iter().map(ToString::to_string).collect_vec();
    // A config that comes first in the loaded ones wins over the ones after it.
    let rank = |file: &PathBuf| config_files.get_index_of(file).unwrap_or(usize::MAX);
    let others = (task.additional_config_sources.iter().cloned())
        .sorted_by_key(rank)
        .collect_vec();
    let configs = (others.iter().chain([&task.config_source]).cloned())
        .sorted_by_key(rank)
        .collect_vec();
    let in_configs = |configs: &[PathBuf], tables: Vec<Vec<String>>| {
        configs
            .iter()
            .cartesian_product(tables)
            .map(|(file, table)| (file.clone(), Table::Config(table)))
            .collect_vec()
    };
    let tasks = || names.iter().map(|name| path(&["tasks", name])).collect();

    let mut candidates = vec![];
    let own = task.config_source.clone();
    if task.is_file_task() {
        candidates.extend(in_configs(&others, tasks()));
        candidates.push((own, Table::Header));
    } else if task.is_toml_include {
        candidates.extend(in_configs(&others, tasks()));
        candidates.extend(
            (names.iter()).map(|name| (own.clone(), Table::Include(vec![name.to_string()]))),
        );
    } else {
        // A table without a command adds to the one in another config.
        candidates.extend(in_configs(&configs, tasks()));
    }
    if let Some(template) = &task.extends {
        candidates.extend(in_configs(
            &configs,
            vec![path(&["task_templates", template])],
        ));
    }
    let defaults = (names.iter()).map(|name| path(&["monorepo", "task_defaults", name]));
    candidates.extend(in_configs(&configs, defaults.collect()));
    (candidates, configs)
}

/// The name a project's own files give the task that a monorepo calls `//project:name`, or
/// `project#name` after a workspace package.
fn task_name(name: &str) -> &str {
    if super::is_workspace_project_task(name)
        && let Some((_, name)) = name.split_once('#')
    {
        return name;
    }
    match name
        .strip_prefix("//")
        .and_then(|name| name.split_once(':'))
    {
        Some((_, name)) => name,
        None => name,
    }
}

/// The template that the `[tasks.<name>]` table `table` extends.
fn template_of(text: &str, table: &Table) -> Option<String> {
    let Table::Config(path) = table else {
        return None;
    };
    if path.first().is_none_or(|first| first != "tasks") {
        return None;
    }
    let mut doc = text.parse::<DocumentMut>().ok()?;
    let mut table: &mut dyn TableLike = doc.as_table_mut();
    for name in path {
        table = table.get_mut(name)?.as_table_like_mut()?;
    }
    Some(table.get("extends")?.as_str()?.to_string())
}

/// The version `text` has for the tool `key` in `table`.
fn written_version(text: &str, table: &Table, key: &str) -> Option<String> {
    match table {
        Table::Config(path) | Table::Include(path) => {
            let mut doc = text.parse::<DocumentMut>().ok()?;
            version_of(tool_item(doc.as_table_mut(), path, key)?)
        }
        Table::Header => HeaderLines::scan(text).into_iter().rev().find_map(|lines| {
            let mut doc = lines.toml().parse::<DocumentMut>().ok()?;
            version_of(tool_item(doc.as_table_mut(), &[], key)?)
        }),
    }
}

/// `text` with `version` for the tool `key` in `table`, which has a version for it.
fn with_version(text: &str, table: &Table, key: &str, version: &str) -> Result<String> {
    let missing = || err!("there is no version for {key}");
    match table {
        Table::Config(path) | Table::Include(path) => {
            let mut doc = text.parse::<DocumentMut>()?;
            let item = tool_item(doc.as_table_mut(), path, key).ok_or_else(missing)?;
            set_version(item, version).ok_or_else(missing)?;
            Ok(doc.to_string())
        }
        Table::Header => {
            // The last line that sets a key wins.
            for lines in HeaderLines::scan(text).into_iter().rev() {
                let Ok(mut doc) = lines.toml().parse::<DocumentMut>() else {
                    continue;
                };
                let Some(item) = tool_item(doc.as_table_mut(), &[], key) else {
                    continue;
                };
                if set_version(item, version).is_some() {
                    return lines.replaced_in(text, &doc.to_string());
                }
            }
            Err(missing())
        }
    }
}

/// The entry for the tool `key` in the `tools` of the table at `path`.
fn tool_item<'a>(root: &'a mut dyn TableLike, path: &[String], key: &str) -> Option<&'a mut Item> {
    let mut table = root;
    for name in path.iter().map(String::as_str).chain(["tools"]) {
        table = table.get_mut(name)?.as_table_like_mut()?;
    }
    table.get_mut(key)
}

/// The version of a tool's entry: the entry itself, or the `version` or `prefix` in it.
fn version_of(item: &mut Item) -> Option<String> {
    if let Some(version) = item.as_str() {
        return Some(version.to_string());
    }
    let table = item.as_table_like()?;
    let get = |key| table.get(key).and_then(Item::as_str);
    get("version")
        .map(str::to_string)
        .or_else(|| get("prefix").map(|prefix| format!("prefix:{prefix}")))
}

/// Changes what [`version_of`] reads. `None` if it reads nothing.
fn set_version(item: &mut Item, version: &str) -> Option<()> {
    if let Some(value) = item.as_value_mut().filter(|value| value.is_str()) {
        set_string(value, version);
        return Some(());
    }
    let table = item.as_table_like_mut()?;
    if let Some(value) = table.get_mut("version").and_then(Item::as_value_mut) {
        set_string(value, version);
        return Some(());
    }
    let value = table.get_mut("prefix").and_then(Item::as_value_mut)?;
    set_string(value, version.strip_prefix("prefix:").unwrap_or(version));
    Some(())
}

/// Replaces a string, with the quotes, spaces and comments around it left as they are.
fn set_string(value: &mut Value, new: &str) {
    let literal = (value.to_string().trim_start()).starts_with('\'')
        && !new.contains('\'')
        && !new.chars().any(char::is_control);
    let decor = value.decor().clone();
    *value = match format!("'{new}'").parse() {
        Ok(quoted) if literal => quoted,
        _ => Value::from(new),
    };
    *value.decor_mut() = decor;
}

impl Declaration {
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// The version as it is written now, before [`Self::write`].
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Writes `version` in the place of this one. False if the file says something else than it
    /// did when it was read, as another command can have changed it.
    pub fn write(&self, version: &str) -> Result<bool> {
        let _lock = config_file::lock_for_edit(&self.file)?;
        let text = file::read_to_string(&self.file)?;
        match written_version(&text, &self.table, &self.key) {
            Some(written) if written == version => return Ok(true),
            Some(written) if written == self.version => {}
            _ => return Ok(false),
        }
        let edited = with_version(&text, &self.table, &self.key, version)?;
        if written_version(&edited, &self.table, &self.key).as_deref() != Some(version) {
            bail!(
                "could not write {} {version} to {}",
                self.key,
                display_path(&self.file)
            );
        }
        match self.table {
            Table::Config(_) => config_file::save_mise_toml(&self.file, &edited)?,
            Table::Include(_) | Table::Header => config_file::save_task_file(&self.file, &edited)?,
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(path: &[&str]) -> Table {
        Table::Config(path.iter().map(ToString::to_string).collect())
    }

    fn bumped(text: &str, table: &Table, key: &str, new: &str) -> String {
        with_version(text, table, key, new).unwrap()
    }

    #[test]
    fn a_version_in_a_toml_table_changes_and_nothing_else() {
        let table = config(&["tasks", "fmt"]);
        for (before, after) in [
            (
                "[tasks.fmt]\nrun = \"x\"\ntools = { jq = \"1.7\", node = '20' } # why\n",
                "[tasks.fmt]\nrun = \"x\"\ntools = { jq = \"1.8\", node = '20' } # why\n",
            ),
            (
                "[tasks.fmt.tools]\njq = '1.7' # old\n[tools]\njq = '1.7'\n",
                "[tasks.fmt.tools]\njq = '1.8' # old\n[tools]\njq = '1.7'\n",
            ),
            (
                "[tasks]\nfmt = { run = \"x\", tools.jq = { version = \"1.7\", os = [\"linux\"] } }\n",
                "[tasks]\nfmt = { run = \"x\", tools.jq = { version = \"1.8\", os = [\"linux\"] } }\n",
            ),
            (
                "[tasks.fmt.tools.jq]\nversion = \"1.7\"\n",
                "[tasks.fmt.tools.jq]\nversion = \"1.8\"\n",
            ),
        ] {
            assert_eq!(
                written_version(before, &table, "jq").as_deref(),
                Some("1.7")
            );
            assert_eq!(bumped(before, &table, "jq", "1.8"), after);
        }
    }

    #[test]
    fn a_prefix_stays_a_prefix() {
        let table = config(&["tasks", "a"]);
        let text = "[tasks.a.tools]\njq = { prefix = \"1.7\" }\nyq = \"prefix:4\"\n";
        assert_eq!(
            written_version(text, &table, "jq").as_deref(),
            Some("prefix:1.7")
        );
        let text = bumped(text, &table, "jq", "prefix:1.8");
        let text = bumped(&text, &table, "yq", "prefix:5");
        assert_eq!(
            text,
            "[tasks.a.tools]\njq = { prefix = \"1.8\" }\nyq = \"prefix:5\"\n"
        );
    }

    #[test]
    fn a_version_in_a_script_header_changes_and_nothing_else() {
        for (before, after) in [
            (
                "#!/bin/sh\n#MISE tools={jq=\"1.7\", node=\"20\"}\necho 1.7\n",
                "#!/bin/sh\n#MISE tools={jq=\"1.8\", node=\"20\"}\necho 1.7\n",
            ),
            (
                "#!/bin/sh\r\n# [MISE] tools.jq = '1.7'\r\necho\r\n",
                "#!/bin/sh\r\n# [MISE] tools.jq = '1.8'\r\necho\r\n",
            ),
            (
                "//MISE tools.jq.version=\"1.7\"\n//MISE tools.jq.os=[\n//MISE   \"linux\",\n//MISE ]",
                "//MISE tools.jq.version=\"1.8\"\n//MISE tools.jq.os=[\n//MISE   \"linux\",\n//MISE ]",
            ),
            (
                "#MISE tools.jq={\n#MISE   version=\"1.7\", # old\n#MISE }\n",
                "#MISE tools.jq={\n#MISE   version=\"1.8\", # old\n#MISE }\n",
            ),
            (
                "\u{feff}//MISE tools.jq=\"1.7\"\nx\n",
                "\u{feff}//MISE tools.jq=\"1.8\"\nx\n",
            ),
            // The last one wins.
            (
                "#MISE tools.jq=\"1.6\"\n#MISE tools.jq=\"1.7\"\n",
                "#MISE tools.jq=\"1.6\"\n#MISE tools.jq=\"1.8\"\n",
            ),
        ] {
            assert_eq!(
                written_version(before, &Table::Header, "jq").as_deref(),
                Some("1.7"),
                "{before}"
            );
            assert_eq!(bumped(before, &Table::Header, "jq", "1.8"), after);
        }
    }

    #[test]
    fn a_table_about_a_script_names_its_template() {
        let text = "[tasks.fmt]\nextends = \"base\"\n[tasks.lint]\n[task_templates.fmt]\n";
        let extends = |path: &[&str]| template_of(text, &config(path));
        assert_eq!(extends(&["tasks", "fmt"]).as_deref(), Some("base"));
        assert_eq!(extends(&["tasks", "lint"]), None);
        assert_eq!(extends(&["task_templates", "fmt"]), None);
        assert_eq!(template_of(text, &Table::Header), None);
    }

    #[test]
    fn a_task_goes_by_its_name_in_its_own_project() {
        assert_eq!(task_name("lint:js"), "lint:js");
        assert_eq!(task_name("//packages/app:lint:js"), "lint:js");
        assert_eq!(task_name("npm:app#build"), "build");
    }
}
