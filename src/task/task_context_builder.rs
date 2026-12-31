use crate::args::ToolArg;
use crate::config::config_file::ConfigFile;
use crate::config::env_directive::{EnvDirective, EnvResolveOptions, EnvResults, ToolsFilter};
use crate::config::{Config, Settings, SettingsExt};
use crate::env;
use crate::task::Task;
use crate::task::task_helpers::canonicalize_path;
use crate::task::task_tool_scope;
use crate::toolset::env_cache::CachedEnv;
use crate::toolset::{FullEnv, ProjectToolsOnly, ResolveOptions, Toolset, ToolsetBuilder};
use indexmap::IndexMap;
use jdx_err::{Result, WrapErr};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock as Lazy;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

type EnvResolutionResult = (
    BTreeMap<String, String>,
    Vec<(String, String)>,
    Option<IndexMap<String, String>>,
    BTreeSet<String>,
    TaskEnvKeys,
);

/// What the secrets checks need to know about how a task's env came about.
#[derive(Debug, Default, Clone)]
pub(crate) struct TaskEnvKeys {
    /// every key mise itself sets for the task, whatever its value
    pub(crate) mise: BTreeSet<String>,
    /// keys whose task-env `default` directive rendered (and did not yield to a value)
    pub(crate) rendered_defaults: BTreeSet<String>,
}

/// Where a task's env comes from, as [`TaskContextBuilder::resolve_task_env_with_config`]
/// found it.
struct TaskEnvSource<'a> {
    /// The config files of the task's own hierarchy; `None` for the current project's.
    files: Option<&'a crate::config::ConfigMap>,
    /// The view of a `mise_env` task.
    view: Option<&'a Arc<Config>>,
    /// The view of the daemons the current config left out.
    left_out: Option<&'a Config>,
    config_path: &'a Path,
    hierarchy_dir: &'a Path,
}

/// The config-level `[env]` of a monorepo task's own hierarchy, for a secrets source.
#[derive(Debug, Default, Clone)]
pub(crate) struct SourceConfigEnv {
    /// The env the source starts from (the process env and the task's toolset), in place of
    /// the current project's
    pub(crate) base: Option<BTreeMap<String, String>>,
    pub(crate) values: BTreeMap<String, String>,
    pub(crate) unset: BTreeSet<String>,
    /// `_.path` entries of the hierarchy, in the order the directives gave them
    pub(crate) paths: Vec<PathBuf>,
    /// `_.source`, module or venv directives were left out (`skip_scripts`): keys they could
    /// set are unknown.
    pub(crate) skipped_scripts: bool,
}

/// A directory and the task's `mise_env`.
type DirKey = (PathBuf, Option<String>);
/// A config file, the hierarchy's directory, which tools it takes and the task's `mise_env`.
type ToolsetCacheKey = (PathBuf, PathBuf, ProjectToolsOnly, Option<String>);
/// A config file, the hierarchy's directory, whether the hierarchy's own files are read and
/// the task's `mise_env`.
/// The last part says whether the project's flake shell is in the env, which a sandboxed task
/// goes without.
type EnvKey = (PathBuf, PathBuf, bool, Option<String>, bool);

/// The env of the tasks that share an [`EnvKey`], resolved by the first of them, and the
/// [`CurrentEnv::changes`] there were when it started.
type EnvCell = (usize, Arc<tokio::sync::OnceCell<EnvResolutionResult>>);

/// The current config's `[env]` for the tasks of one run.
///
/// Loading the config resolved it, and most runs need nothing else. A task that starts after
/// something ran must see what that changed, such as a file a value reads, so `[env]` is then
/// resolved again, once for all the tasks that start before the next change. The same goes for
/// one that may come from the env cache, which can hold what an earlier run resolved.
#[derive(Default)]
struct CurrentEnv {
    /// How many times something ran that may have changed what `[env]` resolves to.
    changes: AtomicUsize,
    /// The config resolved after that many changes.
    latest: std::sync::Mutex<(usize, Arc<tokio::sync::OnceCell<Arc<Config>>>)>,
}

impl CurrentEnv {
    async fn config(&self, config: &Arc<Config>) -> Result<Arc<Config>> {
        let (changes, cell) = {
            let mut latest = self.latest.lock().unwrap();
            let changes = self.changes.load(Ordering::SeqCst);
            if changes == 0 && !CachedEnv::is_enabled() {
                return Ok(config.clone());
            }
            if latest.0 != changes {
                *latest = (changes, Default::default());
            }
            (changes, latest.1.clone())
        };
        cell.get_or_try_init(|| async {
            // What the load resolved itself is current until something changes.
            match config.env_results().await? {
                env if changes == 0 && !env.from_cache => Ok(config.with_env_uncached(env)),
                _ => config.with_env_resolved_again().await,
            }
        })
        .await
        .cloned()
    }
}

type ViewCache = IndexMap<(PathBuf, Option<String>), Arc<tokio::sync::OnceCell<Arc<Config>>>>;

/// One view per directory and `mise_env`, so its env scripts run once.
static ENVIRONMENT_VIEWS: Lazy<std::sync::Mutex<ViewCache>> =
    Lazy::new(|| std::sync::Mutex::new(IndexMap::new()));

pub(crate) fn reset_environment_views() {
    ENVIRONMENT_VIEWS.lock().unwrap().clear();
}

/// Directives that run code when resolved.
fn runs_script(directive: &EnvDirective) -> bool {
    matches!(
        directive,
        EnvDirective::Source(..) | EnvDirective::Module(..) | EnvDirective::PythonVenv { .. }
    )
}

/// `path` with the first run of whole entries equal to those of `from` replaced by those of
/// `to`, or unchanged when there is none.
fn replace_path_entries(path: &str, from: &str, to: &str) -> String {
    let split = |p: &str| std::env::split_paths(p).collect::<Vec<_>>();
    let (mut entries, run) = (split(path), split(from));
    let start = (!from.is_empty())
        .then(|| entries.windows(run.len().max(1)).position(|w| w == run))
        .flatten();
    let Some(start) = start else {
        return path.to_string();
    };
    entries.splice(start..start + run.len(), split(to));
    std::env::join_paths(entries)
        .ok()
        .and_then(|p| p.into_string().ok())
        .unwrap_or_else(|| path.to_string())
}

/// Builds toolset and environment context for task execution
///
/// Handles:
/// - Toolset caching for monorepo tasks
/// - Environment resolution with config file contexts
/// - Tool request set caching
pub struct TaskContextBuilder {
    /// Keyed by the task's config file and the directory its hierarchy is loaded from
    /// ([`Self::hierarchy_dir`]): packages that share a parent config differ in the latter.
    toolset_cache: RwLock<IndexMap<ToolsetCacheKey, Arc<Toolset>>>,
    tool_request_set_cache: RwLock<IndexMap<PathBuf, Arc<crate::toolset::ToolRequestSet>>>,
    /// Keyed like `toolset_cache`, plus whether the env came from the task's own config
    /// hierarchy: a task of the same config that runs in the project root (`dir = "{{cwd}}"`)
    /// takes the current project's env instead, so the two must not share an entry.
    env_resolution_cache: RwLock<IndexMap<EnvKey, EnvCell>>,
    /// Shared by the clones: the executor's builder is one, and what runs is noted on either.
    current_env: Arc<CurrentEnv>,
    /// The config-level `[env]` results of a monorepo hierarchy, run once per hierarchy: the
    /// task's own env preparation and the secrets source env both consume it, so a
    /// `_.source`/module script (a credential refresher, say) is not executed twice.
    hierarchy_env_cache: RwLock<IndexMap<String, Arc<tokio::sync::OnceCell<EnvResults>>>>,
    /// [`Self::toolset_backend_aliases`], by the directory the hierarchy is loaded from.
    backend_aliases_cache: RwLock<IndexMap<DirKey, Arc<IndexMap<String, String>>>>,
    /// The flake development shell `--flake` selected for every task. It goes
    /// above the task's own environment (see [crate::toolset::FlakeEnv]).
    pub flake: Option<Arc<crate::toolset::FlakeEnv>>,
    /// Without one, the shells that the tasks' projects select with `[flake]`.
    pub project_shells: Option<Arc<crate::flake::ProjectShells>>,
    /// The same for tasks that `mise run --on` sends to a host, which prepares them.
    pub host_shells: Option<Arc<crate::flake::ProjectShells>>,
}

impl Clone for TaskContextBuilder {
    fn clone(&self) -> Self {
        // Clone by creating a new instance with the same cache contents
        Self {
            toolset_cache: RwLock::new(self.toolset_cache.read().unwrap().clone()),
            tool_request_set_cache: RwLock::new(
                self.tool_request_set_cache.read().unwrap().clone(),
            ),
            env_resolution_cache: RwLock::new(self.env_resolution_cache.read().unwrap().clone()),
            current_env: self.current_env.clone(),
            hierarchy_env_cache: RwLock::new(self.hierarchy_env_cache.read().unwrap().clone()),
            backend_aliases_cache: RwLock::new(self.backend_aliases_cache.read().unwrap().clone()),
            flake: self.flake.clone(),
            project_shells: self.project_shells.clone(),
            host_shells: self.host_shells.clone(),
        }
    }
}

impl TaskContextBuilder {
    pub fn new() -> Self {
        Self {
            toolset_cache: RwLock::new(IndexMap::new()),
            tool_request_set_cache: RwLock::new(IndexMap::new()),
            env_resolution_cache: RwLock::new(IndexMap::new()),
            current_env: Default::default(),
            hierarchy_env_cache: RwLock::new(IndexMap::new()),
            backend_aliases_cache: RwLock::new(IndexMap::new()),
            flake: None,
            project_shells: None,
            host_shells: None,
        }
    }

    /// Note that something ran that may have changed what `[env]` resolves to: a task, a tool
    /// install, a `[deps]` step or a daemon. A task that starts later has it resolved again.
    pub fn note_env_change(&self) {
        self.current_env.changes.fetch_add(1, Ordering::SeqCst);
    }

    /// `resolve_env_directives` for a monorepo hierarchy's config entries, shared only between
    /// callers whose inputs are identical: the key hashes the hierarchy path, the base env
    /// (which carries the toolset's effect, `--tool` included) and the directives. A concurrent miss on one key evaluates once.
    async fn hierarchy_env_results(
        &self,
        config: &Arc<Config>,
        config_path: &Path,
        tera_ctx: &tera::Context,
        env: &BTreeMap<String, String>,
        entries: Vec<(EnvDirective, PathBuf)>,
    ) -> Result<EnvResults> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(canonicalize_path(config_path).to_string_lossy().as_bytes());
        hasher.update(format!("{env:?}").as_bytes());
        // The template context as a whole is not hashed (a map with no stable iteration
        // order): its `tools` come from the toolset, whose install paths are in the base env
        // hashed above. Its `vars` are resolved separately, so they are hashed: directives
        // may read `{{ vars.X }}`. A differently ordered rendering only costs a cache miss.
        if let Some(vars) = tera_ctx.get("vars") {
            hasher.update(vars.to_string().as_bytes());
        }
        if let Some(mise_env) = tera_ctx.get("mise_env") {
            hasher.update(mise_env.to_string().as_bytes());
        }
        hasher.update(format!("{entries:?}").as_bytes());
        let key = hasher.finalize().to_hex().to_string();
        let cell = self
            .hierarchy_env_cache
            .write()
            .unwrap()
            .entry(key)
            .or_default()
            .clone();
        cell.get_or_try_init(|| self.resolve_env_directives(config, tera_ctx, env, entries))
            .await
            .cloned()
    }

    /// The tools `task` runs with. `tools` holds its own and those of `mise run --tool`.
    /// Fails when one of them has to come from a lockfile that has no entry for it.
    pub async fn toolset_to_run_task(
        &self,
        config: &Arc<Config>,
        task: &Task,
        tools: &[ToolArg],
    ) -> Result<Toolset> {
        // Remote tasks need tools from the full config hierarchy rather than a
        // config file rooted at their downloaded source.
        let task_cf = if task.is_remote() {
            None
        } else {
            task.cf(config)
        };
        let project_tools_only = if task.global {
            ProjectToolsOnly::Off
        } else {
            ProjectToolsOnly::FromConfig
        };
        let mut toolset =
            Box::pin(self.build_toolset_for_task(config, task, task_cf, tools, project_tools_only))
                .await?;
        if task.enable_tools.is_some() {
            let task_aliases =
                Box::pin(self.toolset_backend_aliases(config, task, task_cf)).await?;
            task_tool_scope::apply(config, task, &task_aliases, tools, &mut toolset);
        }
        // The view knows the environments of `mise_env`, which the command to add an entry names.
        let task_cf = task_cf.filter(|_| task.cf.is_some());
        let view = match Self::toolset_hierarchy(config, task, task_cf) {
            Some((_, dir)) => Box::pin(Self::environment_view(config, task, &dir)).await?,
            None => None,
        };
        toolset
            .require_lock_entries(view.as_ref().unwrap_or(config), |_| true)
            .wrap_err_with(|| format!("cannot run task {}", task.name))?;
        Ok(toolset)
    }

    /// Build toolset for a task, with caching for monorepo tasks
    pub(crate) async fn build_toolset_for_task(
        &self,
        config: &Arc<Config>,
        task: &Task,
        task_cf: Option<&Arc<dyn ConfigFile>>,
        tools: &[ToolArg],
        project_tools_only: ProjectToolsOnly,
    ) -> Result<Toolset> {
        let task_cf = task_cf.filter(|_| task.cf.is_some());
        if let Some((config_path, task_dir)) = Self::toolset_hierarchy(config, task, task_cf) {
            let config_path = canonicalize_path(&config_path);
            let cache_key = (
                config_path.clone(),
                canonicalize_path(&task_dir),
                project_tools_only,
                task.mise_env().map(String::from),
            );
            // Such a view depends on where the task runs, which the cache key does not hold.
            let left_out = Box::pin(Self::left_out_view(config, task)).await?;
            let cacheable = left_out.is_none() && tools.is_empty() && task.tools.is_empty();

            trace!(
                "task {} using monorepo config file context from {}",
                task.name,
                config_path.display()
            );

            // Check cache first if no task-specific tools or CLI args
            if cacheable {
                let cache = self
                    .toolset_cache
                    .read()
                    .expect("toolset_cache RwLock poisoned");
                if let Some(cached_ts) = cache.get(&cache_key) {
                    trace!(
                        "task {} using cached toolset from {}",
                        task.name,
                        config_path.display()
                    );
                    // Clone Arc, not the entire Toolset
                    return Ok(Arc::unwrap_or_clone(Arc::clone(cached_ts)));
                }
            }

            trace!(
                "Loading config hierarchy for monorepo task {} toolset from {}",
                task.name,
                task_dir.display()
            );

            let task_config_files = Box::pin(Self::load_hierarchy(config, task, &task_dir)).await?;
            // the view of a `mise_env` task has the aliases of the selected files
            let view = Box::pin(Self::environment_view(config, task, &task_dir)).await?;

            let mut builder = ToolsetBuilder::new()
                .with_config_files(task_config_files)
                .with_project_tools_only(project_tools_only)
                .with_args(tools)
                .with_resolve_options(ResolveOptions::without_lockfile_warnings())
                .with_task_tool_args();
            if let Some(task_cf) = task_cf {
                builder =
                    builder.with_task_tool_lockfile_owner(task_cf.source(), &task.tool_args()?);
            }
            builder = match left_out {
                Some(left_out) => builder.with_daemons_from(left_out),
                // A task staying in a nested worktree takes no tools from the daemons
                // left out of it, though its hierarchy still declares them.
                None => builder.without_daemons(config.daemons()?.skipped.clone()),
            };
            let task_ts = builder.build(view.as_ref().unwrap_or(config)).await?;

            trace!("task {} final toolset: {:?}", task.name, task_ts);

            // Cache the toolset if no task-specific tools or CLI args
            if cacheable {
                let mut cache = self
                    .toolset_cache
                    .write()
                    .expect("toolset_cache RwLock poisoned");
                cache.insert(cache_key, Arc::new(task_ts.clone()));
                trace!(
                    "task {} cached toolset to {}",
                    task.name,
                    config_path.display()
                );
            }

            Ok(task_ts)
        } else {
            trace!("task {} using standard toolset build", task.name);
            // Standard toolset build - includes all config files
            let mut builder = ToolsetBuilder::new()
                .with_project_tools_only(project_tools_only)
                .with_args(tools)
                .with_resolve_options(ResolveOptions::without_lockfile_warnings())
                .with_task_tool_args();
            if let Some(view) = Box::pin(Self::left_out_view(config, task)).await? {
                builder = builder.with_daemons_from(view);
            }
            builder.build(config).await
        }
    }

    /// The config root of a task that uses daemons the current config left out: one declared
    /// by the main checkout of a nested worktree, and running there.
    async fn main_checkout_root(config: &Arc<Config>, task: &Task) -> Result<Option<PathBuf>> {
        Ok(crate::daemons::tasks::left_out_for(config, task)
            .await?
            .filter(|(_, dir)| !mise_util::git::in_linked_worktree(dir))
            .map(|(root, _)| root))
    }

    /// The directory whose daemons a task uses in place of the ones left out here.
    async fn left_out_owner(config: &Arc<Config>, task: &Task) -> Result<Option<PathBuf>> {
        let Some((root, dir)) = crate::daemons::tasks::left_out_for(config, task).await? else {
            return Ok(None);
        };
        Ok(Some(if mise_util::git::in_linked_worktree(&dir) {
            dir
        } else {
            root
        }))
    }

    /// For a task that uses daemons the current config left out, the view of daemons it is
    /// started from: its own project's when it runs in the main checkout, and the
    /// worktree's when it runs there. Its env and daemon tools come from the same view.
    async fn left_out_view(config: &Arc<Config>, task: &Task) -> Result<Option<Arc<Config>>> {
        match Self::left_out_owner(config, task).await? {
            Some(owner) => Ok(Some(
                crate::daemons::glue::config_for_root(config, &owner).await?,
            )),
            None => Ok(None),
        }
    }

    /// Where a task's env comes from when the task has no hierarchy of its own and the
    /// current config will not do: the task uses daemons it left out and runs anywhere but
    /// the current worktree's own directory. Returns the directory its daemons come from
    /// and that directory's config files.
    pub(crate) async fn redirected_env(
        config: &Arc<Config>,
        task: &Task,
    ) -> Result<Option<(PathBuf, Arc<Config>)>> {
        let Some(owner) = Self::left_out_owner(config, task).await? else {
            return Ok(None);
        };
        let dir = task.dir(config).await?;
        let runs_here = dir.as_deref().is_some_and(|dir| {
            Self::runs_here(config, dir) && mise_util::git::in_linked_worktree(dir)
        });
        if runs_here {
            return Ok(None);
        }
        let view = crate::daemons::glue::config_for_root(config, &owner).await?;
        Ok(Some((owner, view)))
    }

    /// The config a task's env is resolved from when the task has no hierarchy of its own.
    /// One from [`Self::redirected_env`] is seen from its own directory, with that
    /// directory's vars, templates, `[env]` and daemon variables.
    pub(crate) async fn env_config(config: &Arc<Config>, task: &Task) -> Result<Arc<Config>> {
        let Some((owner, view)) = Self::redirected_env(config, task).await? else {
            return Ok(config.clone());
        };
        config
            .seen_from(&owner, view.config_files.clone(), false)
            .await
    }

    /// The config file and directory whose config hierarchy a task's toolset is built from, or
    /// `None` for one built from the current config. `task_cf` is the task's config file, set
    /// only for a monorepo task.
    ///
    /// Only use task-specific config file context for monorepo tasks
    /// (tasks with self.cf set, not just those with a config_source), and for imported
    /// package scripts outside the current project: a package with no config of its own
    /// may still pick its tools with idiomatic version files.
    /// The main checkout of a nested worktree, for one of its tasks that runs there: as
    /// [`Self::left_out_owner`], but without rendering the task's `dir`, so a task that sets
    /// one is left to the current directory.
    fn left_out_root(config: &Config, task: &Task) -> Option<PathBuf> {
        let root = task.config_root.as_ref().filter(|_| task.dir.is_none())?;
        let skipped = &config.daemons().ok()?.skipped;
        let left_out = skipped.iter().any(|(left, _)| root.starts_with(left))
            && !mise_util::git::in_linked_worktree(root);
        left_out.then(|| root.clone())
    }

    fn toolset_hierarchy<'a>(
        config: &Config,
        task: &'a Task,
        task_cf: Option<&'a Arc<dyn ConfigFile>>,
    ) -> Option<(PathBuf, PathBuf)> {
        let package_outside_project = task.package_root.as_deref().filter(|dir| {
            config
                .project_root
                .as_deref()
                .is_none_or(|root| canonicalize_path(root) != canonicalize_path(dir))
        });
        match task_cf {
            Some(task_cf) => Some((
                task_cf.get_path().to_path_buf(),
                Self::hierarchy_dir(task, task_cf).to_path_buf(),
            )),
            None => package_outside_project
                .map(|dir| (dir.to_path_buf(), dir.to_path_buf()))
                // `mise_env` reads the hierarchy again even for a task of this project
                .or_else(|| {
                    task.mise_env()?;
                    let dir =
                        Self::left_out_root(config, task).or_else(|| crate::dirs::CWD.clone())?;
                    Some((task.config_source.clone(), dir))
                }),
        }
    }

    /// The directory whose config hierarchy configures a task that sets `mise_env`: a
    /// monorepo task's own, otherwise the one mise was started in, as for `mise -E`.
    pub(crate) fn environment_dir(config: &Config, task: &Task) -> Option<PathBuf> {
        let task_cf = task.cf.as_ref().filter(|_| !task.is_remote());
        Self::toolset_hierarchy(config, task, task_cf).map(|(_, dir)| dir)
    }

    /// The config files in the hierarchy of `dir`, with the task's `mise_env` selected.
    pub(crate) async fn load_hierarchy(
        config: &Arc<Config>,
        task: &Task,
        dir: &Path,
    ) -> Result<crate::config::ConfigMap> {
        match Box::pin(Self::environment_view(config, task, dir)).await? {
            Some(view) => Ok(view.config_files.clone()),
            // boxed: a task run's future is close to what a worker's stack holds
            None => Box::pin(Self::parse_hierarchy(task, dir)).await,
        }
    }

    /// The config of a task with `mise_env`: the hierarchy of `dir` with its vars, env and
    /// tool templates resolved as `-E` would resolve them.
    pub(crate) async fn environment_view(
        config: &Arc<Config>,
        task: &Task,
        dir: &Path,
    ) -> Result<Option<Arc<Config>>> {
        let Some(envs) = task.environments() else {
            return Ok(None);
        };
        let key = (dir.to_path_buf(), task.mise_env().map(String::from));
        let cell = ENVIRONMENT_VIEWS
            .lock()
            .unwrap()
            .entry(key)
            .or_default()
            .clone();
        let view = cell
            .get_or_try_init(|| async {
                let files = Self::parse_hierarchy(task, dir).await?;
                config.seen_with_environments(dir, files, &envs).await
            })
            .await?;
        Ok(Some(view.clone()))
    }

    /// The view a `mise_env` task takes its env and vars from; `None` for other tasks.
    async fn selected_view(config: &Arc<Config>, task: &Task) -> Result<Option<Arc<Config>>> {
        if task.mise_env().is_none() {
            return Ok(None);
        }
        match Box::pin(Self::env_dir(config, task)).await? {
            Some(dir) => Box::pin(Self::environment_view(config, task, &dir)).await,
            None => Ok(None),
        }
    }

    /// The directory whose config hierarchy a `mise_env` task's env comes from:
    /// [`Self::environment_dir`], except for a monorepo task that runs in the current project,
    /// which takes the current directory's env, as it does without `mise_env`. Its tools and
    /// templates still come from its own config.
    async fn env_dir(config: &Arc<Config>, task: &Task) -> Result<Option<PathBuf>> {
        let monorepo_cf = task
            .cf
            .as_ref()
            .filter(|cf| !task.is_remote() && cf.project_root() != config.project_root);
        if monorepo_cf.is_some() && Box::pin(Self::takes_current_env(config, task)).await? {
            return Ok(crate::dirs::CWD.clone());
        }
        Ok(Self::environment_dir(config, task))
    }

    /// The active config covers both the project root and the invocation directory,
    /// which can be a subdirectory without its own config for `dir = "{{ cwd }}"`.
    fn runs_here(config: &Config, dir: &Path) -> bool {
        config.project_root.as_deref() == Some(dir) || crate::dirs::CWD.as_deref() == Some(dir)
    }

    async fn takes_current_env(config: &Arc<Config>, task: &Task) -> Result<bool> {
        let runs_here = task
            .dir(config)
            .await?
            .as_deref()
            .is_some_and(|dir| Self::runs_here(config, dir));
        // In a linked worktree nested inside its main checkout, the current config leaves out
        // that checkout's daemons. A task that runs in the main checkout still uses them, and
        // one that runs elsewhere takes its daemons from there, so neither can take its env
        // from the current config.
        Ok(runs_here && Self::main_checkout_root(config, task).await?.is_none())
    }

    async fn parse_hierarchy(task: &Task, dir: &Path) -> Result<crate::config::ConfigMap> {
        let envs = task.environments();
        let (config_paths, idiomatic_filenames) =
            crate::config::load_config_hierarchy(dir, envs.as_ref()).await?;
        trace!("Found {} config files in hierarchy", config_paths.len());
        crate::config::load_config_files_from_paths(&config_paths, &idiomatic_filenames).await
    }

    /// The backend each `[tool_alias]` of the config hierarchy a task's toolset is built from
    /// stands for, by alias name; empty for a toolset built from the current config, whose
    /// aliases `Config` holds. A monorepo task can name its tools by these.
    pub(crate) async fn toolset_backend_aliases(
        &self,
        config: &Arc<Config>,
        task: &Task,
        task_cf: Option<&Arc<dyn ConfigFile>>,
    ) -> Result<Arc<IndexMap<String, String>>> {
        let task_cf = task_cf.filter(|_| task.cf.is_some());
        let Some((_, task_dir)) = Self::toolset_hierarchy(config, task, task_cf) else {
            return Ok(Default::default());
        };
        let key = (
            canonicalize_path(&task_dir),
            task.mise_env().map(String::from),
        );
        if let Some(aliases) = self.backend_aliases_cache.read().unwrap().get(&key) {
            return Ok(Arc::clone(aliases));
        }
        let files = Box::pin(Self::load_hierarchy(config, task, &task_dir)).await?;
        // Lowest precedence first, so a closer config's alias wins.
        let mut aliases = IndexMap::new();
        for (_, cf) in files.iter().rev() {
            aliases.extend(cf.backend_aliases());
        }
        let aliases = Arc::new(aliases);
        self.backend_aliases_cache
            .write()
            .unwrap()
            .insert(key, Arc::clone(&aliases));
        Ok(aliases)
    }

    /// The directory [`Self::task_config_files`] is the hierarchy of.
    async fn files_dir(
        config: &Arc<Config>,
        task: &Task,
        task_cf: Option<&Arc<dyn ConfigFile>>,
    ) -> Result<PathBuf> {
        Ok(match task_cf {
            Some(task_cf) if task.mise_env().is_none() => {
                Self::hierarchy_dir(task, task_cf).to_path_buf()
            }
            _ => Box::pin(Self::env_dir(config, task))
                .await?
                .unwrap_or_default(),
        })
    }

    /// The directory a monorepo task's own config hierarchy is loaded from: its config's
    /// directory or, for an imported workspace script, its package. That package may have no
    /// config of its own and run with the config of a directory above; its hierarchy still
    /// starts at the package, so the package's idiomatic version files select its tools.
    fn hierarchy_dir<'a>(task: &'a Task, task_cf: &'a Arc<dyn ConfigFile>) -> &'a Path {
        task.package_root
            .as_deref()
            .unwrap_or_else(|| task_cf.get_path().parent().unwrap_or(task_cf.get_path()))
    }

    /// The env directives of a monorepo task's own config hierarchy, lowest precedence first:
    /// the variables its daemons export (`<NAME>_PORT`, ...), then each file's `[env]`, as
    /// `Config::load_env` orders them for the current project.
    pub(super) fn hierarchy_env_entries(
        files: &crate::config::ConfigMap,
        dir: &Path,
        view: Option<&Config>,
    ) -> Result<Vec<(EnvDirective, PathBuf)>> {
        use crate::daemons::glue::DaemonSetExt;
        let mut entries = match view {
            Some(view) => view.daemons()?.env_entries(),
            None => crate::daemons::glue::load_for_dir(files, dir)?.env_entries(),
        };
        entries.extend(
            files
                .iter()
                .rev()
                .filter_map(|(source, cf)| {
                    cf.env_entries()
                        .ok()
                        .map(|entries| entries.into_iter().map(move |e| (e, source.clone())))
                })
                .flatten(),
        );
        Ok(entries)
    }

    /// The directory [`Self::task_config_files`] reads for a task, without loading it; `None`
    /// for a task that takes the current project's env. It tells apart the secrets sources of
    /// tasks that share a config file but not an env.
    pub(crate) async fn source_env_dir(
        config: &Arc<Config>,
        task: &Task,
        task_cf: Option<&Arc<dyn ConfigFile>>,
    ) -> Result<Option<PathBuf>> {
        if task.mise_env().is_some() {
            return Box::pin(Self::env_dir(config, task)).await;
        }
        let Some(task_cf) = task_cf else {
            return Ok(None);
        };
        let takes_current_env = if task_cf.project_root() != config.project_root {
            Box::pin(Self::takes_current_env(config, task)).await?
        } else {
            Box::pin(Self::main_checkout_root(config, task))
                .await?
                .is_none()
        };
        Ok((!takes_current_env).then(|| Self::hierarchy_dir(task, task_cf).to_path_buf()))
    }

    /// The config hierarchy of a monorepo task's own directory, or `None` when the task runs
    /// in the current project. This is what task `[env]` is resolved from, and where the
    /// task's secrets source is selected.
    pub(crate) async fn task_config_files(
        &self,
        config: &Arc<Config>,
        task: &Task,
        task_cf: Option<&Arc<dyn ConfigFile>>,
    ) -> Result<Option<crate::config::ConfigMap>> {
        let Some(task_dir) = Box::pin(Self::source_env_dir(config, task, task_cf)).await? else {
            return Ok(None);
        };

        trace!(
            "Loading config hierarchy for task {} from {}",
            task.name,
            task_dir.display()
        );

        Ok(Some(
            Box::pin(Self::load_hierarchy(config, task, &task_dir)).await?,
        ))
    }

    /// The flake shell that `[flake]` in the task's own config hierarchy selects, unless
    /// `--flake` selected one for every task. Prepares nothing.
    pub(crate) async fn project_shell(
        &self,
        config: &Arc<Config>,
        task: &Task,
        task_cf: Option<&Arc<dyn ConfigFile>>,
    ) -> Result<Option<(&crate::flake::ProjectShells, crate::flake::Selection)>> {
        let Some(shells) = &self.project_shells else {
            return Ok(None);
        };
        let selection = self.shell_selection(shells, config, task, task_cf).await?;
        Ok(selection.map(|selection| (&**shells, selection)))
    }

    /// Whether the host that runs `task` adds a flake shell that its project
    /// selects.
    pub(crate) async fn has_host_shell(&self, config: &Arc<Config>, task: &Task) -> Result<bool> {
        let Some(shells) = &self.host_shells else {
            return Ok(false);
        };
        let task_cf = task.cf(config).filter(|_| !task.is_remote());
        let selection = self.shell_selection(shells, config, task, task_cf).await?;
        Ok(selection.is_some())
    }

    async fn shell_selection(
        &self,
        shells: &crate::flake::ProjectShells,
        config: &Arc<Config>,
        task: &Task,
        task_cf: Option<&Arc<dyn ConfigFile>>,
    ) -> Result<Option<crate::flake::Selection>> {
        let dir = Box::pin(Self::source_env_dir(config, task, task_cf)).await?;
        let files = || async {
            Ok(match self.task_config_files(config, task, task_cf).await? {
                Some(files) => files,
                None => config.config_files.clone(),
            })
        };
        let hierarchy = (dir, task.mise_env().map(String::from));
        shells.selection(hierarchy, files).await
    }

    /// The toolsets the secrets source of a monorepo task, or one with `mise_env`, is set up with: every tool in reach, to
    /// find what reads the secrets, and the tools the task itself gets.
    pub(crate) async fn source_toolsets(
        &self,
        config: &Arc<Config>,
        task: &Task,
        task_cf: Option<&Arc<dyn ConfigFile>>,
    ) -> Result<(Toolset, Toolset)> {
        let task_tools = task.tool_args()?;
        let all = self
            .build_toolset_for_task(config, task, task_cf, &[], ProjectToolsOnly::Off)
            .await?;
        let own_scope = if task.global {
            ProjectToolsOnly::Off
        } else {
            ProjectToolsOnly::FromConfig
        };
        let own = self
            .build_toolset_for_task(config, task, task_cf, &task_tools, own_scope)
            .await?;
        // unrestricted, the source is set up with the hierarchy's tools alone: a task's own
        // versions would leave its templates and its PATH disagreeing
        if !own.project_tools_only {
            return Ok((all.clone(), all));
        }
        Ok((all, own))
    }

    /// The config-level `[env]` of a monorepo task's own hierarchy, for a secrets source that
    /// runs from that subproject (so fnox sees its `AWS_PROFILE`, `FNOX_PROFILE`, ...). Returns
    /// the resolved values and the keys the hierarchy unsets, or `None` when the task runs in the
    /// current project. It never includes the task's own env, its dependencies' env or secrets.
    pub(crate) async fn config_env_for_source(
        &self,
        config: &Arc<Config>,
        task: &Task,
        ts: &Toolset,
        task_ts: &Toolset,
        skip_scripts: bool,
    ) -> Result<Option<SourceConfigEnv>> {
        let task_cf = task.cf.as_ref();
        let Some(files) = self.task_config_files(config, task, task_cf).await? else {
            return Ok(None);
        };
        let left_out = Box::pin(Self::left_out_view(config, task)).await?;
        let dir = Box::pin(Self::files_dir(config, task, task_cf)).await?;
        let no_env = Settings::no_env() || Settings::get().no_env.unwrap_or(false);
        let entries: Vec<(EnvDirective, PathBuf)> =
            Self::hierarchy_env_entries(&files, &dir, left_out.as_deref())?
                .into_iter()
                // `--no-env`: the task does not get these, so neither does its source
                .filter(|_| !no_env)
                // A static preflight must not run `_.source` scripts or modules: the keys they
                // could set are then simply unknown, and the spawn-time check decides.
                .filter(|(d, _)| !skip_scripts || !runs_script(d))
                .collect();
        let skipped_scripts = skip_scripts
            && !no_env
            && files.values().any(|cf| {
                cf.env_entries()
                    .map(|entries| entries.iter().any(runs_script))
                    .unwrap_or(false)
            });
        // `[env]` resolves with the task's tools, so that its `_.source` scripts run once for
        // both. The source itself starts from `ts`, which may hold more tools than the task.
        let (tera_ctx, _) = self
            .build_tera_context(task, task_cf, task_ts, config, Some(&files))
            .await?;
        let config_path = Self::config_path(task, task_cf);
        // the directory the task's own env preparation starts from
        let hierarchy_dir = match task.mise_env() {
            Some(_) => Box::pin(Self::env_dir(config, task)).await?,
            None => None,
        };
        let task_dir = hierarchy_dir
            .as_deref()
            .unwrap_or_else(|| config_path.parent().unwrap_or(config_path));
        let mut base = ts.task_base_env(config, &files, task_dir).await?;
        let env = if task_ts.project_tools_only {
            let mut own = task_ts.task_base_env(config, &files, task_dir).await?.env;
            if let Some(envs) = task.environments() {
                envs.insert_child_vars(&mut own);
            }
            own
        } else {
            let mut all = base.env.clone();
            if let Some(envs) = task.environments() {
                envs.insert_child_vars(&mut all);
            }
            all
        };
        if let Some(envs) = task.environments() {
            envs.insert_child_vars(&mut base.env);
        }
        let task_path = env.get(&*env::PATH_KEY).cloned();
        let all_path = base.env.get(&*env::PATH_KEY).cloned();
        // the full (script-running) result is shared with the task's own env preparation
        let view = match skip_scripts {
            true => None,
            false => Self::selected_view(config, task).await?,
        };
        if let Some(view) = view {
            // split, so a `tools = true` `_.path` reaches the source like any other
            let (split, tool_assigned) = ts.env_split_with_tool_assignments(&view).await?;
            base.env
                .insert(env::PATH_KEY.to_string(), ts.child_path(split.tool_paths));
            // what the config assigns stays, even when the value matches the inherited one:
            // the collision check for secret grants reads these names
            let mut assigned: BTreeSet<String> =
                view.env_results().await?.env.keys().cloned().collect();
            assigned.extend(tool_assigned);
            let values = split
                .env
                .into_iter()
                .filter(|(k, v)| {
                    k != env::PATH_KEY.as_str()
                        && (assigned.contains(k) || base.env.get(k) != Some(v))
                })
                .collect();
            return Ok(Some(SourceConfigEnv {
                base: Some(base.env),
                values,
                unset: split.env_remove,
                paths: split.user_paths,
                skipped_scripts,
            }));
        }
        let results = if skip_scripts {
            self.resolve_env_directives(config, &tera_ctx, &env, entries)
                .await?
        } else {
            self.hierarchy_env_results(config, config_path, &tera_ctx, &env, entries)
                .await?
        };
        let mut values: BTreeMap<String, String> = results
            .env
            .iter()
            .map(|(k, (v, _))| (k.clone(), v.clone()))
            .collect();
        // an `[env]` PATH that extends `{{env.PATH}}` extended the task's; the source keeps
        // every tool in reach
        if let (Some(task_path), Some(all_path)) = (task_path, all_path)
            && let Some(path) = values.get_mut(&*env::PATH_KEY)
        {
            *path = replace_path_entries(path, &task_path, &all_path);
        }
        // the source starts from the task's base env too, never the current project's; the
        // hierarchy's `_.path` entries go in front of it when the source env is built
        let path = base.path(ts, &[], &results.env_paths_append);
        base.env.insert(env::PATH_KEY.to_string(), path);
        Ok(Some(SourceConfigEnv {
            base: Some(base.env),
            values,
            unset: results.env_remove.clone(),
            paths: results.env_paths.clone(),
            skipped_scripts,
        }))
    }

    /// Resolve environment variables for a task using its config file context
    /// This is used for monorepo tasks to load env vars from subdirectory mise.toml files
    /// Returns (env, task_env, resolved_vars) where resolved_vars contains vars from the
    /// task's config hierarchy (for injecting into tera context during script rendering)
    pub(crate) async fn resolve_task_env_with_config(
        &self,
        config: &Arc<Config>,
        task: &Task,
        task_cf: Option<&Arc<dyn ConfigFile>>,
        ts: &Toolset,
    ) -> Result<EnvResolutionResult> {
        // Load task config files for monorepo and `mise_env` tasks (reused for both vars and
        // env resolution)
        let task_config_files = self.task_config_files(config, task, task_cf).await?;
        let view = Self::selected_view(config, task).await?;

        let left_out = Box::pin(Self::left_out_view(config, task)).await?;
        let env_config = match task_config_files {
            Some(_) => config.clone(),
            None => Self::env_config(config, task).await?,
        };
        // A redirected config was resolved just now, for this task.
        let is_current = Arc::ptr_eq(config, &env_config);
        let config = &env_config;

        // Early return if no special context needed
        // Check using task_cf entries for compatibility with existing logic
        if task.mise_env().is_none()
            && task_config_files.is_none()
            && let Some(task_cf) = task_cf
        {
            let entries = task_cf.env_entries()?;
            if self.should_use_standard_env_resolution(task, task_cf, config, &entries) {
                let (env, task_env, env_remove, keys) = task.render_env(config, ts).await?;
                return Ok((env, task_env, None, env_remove, keys));
            }
        }

        let config_path = canonicalize_path(Self::config_path(task, task_cf));
        let hierarchy_dir = Box::pin(Self::files_dir(config, task, task_cf)).await?;
        let cache_key = (
            config_path.clone(),
            canonicalize_path(&hierarchy_dir),
            task_config_files.is_some(),
            task.mise_env().map(String::from),
            ts.flake.is_some(),
        );

        let resolve = || async {
            let config = &match task_config_files {
                None if is_current && view.is_none() => self.current_env.config(config).await?,
                _ => config.clone(),
            };
            self.resolve_config_and_task_env(
                config,
                task,
                task_cf,
                ts,
                TaskEnvSource {
                    files: task_config_files.as_ref(),
                    view: view.as_ref(),
                    left_out: left_out.as_deref(),
                    config_path: &config_path,
                    hierarchy_dir: &hierarchy_dir,
                },
            )
            .await
        };

        // Tasks without env directives or tools of their own share one env. Those that start
        // together wait for the first to resolve it. One that starts after a change does not
        // wait for a resolution that may have read the old values.
        if left_out.is_none()
            && task.env.0.is_empty()
            && task.inherited_env.0.is_empty()
            && task.overlay_env.is_empty()
            && task.tools.is_empty()
            && task.enable_tools.is_none()
        {
            let cell = {
                let changes = self.current_env.changes.load(Ordering::SeqCst);
                let mut cache = self
                    .env_resolution_cache
                    .write()
                    .expect("env_resolution_cache RwLock poisoned");
                let shared = cache.entry(cache_key).or_default();
                if shared.0 != changes && !shared.1.initialized() {
                    *shared = (changes, Default::default());
                }
                shared.1.clone()
            };
            if cell.initialized() {
                trace!(
                    "task {} using cached env resolution from {}",
                    task.name,
                    config_path.display()
                );
            }
            return Box::pin(cell.get_or_try_init(resolve)).await.cloned();
        }
        Box::pin(resolve()).await
    }

    /// The env of `task` from the config it was found to use, for
    /// [`Self::resolve_task_env_with_config`].
    async fn resolve_config_and_task_env(
        &self,
        config: &Arc<Config>,
        task: &Task,
        task_cf: Option<&Arc<dyn ConfigFile>>,
        ts: &Toolset,
        source: TaskEnvSource<'_>,
    ) -> Result<EnvResolutionResult> {
        let TaskEnvSource {
            files: task_config_files,
            view,
            left_out,
            config_path,
            hierarchy_dir,
        } = source;

        // A task of another project starts from the process env and its own toolset, not
        // from the current project's env: its own hierarchy's `[env]` is resolved below.
        // A `mise_env` task takes it all from its view instead, as `mise -E` would.
        let base = match task_config_files.filter(|_| view.is_none()) {
            Some(files) => {
                // the task's own wrappers, which the shims written for the current project
                // may not include
                crate::shims::ensure_command_wrapper_shims_for(files, ts)?;
                let task_dir = match task_cf {
                    Some(task_cf) if task.mise_env().is_none() => {
                        task_cf.get_path().parent().unwrap_or(task_cf.get_path())
                    }
                    _ => hierarchy_dir,
                };
                Some(ts.task_base_env(config, files, task_dir).await?)
            }
            None => None,
        };
        let FullEnv {
            mut env,
            mut env_remove,
            keys: mut mise_keys,
            mut redaction_exclusions,
        } = match (&base, view) {
            (Some(base), _) => FullEnv {
                env: base.env.clone(),
                env_remove: BTreeSet::new(),
                keys: base.keys.clone(),
                redaction_exclusions: BTreeSet::new(),
            },
            (None, Some(view)) => {
                if let Some(files) = task_config_files {
                    crate::shims::ensure_command_wrapper_shims_for(files, ts)?;
                }
                // scripts the view already ran are not run again
                ts.full_env_for_task(view).await?
            }
            // the config's `[env]` is in it, as in the env of any other command
            (None, None) => ts.full_env_for_task(config).await?,
        };
        // env directives run with the task's environments, as its command does
        if let Some(envs) = task.environments() {
            envs.insert_child_vars(&mut env);
        }
        let (tera_ctx, resolved_vars) = self
            .build_tera_context(task, task_cf, ts, config, task_config_files)
            .await?;

        let flake_leading: Vec<PathBuf> = ts
            .explicit_flake()
            .into_iter()
            .flat_map(|layer| layer.path())
            .collect();
        // The `[env]` of a task of another project comes from all the config files of its own
        // hierarchy. That of the current project, or of the view, is in `env` already:
        // resolving it once more on top of itself would run its commands again and apply a
        // value that extends its own variable twice.
        if let (Some(base), Some(files)) = (&base, task_config_files) {
            let entries = Self::hierarchy_env_entries(files, hierarchy_dir, left_out)?;
            let config_env_results = self
                .hierarchy_env_results(config, config_path, &tera_ctx, &env, entries)
                .await?;
            Self::apply_env_results_with_leading(
                &mut env,
                &mut env_remove,
                &config_env_results,
                &flake_leading,
            );
            let path = if config_env_results.env.contains_key(&*env::PATH_KEY) {
                // the hierarchy set PATH itself, usually around `{{ env.PATH }}`, which holds the
                // base path (wrappers, tool paths, then the inherited entries): keep it and put
                // the `position = "append"` entries where the base path puts them, after the
                // tool paths and ahead of the inherited entries
                let split = |p: &str| env::split_paths(p).collect::<Vec<_>>();
                let mut paths = split(env.get(&*env::PATH_KEY).map_or("", |p| p.as_str()));
                let append = &config_env_results.env_paths_append;
                let plain = split(&base.path(ts, &[], &[]));
                let with_append = split(&base.path(ts, &[], append));
                let at = (!plain.is_empty() && !append.is_empty())
                    .then(|| {
                        paths
                            .windows(plain.len())
                            .position(|w| w == plain.as_slice())
                    })
                    .flatten();
                match at {
                    Some(i) => {
                        paths.splice(i..i + plain.len(), with_append);
                    }
                    None => {
                        for p in append {
                            if !paths.contains(p) {
                                paths.push(p.clone());
                            }
                        }
                    }
                }
                env::join_paths(paths)?.to_string_lossy().to_string()
            } else {
                // the hierarchy's `_.path` entries around the tool paths, `position = "append"`
                // ones included
                base.path(
                    ts,
                    &config_env_results.env_paths,
                    &config_env_results.env_paths_append,
                )
            };
            env.insert(env::PATH_KEY.to_string(), path);
            mise_keys.extend(config_env_results.env.keys().cloned());

            // Register config-level redactions resolved through the task context
            if !config_env_results.redactions.is_empty() {
                config.add_redactions_excluding(
                    config_env_results.redactions.iter().cloned(),
                    &env,
                    &config_env_results.redaction_exclusions,
                );
            }
            redaction_exclusions = config_env_results.redaction_exclusions;
        }

        // An explicit flake shell is the top layer, over the hierarchy's env too, so the
        // task's templates read its values here, as they do for a task in this project.
        if let Some(layer) = ts.explicit_flake() {
            layer.apply_variables(&mut env, &mut env_remove)?;
        }

        // The task's own vars apply to its env, not to the config-level env above.
        // Its vars read `{{ env.X }}` from the env the config above resolved for the task's
        // own hierarchy, as they do when `run` is rendered.
        let mut task_tera_ctx = tera_ctx.clone();
        task_tera_ctx.insert("env", &env);
        task.insert_task_vars(config, &mut task_tera_ctx).await?;
        let task_env_directives = self.build_task_env_directives(task);
        let task_env_results = self
            .resolve_env_directives(config, &task_tera_ctx, &env, task_env_directives)
            .await?;

        let task_env = self.extract_task_env(&task_env_results);
        mise_keys.extend(task_env.iter().map(|(k, _)| k.clone()));
        let rendered_defaults = task_env_results.rendered_defaults.clone();
        Self::apply_env_results_with_leading(
            &mut env,
            &mut env_remove,
            &task_env_results,
            &flake_leading,
        );

        // Register task-specific redactions with the global redactor
        // Include both task-level redact=true keys and config-level redaction patterns
        // so that config-level `redactions = ["PATTERN"]` also covers task-specific env vars.
        // A monorepo task's env comes from its own hierarchy, so that hierarchy's patterns
        // apply too, not only the invocation's.
        let hierarchy_redact_keys = task_config_files
            .iter()
            .flat_map(|files| files.values())
            .flat_map(|cf| cf.redactions().0.iter().cloned());
        let task_redact_keys = config
            .redaction_keys()
            .into_iter()
            .chain(hierarchy_redact_keys)
            .chain(task_env_results.redactions.iter().cloned());
        for key in task_env_results
            .env
            .keys()
            .chain(&task_env_results.redactions)
        {
            crate::config::env_directive::remove_name(&mut redaction_exclusions, key);
        }
        redaction_exclusions.extend(task_env_results.redaction_exclusions.iter().cloned());
        config.add_redactions_excluding(task_redact_keys, &env, &redaction_exclusions);

        Ok((
            env,
            task_env,
            resolved_vars,
            env_remove,
            TaskEnvKeys {
                mise: mise_keys,
                rendered_defaults,
            },
        ))
    }

    /// Check if standard env resolution should be used instead of special context
    fn should_use_standard_env_resolution(
        &self,
        task: &Task,
        task_cf: &Arc<dyn ConfigFile>,
        config: &Arc<Config>,
        config_env_entries: &[EnvDirective],
    ) -> bool {
        if let (Some(task_config_root), Some(current_config_root)) =
            (task_cf.project_root(), config.project_root.as_ref())
            && task_config_root == *current_config_root
            && config_env_entries.is_empty()
        {
            trace!(
                "task {} config root matches current and no config env, using standard env resolution",
                task.name
            );
            return true;
        }
        false
    }

    /// The file a task's cached environment is keyed by.
    fn config_path<'a>(task: &'a Task, task_cf: Option<&'a Arc<dyn ConfigFile>>) -> &'a Path {
        task_cf.map_or(task.config_source.as_path(), |cf| cf.get_path())
    }

    /// Build tera context with config_root for monorepo tasks
    /// If task_config_files is provided, resolves vars from the task's config hierarchy
    /// and merges them into the tera context so env directives can reference {{ vars.X }}
    /// Returns (tera_context, resolved_vars) where resolved_vars is Some if task-specific
    /// vars were resolved (for passing to script rendering)
    async fn build_tera_context(
        &self,
        task: &Task,
        task_cf: Option<&Arc<dyn ConfigFile>>,
        ts: &Toolset,
        config: &Arc<Config>,
        task_config_files: Option<&IndexMap<PathBuf, Arc<dyn ConfigFile>>>,
    ) -> Result<(tera::Context, Option<IndexMap<String, String>>)> {
        // Without an env: resolving directives with it adds the one they start from.
        let mut tera_ctx = ts.tera_ctx_without_env(config);
        if let Some(root) = task_cf
            .and_then(|cf| cf.project_root())
            .or_else(|| task.config_root.clone())
        {
            tera_ctx.insert("config_root", &root.to_string_lossy());
        }
        let mut resolved_vars = None;
        if let Some(envs) = task.environments()
            && let Some(view) = Box::pin(Self::selected_view(config, task)).await?
        {
            envs.apply_to(&mut tera_ctx);
            tera_ctx.insert("vars", &view.vars);
            return Ok((tera_ctx, Some(view.vars.clone())));
        }
        // If we have task-specific config files, resolve vars from them
        if let Some(task_config_files) = task_config_files {
            let vars_entries: Vec<(EnvDirective, PathBuf)> = task_config_files
                .iter()
                .rev()
                .map(|(source, cf)| {
                    cf.vars_entries()
                        .map(|ee| ee.into_iter().map(|e| (e, source.clone())))
                })
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect();

            if !vars_entries.is_empty() {
                let vars_results = EnvResults::resolve(
                    config,
                    tera_ctx.clone(),
                    &env::PRISTINE_ENV,
                    vars_entries,
                    EnvResolveOptions {
                        vars: true,
                        tools: ToolsFilter::NonToolsOnly,
                        warn_on_missing_required: false,
                    },
                )
                .await?;
                // Merge task vars with existing global vars
                let mut vars: IndexMap<String, String> = config.vars.clone();
                for (k, (v, _)) in &vars_results.vars {
                    vars.insert(k.clone(), v.clone());
                }
                config.add_var_redactions_excluding(
                    vars_results.redactions.iter().cloned(),
                    &vars.clone().into_iter().collect(),
                    &vars_results.redaction_exclusions,
                );
                tera_ctx.insert("vars", &vars);
                resolved_vars = Some(vars);
            }
        }
        Ok((tera_ctx, resolved_vars))
    }

    /// Build env directives from task-specific env (including inherited env)
    ///
    /// Inherited env comes first (so the task's own env can override it), and overlay entries
    /// come last so a TOML `[tasks.<name>]` block's env overrides the file task's on key
    /// collision, using the overlay's own config path for path-based directives. Values
    /// that use `{{ secrets.X }}` are left out: the executor renders them just before spawn.
    fn build_task_env_directives(&self, task: &Task) -> Vec<(EnvDirective, PathBuf)> {
        task.render_env_directives()
    }

    /// Resolve env directives using EnvResults
    async fn resolve_env_directives(
        &self,
        config: &Arc<Config>,
        tera_ctx: &tera::Context,
        env: &BTreeMap<String, String>,
        directives: Vec<(EnvDirective, PathBuf)>,
    ) -> Result<EnvResults> {
        EnvResults::resolve(
            config,
            tera_ctx.clone(),
            env,
            directives,
            EnvResolveOptions {
                vars: false,
                tools: ToolsFilter::Both,
                warn_on_missing_required: false,
            },
        )
        .await
    }

    /// Extract task env from EnvResults (only task-specific directives)
    fn extract_task_env(&self, task_env_results: &EnvResults) -> Vec<(String, String)> {
        task_env_results
            .env
            .iter()
            .map(|(k, (v, _))| (k.clone(), v.clone()))
            .collect()
    }

    /// Apply EnvResults to an environment map
    /// Handles env vars, env_remove, and env_paths (PATH modifications)
    #[cfg(test)]
    fn apply_env_results(
        env: &mut BTreeMap<String, String>,
        env_remove: &mut BTreeSet<String>,
        results: &EnvResults,
    ) {
        Self::apply_env_results_with_leading(env, env_remove, results, &[]);
    }

    fn apply_env_results_with_leading(
        env: &mut BTreeMap<String, String>,
        env_remove: &mut BTreeSet<String>,
        results: &EnvResults,
        leading: &[PathBuf],
    ) {
        // Apply environment variables
        for (k, (v, _)) in &results.env {
            crate::config::env_directive::extend_env(env, [(k.clone(), v.clone())]);
            crate::config::env_directive::remove_name(env_remove, k);
        }

        // Remove explicitly unset variables
        crate::config::env_directive::remove_unset(env, &results.env_remove);
        env_remove.extend(results.env_remove.iter().cloned());
        crate::config::env_directive::add_caller_spellings(env, &results.caller_env_keys);

        // Apply path additions. `env` holds the PATH the toolset built, whose leading layer
        // and command wrappers stay ahead of the directories added here.
        if !results.env_paths.is_empty() {
            use crate::path_env::PathEnv;
            let mut path_env = PathEnv::from_child_path_with_leading(
                env::split_paths(&env.get(&*env::PATH_KEY).cloned().unwrap_or_default()),
                leading.iter().cloned(),
            );
            for path in &results.env_paths {
                path_env.add(path.clone());
            }
            env.insert(env::PATH_KEY.to_string(), path_env.to_string());
        }
    }

    /// Get access to the tool request set cache for collecting tools
    pub(crate) fn tool_request_set_cache(
        &self,
    ) -> &RwLock<IndexMap<PathBuf, Arc<crate::toolset::ToolRequestSet>>> {
        &self.tool_request_set_cache
    }
}

impl Default for TaskContextBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[tokio::test]
async fn hierarchy_env_cache_distinguishes_vars() {
    use crate::config::config_file::mise_toml::MiseToml;
    let config = Config::get().await.unwrap();
    let cf: Arc<dyn ConfigFile> =
        Arc::new(MiseToml::init(std::path::Path::new("/tmp/hier/mise.toml")));
    let builder = TaskContextBuilder::new();
    let entries = || {
        vec![(
            EnvDirective::Val("OUT".into(), "{{ vars.v }}".into(), Default::default()),
            PathBuf::from("/tmp/hier/mise.toml"),
        )]
    };
    let ctx_with = |v: &str| {
        let mut ctx = tera::Context::new();
        ctx.insert("vars", &BTreeMap::from([("v".to_string(), v.to_string())]));
        ctx
    };
    let env = BTreeMap::new();
    let mut seen = vec![];
    for v in ["one", "two"] {
        let res = builder
            .hierarchy_env_results(&config, cf.get_path(), &ctx_with(v), &env, entries())
            .await
            .unwrap();
        seen.push(res.env.get("OUT").map(|(v, _)| v.clone()));
    }
    assert_eq!(seen, [Some("one".to_string()), Some("two".to_string())]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_path_entries_matches_whole_entries() {
        let join = |p: &[&str]| std::env::join_paths(p).unwrap().into_string().unwrap();
        let from = join(&["/usr/bin"]);
        let to = join(&["/tools/bin", "/usr/bin"]);
        assert_eq!(
            replace_path_entries(&join(&["/sdk/usr/bin", "/usr/bin", "/m"]), &from, &to),
            join(&["/sdk/usr/bin", "/tools/bin", "/usr/bin", "/m"])
        );
        let other = join(&["/sdk/usr/bin"]);
        assert_eq!(replace_path_entries(&other, &from, &to), other);
    }

    #[test]
    fn test_task_context_builder_new() {
        let builder = TaskContextBuilder::new();
        assert!(builder.toolset_cache.read().unwrap().is_empty());
        assert!(builder.tool_request_set_cache.read().unwrap().is_empty());
        assert!(builder.env_resolution_cache.read().unwrap().is_empty());
    }

    #[test]
    fn test_apply_env_results_basic() {
        let mut env = BTreeMap::new();
        env.insert("EXISTING".to_string(), "value".to_string());

        let mut results = EnvResults::default();
        results.env.insert(
            "NEW_VAR".to_string(),
            ("new_value".to_string(), PathBuf::from("/test")),
        );

        TaskContextBuilder::apply_env_results(&mut env, &mut BTreeSet::new(), &results);

        assert_eq!(env.get("EXISTING"), Some(&"value".to_string()));
        assert_eq!(env.get("NEW_VAR"), Some(&"new_value".to_string()));
    }

    #[test]
    fn test_apply_env_results_removes_vars() {
        let mut env = BTreeMap::new();
        env.insert("TO_REMOVE".to_string(), "value".to_string());
        env.insert("TO_KEEP".to_string(), "value".to_string());

        let mut results = EnvResults::default();
        results.env_remove.insert("TO_REMOVE".to_string());

        let mut env_remove = BTreeSet::new();
        TaskContextBuilder::apply_env_results(&mut env, &mut env_remove, &results);

        assert_eq!(env.get("TO_REMOVE"), None);
        assert_eq!(env.get("TO_KEEP"), Some(&"value".to_string()));
        assert!(env_remove.contains("TO_REMOVE"));
    }

    #[test]
    fn test_apply_env_results_path_handling() {
        let mut env = BTreeMap::new();
        env.insert(env::PATH_KEY.to_string(), "/existing/path".to_string());

        let mut results = EnvResults::default();
        results
            .env_paths
            .push(PathBuf::from("/new/path").to_path_buf());

        TaskContextBuilder::apply_env_results(&mut env, &mut BTreeSet::new(), &results);

        let path = env.get(&*env::PATH_KEY).unwrap();
        assert!(path.contains("/new/path"));
    }

    #[test]
    fn test_extract_task_env() {
        let builder = TaskContextBuilder::new();
        let mut results = EnvResults::default();
        results.env.insert(
            "VAR1".to_string(),
            ("value1".to_string(), PathBuf::from("/test")),
        );
        results.env.insert(
            "VAR2".to_string(),
            ("value2".to_string(), PathBuf::from("/test")),
        );

        let task_env = builder.extract_task_env(&results);

        assert_eq!(task_env.len(), 2);
        assert!(task_env.contains(&("VAR1".to_string(), "value1".to_string())));
        assert!(task_env.contains(&("VAR2".to_string(), "value2".to_string())));
    }
}
