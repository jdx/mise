use crate::config::config_file::{ConfigFile, TaskConfig};
use crate::config::settings::Settings;
use crate::file;
use crate::file::display_path;
use crate::task::task_sources::TaskOutputs;
use crate::task::{Task, TaskCacheConfig, TaskRustCacheConfig, TaskTemplate};
use crate::tera::{contains_template_syntax, render_str};
use indexmap::IndexMap;
use itertools::Itertools;
use jdx_err::{Result, bail, err};
use mise_config::monorepo::TaskDefault;
use std::collections::{BTreeSet, HashSet};
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::config::config_roots::{config_roots_that_take_created_tasks, expand_config_root_dirs};
use crate::config::global_config::is_global_config;
use crate::config::monorepo::find_monorepo_config;
use crate::config::{Config, ConfigMap, configs_at_root, desymlink_project_root};

#[derive(Clone, Debug, Default)]
pub(crate) struct TaskDefinitions {
    pub(crate) templates: IndexMap<String, SourcedTaskTemplate>,
    pub(crate) workspace_defaults: Option<WorkspaceTaskDefaults>,
    // Keep even empty definitions so a local-only template is distinguishable
    // from a local override of an existing shared template.
    pub(crate) shared_packages: IndexMap<String, IndexMap<String, String>>,
    pub(crate) shared_only: bool,
    // Child discovery reads additional configs from disk during base package edits.
    pub(crate) base_edit: bool,
    // Shared only within this load, including its concurrent project views.
    pub(crate) saw_task_packages: Arc<AtomicBool>,
}

impl TaskDefinitions {
    pub(super) fn includes_config(&self, path: &Path) -> bool {
        (!self.shared_only || !crate::lockfile::is_local_config(path))
            && (!self.base_edit || crate::lockfile::extract_env_from_config_path(path).is_none())
    }

    pub(super) fn extend_templates(&mut self, other: Self) {
        self.templates.extend(other.templates);
        self.shared_packages.extend(other.shared_packages);
    }

    // A shared lock excludes local templates. Refreshing the base lock also
    // excludes environment templates, including in monorepo children. Skip
    // dependent tasks only in these filtered views. Ordinary discovery still
    // reports a missing template in the active configuration.
    pub(super) fn skip_filtered_task(&self, task: &Task) -> bool {
        (self.shared_only || self.base_edit)
            && task
                .extends
                .as_ref()
                .is_some_and(|name| !self.templates.contains_key(name))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SourcedTaskTemplate {
    pub(crate) template: TaskTemplate,
    pub(crate) source: PathBuf,
}

#[derive(Clone, Debug)]
pub(crate) struct WorkspaceTaskDefaults {
    pub(crate) project_roots: BTreeSet<PathBuf>,
    tasks: IndexMap<String, SourcedTaskTemplate>,
    /// Shared, since the loader copies the definitions for every config root.
    created: Option<Arc<CreatedTasks>>,
}

/// The tasks that root task defaults with `create = true` add to config roots.
#[derive(Debug)]
struct CreatedTasks {
    /// Names of the defaults, which are in [`WorkspaceTaskDefaults::tasks`].
    names: Vec<String>,
    /// The config roots that get them, with links followed.
    roots: HashSet<PathBuf>,
}

impl WorkspaceTaskDefaults {
    /// Whether any root task default creates its task.
    pub(super) fn creates_tasks(&self) -> bool {
        self.created.is_some()
    }

    /// Whether `dir` is a config root that gets the created tasks.
    pub(super) fn creates_tasks_in(&self, dir: &Path) -> bool {
        self.created
            .as_ref()
            .is_some_and(|created| created.roots.contains(&file::desymlink_path(dir)))
    }

    /// Every default that creates its task, by name.
    pub(crate) fn created_tasks(&self) -> impl Iterator<Item = (&str, &SourcedTaskTemplate)> {
        self.created
            .iter()
            .flat_map(|created| &created.names)
            .filter_map(|name| Some((name.as_str(), self.tasks.get(name)?)))
    }
}

/// Collect all task templates from the config file hierarchy and task-name defaults from the
/// selected monorepo root.
/// Templates from child configs (closer to cwd) override templates from parent configs.
pub(super) fn collect_task_definitions(
    config_files: &ConfigMap,
    workspace_graph: Option<&crate::task::workspace::WorkspaceProjectGraph>,
) -> TaskDefinitions {
    let mut definitions = collect_task_templates(config_files);
    definitions.workspace_defaults = workspace_task_defaults(config_files, workspace_graph);
    definitions
}

/// [`collect_task_definitions`] without the task-name defaults, which expand every config root.
pub(super) fn collect_task_templates(config_files: &ConfigMap) -> TaskDefinitions {
    let mut definitions = TaskDefinitions::default();

    // Iterate in reverse order (global -> local) so child directories override parent configs
    for cf in config_files.values().rev() {
        for (name, template) in cf.task_templates() {
            if !crate::lockfile::is_local_config(cf.get_path()) {
                definitions
                    .shared_packages
                    .insert(name.clone(), template.packages.clone());
            }
            definitions.templates.insert(
                name,
                SourcedTaskTemplate {
                    template,
                    source: cf.get_path().to_path_buf(),
                },
            );
        }
    }
    definitions
}

/// The workspace-root task defaults, with the roots of every project they apply to.
pub(crate) fn workspace_task_defaults(
    config_files: &ConfigMap,
    workspace_graph: Option<&crate::task::workspace::WorkspaceProjectGraph>,
) -> Option<WorkspaceTaskDefaults> {
    let config = find_monorepo_config(config_files)?;
    let root = config.root;
    let monorepo = config.monorepo;
    let tasks = config.task_defaults;
    let patterns = monorepo.config_roots.as_deref().unwrap_or_default();
    let config_roots = expand_config_root_dirs(&root, patterns, None).unwrap_or_default();
    let created = created_tasks(&monorepo.task_defaults, || {
        config_roots_that_take_created_tasks(&root, patterns, &config_roots)
    });
    let mut project_roots = config_roots
        .iter()
        .map(|project_root| file::desymlink_path(project_root))
        .collect::<BTreeSet<_>>();
    project_roots.extend(
        monorepo
            .projects
            .values()
            .filter(|project| !project.remove)
            .filter_map(|project| project.root.as_ref())
            .map(|project_root| desymlink_project_root(&root.join(project_root))),
    );
    if let Some(graph) = workspace_graph {
        project_roots.extend(
            graph
                .projects()
                .map(|project| desymlink_project_root(&root.join(&project.root))),
        );
    }
    (!tasks.is_empty()).then_some(WorkspaceTaskDefaults {
        project_roots,
        tasks,
        created,
    })
}

/// The tasks that the `defaults` with `create = true` add to the config roots that `roots` names,
/// which is only asked when there are any.
fn created_tasks(
    defaults: &IndexMap<String, TaskDefault>,
    roots: impl FnOnce() -> Vec<PathBuf>,
) -> Option<Arc<CreatedTasks>> {
    let names = defaults
        .iter()
        .filter(|(_, default)| default.create)
        .filter(|(name, TaskDefault { template, .. })| {
            let runs = !template.run.is_empty()
                || template.run_windows.as_ref().is_some_and(|run| !run.is_empty())
                || template.file.is_some()
                || !template.depends.is_empty()
                || !template.depends_post.is_empty();
            if !runs {
                warn_once!(
                    "[monorepo.task_defaults.{name}] has `create = true` but nothing to run, so it creates no task. Add `run`, `file` or `depends`."
                );
            }
            runs
        })
        .map(|(name, _)| name.clone())
        .collect::<Vec<_>>();
    (!names.is_empty()).then(|| {
        Arc::new(CreatedTasks {
            names,
            roots: roots()
                .iter()
                .map(|root| file::desymlink_path(root))
                .collect(),
        })
    })
}

/// Resolve task definition layers from highest to lowest precedence.
///
/// The task already contains either project-local or provider-inferred fields. An explicitly named
/// template fills gaps first, then the workspace-root task default fills anything still unset.
/// Explicit tasks replace matching provider-inferred tasks separately when the final task map is
/// assembled.
/// Returns an error if the named template is not found.
pub(super) fn resolve_task_template(task: &mut Task, definitions: &TaskDefinitions) -> Result<()> {
    // A later include may fail and discard the entire map. Remember
    // requirements we already saw, including those in pinned remote tasks.
    if !task.packages.is_empty() {
        definitions.saw_task_packages.store(true, Ordering::Relaxed);
    }
    apply_named_template(task, definitions)?;
    apply_workspace_task_default(task, definitions);
    Ok(())
}

/// Apply the template the task named with `extends`, if any.
///
/// Returns an error if the template is not found.
pub(crate) fn apply_named_template(task: &mut Task, definitions: &TaskDefinitions) -> Result<()> {
    if let Some(template_name) = &task.extends {
        let template = definitions.templates.get(template_name).ok_or_else(|| {
            err!(
                "Task '{}' extends template '{}' which was not found. \
                 Available templates: {}",
                task.name,
                template_name,
                if definitions.templates.is_empty() {
                    "(none)".to_string()
                } else {
                    definitions.templates.keys().join(", ")
                }
            )
        })?;

        if crate::lockfile::is_local_config(&template.source) {
            // A task without a shared template only exists locally. Otherwise
            // compare what survives the task's own provider/version overrides.
            let shared = definitions.shared_packages.get(template_name);
            if shared.is_none_or(|packages| {
                packages
                    .keys()
                    .chain(template.template.packages.keys())
                    .any(|key| {
                        packages.get(key) != template.template.packages.get(key)
                            && !task
                                .packages
                                .keys()
                                .any(|own| crate::packages::same_declaration(own, key))
                    })
            }) {
                task.package_overlay_path = Some(template.source.clone());
            }
        }
        if !template.template.packages.is_empty() && task.package_environment.is_none() {
            task.package_environment =
                crate::lockfile::extract_env_from_config_path(&template.source);
        }
        task.merge_extended_template(&template.template);
        task.add_config_source(&template.source);
    }
    Ok(())
}

/// Fill anything still unset from the workspace-root default for a task of this name.
pub(crate) fn apply_workspace_task_default(task: &mut Task, definitions: &TaskDefinitions) {
    if let Some(defaults) = &definitions.workspace_defaults
        && !task.global
        && task
            .config_root
            .as_deref()
            .map(file::desymlink_path)
            .is_some_and(|root| defaults.project_roots.contains(&root))
    {
        let task_name = task
            .name
            .split_once('#')
            .filter(|_| crate::task::is_workspace_project_task(&task.name))
            .map_or(task.name.as_str(), |(_, name)| name);
        if let Some(default) = defaults.tasks.get(task_name) {
            task.merge_template(&default.template);
            if task.default_package_count > 0 && task.package_environment.is_none() {
                task.package_environment =
                    crate::lockfile::extract_env_from_config_path(&default.source);
            }
            if task.default_package_count > 0 && crate::lockfile::is_local_config(&default.source) {
                task.package_overlay_path
                    .get_or_insert_with(|| default.source.clone());
            }
            task.add_config_source(&default.source);
        }
    }
}

pub(super) fn apply_task_config_cache_default(task: &mut Task, cache: &Option<TaskCacheConfig>) {
    if task.cache.is_none()
        && !task.sources.is_empty()
        && !task.outputs.is_auto()
        && let Some(cache) = cache
    {
        task.cache = Some(cache.clone());
    }
}

pub(super) fn apply_task_config_rust_cache_default(
    task: &mut Task,
    rust_cache: &Option<TaskRustCacheConfig>,
) {
    if task.rust_cache.is_none() {
        task.rust_cache = rust_cache.clone();
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct ResolvedTaskEnvironment {
    global_env: Vec<String>,
    global_pass_through_env: Vec<String>,
}

impl ResolvedTaskEnvironment {
    pub(super) fn from_configs(
        configs: &[&Arc<dyn ConfigFile>],
        cascaded: Option<&TaskConfig>,
    ) -> Self {
        Self {
            global_env: configs
                .iter()
                .find_map(|cf| {
                    let env = &cf.task_config().global_env;
                    (!env.is_empty()).then(|| env.clone())
                })
                .or_else(|| {
                    cascaded
                        .map(|tc| tc.global_env.clone())
                        .filter(|env| !env.is_empty())
                })
                .unwrap_or_default(),
            global_pass_through_env: configs
                .iter()
                .find_map(|cf| {
                    let env = &cf.task_config().global_pass_through_env;
                    (!env.is_empty()).then(|| env.clone())
                })
                .or_else(|| {
                    cascaded
                        .map(|tc| tc.global_pass_through_env.clone())
                        .filter(|env| !env.is_empty())
                })
                .unwrap_or_default(),
        }
    }

    pub(super) fn apply(&self, task: &mut Task) -> Result<()> {
        if self.global_env.is_empty() && self.global_pass_through_env.is_empty() {
            return Ok(());
        }
        Settings::get().ensure_experimental(mise_config::experimental::TASK_GLOBAL_ENV.what)?;

        if let Some(cache) = &mut task.cache {
            cache.env.extend(self.global_env.iter().cloned());
            cache.env.sort();
            cache.env.dedup();
        }
        task.pass_through_env
            .extend(self.global_pass_through_env.iter().cloned());
        task.pass_through_env.sort();
        task.pass_through_env.dedup();
        Ok(())
    }
}

/// Prefix that marks a `sources` or `global_inputs` entry as a reference to a
/// named input group rather than a file pattern.
pub const TASK_INPUT_GROUP_PREFIX: &str = "@group:";

/// Entries a config declares for tasks: the entries, the config's root, and whether the config
/// is global or system config, whose templates the operator wrote.
type DeclaredTaskInputs = (Vec<String>, PathBuf, bool);

#[derive(Clone, Debug, Default)]
pub(crate) struct ResolvedTaskInputs {
    global_inputs: Option<DeclaredTaskInputs>,
    input_groups: IndexMap<String, DeclaredTaskInputs>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct ResolvedTaskConfig {
    pub(super) inputs: ResolvedTaskInputs,
    pub(super) environment: ResolvedTaskEnvironment,
    pub(super) dir: Option<String>,
    pub(super) shell: Option<String>,
    pub(super) cache: Option<TaskCacheConfig>,
    pub(super) rust_cache: Option<TaskRustCacheConfig>,
}

/// Whether an inline block gives its task a command. A block without one
/// overlays a same-named task that has one, or stands alone, such as a group
/// of `depends`.
pub(super) fn task_has_command(task: &Task) -> bool {
    !task.run.is_empty() || !task.run_windows.is_empty() || task.file.is_some()
}

impl ResolvedTaskConfig {
    /// The defaults for an inline block with no command of its own, while its
    /// tasks load. Such a block may overlay a task that already has the
    /// defaults of its own root -- possibly a different one, such as a conf.d
    /// folder -- so until the merge it takes none, keeping only the input
    /// groups its own `sources` can name. A block still without a command after
    /// the merge stands alone and gets the rest from
    /// [`Self::apply_to_standalone`].
    pub(super) fn for_overlay(&self) -> Self {
        Self {
            inputs: ResolvedTaskInputs {
                global_inputs: None,
                input_groups: self.inputs.input_groups.clone(),
            },
            ..Default::default()
        }
    }

    /// Give a task that loaded with [`Self::for_overlay`] and was merged onto
    /// nothing the defaults it would have had as a task of its own.
    pub(super) async fn apply_to_standalone(
        &self,
        task: &mut Task,
        config: &Arc<Config>,
    ) -> Result<()> {
        if task.dir.is_none() {
            task.dir = self.dir.clone();
        }
        if task.shell.is_none() {
            task.shell = self.shell.clone();
        }
        apply_task_config_inputs(task, config, &self.inputs).await?;
        apply_task_config_cache_default(task, &self.cache);
        apply_task_config_rust_cache_default(task, &self.rust_cache);
        self.environment.apply(task)
    }
}

impl ResolvedTaskInputs {
    pub(crate) fn from_configs(configs: &[&Arc<dyn ConfigFile>]) -> Self {
        Self {
            global_inputs: configs.iter().find_map(|cf| {
                let inputs = &cf.task_config().global_inputs;
                (!inputs.is_empty()).then(|| {
                    (
                        inputs.clone(),
                        cf.config_root(),
                        is_global_config(cf.get_path()),
                    )
                })
            }),
            input_groups: configs
                .iter()
                .find_map(|cf| {
                    let groups = &cf.task_config().input_groups;
                    (!groups.is_empty()).then(|| {
                        let root = cf.config_root();
                        let global = is_global_config(cf.get_path());
                        groups
                            .iter()
                            .map(|(name, entries)| {
                                (name.clone(), (entries.clone(), root.clone(), global))
                            })
                            .collect()
                    })
                })
                .unwrap_or_default(),
        }
    }

    fn is_empty(&self) -> bool {
        self.global_inputs.is_none() && self.input_groups.is_empty()
    }

    /// Whether any declared entry is a template, so rendering needs a task's context.
    fn has_templates(&self) -> bool {
        self.global_inputs
            .iter()
            .chain(self.input_groups.values())
            .any(|(entries, _, _)| entries.iter().any(|entry| contains_template_syntax(entry)))
    }

    pub(super) fn overlay(&mut self, overlay: Self) {
        if overlay.global_inputs.is_some() {
            self.global_inputs = overlay.global_inputs;
        }
        self.input_groups.extend(overlay.input_groups);
    }
}

fn anchor_task_input(root: &Path, input: &str) -> String {
    if crate::task::is_gitignore_entry(input) {
        return input.to_string();
    }
    let (exclude, input) = input
        .strip_prefix('!')
        .map(|input| (true, input))
        .unwrap_or((false, input));
    let input = input
        .strip_prefix("\\!")
        .map(|input| format!("!{input}"))
        .unwrap_or_else(|| input.to_string());
    let path = Path::new(&input);
    let anchored = if path.is_absolute() {
        input
    } else {
        root.join(path).to_string_lossy().to_string()
    };
    if exclude {
        format!("!{anchored}")
    } else {
        anchored
    }
}

fn expand_task_inputs(
    entries: &[String],
    task_inputs: &ResolvedTaskInputs,
    root: &Path,
    task_name: &str,
    stack: &mut Vec<String>,
    anchor_literals: bool,
) -> Result<Vec<String>> {
    let mut expanded = vec![];
    for entry in entries {
        let Some(group) = entry.strip_prefix(TASK_INPUT_GROUP_PREFIX) else {
            expanded.push(if anchor_literals {
                anchor_task_input(root, entry)
            } else {
                entry.clone()
            });
            continue;
        };
        let (inputs, group_root, _) = task_inputs.input_groups.get(group).ok_or_else(|| {
            err!("task {task_name} references undefined input group {group:?} with {entry:?}")
        })?;
        if let Some(cycle_start) = stack.iter().position(|name| name == group) {
            let mut cycle = stack[cycle_start..].to_vec();
            cycle.push(group.to_string());
            bail!(
                "task {task_name} input group cycle: {}",
                cycle.iter().join(" -> ")
            );
        }
        stack.push(group.to_string());
        expanded.extend(expand_task_inputs(
            inputs,
            task_inputs,
            group_root,
            task_name,
            stack,
            true,
        )?);
        stack.pop();
    }
    Ok(expanded)
}

/// Renders the templated `entries` a config declared. With `keep_failed`, an entry that does
/// not render stays as written instead of failing the load, except a `@group:` reference: no
/// group is named after the template, so it is left out rather than fail the task's load when
/// its groups are expanded. With `operators`, the entries are the operator's own and keep `env`
/// and `vars` in safe mode.
fn render_task_input_entries(
    entries: &[String],
    config_root: &Path,
    tera_ctx: &tera::Context,
    keep_failed: bool,
    operators: bool,
) -> Result<Vec<String>> {
    let mut tera_ctx = tera_ctx.clone();
    tera_ctx.insert("config_root", &config_root.to_string_lossy());
    let mut tera = crate::tera::get_tera(Some(config_root));
    entries
        .iter()
        .filter_map(|entry| {
            if !contains_template_syntax(entry) {
                return Some(Ok(entry.clone()));
            }
            let rendered = if operators {
                crate::tera::render_str_with_env(&mut tera, entry, &tera_ctx)
            } else {
                render_str(&mut tera, entry, &tera_ctx)
            };
            match rendered {
                Ok(rendered) => Some(Ok(rendered)),
                Err(_) if keep_failed && entry.starts_with(TASK_INPUT_GROUP_PREFIX) => {
                    debug!(
                        "leaving out input group reference {entry:?}: it needs the context of a task that is not trusted"
                    );
                    None
                }
                Err(_) if keep_failed => Some(Ok(entry.clone())),
                Err(err) => Some(Err(err.into())),
            }
        })
        .collect()
}

pub(crate) async fn apply_task_config_inputs(
    task: &mut Task,
    config: &Arc<Config>,
    task_inputs: &ResolvedTaskInputs,
) -> Result<()> {
    let has_group_references = task
        .sources
        .iter()
        .any(|source| source.starts_with(TASK_INPUT_GROUP_PREFIX));
    if task_inputs.is_empty() && !has_group_references {
        return Ok(());
    }
    Settings::get().ensure_experimental(mise_config::experimental::TASK_INPUT_GROUPS.what)?;

    // Only the entries a config declares are rendered here, never the task's own
    // `sources`. The task's context resolves its `vars` and `env`, and `vars._.source`
    // runs a script, so this builds it only for a task the user vouches for: a task from
    // a tasks-only config nobody trusted stays inert until it is run, even when a trusted
    // ancestor cascades templated entries to it. Such a task renders them without its own
    // `vars` and `env`, and an entry that needs them stays as written.
    //
    // The entries, `vars` and `env` all come from config, so the trust that counts is the
    // trust of the task's definition. The script a `file` task names adds none of them, and
    // its path, which can be a template, is not rendered here. Plain-text entries need no
    // context, so no trust is looked up for them.
    let trusted = task_inputs.has_templates() && task.definition_is_trusted(config);
    let tera_ctx = if !task_inputs.has_templates() {
        tera::Context::new()
    } else if trusted {
        task.tera_ctx(config).await?
    } else {
        task.tera_ctx_for_usage_preflight(config)
    };
    let keep_failed = !trusted;
    // In safe mode, a task is trusted only when every file it is defined in is the user's own,
    // as the loader recorded it (`Task::is_trusted`). The entries global or system config
    // declares for such a task keep the `env` and `vars` of the context built for it above.
    let render = |(entries, root, global): &DeclaredTaskInputs| -> Result<DeclaredTaskInputs> {
        let rendered =
            render_task_input_entries(entries, root, &tera_ctx, keep_failed, trusted && *global)?;
        Ok((rendered, root.clone(), *global))
    };
    let global_inputs = task_inputs.global_inputs.as_ref().map(render).transpose()?;
    let input_groups = task_inputs
        .input_groups
        .iter()
        .map(|(name, declared)| Ok((name.clone(), render(declared)?)))
        .collect::<Result<_>>()?;
    let task_inputs = ResolvedTaskInputs {
        global_inputs,
        input_groups,
    };
    let had_sources = !task.sources.is_empty();
    let mut sources = expand_task_inputs(
        &task.sources,
        &task_inputs,
        Path::new(""),
        &task.name,
        &mut vec![],
        false,
    )?;
    if let Some((global_inputs, root, _)) = &task_inputs.global_inputs {
        sources.extend(expand_task_inputs(
            global_inputs,
            &task_inputs,
            root,
            &task.name,
            &mut vec![],
            true,
        )?);
    }

    task.sources = sources;
    if !had_sources && !task.sources.is_empty() && task.outputs.is_empty() {
        task.outputs = TaskOutputs::Auto;
    }
    Ok(())
}

/// Resolve `extends` on a task that was built outside the task-loading pass.
///
/// A remote file task is parsed from its downloaded script at run time, long after the
/// loaders that resolve templates have finished, so it has to ask for the definitions
/// itself. Without this its `#MISE extends=...` is parsed and then silently dropped.
///
/// Collecting the definitions is not free, so a task that names no template pays nothing.
pub(crate) fn resolve_template_for_late_task(config: &Arc<Config>, task: &mut Task) -> Result<()> {
    if task.extends.is_none() {
        return Ok(());
    }
    let workspace_graph = config
        .monorepo_root()
        .is_some()
        .then(|| config.workspace_project_graph_for_task_loading());
    let definitions = collect_task_definitions(
        &config.config_files,
        workspace_graph
            .as_ref()
            .and_then(|graph| graph.as_ref().ok())
            .map(Arc::as_ref),
    );
    // Only the named template. The workspace default was already applied to the toml task
    // that pointed at this script, and `merge_toml_overlay` copies that task's fields onto
    // the fetched one afterwards -- extending `depends` rather than replacing it, so applying
    // the default a second time here would list its dependencies twice.
    apply_named_template(task, &definitions)
}

#[derive(Clone)]
pub(super) struct CascadedTaskConfig {
    pub(super) task_config: TaskConfig,
    pub(super) inputs: ResolvedTaskInputs,
    pub(super) includes_root: PathBuf,
    pub(super) includes_source: Option<PathBuf>,
    pub(super) excludes_root: PathBuf,
    /// Whether global config declares the excludes.
    pub(super) excludes_global: bool,
}

fn merge_cascaded_task_config(
    cascaded: &mut CascadedTaskConfig,
    configs: &[&Arc<dyn ConfigFile>],
    entries: TaskConfigEntries,
) -> Result<()> {
    cascaded
        .inputs
        .overlay(ResolvedTaskInputs::from_configs(configs));
    if let Some(dir) = configs.iter().find_map(|cf| cf.task_config().dir.clone()) {
        cascaded.task_config.dir = Some(dir);
    }
    if let Some(shell) = configs.iter().find_map(|cf| cf.task_config().shell.clone()) {
        cascaded.task_config.shell = Some(shell);
    }
    if let Some(cache) = configs.iter().find_map(|cf| cf.task_config().cache.clone()) {
        cascaded.task_config.cache = Some(cache);
    }
    if let Some(rust_cache) = configs
        .iter()
        .find_map(|cf| cf.task_config().rust_cache.clone())
    {
        cascaded.task_config.rust_cache = Some(rust_cache);
    }
    if let Some(global_env) = configs.iter().find_map(|cf| {
        let env = &cf.task_config().global_env;
        (!env.is_empty()).then(|| env.clone())
    }) {
        cascaded.task_config.global_env = global_env;
    }
    if let Some(global_pass_through_env) = configs.iter().find_map(|cf| {
        let env = &cf.task_config().global_pass_through_env;
        (!env.is_empty()).then(|| env.clone())
    }) {
        cascaded.task_config.global_pass_through_env = global_pass_through_env;
    }
    if let Some((includes, cf)) = first_task_config_list(configs, |cf| entries.includes(cf))? {
        cascaded.task_config.includes = Some(includes);
        cascaded.includes_root = cf.config_root();
        cascaded.includes_source = Some(cf.get_path().to_owned());
    }
    if let Some((excludes, cf)) = first_task_config_list(configs, |cf| entries.excludes(cf))? {
        cascaded.task_config.excludes = Some(excludes);
        cascaded.excludes_root = cf.config_root();
        cascaded.excludes_global = is_global_config(cf.get_path());
    }
    Ok(())
}

/// How the `task_config.includes` and `excludes` entries of a config are read.
#[derive(Clone, Copy)]
pub(super) enum TaskConfigEntries {
    /// Rendered, as task discovery reads them.
    Rendered,
    /// As written, for a check that must not render a config (see
    /// [`is_declared_task_script`]). A templated include is left out. A templated exclude can
    /// exclude anything, so reading one fails.
    Literal,
}

impl TaskConfigEntries {
    pub(super) fn includes(self, cf: &Arc<dyn ConfigFile>) -> Result<Option<Vec<String>>> {
        match self {
            Self::Rendered => cf.task_config_includes(),
            Self::Literal => Ok(cf.task_config().includes.as_ref().map(|includes| {
                includes
                    .iter()
                    .filter(|include| !contains_template_syntax(include))
                    .cloned()
                    .collect()
            })),
        }
    }

    pub(super) fn excludes(self, cf: &Arc<dyn ConfigFile>) -> Result<Option<Vec<String>>> {
        match self {
            Self::Rendered => cf.task_config_excludes(),
            Self::Literal => {
                let excludes = &cf.task_config().excludes;
                if let Some(exclude) = excludes
                    .iter()
                    .flatten()
                    .find(|exclude| contains_template_syntax(exclude))
                {
                    bail!(
                        "{} excludes the templated task path `{exclude}`",
                        display_path(cf.get_path())
                    );
                }
                Ok(excludes.clone())
            }
        }
    }
}

/// The highest-precedence list and the exact config that declared it.
pub(super) fn first_task_config_list<'a>(
    configs: &'a [&Arc<dyn ConfigFile>],
    list: impl Fn(&Arc<dyn ConfigFile>) -> Result<Option<Vec<String>>>,
) -> Result<Option<(Vec<String>, &'a dyn ConfigFile)>> {
    configs
        .iter()
        .find_map(|cf| match list(cf) {
            Ok(Some(entries)) => Some(Ok((entries, cf.as_ref()))),
            Ok(None) => None,
            Err(err) => Some(Err(err)),
        })
        .transpose()
}

pub(super) fn cascaded_task_config_for_dir(
    dir: &Path,
    config_files: &ConfigMap,
) -> Result<Option<CascadedTaskConfig>> {
    cascaded_task_config_for_dir_with(dir, config_files, TaskConfigEntries::Rendered)
}

pub(super) fn cascaded_task_config_for_dir_with(
    dir: &Path,
    config_files: &ConfigMap,
    entries: TaskConfigEntries,
) -> Result<Option<CascadedTaskConfig>> {
    // This runs once per directory and checks every config file's root, so with many
    // configs (e.g. `mise prune`/`upgrade` scanning every tracked project) it is
    // quadratic in `realpath` calls unless the resolutions are cached.
    let dir_resolved = file::desymlink_path_cached(dir);
    let mut roots = config_files
        .values()
        .map(|cf| (cf, cf.config_root()))
        .filter(|(_, root)| {
            if root == dir {
                return false;
            }
            let root_resolved = file::desymlink_path_cached(root);
            root_resolved != dir_resolved
                && (dir.starts_with(root) || dir_resolved.starts_with(&root_resolved))
        })
        // Last, because it is the costliest check and few roots get this far.
        .filter(|(cf, _)| !is_global_config(cf.get_path()))
        .map(|(_, root)| root)
        .unique()
        .collect::<Vec<_>>();
    roots.sort_by_key(|root| root.components().count());

    let mut cascaded = None;
    for root in roots {
        let configs = configs_at_root(&root, config_files);
        cascade_through_root(&mut cascaded, &root, &configs, entries)?;
    }
    Ok(cascaded)
}

/// Carry the task config cascaded from `root`'s ancestors through `root`
/// itself, on the way to a descendant root: `cascade = false` there drops it,
/// and `cascade = true` starts it or adds `root`'s own `task_config`.
pub(super) fn cascade_through_root(
    cascaded: &mut Option<CascadedTaskConfig>,
    root: &Path,
    configs: &[&Arc<dyn ConfigFile>],
    entries: TaskConfigEntries,
) -> Result<()> {
    match configs.iter().find_map(|cf| cf.task_config().cascade) {
        Some(false) => {
            *cascaded = None;
            return Ok(());
        }
        Some(true) if cascaded.is_none() => {
            *cascaded = Some(CascadedTaskConfig {
                task_config: TaskConfig::default(),
                inputs: ResolvedTaskInputs::default(),
                includes_root: root.to_path_buf(),
                includes_source: None,
                excludes_root: root.to_path_buf(),
                excludes_global: false,
            });
        }
        _ => {}
    }
    if let Some(cascaded) = cascaded {
        merge_cascaded_task_config(cascaded, configs, entries)?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests;
