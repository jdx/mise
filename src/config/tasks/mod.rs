use super::CachedTasks;
use super::settings::{Settings, SettingsExt};
use crate::config::config_file::ConfigFile;
use crate::config::config_file::mise_toml::Tasks;
use crate::file::display_path;
use crate::task::task_file_providers::{OCI_INCLUDE_PREFIX, TaskFileArtifact, ZIP_INCLUDE_PREFIX};
use crate::task::{RunEntry, Task, is_workspace_project_task, monorepo_scope, split_monorepo_name};
use crate::tera::contains_template_syntax;
use crate::{dirs, env, file};
use indexmap::{IndexMap, IndexSet};
use itertools::Itertools;
use jdx_err::{Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::config_roots::{discover_monorepo_subdirs, expand_config_root_dirs, has_mise_config};
use super::discovery::{
    all_dirs, all_dirs_from, config_path_is_ignored, config_paths_in_dir, is_conf_d_folder_file,
};
use super::global_config::{
    global_config_files, is_global_config, is_override_config, override_config_files,
    system_config_files,
};
use super::monorepo::{
    dir_is_in_enclosing_monorepo, enclosing_monorepo_roots, expand_monorepo_path_alias,
    find_monorepo_config,
};
use super::{Config, ConfigMap, config_file, configs_at_root, desymlink_project_root};
use definitions::{
    CascadedTaskConfig, ResolvedTaskConfig, ResolvedTaskEnvironment, ResolvedTaskInputs,
    TaskConfigEntries, TaskDefinitions, apply_task_config_cache_default, apply_task_config_inputs,
    apply_task_config_rust_cache_default, cascade_through_root, cascaded_task_config_for_dir,
    collect_task_definitions, collect_task_templates, first_task_config_list,
    resolve_task_template, task_has_command,
};
use include_glob::expand_bounded_task_include;
use includes::{
    CACHED_REMOTE_TASK_INCLUDES, LoadTaskIncludesOptions, SKIP_REMOTE_TASK_INCLUDES,
    cached_remote_task_include, default_task_includes, is_remote_task_include, load_tasks_includes,
    resolve_git_url_to_path, resolve_oci_url_to_path, resolve_task_excludes,
    user_global_task_includes,
};
use merge::{merge_file_and_config_tasks, strip_task_extension, tasks_have_same_source};
use trust::{
    ensure_remote_task_source_pinned, is_global_task_include_path, record_safe_mode_skip,
    safe_mode_task_include_bounds,
};

pub(super) mod declared;
pub(super) mod definitions;
pub(super) mod include_glob;
pub(super) mod includes;
mod merge;
pub(super) mod trust;

#[derive(Debug, thiserror::Error)]
#[error("failed to load tasks after discovering task package requirements")]
pub(crate) struct TaskPackagesDiscovered;

impl Config {
    /// Apply only declaration layers to inline tasks of this lockfile's writers.
    /// Full task discovery would load includes and render unrelated templates.
    pub(crate) fn inline_task_tools_for_lock(
        &self,
        writers: &[PathBuf],
    ) -> Vec<(String, crate::task::TaskToolValue)> {
        let definitions = std::cell::LazyCell::new(|| {
            let graph = find_monorepo_config(&self.config_files)
                .filter(|config| !config.task_defaults.is_empty())
                .and_then(|_| self.workspace_project_graph_for_task_loading().ok());
            collect_task_definitions(&self.config_files, graph.as_deref())
        });
        // Writers arrive lowest precedence first. Use the same command and
        // metadata overlay rules as discovery, separately for each project.
        let mut roots = BTreeMap::<_, Vec<Task>>::new();
        for file in writers
            .iter()
            .rev()
            .filter_map(|path| self.config_files.get(path))
        {
            let root = file.config_root();
            // A conf.d folder has its own root for templates and defaults,
            // but its tasks compete with the enclosing project's commands.
            let project = config_file::config_root::project_by_name(file.get_path());
            roots.entry(project.clone()).or_default();
            for task in file.tasks() {
                let mut task = task.clone();
                task.config_root.get_or_insert_with(|| root.clone());
                // A missing named template must not hide the task's own tools.
                let _ = definitions::apply_named_template(&mut task, &definitions);
                definitions::apply_workspace_task_default(&mut task, &definitions);
                roots.entry(project.clone()).or_default().push(task);
            }
        }
        // A root task default can create a task that no writer declares. Its tools are in the
        // lockfile of the config root, or of a config above one that has no config.
        let created = definitions
            .workspace_defaults
            .iter()
            .flat_map(|defaults| {
                defaults.created_tasks().filter(|(name, default)| {
                    writers.contains(&default.source)
                        || roots.iter().any(|(root, tasks)| {
                            defaults.creates_tasks_in(root)
                                && !tasks.iter().any(|task| declares_task(task, name))
                        })
                })
            })
            .flat_map(|(_, default)| default.template.tools.clone())
            .collect_vec();
        roots
            .into_values()
            .flat_map(|tasks| merge_file_and_config_tasks(Vec::new(), tasks))
            .flat_map(|task| task.tools)
            .chain(created)
            .collect()
    }

    /// An install merge cannot distinguish obsolete selectors from live file
    /// task selectors on a shared row. Inspect literal declarations and default
    /// directory names only. Never expand includes or read script bodies.
    pub(crate) fn may_have_file_tasks_for_lock(&self, writers: &[PathBuf]) -> bool {
        let defaults = default_task_includes();
        writers.is_empty()
            || writers.iter().any(|path| {
                let Some(file) = self.config_files.get(path) else {
                    return true;
                };
                let root = file.config_root();
                let global = is_global_config(path);
                // Includes can cascade from an ancestor writing a different lock.
                // Global task includes never supply project tasks.
                self.config_files.values().any(|source| {
                    source
                        .task_config()
                        .includes
                        .as_ref()
                        .is_some_and(|paths| !paths.is_empty())
                        && global == is_global_config(source.get_path())
                        && (global || root.starts_with(source.config_root()))
                }) || defaults
                    .iter()
                    .any(|dir| root.join(dir).try_exists().unwrap_or(true))
                    || (global && dirs::CONFIG.join("tasks").try_exists().unwrap_or(true))
            })
    }

    pub async fn tasks(&self) -> Result<Arc<BTreeMap<String, Task>>> {
        self.tasks_with_context(None).await
    }

    pub async fn tasks_with_context(
        &self,
        ctx: Option<&crate::task::TaskLoadContext>,
    ) -> Result<Arc<BTreeMap<String, Task>>> {
        let expanded_ctx = self.expand_path_hints(ctx)?;
        // Use the entire context as cache key
        // Default context (None) becomes TaskLoadContext::default()
        let cache_key = expanded_ctx.clone().unwrap_or_default();

        // Check if already cached
        if let Some(cached) = self.tasks_cache.get(&cache_key) {
            return Ok(cached.visible.clone());
        }

        // Not cached, load tasks
        let tasks = measure!("config::load_all_tasks_with_context", {
            self.load_all_tasks_with_context(Config::get().await?, expanded_ctx.as_ref(), false)
                .await?
        });
        let visible = tasks.visible.clone();
        self.tasks_cache.insert(cache_key, Arc::new(tasks));
        Ok(visible)
    }

    /// The tasks whose tools this config's lockfiles hold: those of the directory
    /// it is seen from, or else of the current command.
    pub async fn tasks_for_lock(
        self: &Arc<Self>,
        ctx: &crate::task::TaskLoadContext,
    ) -> Result<Arc<BTreeMap<String, Task>>> {
        if self.dir_view.is_some() {
            self.tasks_seen_from_here(Some(ctx)).await
        } else {
            self.tasks_with_context(Some(ctx)).await
        }
    }

    /// The tasks `mise run` finds in the directory this config is seen from (see
    /// [`Config::seen_from`]). [`Config::tasks_with_context`] instead loads what the current
    /// command sees, whichever config it is called on.
    pub(crate) async fn tasks_seen_from_here(
        self: &Arc<Self>,
        ctx: Option<&crate::task::TaskLoadContext>,
    ) -> Result<Arc<BTreeMap<String, Task>>> {
        let ctx = self.expand_path_hints(ctx)?;
        let cache_key = ctx.clone().unwrap_or_default();
        if let Some(cached) = self.tasks_cache.get(&cache_key) {
            return Ok(cached.visible.clone());
        }
        let loading = self.load_all_tasks_with_context(self.clone(), ctx.as_ref(), false);
        let tasks = Box::pin(loading).await?;
        let visible = tasks.visible.clone();
        self.tasks_cache.insert(cache_key, Arc::new(tasks));
        Ok(visible)
    }

    fn expand_path_hints(
        &self,
        ctx: Option<&crate::task::TaskLoadContext>,
    ) -> Result<Option<crate::task::TaskLoadContext>> {
        let path_aliases = self.monorepo_path_aliases()?;
        Ok(ctx.map(|ctx| {
            let mut ctx = ctx.clone();
            ctx.path_hints = ctx
                .path_hints
                .iter()
                .map(|hint| expand_monorepo_path_alias(hint, &path_aliases))
                .collect();
            ctx
        }))
    }

    /// Snapshot the completed task maps without holding a cache guard across trust checks.
    pub(crate) fn loaded_task_maps(&self, include_shared: bool) -> Vec<Arc<CachedTasks>> {
        self.tasks_cache
            .iter()
            .filter(|entry| include_shared || !entry.key().shared_only)
            .map(|entry| entry.value().clone())
            .collect()
    }

    /// A remote include cannot vouch for its cache file. The trusted config
    /// must name the immutable source literally, and the local template must
    /// supply the entire package declaration without remote overrides.
    pub(crate) fn pins_included_task_packages(
        &self,
        task: &Task,
        declaring_config: &Path,
        overlay: &Path,
    ) -> bool {
        let (Some(source), Some(name)) = (&task.remote_include, &task.extends) else {
            return false;
        };
        super::remote_include::is_pinned(source)
            && self
                .config_files
                .get(declaring_config)
                .and_then(|cf| cf.task_config().includes.as_ref())
                .is_some_and(|includes| includes.contains(source))
            && self.config_files.get(overlay).is_some_and(|cf| {
                cf.task_templates()
                    .get(name)
                    .is_some_and(|template| template.packages == task.packages)
            })
    }

    pub(crate) async fn reload_tasks_with_context(
        &self,
        ctx: Option<&crate::task::TaskLoadContext>,
    ) -> Result<Arc<BTreeMap<String, Task>>> {
        let cache_key = self.expand_path_hints(ctx)?.unwrap_or_default();
        self.tasks_cache.remove(&cache_key);
        self.tasks_with_context(ctx).await
    }

    /// Every task the config scopes define, highest precedence first, including the ones a
    /// task of the same name shadows in [`Config::tasks`]. Inferred workspace tasks are not
    /// included, since they are derived rather than defined.
    pub async fn tasks_with_shadowed(&self) -> Result<Vec<Task>> {
        let config = Config::get().await?;
        let workspace_graph = config
            .monorepo_root()
            .is_some()
            .then(|| config.workspace_project_graph_for_task_loading());
        let task_definitions = collect_task_definitions(
            &config.config_files,
            workspace_graph
                .as_ref()
                .and_then(|graph| graph.as_ref().ok())
                .map(Arc::as_ref),
        );
        load_scoped_tasks(&config, None, &task_definitions).await
    }

    /// Tasks keyed by both their name and their aliases. A task's own name
    /// always wins over another task's alias, so a `tests` task aliased to
    /// `test` in a parent config cannot shadow a `test` task defined closer to
    /// the current directory (#13219).
    pub async fn tasks_with_aliases(&self) -> Result<BTreeMap<String, Task>> {
        let tasks = self.tasks().await?;
        let mut map: BTreeMap<String, Task> = tasks
            .values()
            .flat_map(|t| t.aliases.iter().map(|a| (a.to_string(), t.clone())))
            .collect();
        for t in tasks.values() {
            map.insert(t.name.clone(), t.clone());
        }
        Ok(map)
    }

    fn shared_task_config(&self) -> Arc<Config> {
        let mut files = self.config_files.clone();
        files.retain(|path, _| !crate::lockfile::is_local_config(path));
        self.with_config_files(files)
    }

    /// Reload a shared task whose effective packages use a local overlay.
    /// Task discovery reads from disk, so use the proposed config directly.
    pub async fn shared_package_task(&self, task: &Task) -> Result<Option<Task>> {
        if task.package_overlay_path.is_none()
            || crate::lockfile::is_local_config(&task.config_source)
        {
            return Ok(None);
        }
        let shared = self.shared_task_config();
        let root = shared
            .config_files
            .get(&task.config_source)
            .ok_or_else(|| jdx_err::err!("missing shared config for task {}", task.name))?
            .config_root();
        let tasks =
            load_tasks_in_dir_inner(&shared, &root, &shared.config_files, DirectoryView::Shared)
                .await?;
        Ok(tasks
            .into_iter()
            .find(|t| t.name == task.name && t.config_source == task.config_source))
    }

    /// Resolve an individual task in the proposal without environment
    /// overlays, using the same filtered view as a project package edit.
    pub(crate) async fn base_package_tasks_in_dir(
        self: &Arc<Self>,
        dir: &Path,
    ) -> Result<Vec<Task>> {
        load_tasks_in_dir_inner(self, dir, &self.config_files, DirectoryView::BaseEdit).await
    }

    pub(crate) async fn package_edit_tasks(
        &self,
        ctx: &crate::task::TaskLoadContext,
    ) -> Result<Arc<BTreeMap<String, Task>>> {
        let config = self.with_config_files(self.config_files.clone());
        Ok(self
            .load_all_tasks_with_context(config, Some(ctx), true)
            .await?
            .visible)
    }

    async fn load_all_tasks_with_context(
        &self,
        mut config: Arc<Config>,
        ctx: Option<&crate::task::TaskLoadContext>,
        base_edit: bool,
    ) -> Result<CachedTasks> {
        // Filtering tasks after the name map is built would lose any shared
        // definition shadowed by a local task or template of the same name.
        let shared_only = ctx.is_some_and(|ctx| ctx.shared_only);
        if shared_only {
            config = config.shared_task_config();
        }
        time!("load_all_tasks");

        let workspace_graph = config
            .monorepo_root()
            .is_some()
            .then(|| config.workspace_project_graph_for_task_loading());
        let mut task_definitions = collect_task_definitions(
            &config.config_files,
            workspace_graph
                .as_ref()
                .and_then(|graph| graph.as_ref().ok())
                .map(Arc::as_ref),
        );

        task_definitions.shared_only = shared_only;
        task_definitions.base_edit = base_edit;

        // Highest precedence first; the reversed collect lets the last insert win.
        let globals = ctx.map(|c| c.globals).unwrap_or_default();
        // Loaded tasks are cached and shared, so they load alike for every command, also one
        // that runs no command of its own (`mise tasks plan`).
        let loading = load_scoped_tasks(&config, ctx, &task_definitions);
        let mut tasks = BTreeMap::new();
        let mut shadowed_package_tasks = Vec::new();
        for task in Box::pin(crate::tera::with_exec(loading))
            .await
            .map_err(|err| {
                if task_definitions.saw_task_packages.load(Ordering::Relaxed) {
                    err.wrap_err(TaskPackagesDiscovered)
                } else {
                    err
                }
            })?
            .into_iter()
            .filter(|t| globals.allows(t.global))
            .rev()
            .inspect(|t| {
                trace!(
                    "loaded task {} – {}",
                    &t.name,
                    display_path(&t.config_source)
                )
            })
        {
            if let Some(previous) = tasks.insert(task.name.clone(), task)
                && !previous.packages.is_empty()
                && previous.package_overlay_path.is_some()
                && !previous.global
            {
                shadowed_package_tasks.push(previous);
            }
        }
        let settings = Settings::get();
        if !settings.task.auto_infer.is_empty() && globals.allows(false) {
            let inferred_tasks = match workspace_graph.as_ref() {
                Some(Ok(graph)) => {
                    inferred_workspace_tasks(
                        &config,
                        &task_definitions,
                        graph,
                        &settings.task.auto_infer,
                    )
                    .await
                }
                Some(Err(err)) => {
                    warn!(
                        "failed to load workspace project graph; inferred tasks and root task \
                         defaults are unavailable: {err:#}"
                    );
                    Vec::new()
                }
                None => Vec::new(),
            };
            for task in inferred_tasks {
                // Explicit project tasks replace provider inference. Preserve the provider-scoped
                // name as an alias, but never merge provider fields into the explicit definition.
                if tasks.contains_key(&task.name) {
                    let available_aliases = task
                        .aliases
                        .into_iter()
                        .filter(|alias| {
                            !tasks.contains_key(alias)
                                && !tasks
                                    .values()
                                    .any(|explicit| explicit.aliases.contains(alias))
                        })
                        .collect::<Vec<_>>();
                    tasks
                        .get_mut(&task.name)
                        .expect("explicit task name was just found")
                        .aliases
                        .extend(available_aliases);
                    continue;
                }
                let explicit_name = task
                    .aliases
                    .iter()
                    .find(|alias| tasks.contains_key(*alias))
                    .cloned()
                    .or_else(|| {
                        task.aliases.iter().find_map(|alias| {
                            tasks.iter().find_map(|(name, explicit)| {
                                (explicit.file.is_some() && strip_task_extension(name) == alias)
                                    .then(|| name.clone())
                            })
                        })
                    })
                    .or_else(|| {
                        task.aliases.iter().find_map(|alias| {
                            tasks.iter().find_map(|(name, explicit)| {
                                explicit.aliases.contains(alias).then(|| name.clone())
                            })
                        })
                    });
                if let Some(explicit_name) = explicit_name {
                    let explicit = tasks
                        .get_mut(&explicit_name)
                        .expect("explicit task name was just found");
                    if !explicit.aliases.contains(&task.name) {
                        explicit.aliases.push(task.name);
                    }
                    continue;
                }
                if tasks
                    .values()
                    .any(|explicit| explicit.aliases.contains(&task.name))
                {
                    continue;
                }
                tasks.insert(task.name.clone(), task);
            }
        }
        if let Some(monorepo_root) = config.monorepo_root() {
            match workspace_graph.as_ref() {
                Some(Ok(graph)) => {
                    let mut project_ids_by_root = BTreeMap::new();
                    for project in graph.projects() {
                        project_ids_by_root
                            .entry(desymlink_project_root(&monorepo_root.join(&project.root)))
                            .or_insert_with(BTreeSet::new)
                            .insert(project.id.clone());
                    }
                    for task in tasks.values_mut() {
                        task.resolve_workspace_task_dependencies(graph, &project_ids_by_root)?;
                        if task.may_have_upstream_sources() {
                            let dirs = task.upstream_project_dirs(
                                graph,
                                &project_ids_by_root,
                                &monorepo_root,
                            );
                            task.set_upstream_sources(&config, dirs).await;
                        }
                    }
                }
                Some(Err(err)) => {
                    for task in tasks.values_mut() {
                        task.set_workspace_task_dependency_error(err);
                        if task.may_have_upstream_sources() {
                            let reason =
                                format!("the workspace project graph could not be loaded: {err:#}");
                            task.set_upstream_sources(&config, Err(reason)).await;
                        }
                    }
                }
                _ => {}
            }
        } else {
            for task in tasks.values_mut() {
                if task.may_have_upstream_sources() {
                    let reason = "they need `monorepo_root = true`".to_string();
                    task.set_upstream_sources(&config, Err(reason)).await;
                }
            }
        }
        let path_aliases = self.monorepo_path_aliases()?;
        add_path_aliases(&mut tasks, &path_aliases);
        let all_tasks = tasks.clone();
        for task in tasks.values_mut() {
            task.display_name = task.display_name(&all_tasks);
        }
        time!("load_all_tasks {count}", count = tasks.len(),);
        Ok(CachedTasks {
            visible: Arc::new(tasks),
            shadowed_package_tasks,
        })
    }
}

/// Give each task under a `[monorepo.path_aliases]` target its names under the alias, for its own
/// name and for its aliases.
fn add_path_aliases(tasks: &mut BTreeMap<String, Task>, path_aliases: &BTreeMap<String, String>) {
    if path_aliases.is_empty() {
        return;
    }
    let shorten = |(path, name): (&str, &str)| {
        path_aliases
            .iter()
            .filter_map(|(alias, target)| {
                let suffix = path
                    .strip_prefix(target.as_str())
                    .filter(|suffix| suffix.is_empty() || suffix.starts_with('/'))?;
                Some(format!("//{alias}{suffix}:{name}"))
            })
            .collect_vec()
    };
    let mut added = Vec::new();
    for (key, task) in tasks.iter() {
        let task_path = split_monorepo_name(&task.name).map(|(path, _)| path);
        // A bare alias belongs to the task's own project.
        let bare_aliases = task
            .aliases
            .iter()
            .filter(|alias| !alias.starts_with("//") && !is_workspace_project_task(alias))
            .filter_map(|alias| Some((task_path?, alias.as_str())));
        let own_names = split_monorepo_name(&task.name)
            .into_iter()
            .flat_map(shorten)
            .collect_vec();
        let aliases = task
            .aliases
            .iter()
            .filter_map(|alias| split_monorepo_name(alias))
            .chain(bare_aliases)
            // Another task may have the alias as its name, and a name wins over an alias (see
            // `build_task_ref_map`).
            .filter(|(path, alias)| !tasks.contains_key(&format!("//{path}:{alias}")))
            .flat_map(shorten)
            .collect_vec();
        if !own_names.is_empty() || !aliases.is_empty() {
            added.push((key.clone(), (own_names, aliases)));
        }
    }
    for (key, (own_names, aliases)) in added {
        let Some(task) = tasks.get_mut(&key) else {
            continue;
        };
        for alias in own_names.iter().chain(&aliases) {
            if !task.aliases.contains(alias) {
                task.aliases.push(alias.clone());
            }
        }
        task.path_alias_names = own_names.into();
    }
}

fn prefix_monorepo_task_names(tasks: &mut [Task], dir: &Path, monorepo_root: &Path) {
    if let Some(scope) = monorepo_scope(monorepo_root, dir) {
        for task in tasks.iter_mut() {
            task.name = format!("{scope}:{}", task.name);
        }
    }
}

async fn inferred_workspace_tasks(
    config: &Arc<Config>,
    task_definitions: &TaskDefinitions,
    graph: &crate::task::workspace::WorkspaceProjectGraph,
    providers: &BTreeSet<String>,
) -> Vec<Task> {
    let Some(monorepo_root) = config.monorepo_root() else {
        return Vec::new();
    };
    let mut tasks = Vec::new();

    let projects = graph
        .projects()
        .filter(|project| {
            !project.tasks.is_empty()
                && project
                    .id
                    .as_str()
                    .split_once(':')
                    .is_some_and(|(provider, _)| providers.contains(provider))
        })
        .map(|project| (project, monorepo_root.join(&project.root)))
        .collect::<Vec<_>>();
    let project_cfs = futures_util::future::join_all(projects.iter().map(|(_, project_root)| {
        inferred_project_config(config, &monorepo_root, project_root, task_definitions)
    }))
    .await;

    for ((project, project_root), project_cf) in projects.into_iter().zip(project_cfs) {
        let path_scope = monorepo_scope(&monorepo_root, &project_root);
        for (name, inferred) in &project.tasks {
            let aliases = path_scope
                .as_ref()
                .map(|scope| vec![format!("{scope}:{name}")])
                .unwrap_or_default();
            let mut task = Task {
                name: format!("{}#{name}", project.id),
                description: inferred.description.clone(),
                aliases,
                config_source: monorepo_root.join(&inferred.source),
                config_root: Some(project_root.clone()),
                package_root: Some(project_root.clone()),
                cf: project_cf.clone(),
                raw_args: true,
                run: vec![RunEntry::Script(inferred.command.clone())],
                ..Default::default()
            };
            // What a provider imports is text from manifests and directory names, which no
            // trust decision covers. Only config is a template. A task's command, aliases,
            // sources, outputs and dependencies are all rendered (some again when it runs),
            // with `exec()` available, so an import that holds template syntax there cannot
            // be used as it is written.
            let suggestions = &inferred.suggestions;
            if std::iter::once(&inferred.command)
                .chain(&task.aliases)
                .chain(&suggestions.inputs)
                .chain(suggestions.outputs.iter().flatten())
                .chain(suggestions.depends.iter().flatten())
                .any(|text| contains_template_syntax(text))
            {
                warn!(
                    "Inferred task {} in {} has template syntax in its name, path, inputs, \
                     outputs or dependencies, and imported text is not rendered. Task will not \
                     be available.",
                    task.name,
                    display_path(&task.config_source)
                );
                continue;
            }
            inferred.suggestions.apply_before_defaults(&mut task);
            if let Err(err) = resolve_task_template(&mut task, task_definitions) {
                warn!(
                    "Failed to resolve inferred task {} in {}: {err:#}. Task will not be available.",
                    task.name,
                    display_path(&task.config_source)
                );
                continue;
            }
            inferred.suggestions.apply_after_defaults(&mut task);
            // The description is the script itself and is only displayed, so it stays out of
            // `render` and is shown as written, e.g. `docker inspect -f '{{.Id}}' web`. A
            // description that a root task default supplied is config and still renders.
            let description =
                (!inferred.description.is_empty()).then(|| std::mem::take(&mut task.description));
            // A package script runs in its package. With no `dir` of its own, it must not take
            // `task_config.dir` from the config above, which `Task::dir` would read only when
            // that config is not the current project's. This comes before the
            // `dir` check below, so a broken `task_config.dir` there cannot drop the script.
            if task.dir.is_none() {
                task.dir = Some(project_root.to_string_lossy().to_string());
                task.dir_rendered = true;
            }
            // `render` leaves a broken `dir` template raw, but an inferred task is not
            // user-authored, so drop it instead of failing later.
            let rendered = match task.render(config, &project_root).await {
                Ok(()) => task.dir(config).await.map(|_| ()),
                Err(err) => Err(err),
            };
            if let Err(err) = rendered {
                warn!(
                    "Failed to render inferred task {} in {}: {err:#}. Task will not be available.",
                    task.name,
                    display_path(&task.config_source)
                );
                continue;
            }
            if let Some(description) = description {
                task.description = description;
            }
            tasks.push(task);
        }
    }

    tasks
}

/// The config a workspace project's inferred tasks run with, as a task defined in that
/// project's own config does: the highest-precedence config of the project's directory or,
/// when it has none, of the nearest directory above it inside the monorepo. The task then
/// gets that hierarchy's `[env]` and tools wherever it runs from. `None` when no such config
/// exists, or when it belongs to the current project, whose hierarchy the task then uses
/// like any other task.
async fn inferred_project_config(
    config: &Config,
    monorepo_root: &Path,
    project_root: &Path,
    definitions: &TaskDefinitions,
) -> Option<Arc<dyn ConfigFile>> {
    nearest_project_config(config, monorepo_root, project_root, definitions)
        .await
        .filter(|cf| cf.project_root() != config.project_root)
}

/// The highest-precedence config of `project_root` or, when it has none, of the nearest
/// directory above it inside the monorepo.
///
/// A config that does not parse is left out quietly: loading that project's own tasks
/// warns about it, while this runs on every task load, whichever task runs.
async fn nearest_project_config(
    config: &Config,
    monorepo_root: &Path,
    project_root: &Path,
    definitions: &TaskDefinitions,
) -> Option<Arc<dyn ConfigFile>> {
    let path = project_root
        .ancestors()
        .take_while(|dir| file::path_starts_with_resolved(dir, monorepo_root))
        .find_map(|dir| {
            config_paths_in_dir(dir).into_iter().find(|path| {
                definitions.includes_config(path) && !config_path_is_ignored(path, false)
            })
        })?;
    let cf = match config.config_files.get(&path) {
        Some(cf) => cf.clone(),
        None => match config_file::parse(&path).await {
            Ok(cf) => cf,
            Err(err) => {
                debug!(
                    "Failed to parse config file {}: {err:#}. Tasks of {} run without it.",
                    display_path(&path),
                    display_path(project_root)
                );
                return None;
            }
        },
    };
    Some(cf)
}

async fn load_local_tasks_with_context(
    config: &Arc<Config>,
    ctx: Option<&crate::task::TaskLoadContext>,
    templates: &TaskDefinitions,
) -> Result<Vec<Task>> {
    let mut tasks = vec![];
    let monorepo_config = find_monorepo_config(&config.config_files);
    let monorepo_root = monorepo_config.as_ref().map(|config| config.root.clone());

    // Load tasks from parent directories (current working directory up to root)

    let local_config_files = config
        .config_files
        .iter()
        .filter(|(_, cf)| !is_global_config(cf.get_path()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect::<IndexMap<_, _>>();
    let enclosing_roots = monorepo_root
        .as_deref()
        .map(|root| enclosing_monorepo_roots(&config.config_files, root))
        .unwrap_or_default();
    let start_dirs = match config
        .dir_view
        .as_ref()
        .and_then(|view| view.cwd.as_deref())
    {
        Some(cwd) => all_dirs_from(cwd)?,
        None => all_dirs()?,
    };
    for d in start_dirs {
        if mise_util::testing::in_tests() && !d.starts_with(*dirs::HOME) {
            continue;
        }
        if let Some(ref monorepo_root) = monorepo_root
            && dir_is_in_enclosing_monorepo(&d, monorepo_root, &enclosing_roots)
        {
            trace!(
                "skipping tasks in {}: belongs to a monorepo enclosing {}",
                display_path(&d),
                display_path(monorepo_root)
            );
            continue;
        }
        let mut dir_tasks =
            load_tasks_in_dir_with_definitions(config, &d, &local_config_files, templates).await?;

        if let Some(ref monorepo_root) = monorepo_root {
            prefix_monorepo_task_names(&mut dir_tasks, &d, monorepo_root);
        }

        tasks.extend(dir_tasks);
    }

    // Determine if we should load monorepo tasks from subdirectories
    // We should load subdirs if:
    // 1. load_all is true (--all flag or wildcard patterns like //...:task)
    // 2. OR we have specific path_hints (patterns like //foo/bar:task)
    let should_load_subdirs = ctx.is_some_and(|c| c.load_all || !c.path_hints.is_empty());

    // If in a monorepo, also discover and load tasks from subdirectories
    if let Some(monorepo_root) = &monorepo_root {
        // By default, only load tasks from current directory hierarchy (already loaded above)
        // With --all flag or path hints, also load tasks from matching subdirectories
        if !should_load_subdirs {
            // Default: don't load any additional monorepo subdirs (they're not in our hierarchy)
            return Ok(tasks);
        }

        // Get config_roots from [monorepo] section if defined
        let config_roots = monorepo_config
            .as_ref()
            .and_then(|config| config.monorepo.config_roots.as_ref());
        // A root task default can create tasks in config roots that have no config or tasks of
        // their own, which discovery leaves out.
        let creating = templates
            .workspace_defaults
            .as_ref()
            .filter(|defaults| defaults.creates_tasks());
        let subdirs = match (creating, config_roots) {
            (Some(defaults), Some(patterns)) => {
                let mut dirs = expand_config_root_dirs(monorepo_root, patterns, ctx)?;
                dirs.retain(|dir| defaults.creates_tasks_in(dir) || has_mise_config(dir));
                dirs
            }
            _ => discover_monorepo_subdirs(monorepo_root, config_roots, ctx)?,
        };

        // Load tasks from subdirectories in parallel
        let subdir_tasks_futures: Vec<_> = subdirs
            .into_iter()
            .filter(|subdir| !mise_util::testing::in_tests() || subdir.starts_with(*dirs::HOME))
            .map(|subdir| {
                let config = config.clone();
                let monorepo_root = monorepo_root.clone();
                let templates = templates.clone();
                async move {
                    let found_config = config_paths_in_dir(&subdir)
                        .iter()
                        .any(|path| templates.includes_config(path));
                    let mut seen_config_paths = std::collections::HashSet::new();
                    let mut hierarchy_configs = config
                        .config_files
                        .iter()
                        .filter(|(_, cf)| {
                            let root = cf.config_root();
                            file::path_starts_with_resolved(&root, &monorepo_root)
                                && file::path_starts_with_resolved(&subdir, &root)
                        })
                        .filter(|(path, _)| {
                            seen_config_paths.insert(file::desymlink_path(path))
                        })
                        .map(|(path, cf)| (path.clone(), cf.clone()))
                        .collect::<ConfigMap>();
                    let mut hierarchy_dirs = subdir
                        .ancestors()
                        .take_while(|dir| {
                            file::path_starts_with_resolved(dir, &monorepo_root)
                        })
                        .map(Path::to_path_buf)
                        .collect::<Vec<_>>();
                    hierarchy_dirs.reverse();
                    for hierarchy_dir in hierarchy_dirs {
                        for config_path in config_paths_in_dir(&hierarchy_dir) {
                            // an ignored subproject is left out, as config discovery leaves it
                            // out. This runs first so an ignored link does not mark its target as
                            // seen and hide the config of the project it points into.
                            if !templates.includes_config(&config_path) || config_path_is_ignored(&config_path, false) {
                                continue;
                            }
                            if !seen_config_paths.insert(file::desymlink_path(&config_path)) {
                                continue;
                            }
                            match config_file::parse(&config_path).await {
                                Ok(cf) => {
                                    hierarchy_configs.insert(config_path, cf);
                                }
                                Err(err) => {
                                    let rel_path = hierarchy_dir
                                        .strip_prefix(&monorepo_root)
                                        .unwrap_or(&hierarchy_dir);
                                    warn!(
                                        "Failed to parse config file {} in monorepo directory {}: {}. Cascaded task configuration from this directory will be ignored.",
                                        config_path.display(),
                                        rel_path.display(),
                                        err
                                    );
                                }
                            }
                        }
                    }
                    let configs = configs_at_root(&subdir, &hierarchy_configs);
                    let cascaded_task_config =
                        cascaded_task_config_for_dir(&subdir, &hierarchy_configs)?;
                    let templates = with_project_templates(
                        &templates,
                        &subdir,
                        &hierarchy_configs,
                        &config.config_files,
                    );

                    if found_config {
                        if configs.is_empty() {
                            return Ok(vec![]);
                        }
                        let mut tasks = load_tasks_from_configs(
                            &config,
                            &subdir,
                            configs,
                            &templates,
                            true,
                            cascaded_task_config.as_ref(),
                        )
                        .await?;
                        prefix_monorepo_task_names(&mut tasks, &subdir, &monorepo_root);
                        return Ok(tasks);
                    }

                    // If no config file exists, load file tasks with any task
                    // configuration cascaded from the monorepo root.
                    let mut tasks = load_tasks_from_configs(
                        &config,
                        &subdir,
                        vec![],
                        &templates,
                        true,
                        cascaded_task_config.as_ref(),
                    )
                    .await?;
                    prefix_monorepo_task_names(&mut tasks, &subdir, &monorepo_root);
                    Ok::<Vec<Task>, jdx_err::Report>(tasks)
                }
            })
            .collect();

        // Wait for all subdirectory tasks to load
        use tokio::task::JoinSet;
        let mut join_set = JoinSet::new();
        for future in subdir_tasks_futures {
            join_set.spawn(future);
        }

        while let Some(result) = join_set.join_next().await {
            tasks.extend(result??);
        }
    }

    Ok(tasks)
}

/// Layer the templates a monorepo project's own config files define over `base`.
///
/// `base` holds the templates of the configs loaded for the current directory, which may
/// not include a sibling project's. Without this, a task in `/foo` that extends a template
/// defined in `/foo/mise.toml` fails to resolve when mise runs from `/bar`.
fn with_project_templates(
    base: &TaskDefinitions,
    project_dir: &Path,
    project_configs: &ConfigMap,
    loaded_configs: &ConfigMap,
) -> TaskDefinitions {
    // Highest precedence first, as `collect_task_templates` expects: the project's own
    // directory, then each ancestor up to the monorepo root.
    let mut ordered = ConfigMap::new();
    for dir in project_dir.ancestors() {
        for cf in configs_at_root(dir, project_configs) {
            ordered
                .entry(cf.get_path().to_path_buf())
                .or_insert_with(|| cf.clone());
        }
    }
    let mut definitions = base.clone();
    definitions.extend_templates(collect_task_templates(&ordered));
    // Global override files outrank all project config, so they keep the final say.
    let overrides = loaded_configs
        .iter()
        .filter(|(path, _)| is_override_config(path))
        .map(|(path, cf)| (path.clone(), cf.clone()))
        .collect::<ConfigMap>();
    definitions.extend_templates(collect_task_templates(&overrides));
    definitions
}

/// The tasks of the override, local and global scopes, in that order, which is highest
/// precedence first. A global task that local loading also found is kept only once, as global.
async fn load_scoped_tasks(
    config: &Arc<Config>,
    ctx: Option<&crate::task::TaskLoadContext>,
    task_definitions: &TaskDefinitions,
) -> Result<Vec<Task>> {
    let mut local_tasks = load_local_tasks_with_context(config, ctx, task_definitions).await?;
    let global_tasks = load_global_tasks(config, task_definitions).await?;
    let override_tasks = load_override_tasks(config, task_definitions).await?;
    local_tasks.retain(|local| {
        !global_tasks
            .iter()
            .any(|global| tasks_have_same_source(local, global))
    });
    Ok(override_tasks
        .into_iter()
        .chain(local_tasks)
        .chain(global_tasks)
        .collect())
}

async fn load_global_tasks(config: &Arc<Config>, templates: &TaskDefinitions) -> Result<Vec<Task>> {
    load_tasks_from_scopes(
        config,
        templates,
        [
            (true, global_config_files()),
            (false, system_config_files()),
        ],
        false,
    )
    .await
}

/// Tasks from the global override files. They outrank project tasks of the same name,
/// so the caller layers them above local tasks instead of with the other global ones.
async fn load_override_tasks(
    config: &Arc<Config>,
    templates: &TaskDefinitions,
) -> Result<Vec<Task>> {
    let files = override_config_files();
    if files.is_empty() {
        return Ok(vec![]);
    }
    load_tasks_from_scopes(config, templates, [(false, files)], true).await
}

async fn load_tasks_from_scopes(
    config: &Arc<Config>,
    templates: &TaskDefinitions,
    scopes: impl IntoIterator<Item = (bool, IndexSet<PathBuf>)>,
    // The override tier holds only what its files declare or include. Task folders such
    // as `~/.config/mise/tasks` belong to the ordinary global scope.
    no_default_includes: bool,
) -> Result<Vec<Task>> {
    // Compose user-global and system configs as separate scopes so task_config
    // fields follow the same override semantics as local config files. Load the
    // user scope first so a user task replaces a same-named system task without
    // inheriting metadata from it.
    let mut seen_configs = BTreeSet::new();
    let mut config_groups = vec![];
    for (user_scope, config_paths) in scopes {
        let configs = config_paths
            .iter()
            .rev()
            .filter_map(|path| {
                config.config_files.get(path).or_else(|| {
                    let path = file::desymlink_path(path);
                    config
                        .config_files
                        .iter()
                        .find(|(loaded, _)| file::desymlink_path(loaded) == path)
                        .map(|(_, cf)| cf)
                })
            })
            .filter(|cf| seen_configs.insert(file::desymlink_path(cf.get_path())))
            .collect::<Vec<_>>();
        // `$MISE_CONFIG_DIR/tasks` holds global tasks even when no global
        // config file exists.
        if user_scope {
            let default_includes = user_global_task_includes(!configs.is_empty());
            config_groups.push((configs, Some(default_includes)));
        } else if !configs.is_empty() {
            config_groups.push((configs, no_default_includes.then(Vec::new)));
        }
    }

    // Aggregate the user and system scopes high-to-low. Each scope has already
    // composed its file and inline tasks, so precedence between scopes is a
    // simple first-wins replacement by task name.
    let mut tasks: IndexMap<String, Task> = IndexMap::new();
    let mut rendered_file_tasks = RenderedTaskCache::default();
    for (configs, default_includes) in config_groups {
        let mut scope_tasks = load_tasks_from_configs_and_folders(
            config,
            &env::MISE_GLOBAL_CONFIG_ROOT,
            configs,
            templates,
            TaskSourceOptions {
                rendered_file_tasks: Some(&mut rendered_file_tasks),
                default_includes,
                ..Default::default()
            },
        )
        .await?;
        rendered_file_tasks.finish_config();
        // A global config marks its tasks global. Without one, the scope's
        // task directory still holds global tasks.
        mark_tasks_as_global(&mut scope_tasks);
        for task in scope_tasks {
            tasks.entry(task.name.clone()).or_insert(task);
        }
    }
    Ok(tasks.into_values().collect())
}

async fn load_config_tasks(
    config: &Arc<Config>,
    cf: Arc<dyn ConfigFile>,
    config_root: &Path,
    templates: &TaskDefinitions,
    monorepo_cf: Option<&Arc<dyn ConfigFile>>,
    task_config: &ResolvedTaskConfig,
) -> Result<Vec<Task>> {
    let is_global = is_global_config(cf.get_path());
    let overlay_task_config = task_config.for_overlay();
    let mut tasks = vec![];
    for t in cf.tasks().into_iter() {
        let mut t = t.clone();
        if is_global {
            t.global = true;
        }
        if t.config_root.is_none() {
            t.config_root = Some(config_root.to_path_buf());
        }
        if let Some(monorepo_cf) = monorepo_cf {
            t.cf = Some(monorepo_cf.clone());
        }
        // Resolve template if the task extends one
        if templates.skip_filtered_task(&t) {
            continue;
        }
        resolve_task_template(&mut t, templates)?;
        let task_config = if task_has_command(&t) {
            task_config
        } else {
            &overlay_task_config
        };
        let skip_broken = monorepo_cf.is_some();
        tasks.extend(finish_inline_task(config, t, config_root, task_config, skip_broken).await?);
    }
    Ok(tasks)
}

/// Apply `task_config` to an inline task whose templates are resolved, and render it. With
/// `skip_broken`, as for another project's task, one that fails to render is left out with a
/// warning.
async fn finish_inline_task(
    config: &Arc<Config>,
    mut task: Task,
    config_root: &Path,
    task_config: &ResolvedTaskConfig,
    skip_broken: bool,
) -> Result<Option<Task>> {
    if task.dir.is_none() {
        task.dir = task_config.dir.clone();
    }
    if task.shell.is_none() {
        task.shell = task_config.shell.clone();
    }
    match task.render(config, config_root).await {
        Ok(()) => {
            apply_task_config_inputs(&mut task, config, &task_config.inputs).await?;
            apply_task_config_cache_default(&mut task, &task_config.cache);
            apply_task_config_rust_cache_default(&mut task, &task_config.rust_cache);
            task_config.environment.apply(&mut task)?;
            Ok(Some(task))
        }
        Err(e) if skip_broken => {
            warn!(
                "Failed to render task {} in {}: {e:#}. Task will not be available.",
                task.name,
                display_path(&task.config_source)
            );
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Whether `task` is what a config root calls `name`, so that no root default creates it there.
/// Only a script goes by its name without the extension: a TOML task `lint.sh` is not `lint`.
fn declares_task(task: &Task, name: &str) -> bool {
    task.name == name
        || (task.name_from_file && task.answers_to(name))
        || task.aliases.iter().any(|alias| alias == name)
}

/// The tasks that root task defaults with `create = true` add to the config root `dir`, whose
/// `configs` and `tasks` are given. Each is what an empty `[tasks.<name>]` in the root's own
/// config would be. A root that has a task of that name, or with that alias, keeps its own.
async fn created_tasks(
    config: &Arc<Config>,
    dir: &Path,
    configs: &[Arc<dyn ConfigFile>],
    tasks: &[Task],
    templates: &TaskDefinitions,
    task_config: &ResolvedTaskConfig,
    monorepo_context: bool,
) -> Result<Vec<Task>> {
    let Some(defaults) = templates
        .workspace_defaults
        .as_ref()
        .filter(|defaults| defaults.creates_tasks_in(dir))
    else {
        return Ok(vec![]);
    };
    // A config that did not load, such as an ignored one, may declare anything.
    if configs.is_empty()
        && config_paths_in_dir(dir)
            .iter()
            .any(|path| templates.includes_config(path))
    {
        return Ok(vec![]);
    }
    // A task that failed to load is declared too, and has been warned about.
    let declares = |name: &str| {
        let own = configs.iter().flat_map(|cf| cf.tasks());
        own.chain(tasks).any(|task| declares_task(task, name))
    };
    let missing = defaults
        .created_tasks()
        .filter(|(name, _)| !declares(name))
        .collect_vec();
    if missing.is_empty() {
        return Ok(vec![]);
    }
    // A glob such as `stacks/*/` leaves a trailing slash.
    let dir = dir.components().collect::<PathBuf>();
    // The config that would hold the empty table: one the whole team has, not an overlay.
    let owner = configs.iter().find(|cf| {
        let path = cf.get_path();
        cf.source().is_mise_toml()
            && !is_conf_d_folder_file(path)
            && !crate::lockfile::is_local_config(path)
            && crate::lockfile::extract_env_from_config_path(path).is_none()
    });
    // Without one, the task runs with the config hierarchy from `dir` up, as an imported
    // package script does, and comes from the config that has the default.
    let hierarchy_cf = match (owner, config.monorepo_root()) {
        (None, Some(root)) => nearest_project_config(config, &root, &dir, templates).await,
        _ => None,
    };
    let mut created = vec![];
    for (name, default) in missing {
        let mut task = Task {
            name: name.to_string(),
            config_root: Some(dir.clone()),
            ..Default::default()
        };
        if let Some(owner) = owner {
            task.config_source = owner.get_path().to_path_buf();
            task.cf = monorepo_context.then(|| owner.clone());
        } else {
            task.config_source = default.source.clone();
            task.cf = hierarchy_cf.clone();
            task.package_root = Some(dir.clone());
        }
        resolve_task_template(&mut task, templates)?;
        created
            .extend(finish_inline_task(config, task, &dir, task_config, monorepo_context).await?);
    }
    Ok(created)
}

pub async fn load_tasks_in_dir(
    config: &Arc<Config>,
    dir: &Path,
    config_files: &ConfigMap,
) -> Result<Vec<Task>> {
    load_tasks_in_dir_inner(config, dir, config_files, DirectoryView::Active).await
}

enum DirectoryView {
    Active,
    Shared,
    BaseEdit,
}

async fn load_tasks_in_dir_inner(
    config: &Arc<Config>,
    dir: &Path,
    config_files: &ConfigMap,
    view: DirectoryView,
) -> Result<Vec<Task>> {
    let workspace_graph = config
        .monorepo_root()
        .is_some()
        .then(|| config.workspace_project_graph_for_task_loading());
    let mut definitions = collect_task_definitions(
        config_files,
        workspace_graph
            .as_ref()
            .and_then(|graph| graph.as_ref().ok())
            .map(Arc::as_ref),
    );
    definitions.shared_only = matches!(view, DirectoryView::Shared);
    definitions.base_edit = matches!(view, DirectoryView::BaseEdit);
    load_tasks_in_dir_with_definitions(config, dir, config_files, &definitions).await
}

async fn load_tasks_in_dir_with_definitions(
    config: &Arc<Config>,
    dir: &Path,
    config_files: &ConfigMap,
    templates: &TaskDefinitions,
) -> Result<Vec<Task>> {
    let configs = configs_at_root(dir, config_files);
    let cascaded_task_config = cascaded_task_config_for_dir(dir, config_files)?;
    load_tasks_from_configs(
        config,
        dir,
        configs,
        templates,
        false,
        cascaded_task_config.as_ref(),
    )
    .await
}

struct TaskSources {
    file_tasks: Vec<Task>,
    config_tasks: Vec<Task>,
    task_config: ResolvedTaskConfig,
}

/// The task's file, its name and whether it is the user's own (`Task::global`).
type RenderedTaskKey = (PathBuf, String, bool);

#[derive(Default)]
struct RenderedTaskCache {
    previous_configs: HashMap<RenderedTaskKey, Task>,
    current_config: HashMap<RenderedTaskKey, Task>,
}

/// A task rendered as the user's own (`global`) is not reused for a project that includes
/// the same file, nor the other way round.
fn rendered_task_cache_key(task: &Task) -> RenderedTaskKey {
    (
        file::desymlink_path(&task.config_source),
        task.name.clone(),
        task.global,
    )
}

impl RenderedTaskCache {
    fn get(&self, key: &RenderedTaskKey) -> Option<&Task> {
        self.previous_configs.get(key)
    }

    fn insert(&mut self, key: RenderedTaskKey, task: Task) {
        self.current_config.insert(key, task);
    }

    fn finish_config(&mut self) {
        for (key, task) in self.current_config.drain() {
            self.previous_configs.entry(key).or_insert(task);
        }
    }
}

fn sort_and_name_tasks(tasks: Vec<Task>) -> Vec<Task> {
    let mut tasks = tasks
        .into_iter()
        .sorted_by_cached_key(|t| t.name.clone())
        .collect::<Vec<_>>();
    let all_tasks = tasks
        .clone()
        .into_iter()
        .map(|t| (t.name.clone(), t))
        .collect::<BTreeMap<_, _>>();
    for task in tasks.iter_mut() {
        task.display_name = task.display_name(&all_tasks);
    }
    tasks
}

/// Load one config root as a single precedence unit.
///
/// `configs` must be ordered highest precedence first. For monorepo config
/// roots outside the active hierarchy, each inline task keeps its owning config
/// context while file tasks use the highest-precedence config context.
async fn load_tasks_from_configs(
    config: &Arc<Config>,
    dir: &Path,
    configs: Vec<&Arc<dyn ConfigFile>>,
    templates: &TaskDefinitions,
    monorepo_context: bool,
    cascaded_task_config: Option<&CascadedTaskConfig>,
) -> Result<Vec<Task>> {
    load_tasks_from_configs_and_folders(
        config,
        dir,
        configs,
        templates,
        TaskSourceOptions {
            monorepo_context,
            cascaded_task_config,
            create_tasks: true,
            ..Default::default()
        },
    )
    .await
}

/// How a task root loads, beyond its configs.
#[derive(Default)]
struct TaskSourceOptions<'a> {
    monorepo_context: bool,
    cascaded_task_config: Option<&'a CascadedTaskConfig>,
    /// Shared by the global user and system scopes, see
    /// [`load_task_sources_from_configs`].
    rendered_file_tasks: Option<&'a mut RenderedTaskCache>,
    /// The task directories searched when no config sets
    /// `task_config.includes`, in place of [`default_task_includes`]. For
    /// [`load_tasks_from_configs_and_folders`], this applies to `dir` and not
    /// to its conf.d folders.
    default_includes: Option<Vec<String>>,
    /// Whether root task defaults can create tasks here, which the global scopes do not allow.
    create_tasks: bool,
}

/// The configs of one task root, with each config's precedence among all the
/// configs being loaded.
#[derive(Default)]
struct TaskRootConfigs<'a> {
    precedences: Vec<usize>,
    configs: Vec<&'a Arc<dyn ConfigFile>>,
}

/// Load `configs` as one root, except that the files of each conf.d folder
/// fragment among them load as a root of their own, the folder.
///
/// A folder fragment is self-contained: its tasks run in the folder, its
/// `task_config` applies only to its own tasks, and its `includes` neither
/// replace nor are replaced by the enclosing root's. As a root inside `dir`,
/// it inherits the defaults and `excludes` that cascade from `dir`'s ancestors
/// and from `dir` itself, but not their `includes`, which `dir` already loads.
///
/// Only where tasks run and which `task_config` applies differ by root. Every
/// root's file and inline tasks are then merged as if they came from one root,
/// by the precedence of their configs among all of `configs`, so a metadata
/// block in one root still overlays a same-named task from another. A folder
/// beats the single-file fragments beside it and loses to the root's own
/// config. When two roots' default task directories hold the same file task,
/// the enclosing root's wins, then folders in config order.
async fn load_tasks_from_configs_and_folders(
    config: &Arc<Config>,
    dir: &Path,
    configs: Vec<&Arc<dyn ConfigFile>>,
    templates: &TaskDefinitions,
    options: TaskSourceOptions<'_>,
) -> Result<Vec<Task>> {
    let TaskSourceOptions {
        monorepo_context,
        cascaded_task_config,
        mut rendered_file_tasks,
        mut default_includes,
        create_tasks,
    } = options;
    let own_configs = (create_tasks
        && templates
            .workspace_defaults
            .as_ref()
            .is_some_and(|defaults| defaults.creates_tasks()))
    .then(|| configs.iter().map(|cf| (*cf).clone()).collect_vec());
    let mut roots: IndexMap<PathBuf, TaskRootConfigs> = IndexMap::new();
    roots.insert(dir.to_path_buf(), TaskRootConfigs::default());
    for (precedence, cf) in configs.into_iter().enumerate() {
        let root = if is_conf_d_folder_file(cf.get_path()) {
            cf.config_root()
        } else {
            dir.to_path_buf()
        };
        let root = roots.entry(root).or_default();
        root.precedences.push(precedence);
        root.configs.push(cf);
    }
    // A folder is a root inside `dir`, so it inherits what cascades through
    // `dir` itself, except `includes`, which `dir` already loads.
    let mut folder_cascaded_task_config = cascaded_task_config.cloned();
    cascade_through_root(
        &mut folder_cascaded_task_config,
        dir,
        &roots[dir].configs,
        TaskConfigEntries::Rendered,
    )?;
    if let Some(tc) = &mut folder_cascaded_task_config {
        tc.task_config.includes = None;
    }

    // The precedence of a file task from a root's default task directories,
    // which no config selected, below every config.
    let default_precedence = roots.values().map(|r| r.configs.len()).sum::<usize>();
    // The root each config belongs to, to find a standalone block's defaults.
    let config_roots: HashMap<PathBuf, usize> = roots
        .values()
        .enumerate()
        .flat_map(|(i, root)| {
            root.configs
                .iter()
                .map(move |cf| (cf.get_path().to_path_buf(), i))
        })
        .collect();
    let mut root_task_configs = vec![];
    let mut file_tasks = vec![];
    let mut config_tasks = vec![];
    for (
        i,
        (
            root,
            TaskRootConfigs {
                precedences,
                configs,
            },
        ),
    ) in roots.into_iter().enumerate()
    {
        let root_cascaded_task_config = if i == 0 {
            cascaded_task_config
        } else {
            folder_cascaded_task_config.as_ref()
        };
        // A nested task can reload its dependencies on the scheduler's
        // worker stack. Keep the source loader out of each enclosing future.
        let sources = Box::pin(load_task_sources_from_configs(
            config,
            &root,
            configs,
            templates,
            TaskSourceOptions {
                monorepo_context,
                cascaded_task_config: root_cascaded_task_config,
                rendered_file_tasks: rendered_file_tasks.as_deref_mut(),
                // `dir` is the first root, so only it takes these.
                default_includes: default_includes.take(),
                create_tasks: false,
            },
        ))
        .await?;
        let global_precedence = |task: &Task| {
            precedences
                .get(task.config_precedence)
                .copied()
                .unwrap_or(default_precedence)
        };
        for mut task in sources.file_tasks {
            task.config_precedence = global_precedence(&task);
            file_tasks.push((i, task));
        }
        for mut task in sources.config_tasks {
            task.config_precedence = global_precedence(&task);
            config_tasks.push(task);
        }
        root_task_configs.push(sources.task_config);
    }
    // The merge wants file tasks in rising precedence, since the last file
    // task with a name wins, and inline tasks highest precedence first. Roots
    // were loaded enclosing root first, then folders highest precedence first,
    // so equal file tasks sort in reverse load order. The sorts are stable,
    // keeping each root's include order.
    file_tasks.sort_by_key(|(root, task)| {
        (
            std::cmp::Reverse(task.config_precedence),
            std::cmp::Reverse(*root),
        )
    });
    config_tasks.sort_by_key(|task| task.config_precedence);
    let file_tasks = file_tasks.into_iter().map(|(_, task)| task).collect();
    let mut tasks = merge_file_and_config_tasks(file_tasks, config_tasks);
    for task in &mut tasks {
        if task_has_command(task) {
            continue;
        }
        if let Some(&root) = config_roots.get(&task.config_source) {
            root_task_configs[root]
                .apply_to_standalone(task, config)
                .await?;
        }
    }
    if let Some(configs) = own_configs {
        // boxed: a task run's future is close to what a worker's stack holds
        let created = Box::pin(created_tasks(
            config,
            dir,
            &configs,
            &tasks,
            templates,
            &root_task_configs[0],
            monorepo_context,
        ))
        .await?;
        tasks.extend(created);
    }
    Ok(sort_and_name_tasks(tasks))
}

/// The task config that cascades into a root from its ancestors: none when a config at the root
/// sets `cascade = false`.
fn root_cascaded_task_config<'a>(
    configs: &[&Arc<dyn ConfigFile>],
    cascaded_task_config: Option<&'a CascadedTaskConfig>,
) -> Option<&'a CascadedTaskConfig> {
    if configs.iter().find_map(|cf| cf.task_config().cascade) == Some(false) {
        None
    } else {
        cascaded_task_config
    }
}

/// Where one task root's file tasks come from, and how they are checked before they load.
struct TaskIncludePlan {
    /// The `task_config.includes` entries, or the default task directories.
    includes: Vec<String>,
    /// The directory relative includes resolve in.
    resolve_dir: PathBuf,
    /// The precedence of the config that set `includes`, below every config for defaults.
    include_config_precedence: usize,
    /// Whether the includes are global config's.
    is_global: bool,
    /// Whether a remote include needs trust of its own.
    require_task_include_trust: bool,
    /// Whether a task file on disk needs trust of its own.
    require_local_task_include_trust: bool,
    excludes: Vec<PathBuf>,
    /// See [`safe_mode_task_include_bounds`].
    bounds: Option<Vec<PathBuf>>,
}

/// The include plan of the task root `dir`, from `configs`, its configs highest precedence
/// first, and the task config cascaded into it (see [`root_cascaded_task_config`]).
/// `default_includes` replaces [`default_task_includes`] as in [`TaskSourceOptions`]. Task
/// discovery reads the entries [`TaskConfigEntries::Rendered`]; with
/// [`TaskConfigEntries::Literal`], nothing is rendered.
fn resolve_task_include_plan(
    dir: &Path,
    configs: &[&Arc<dyn ConfigFile>],
    cascaded_task_config: Option<&CascadedTaskConfig>,
    default_includes: Option<Vec<String>>,
    config_files: &ConfigMap,
    entries: TaskConfigEntries,
) -> Result<TaskIncludePlan> {
    let global_at_root = configs.iter().any(|cf| is_global_config(cf.get_path()));
    // Only the global loader passes default includes: they are global config's defaults, also
    // when no global config file exists and so none is at this root.
    let global_defaults = default_includes.is_some();
    // a config can only vouch for task include files when its root was actually
    // trusted — safe configs load without trust, and trust in one file, as a
    // write records, vouches for nothing beside it
    let require_task_include_trust = !configs
        .iter()
        .any(|cf| config_file::vouches_for_project(cf.get_path()));
    // `is_global` is whether the includes are global config's: the config that declared
    // them, not any config at this root, which a project config can share with global
    // config (`~/mise.toml`). Includes that cascade from an ancestor are a project's.
    let (includes, resolve_dir, include_config_precedence, is_global) = configs
        .iter()
        .enumerate()
        .find_map(|(precedence, cf)| match entries.includes(cf) {
            Ok(Some(includes)) => Some(Ok((
                includes,
                cf.config_root(),
                precedence,
                is_global_config(cf.get_path()),
            ))),
            Ok(None) => None,
            Err(err) => Some(Err(err)),
        })
        .transpose()?
        .or_else(|| {
            cascaded_task_config.and_then(|tc| {
                tc.task_config
                    .includes
                    .clone()
                    .map(|includes| (includes, tc.includes_root.clone(), configs.len(), false))
            })
        })
        .unwrap_or_else(|| {
            (
                default_includes.unwrap_or_else(default_task_includes),
                dir.to_path_buf(),
                configs.len(),
                global_at_root || global_defaults,
            )
        });
    // Paranoid mode binds a project config's trust to its own content, which
    // covers the remote includes it pins but not task files on disk that change
    // without it, so each of those needs trust of its own there. Global config
    // is trusted by path, and so are the task files it includes.
    let require_local_task_include_trust = require_task_include_trust
        || (!is_global && Settings::try_get().is_ok_and(|settings| settings.paranoid.config()));
    let (excludes, excludes_root, global_excludes) =
        first_task_config_list(configs, |cf| entries.excludes(cf))?
            .map(|(excludes, cf)| (excludes, cf.config_root(), is_global_config(cf.get_path())))
            .or_else(|| {
                cascaded_task_config.and_then(|tc| {
                    tc.task_config
                        .excludes
                        .clone()
                        .map(|excludes| (excludes, tc.excludes_root.clone(), tc.excludes_global))
                })
            })
            .unwrap_or_default();
    let excludes = resolve_task_excludes(&excludes_root, &excludes, global_excludes);
    let bounds = safe_mode_task_include_bounds(&resolve_dir, is_global, config_files);
    Ok(TaskIncludePlan {
        includes,
        resolve_dir,
        include_config_precedence,
        is_global,
        require_task_include_trust,
        require_local_task_include_trust,
        excludes,
        bounds,
    })
}

/// Load file and inline task sources without merging them.
///
/// Global user and system scopes pass a shared rendered-task cache through
/// [`load_tasks_from_configs_and_folders`] so they can share rendered file
/// tasks without merging task definitions across the scope boundary.
async fn load_task_sources_from_configs(
    config: &Arc<Config>,
    dir: &Path,
    configs: Vec<&Arc<dyn ConfigFile>>,
    templates: &TaskDefinitions,
    options: TaskSourceOptions<'_>,
) -> Result<TaskSources> {
    let TaskSourceOptions {
        monorepo_context,
        cascaded_task_config,
        mut rendered_file_tasks,
        default_includes,
        create_tasks: _,
    } = options;
    let cascaded_task_config = root_cascaded_task_config(&configs, cascaded_task_config);
    let TaskIncludePlan {
        includes,
        resolve_dir,
        include_config_precedence,
        is_global,
        require_task_include_trust,
        require_local_task_include_trust,
        excludes,
        bounds: local_bounds,
    } = resolve_task_include_plan(
        dir,
        &configs,
        cascaded_task_config,
        default_includes,
        &config.config_files,
        TaskConfigEntries::Rendered,
    )?;
    // Safe mode loads untrusted project config without a trust prompt, and
    // fetching a URL is not something such a config gets to do, as for a remote
    // `include` and a remote task file. Only a list that a global config set is
    // fetched there.
    let skip_remote_includes = Settings::safe_mode() && !is_global;

    let mut inputs = cascaded_task_config
        .map(|tc| tc.inputs.clone())
        .unwrap_or_default();
    inputs.overlay(ResolvedTaskInputs::from_configs(&configs));

    // Resolve task defaults once for the config root so inline tasks from
    // lower-precedence overlay files use the same defaults as file tasks.
    let task_config = ResolvedTaskConfig {
        inputs,
        environment: ResolvedTaskEnvironment::from_configs(
            &configs,
            cascaded_task_config.map(|tc| &tc.task_config),
        ),
        dir: configs
            .iter()
            .find_map(|cf| cf.task_config().dir.clone())
            .or_else(|| cascaded_task_config.and_then(|tc| tc.task_config.dir.clone())),
        shell: configs
            .iter()
            .find_map(|cf| cf.task_config().shell.clone())
            .or_else(|| cascaded_task_config.and_then(|tc| tc.task_config.shell.clone())),
        cache: configs
            .iter()
            .find_map(|cf| cf.task_config().cache.clone())
            .or_else(|| cascaded_task_config.and_then(|tc| tc.task_config.cache.clone())),
        rust_cache: configs
            .iter()
            .find_map(|cf| cf.task_config().rust_cache.clone())
            .or_else(|| cascaded_task_config.and_then(|tc| tc.task_config.rust_cache.clone())),
    };

    let mut config_tasks = vec![];
    for (precedence, cf) in configs.iter().enumerate() {
        let dir = dir.to_path_buf();
        let monorepo_cf = monorepo_context.then_some(*cf);
        let mut loaded = load_config_tasks(
            config,
            (*cf).clone(),
            &dir,
            templates,
            monorepo_cf,
            &task_config,
        )
        .await?;
        for task in &mut loaded {
            task.config_precedence = precedence;
        }
        config_tasks.extend(loaded);
    }

    let mut file_tasks = vec![];
    let monorepo_cf = if monorepo_context {
        configs.first().copied()
    } else {
        None
    };
    for include in &includes {
        if is_remote_task_include(include) && SKIP_REMOTE_TASK_INCLUDES.load(Ordering::Relaxed) {
            warn_once!(
                "skipping remote task include `{include}`: this command reads only local files, so it does not see the tasks it defines"
            );
            continue;
        }
        // A remote include is experimental. Without it, skip just that include so
        // the config's other tasks still list, complete and run. This comes before safe
        // mode's skip: an include that loads in no mode hides no tasks from safe mode.
        let remote_source = if include.starts_with("git::") {
            Some("a `git::` source")
        } else if include.starts_with(OCI_INCLUDE_PREFIX) {
            Some("an `oci::` source")
        } else if include.starts_with(ZIP_INCLUDE_PREFIX) {
            Some("a `zip::` source")
        } else {
            None
        };
        if let Some(source) = remote_source
            && !Settings::get().experimental
        {
            warn_once!(
                "skipping task include `{include}`: including tasks from {source} is experimental. Enable it with `mise settings experimental=true`"
            );
            continue;
        }
        if skip_remote_includes && is_remote_task_include(include) {
            record_safe_mode_skip(|| format!("the remote task include `{include}`"));
            debug!("ignoring task include `{include}`: safe mode (MISE_SAFE=1)");
            continue;
        }
        if remote_source.is_some() && !is_global {
            ensure_remote_task_source_pinned(include)?;
        }
        let artifacts = if remote_source.is_some()
            && CACHED_REMOTE_TASK_INCLUDES.load(Ordering::Relaxed)
        {
            let cached = cached_remote_task_include(include);
            if cached.is_none() {
                let reason = if Settings::get().task.remote_no_cache.unwrap_or(false) {
                    "`task.remote_no_cache` is set and this command does not fetch a fresh copy, so it does not see the tasks it defines"
                } else {
                    "it has no cached copy and this command does not fetch one, so it does not see the tasks it defines. `mise tasks ls --all` in this project fetches and caches it"
                };
                warn_once!("skipping remote task include `{include}`: {reason}");
            }
            cached.into_iter().collect()
        } else if include.starts_with("git::") {
            vec![resolve_git_url_to_path(include).await?]
        } else if include.starts_with(OCI_INCLUDE_PREFIX) || include.starts_with(ZIP_INCLUDE_PREFIX)
        {
            vec![resolve_oci_url_to_path(include).await?]
        } else {
            expand_bounded_task_include(&resolve_dir, include, &excludes, local_bounds.as_deref())
                .into_iter()
                .map(TaskFileArtifact::persistent)
                .collect()
        };
        let remote = is_remote_task_include(include).then(|| include.clone());
        // For a cascaded list precedence is below every config at this root.
        // Its original config, not the task's lock owner, supplied the pin.
        let remote_config = remote.as_ref().and_then(|_| {
            configs
                .get(include_config_precedence)
                .map(|cf| cf.get_path())
                .or_else(|| cascaded_task_config?.includes_source.as_deref())
        });
        let require_trust = if remote.is_some() {
            require_task_include_trust
        } else {
            require_local_task_include_trust
        };
        for artifact in artifacts {
            let p = artifact.path;
            let mut loaded = load_tasks_includes(
                config,
                &p,
                dir,
                &task_config,
                templates,
                LoadTaskIncludesOptions {
                    monorepo_cf,
                    require_trust,
                    rendered_file_tasks: rendered_file_tasks.as_deref_mut(),
                    excludes: &excludes,
                    bounds: local_bounds.as_deref(),
                    global: is_global || is_global_task_include_path(&p),
                },
            )
            .await?;
            for task in &mut loaded {
                task.remote_include = remote.clone();
                task.remote_include_config = remote_config.map(Path::to_owned);
                // Both task kinds are reachable only because some config's
                // `task_config.includes` named this path, so both answer to that
                // config's precedence when an inline block claims their name.
                task.config_precedence = include_config_precedence;
                apply_task_config_inputs(task, config, &task_config.inputs).await?;
                apply_task_config_cache_default(task, &task_config.cache);
                apply_task_config_rust_cache_default(task, &task_config.rust_cache);
                task_config.environment.apply(task)?;
            }
            file_tasks.extend(loaded);
        }
    }

    Ok(TaskSources {
        file_tasks,
        config_tasks,
        task_config,
    })
}

/// How [`load_task_file`] loads one task file that a task include reached.
struct TaskFileLoad<'a> {
    monorepo_cf: Option<&'a Arc<dyn ConfigFile>>,
    rendered_file_tasks: Option<&'a mut RenderedTaskCache>,
    /// See [`LoadTaskIncludesOptions::global`].
    global: bool,
}

async fn load_task_file(
    config: &Arc<Config>,
    path: &Path,
    config_root: &Path,
    task_config: &ResolvedTaskConfig,
    templates: &TaskDefinitions,
    load: TaskFileLoad<'_>,
) -> Result<Vec<Task>> {
    let TaskFileLoad {
        monorepo_cf,
        mut rendered_file_tasks,
        global,
    } = load;
    let raw = file::read_config_to_string_async(path).await?;
    if crate::secrets::may_name_secrets(&raw)
        && let Ok(table) = toml::from_str::<toml::Table>(&raw)
    {
        crate::secrets::check_toml_locations(crate::secrets::TomlShape::TaskInclude, &table, path)?;
    }
    let declaration_hash = blake3::hash(raw.as_bytes());
    let mut tasks = toml::from_str::<Tasks>(&raw)
        .map_err(|err| config_file::diagnostic::task_file_error(err, &raw, path, config_root))
        .wrap_err_with(|| format!("Error parsing task file: {}", display_path(path)))?
        .0;
    for (name, task) in &mut tasks {
        task.name = name.clone();
        task.record_late_secret_env(path)?;
        task.config_source = path.to_path_buf();
        task.config_root = Some(config_root.to_path_buf());
        task.is_toml_include = true;
        task.declaration_hash = Some(declaration_hash);
        task.global = global;
        if let Some(monorepo_cf) = monorepo_cf {
            task.cf = Some(monorepo_cf.clone());
        }
    }
    let mut out = vec![];
    for (_, mut task) in tasks {
        let config_root = config_root.to_path_buf();
        if templates.skip_filtered_task(&task) {
            continue;
        }
        resolve_task_template(&mut task, templates)?;
        let cache_key = rendered_task_cache_key(&task);
        if let Some(cached) = rendered_file_tasks
            .as_deref()
            .and_then(|cache| cache.get(&cache_key))
        {
            out.push(cached.clone());
            continue;
        }
        if task.dir.is_none() {
            task.dir = task_config.dir.clone();
        }
        if task.shell.is_none() {
            task.shell = task_config.shell.clone();
        }
        match task.render(config, &config_root).await {
            Ok(()) => {
                if let Some(cache) = rendered_file_tasks.as_deref_mut() {
                    cache.insert(cache_key, task.clone());
                }
                out.push(task);
            }
            Err(err) => {
                if monorepo_cf.is_some() {
                    warn!(
                        "Failed to render task {} in {}: {err:#}. Task will not be available.",
                        task.name,
                        display_path(path)
                    );
                } else {
                    warn!("rendering task: {err:?}");
                    if let Some(cache) = rendered_file_tasks.as_deref_mut() {
                        cache.insert(cache_key, task.clone());
                    }
                    out.push(task);
                }
            }
        }
    }
    Ok(out)
}

fn mark_tasks_as_global(tasks: &mut [Task]) {
    tasks.iter_mut().for_each(|task| task.global = true);
}

#[cfg(all(test, unix))]
mod tests;
