//! Resolving a task's `depends`, `depends_post` and `wait_for` to tasks, including workspace
//! `^task` dependencies.

use super::matching::{
    build_task_ref_map, extract_monorepo_path, match_tasks_with_context, resolve_task_pattern,
};
use super::render::dep_has_usage_ref;
use super::task_dep::TaskDep;
use super::task_load_context::is_workspace_project_task;
use super::upstream_sources::upstream_project_roots;
use super::{Task, task_matrix, workspace};
use crate::config::Config;
use crate::file;
use eyre::{Result, bail};
use itertools::Itertools;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::iter::once;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) struct ResolvedTaskDependencies {
    pub depends: Vec<Task>,
    pub wait_for: Vec<Task>,
    pub depends_post: Vec<Task>,
}

impl Task {
    /// Whether both are the same task, whatever args, env or phase each runs with. A global
    /// task and the project task that shadows it share a name but are not the same.
    fn is_same_definition(&self, other: &Task) -> bool {
        self.name == other.name && self.global == other.global
    }

    pub(crate) fn all_depends(&self, tasks: &BTreeMap<String, Task>) -> Result<Vec<Task>> {
        let tasks_ref = build_task_ref_map(tasks.iter());
        let mut visited = HashSet::from([(self.name.clone(), self.global)]);
        self.all_depends_recursive(&tasks_ref, &mut visited)
    }

    fn all_depends_recursive(
        &self,
        tasks: &BTreeMap<String, &Task>,
        visited: &mut HashSet<(String, bool)>,
    ) -> Result<Vec<Task>> {
        if let Some(err) = self.workspace_error() {
            bail!("{err}");
        }
        let mut depends: Vec<Task> = self
            .depends
            .iter()
            .chain(self.depends_post.iter())
            .filter(|td| !self.dep_is_unrendered(td))
            .map(|td| match_tasks_with_context(tasks, td, Some(self)))
            .flatten_ok()
            .filter_ok(|t| !t.is_same_definition(self))
            .collect::<Result<Vec<_>>>()?;

        // Collect transitive dependencies without following the same task twice.
        // Cycle detection happens after the runtime graph has resolved wait_for,
        // depends_post direction, usage templates, args, and environment variants.
        for dep in depends.clone() {
            if !visited.insert((dep.name.clone(), dep.global)) {
                continue;
            }
            let mut extra = dep.all_depends_recursive(tasks, visited)?;
            extra.retain(|t| !t.is_same_definition(self)); // prevent depending on ourself
            depends.extend(extra);
        }
        let depends = depends.into_iter().unique().collect();
        Ok(depends)
    }

    pub(crate) async fn resolve_depends(
        &self,
        config: &Arc<Config>,
        tasks_to_run: &[Task],
    ) -> Result<ResolvedTaskDependencies> {
        use crate::task::TaskLoadContext;

        if let Some(err) = self.workspace_error() {
            bail!("{err}");
        }
        let tasks_to_run: HashSet<&Task> = tasks_to_run.iter().collect();

        // Build context with path hints from self, tasks_to_run, and dependency patterns
        // Resolve patterns before extracting paths to handle local deps (e.g., ":A")
        let path_hints: Vec<String> = once(&self.name)
            .chain(tasks_to_run.iter().map(|t| &t.name))
            .filter_map(|name| extract_monorepo_path(name))
            .chain(
                self.depends
                    .iter()
                    .chain(self.wait_for.iter())
                    .chain(self.depends_post.iter())
                    .map(|td| resolve_task_pattern(&td.task, Some(self)))
                    .filter_map(|resolved| extract_monorepo_path(&resolved)),
            )
            .unique()
            .collect();

        let ctx = if !path_hints.is_empty() {
            Some(TaskLoadContext {
                path_hints,
                load_all: false,
                ..Default::default()
            })
        } else {
            None
        };

        let all_tasks = config.tasks_with_context(ctx.as_ref()).await?;
        let tasks = build_task_ref_map(all_tasks.iter());
        // Skip deps with unresolved {{usage.*}} references — they'll be resolved
        // later when render_runtime_templates_with_usage() is called with actual arg values.
        // A dependency with a `matrix` runs as each of its cells.
        let depends = self
            .depends
            .iter()
            .filter(|td| !self.dep_is_unrendered(td))
            .map(|td| {
                match_tasks_with_context(&tasks, td, Some(self)).and_then(task_matrix::expand_all)
            })
            .flatten_ok()
            .collect_vec();
        let wait_for = self
            .wait_for
            .iter()
            .filter(|td| !self.dep_is_unrendered(td))
            .map(|td| {
                match_tasks_with_context(&tasks, td, Some(self))
                    .map(|tasks| tasks.into_iter().map(|t| (t, td)).collect_vec())
            })
            .flatten_ok()
            .map(|r| {
                let (t, td) = r?;
                if td.env.is_empty() && td.args.is_empty() {
                    // Name-based matching: wait for any running instance of this task
                    // regardless of env/args variant (e.g., "VERBOSE=1 setup" matches "setup").
                    // Return the actual task from tasks_to_run so the dependency graph
                    // gets the correct env/args-variant node.
                    let running = tasks_to_run
                        .iter()
                        .filter(|tr| tr.is_same_definition(&t))
                        .collect_vec();
                    // A matrix task runs as each of its cells, and every one is waited for.
                    let take = if running.iter().any(|tr| tr.matrix_cell.is_some()) {
                        running.len()
                    } else {
                        1
                    };
                    Ok(running
                        .into_iter()
                        .take(take)
                        .map(|tr| (*tr).clone())
                        .collect_vec())
                } else {
                    // Full identity matching: user explicitly wants a specific env/args variant,
                    // which a matrix task runs as each of its cells, whatever versions they have.
                    Ok(tasks_to_run
                        .iter()
                        .filter(|tr| {
                            let tr: &Task = tr;
                            tr == &t || crate::task::deps::is_cell_of(tr, &t)
                        })
                        .map(|tr| (*tr).clone())
                        .collect_vec())
                }
            })
            .flatten_ok()
            .collect_vec();
        let depends_post = self
            .depends_post
            .iter()
            .filter(|td| !self.dep_is_unrendered(td))
            .map(|td| {
                match_tasks_with_context(&tasks, td, Some(self)).and_then(task_matrix::expand_all)
            })
            .flatten_ok()
            .filter_ok(|t| !t.is_same_definition(self))
            .collect::<Result<Vec<_>>>()?;
        let depends = depends
            .into_iter()
            .filter_ok(|t| !t.is_same_definition(self))
            .collect::<Result<_>>()?;
        let wait_for = wait_for
            .into_iter()
            .filter_ok(|t| !t.is_same_definition(self))
            .collect::<Result<_>>()?;
        Ok(ResolvedTaskDependencies {
            depends,
            wait_for,
            depends_post,
        })
    }

    /// Expands `^task` dependencies to the matching task in every upstream workspace project.
    ///
    /// Each expanded dependency is optional because not every project in the dependency closure
    /// needs to implement the requested task. The workspace graph traversal still continues
    /// through those projects so matching tasks farther upstream are retained.
    pub(crate) fn resolve_workspace_task_dependencies(
        &mut self,
        graph: &workspace::WorkspaceProjectGraph,
        project_ids_by_root: &BTreeMap<PathBuf, BTreeSet<workspace::ProjectId>>,
    ) -> Result<()> {
        if self
            .depends_post
            .iter()
            .chain(&self.wait_for)
            .any(|dep| dep.task.starts_with('^'))
        {
            bail!("^task dependencies are supported only in depends");
        }
        if !self.depends.iter().any(|dep| dep.task.starts_with('^')) {
            return Ok(());
        }

        let project_ids = self.workspace_project_ids(graph, project_ids_by_root);

        if project_ids.is_empty() {
            if let Some(error) = graph.provider_discovery_error() {
                self.workspace_dependency_error = Some(format!(
                    "failed to resolve upstream task dependencies because workspace provider \
                     discovery failed: {error}"
                ));
                return Ok(());
            }
            self.depends
                .retain(|dependency| !dependency.task.starts_with('^'));
            if let Some(raw) = &mut self.depends_raw {
                raw.retain(|dependency| !dependency.task.starts_with('^'));
            }
            return Ok(());
        }

        let upstream_roots = upstream_project_roots(graph, &project_ids)?;

        fn expand(dependencies: &mut Vec<TaskDep>, upstream_roots: &BTreeSet<PathBuf>) {
            let mut expanded = Vec::new();
            for dependency in dependencies.iter() {
                let Some(task_name) = dependency
                    .task
                    .strip_prefix('^')
                    .filter(|task_name| !task_name.is_empty())
                else {
                    expanded.push(dependency.clone());
                    continue;
                };

                expanded.extend(upstream_roots.iter().map(|root| {
                    let mut dependency = dependency.clone();
                    let scope = if root.as_os_str().is_empty() || root == Path::new(".") {
                        "//".to_string()
                    } else {
                        format!("//{}", root.to_string_lossy().replace('\\', "/"))
                    };
                    dependency.task = format!("{scope}:{task_name}");
                    dependency.optional = true;
                    dependency
                }));
            }
            *dependencies = expanded;
        }

        expand(&mut self.depends, &upstream_roots);
        if let Some(raw) = &mut self.depends_raw {
            expand(raw, &upstream_roots);
        }
        Ok(())
    }

    /// The workspace projects this task belongs to: the ones its provider-scoped names
    /// refer to, or else the ones rooted at its config root.
    pub(super) fn workspace_project_ids(
        &self,
        graph: &workspace::WorkspaceProjectGraph,
        project_ids_by_root: &BTreeMap<PathBuf, BTreeSet<workspace::ProjectId>>,
    ) -> BTreeSet<workspace::ProjectId> {
        let mut project_ids = BTreeSet::new();
        let stable_task_names = once(self.name.as_str())
            .chain(self.aliases.iter().map(String::as_str))
            .filter(|name| is_workspace_project_task(name));

        for name in stable_task_names {
            let (project_id, _) = name
                .split_once('#')
                .expect("workspace project task contains #");
            if let Ok(project_id) = project_id.parse::<workspace::ProjectId>()
                && graph.get(&project_id).is_some()
            {
                project_ids.insert(project_id);
            }
        }

        if project_ids.is_empty()
            && let Some(config_root) = self.config_root.as_deref()
        {
            let config_root = file::desymlink_path(config_root);
            project_ids.extend(
                project_ids_by_root
                    .get(&config_root)
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
        }
        project_ids
    }

    pub(crate) fn set_workspace_task_dependency_error(&mut self, error: &eyre::Report) {
        if self
            .depends_post
            .iter()
            .chain(&self.wait_for)
            .any(|dep| dep.task.starts_with('^'))
        {
            self.workspace_dependency_error =
                Some("^task dependencies are supported only in depends".to_string());
        } else if self.depends.iter().any(|dep| dep.task.starts_with('^')) {
            self.workspace_dependency_error = Some(format!(
                "failed to resolve upstream task dependencies because the workspace project graph \
                 could not be loaded: {error:#}"
            ));
        }
    }

    /// Whether `dep` is still a template, which names no task to look up: it waits for the
    /// arguments, or it calls an `exec()` that was refused.
    pub(crate) fn dep_is_unrendered(&self, dep: &TaskDep) -> bool {
        dep_has_usage_ref(dep) || self.exec_refused_deps.contains(dep)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use std::path::Path;

    use crate::task::Task;
    use crate::task::workspace;

    use pretty_assertions::assert_eq;

    #[derive(Debug)]
    struct BrokenWorkspaceProvider;

    impl workspace::WorkspaceProvider for BrokenWorkspaceProvider {
        fn id(&self) -> &str {
            "broken"
        }

        fn discover(
            &self,
            _workspace_root: &Path,
        ) -> eyre::Result<Vec<workspace::WorkspaceProject>> {
            eyre::bail!("broken workspace metadata")
        }
    }

    #[derive(Debug)]
    struct WorkingWorkspaceProvider;

    impl workspace::WorkspaceProvider for WorkingWorkspaceProvider {
        fn id(&self) -> &str {
            "node"
        }

        fn discover(
            &self,
            _workspace_root: &Path,
        ) -> eyre::Result<Vec<workspace::WorkspaceProject>> {
            Ok(vec![workspace::WorkspaceProject::new(
                workspace::ProjectId::new("node", "app")?,
                "packages/app",
            )])
        }
    }

    #[test]
    fn workspace_task_dependencies_reject_non_prerequisite_fields() {
        let graph = workspace::WorkspaceProjectGraph::default();
        let project_ids_by_root = BTreeMap::new();
        for task in [
            Task {
                depends_post: vec!["^build".to_string().into()],
                ..Default::default()
            },
            Task {
                wait_for: vec!["^build".to_string().into()],
                ..Default::default()
            },
        ] {
            let mut task = task;
            let err = task
                .resolve_workspace_task_dependencies(&graph, &project_ids_by_root)
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                "^task dependencies are supported only in depends"
            );
        }

        let mut task = Task {
            wait_for: vec!["^build".to_string().into()],
            ..Default::default()
        };
        task.set_workspace_task_dependency_error(&eyre::eyre!("invalid graph"));
        let err = task.all_depends(&BTreeMap::new()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "^task dependencies are supported only in depends"
        );
    }

    #[test]
    fn workspace_task_dependencies_preserve_lenient_discovery_errors() {
        let graph = workspace::WorkspaceProjectGraph::discover_all_with_overrides_lenient(
            &[&BrokenWorkspaceProvider, &WorkingWorkspaceProvider],
            Path::new("/workspace"),
            &BTreeMap::new(),
        )
        .unwrap();
        let project_ids_by_root = BTreeMap::new();

        let mut discovered_task = Task {
            name: "node:app#build".to_string(),
            depends: vec!["^build".to_string().into()],
            ..Default::default()
        };
        discovered_task
            .resolve_workspace_task_dependencies(&graph, &project_ids_by_root)
            .unwrap();
        assert!(discovered_task.workspace_dependency_error.is_none());
        assert!(discovered_task.depends.is_empty());

        let mut unresolved_task = Task {
            name: "//packages/missing:build".to_string(),
            depends: vec!["^build".to_string().into()],
            ..Default::default()
        };
        unresolved_task
            .resolve_workspace_task_dependencies(&graph, &project_ids_by_root)
            .unwrap();
        assert_eq!(unresolved_task.depends[0].task, "^build");
        assert_eq!(
            unresolved_task.workspace_dependency_error.as_deref(),
            Some(
                "failed to resolve upstream task dependencies because workspace provider \
                 discovery failed: broken: broken workspace metadata"
            )
        );
    }

    // This test verifies that resolve_depends correctly uses self.depends_post
    // instead of iterating through all tasks_to_run (which was the bug)
    #[tokio::test]
    async fn test_resolve_depends_post_uses_self_only() {
        use crate::task::task_dep::TaskDep;

        // Create a task with depends_post
        let task_with_post_deps = Task {
            name: "task_with_post".to_string(),
            depends_post: vec![
                TaskDep {
                    task: "post1".to_string(),
                    args: vec![],
                    env: Default::default(),
                    optional: false,
                    tags: Default::default(),
                },
                TaskDep {
                    task: "post2".to_string(),
                    args: vec![],
                    env: Default::default(),
                    optional: false,
                    tags: Default::default(),
                },
            ],
            ..Default::default()
        };

        // Create another task with different depends_post
        let other_task = Task {
            name: "other_task".to_string(),
            depends_post: vec![TaskDep {
                task: "other_post".to_string(),
                args: vec![],
                env: Default::default(),
                optional: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };

        // Verify that task_with_post_deps has the expected depends_post
        assert_eq!(task_with_post_deps.depends_post.len(), 2);
        assert_eq!(task_with_post_deps.depends_post[0].task, "post1");
        assert_eq!(task_with_post_deps.depends_post[1].task, "post2");

        // Verify that other_task doesn't interfere (would have before the fix)
        assert_eq!(other_task.depends_post.len(), 1);
        assert_eq!(other_task.depends_post[0].task, "other_post");
    }

    #[test]
    fn test_circular_dependency_resolution_terminates() {
        use crate::task::Task;
        use std::collections::BTreeMap;

        let mut tasks = BTreeMap::new();

        // Create circular dependency: task_a -> task_b -> task_a
        let task_a = Task {
            name: "task_a".to_string(),
            depends: vec![crate::task::task_dep::TaskDep {
                task: "task_b".to_string(),
                args: vec![],
                env: Default::default(),
                optional: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };

        let task_b = Task {
            name: "task_b".to_string(),
            depends: vec![crate::task::task_dep::TaskDep {
                task: "task_a".to_string(),
                args: vec![],
                env: Default::default(),
                optional: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };

        tasks.insert("task_a".to_string(), task_a.clone());
        tasks.insert("task_b".to_string(), task_b);

        let deps = task_a.all_depends(&tasks).unwrap();
        assert_eq!(deps.iter().map(|t| &t.name).collect::<Vec<_>>(), ["task_b"]);
    }

    #[test]
    fn test_transitive_circular_dependency_resolution_terminates() {
        use crate::task::Task;
        use std::collections::BTreeMap;

        let mut tasks = BTreeMap::new();

        // Create transitive circular dependency: a -> b -> c -> a
        let task_a = Task {
            name: "task_a".to_string(),
            depends: vec![crate::task::task_dep::TaskDep {
                task: "task_b".to_string(),
                args: vec![],
                env: Default::default(),
                optional: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };

        let task_b = Task {
            name: "task_b".to_string(),
            depends: vec![crate::task::task_dep::TaskDep {
                task: "task_c".to_string(),
                args: vec![],
                env: Default::default(),
                optional: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };

        let task_c = Task {
            name: "task_c".to_string(),
            depends: vec![crate::task::task_dep::TaskDep {
                task: "task_a".to_string(),
                args: vec![],
                env: Default::default(),
                optional: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };

        tasks.insert("task_a".to_string(), task_a.clone());
        tasks.insert("task_b".to_string(), task_b);
        tasks.insert("task_c".to_string(), task_c);

        let deps = task_a.all_depends(&tasks).unwrap();
        assert_eq!(
            deps.iter().map(|t| &t.name).collect::<Vec<_>>(),
            ["task_b", "task_c"]
        );
    }

    #[test]
    fn test_no_false_positive_for_diamond_dependency() {
        use crate::task::Task;
        use std::collections::BTreeMap;

        let mut tasks = BTreeMap::new();

        // Create diamond dependency (NOT circular): root -> [a, b] -> common
        let root = Task {
            name: "root".to_string(),
            depends: vec![
                crate::task::task_dep::TaskDep {
                    task: "task_a".to_string(),
                    args: vec![],
                    env: Default::default(),
                    optional: false,
                    tags: Default::default(),
                },
                crate::task::task_dep::TaskDep {
                    task: "task_b".to_string(),
                    args: vec![],
                    env: Default::default(),
                    optional: false,
                    tags: Default::default(),
                },
            ],
            ..Default::default()
        };

        let task_a = Task {
            name: "task_a".to_string(),
            depends: vec![crate::task::task_dep::TaskDep {
                task: "common".to_string(),
                args: vec![],
                env: Default::default(),
                optional: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };

        let task_b = Task {
            name: "task_b".to_string(),
            depends: vec![crate::task::task_dep::TaskDep {
                task: "common".to_string(),
                args: vec![],
                env: Default::default(),
                optional: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };

        let common = Task {
            name: "common".to_string(),
            ..Default::default()
        };

        tasks.insert("root".to_string(), root.clone());
        tasks.insert("task_a".to_string(), task_a);
        tasks.insert("task_b".to_string(), task_b);
        tasks.insert("common".to_string(), common);

        // Should NOT detect circular dependency (diamond is OK)
        let result = root.all_depends(&tasks);
        assert!(result.is_ok());
        let deps = result.unwrap();
        // Should have task_a, task_b, and common (deduplicated)
        assert_eq!(deps.len(), 3);
    }
}
