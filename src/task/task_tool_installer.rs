use crate::args::ToolArg;
use crate::config::{Config, Settings};
use crate::task::task_context_builder::TaskContextBuilder;
use crate::task::task_helpers::canonicalize_path;
use crate::task::{Deps, Task};
use crate::toolset::{InstallOptions, ToolRequest, ToolSource, ToolVersion, Toolset, lock_query};
use indexmap::IndexMap;
use jdx_err::Result;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Handles collection and installation of tools required by tasks
pub struct TaskToolInstaller<'a> {
    context_builder: &'a TaskContextBuilder,
    cli_tools: &'a [ToolArg],
}

impl<'a> TaskToolInstaller<'a> {
    pub fn new(context_builder: &'a TaskContextBuilder, cli_tools: &'a [ToolArg]) -> Self {
        Self {
            context_builder,
            cli_tools,
        }
    }

    /// Collect and install all tools needed by tasks
    pub async fn install_tools(
        &self,
        config: &mut Arc<Config>,
        tasks: &Deps,
        dry_run: bool,
        previewed_tools: &[ToolVersion],
    ) -> Result<()> {
        self.install_task_list(
            config,
            tasks.all().cloned().collect(),
            dry_run,
            previewed_tools,
            true,
        )
        .await
    }

    /// Install tools for tasks that were resolved after the initial graph.
    pub async fn install_tasks(
        &self,
        config: &mut Arc<Config>,
        tasks: Vec<Task>,
        dry_run: bool,
        previewed_tools: &[ToolVersion],
    ) -> Result<()> {
        self.install_task_list(config, tasks, dry_run, previewed_tools, false)
            .await
    }

    async fn install_task_list(
        &self,
        config: &mut Arc<Config>,
        tasks: Vec<Task>,
        dry_run: bool,
        previewed_tools: &[ToolVersion],
        reload_config: bool,
    ) -> Result<()> {
        // A `mise_env` task's tools are installed with the config of its environment, whose
        // aliases and lockfiles decide what its requests mean. Its dependencies and the
        // other tasks keep theirs.
        let mut plain = vec![];
        let mut selected: IndexMap<(PathBuf, String), Vec<&Task>> = IndexMap::new();
        for task in &tasks {
            let dir = task
                .mise_env()
                .and_then(|_| TaskContextBuilder::environment_dir(config, task));
            match (task.mise_env(), dir) {
                (Some(mise_env), Some(dir)) => selected
                    // spelled as task execution spells it, so both use one cached view
                    .entry((dir, mise_env.to_string()))
                    .or_default()
                    .push(task),
                _ => plain.push(task),
            }
        }

        let mut all_missing = vec![];
        if !plain.is_empty() || selected.is_empty() {
            let requests = self.collect_tool_requests(config, plain).await?;
            let toolset = self
                .build_toolset(config, self.cli_tools.to_vec(), requests)
                .await?;
            all_missing.extend(
                self.install_toolset(config, toolset, dry_run, previewed_tools, reload_config)
                    .await?,
            );
        }

        for ((dir, _), tasks) in selected {
            let Some(view) =
                Box::pin(TaskContextBuilder::environment_view(config, tasks[0], &dir)).await?
            else {
                continue;
            };
            let mut requests = vec![];
            for task in &tasks {
                requests.extend(task.tool_args()?.into_iter().filter_map(|tool| tool.tvr));
            }
            requests.extend(self.collect_tools_from_dir(config, &dir, tasks[0]).await?);
            let toolset = self
                .build_toolset(&view, self.cli_tools.to_vec(), requests)
                .await?;
            let mut installed_with = view.clone();
            all_missing.extend(
                self.install_toolset(
                    &mut installed_with,
                    toolset,
                    dry_run,
                    previewed_tools,
                    reload_config,
                )
                .await?,
            );
            // the installation reloaded the config, which the caller has to see
            if !Arc::ptr_eq(&installed_with, &view) {
                *config = installed_with;
            }
        }

        // Write bootstrap shims after every group has installed and reshimmed,
        // so a later group's reshim cannot prune an earlier group's task-local lazy shims.
        if !dry_run && let Err(err) = crate::shims::ensure_lazy_shims(&all_missing).await {
            warn!("failed to create shims for lazy tools: {err:#}");
        }

        Ok(())
    }

    /// Collect every tool request needed to prepare the supplied tasks without
    /// executing their commands or dependency graphs.
    pub async fn collect_tool_requests<'t>(
        &self,
        config: &Arc<Config>,
        tasks: impl IntoIterator<Item = &'t Task>,
    ) -> Result<Vec<ToolRequest>> {
        let tasks = tasks.into_iter().collect::<Vec<_>>();
        let mut requests = vec![];
        let mut seen_config_roots = HashSet::new();

        trace!("Collecting tools from {} tasks", tasks.len());

        for task in tasks {
            let mut task_requests: Vec<_> = task
                .tool_args()?
                .into_iter()
                .filter_map(|tool| tool.tvr)
                .collect();
            if let Some(dir) = TaskContextBuilder::environment_dir(config, task)
                && let Some(view) =
                    Box::pin(TaskContextBuilder::environment_view(config, task, &dir)).await?
            {
                // pin first: an entry may be recorded for the alias itself
                pin_to_environment_lockfiles(&view, &mut task_requests)?;
                expand_environment_aliases(config, &view, &mut task_requests)?;
            }
            requests.extend(task_requests);

            // Task execution combines task-level tools with the config hierarchy
            // that owns the task. Keep pre-installation consistent with that
            // environment, including file and monorepo tasks.
            // An imported workspace script loads its tools from its package, so the package's
            // idiomatic version files are installed too.
            // `mise_env` reads the hierarchy the task's environment is resolved from
            let config_root = match task.mise_env() {
                Some(_) => TaskContextBuilder::environment_dir(config, task),
                None => task
                    .package_root
                    .clone()
                    .or_else(|| task.cf(config).map(|task_cf| task_cf.config_root()))
                    .or_else(|| task.config_root.clone()),
            };
            if let Some(config_root) = config_root {
                // `mise_env` keeps the spelling task execution builds its view from
                let config_root = match task.mise_env() {
                    Some(_) => config_root,
                    None => canonicalize_path(&config_root),
                };
                if seen_config_roots.insert((config_root.clone(), task.mise_env())) {
                    let mut dir_requests = self
                        .collect_tools_from_dir(config, &config_root, task)
                        .await?;
                    if let Some(view) = Box::pin(TaskContextBuilder::environment_view(
                        config,
                        task,
                        &config_root,
                    ))
                    .await?
                    {
                        expand_environment_aliases(config, &view, &mut dir_requests)?;
                    }
                    requests.extend(dir_requests);
                }
            }
        }

        Ok(requests)
    }

    /// Collect tools from config files found in a directory hierarchy
    async fn collect_tools_from_dir(
        &self,
        config: &Arc<Config>,
        dir: &Path,
        task: &Task,
    ) -> Result<Vec<ToolRequest>> {
        let task_name = &task.name;
        let task_config_files = TaskContextBuilder::load_hierarchy(config, task, dir).await?;

        let mut tool_requests: Vec<ToolRequest> = vec![];
        let mut seen_tools: std::collections::HashSet<String> = std::collections::HashSet::new();

        for (source, cf) in task_config_files.iter() {
            let config_path = canonicalize_path(source);

            // Check cache first for this config file's tool request set
            // the cache is keyed by file alone, and a `mise_env` task renders the same file
            // with its own vars and env
            let cacheable = task.mise_env().is_none();
            let trs = if !cacheable {
                None
            } else {
                let cache = self
                    .context_builder
                    .tool_request_set_cache()
                    .read()
                    .expect("tool_request_set_cache RwLock poisoned");
                cache.get(&config_path).cloned()
            };

            let trs = if let Some(cached) = trs {
                trace!(
                    "Using cached tool request set from {}",
                    config_path.display()
                );
                cached
            } else {
                match cf.to_tool_request_set() {
                    Ok(trs) => {
                        let trs = Arc::new(trs);
                        if cacheable {
                            let mut cache = self
                                .context_builder
                                .tool_request_set_cache()
                                .write()
                                .expect("tool_request_set_cache RwLock poisoned");
                            cache.insert(config_path.clone(), Arc::clone(&trs));
                            trace!("Cached tool request set from {}", config_path.display());
                        }
                        trs
                    }
                    Err(e) => {
                        warn!(
                            "Failed to parse tools from {} for task {}: {}",
                            source.display(),
                            task_name,
                            e
                        );
                        continue;
                    }
                }
            };

            for (ba, reqs) in trs.tools.iter() {
                let tool_key = ba.to_string();
                if !seen_tools.contains(&tool_key) {
                    trace!(
                        "Adding tool {} from {} for task {}",
                        ba,
                        source.display(),
                        task_name
                    );
                    tool_requests.extend(reqs.iter().cloned());
                    seen_tools.insert(tool_key);
                }
            }
        }

        trace!(
            "Found {} tool requests in config hierarchy for task {}",
            tool_requests.len(),
            task_name
        );

        Ok(tool_requests)
    }

    /// Build a toolset from CLI tools and collected tool requests
    async fn build_toolset(
        &self,
        config: &Arc<Config>,
        all_tools: Vec<ToolArg>,
        all_tool_requests: Vec<ToolRequest>,
    ) -> Result<Toolset> {
        let source = ToolSource::Argument;
        let mut ts = Toolset::new(source.clone());

        // Add tools from CLI args and task.tools
        for tool_arg in all_tools {
            if let Some(tvr) = tool_arg.tvr {
                ts.add_version(tvr);
            }
        }

        // Add tools from config files
        for tr in all_tool_requests {
            trace!("Adding tool from config: {}", tr);
            ts.add_version(tr);
        }

        ts.resolve(config).await?;

        Ok(ts)
    }

    /// Install missing versions from the toolset, returning versions that remain missing
    /// (such as lazy tools that need bootstrap shims).
    async fn install_toolset(
        &self,
        config: &mut Arc<Config>,
        mut ts: Toolset,
        dry_run: bool,
        previewed_tools: &[ToolVersion],
        reload_config: bool,
    ) -> Result<Vec<ToolVersion>> {
        if dry_run {
            for tvl in ts.versions.values_mut() {
                tvl.versions.retain(|tv| !previewed_tools.contains(tv));
            }
        }
        let result = ts
            .install_missing_versions(
                config,
                &InstallOptions {
                    dry_run,
                    missing_args_only: !Settings::get().task.run_auto_install,
                    skip_auto_install: !Settings::get().task.run_auto_install
                        || !Settings::get().auto_install,
                    reload_config,
                    ..Default::default()
                },
            )
            .await;
        // An install that fails may have installed other tools first.
        if !dry_run
            && result
                .as_ref()
                .map_or(true, |(installed, _)| !installed.is_empty())
        {
            self.context_builder.note_env_change();
        }
        let (_, missing) = result?;

        Ok(missing)
    }
}

/// For requests that will be resolved with `config`: expand the aliases that only `view`,
/// the config of a task's `mise_env`, defines that way. Others stay as written, since a
/// lockfile records what was asked for.
fn expand_environment_aliases(
    config: &Config,
    view: &Config,
    requests: &mut [ToolRequest],
) -> Result<()> {
    for request in requests {
        if let ToolRequest::Version {
            backend, version, ..
        } = request
        {
            let target = backend.backend()?;
            if let Some(alias) = view.resolve_static_alias(&target, version)?
                && config.resolve_static_alias(&target, version)?.as_ref() != Some(&alias)
            {
                *version = alias;
            }
        }
    }
    Ok(())
}

/// A task's own `tools` name no config file, so they would be locked by the lockfiles of the
/// config installing them. Take the version the lockfiles of the task's `mise_env` pin.
fn pin_to_environment_lockfiles(view: &Config, requests: &mut [ToolRequest]) -> Result<()> {
    for request in requests {
        let mut locked = request.lockfile_resolve(view)?;
        // as resolution does, look again for what an alias means
        if locked.is_none()
            && let ToolRequest::Version {
                backend, version, ..
            } = request
            && let Some(alias) = view.resolve_static_alias(&backend.backend()?, version)?
        {
            let (query, prefix_boundary) = lock_query(&alias);
            locked = request.lockfile_resolve_with_prefix(view, query, prefix_boundary, false)?;
        }
        let Some(locked) = locked else {
            continue;
        };
        match request {
            ToolRequest::Version { version, .. } => *version = locked.version,
            // a selector names no version itself, so the pin replaces it
            ToolRequest::Prefix {
                backend,
                options,
                source,
                lockfile_scope,
                ..
            }
            | ToolRequest::Sub {
                backend,
                options,
                source,
                lockfile_scope,
                ..
            } => {
                *request = ToolRequest::Version {
                    backend: backend.clone(),
                    version: locked.version,
                    options: options.clone(),
                    source: source.clone(),
                    lockfile_scope: lockfile_scope.clone(),
                };
            }
            // a ref, a path and `system` are locked as written
            ToolRequest::Ref { .. } | ToolRequest::Path { .. } | ToolRequest::System { .. } => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_task_tool_installer_new() {
        let context_builder = TaskContextBuilder::new();
        let cli_tools: Vec<ToolArg> = vec![];
        let installer = TaskToolInstaller::new(&context_builder, &cli_tools);
        assert_eq!(installer.cli_tools.len(), 0);
    }
}
