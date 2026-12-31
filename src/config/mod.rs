use dashmap::DashMap;
use indexmap::{IndexMap, IndexSet};
use itertools::Itertools;
use jdx_err::{Context, Result, bail, err};
use path_absolutize::Absolutize;
pub use settings::{CompilePurpose, Settings, SettingsExt};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::{Debug, Formatter};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::OnceCell;

use crate::args::{BackendArg, split_bracketed_opts};
use crate::backend::ABackend;
use crate::config::config_file::idiomatic_version::IdiomaticVersionFile;
use crate::config::config_file::min_version::MinVersionSpec;
use crate::config::config_file::mise_toml::MiseToml;
use crate::config::config_file::{ConfigFile, config_trust_root, trust_check};
use crate::config::env_directive::EnvResults;
use crate::config::tracking::Tracker;
use crate::file::display_path;
use crate::remote_source::RemoteSource;
use crate::shorthands::{Shorthands, get_shorthands};
use crate::task::Task;
use crate::tera::{BASE_CONTEXT, tera_accessed_files};
use crate::toolset::{
    ResolveOptions, ResolvedToolOptions, ToolOptions, ToolRequest, ToolRequestSet,
    ToolRequestSetBuilder, ToolSource, ToolVersionOptions, Toolset, install_state,
};
use crate::ui::style;
use crate::{backend, dirs, env, file, registry, timeout, version};

mod bootstrap;
pub(crate) mod command_wrapper;
pub mod config_file;
mod config_roots;
mod discovery;
pub mod doctor;
pub mod edit;
pub mod env_directive;
mod env_resolution;
mod filenames;
mod global_config;
pub mod miserc;
mod monorepo;
pub mod project;
pub(crate) mod provenance;
mod rebuild;
pub(crate) mod remote_include;
pub use remote_include::apply as apply_includes;
pub(crate) use remote_include::{
    is_readable_now as include_is_readable_now, skipped_files as skipped_include_files,
};
pub mod schema;
pub mod settings;
pub mod shared_upgrade_prs;
mod tasks;
mod tracked_configs;
pub mod tracked_needs;
pub mod tracking;
mod trust;
mod warnings;
mod windows_share;
mod write_target;

pub use bootstrap::DryRunChanges;
use bootstrap::{BootstrapConfigMap, load_bootstrap_config_maps};
pub(crate) use config_roots::sparse_checkout_skipped_files;
#[cfg(nix_store)]
pub(crate) use discovery::hidden_by_project;
pub(crate) use discovery::load_config_hierarchy;
use discovery::{RESET_HOOKS, load_config_glob, warn_on_dotted_conf_d_file};
pub use discovery::{
    clear_config_glob_cache, config_file_in_dir, config_files_in_dir,
    config_files_in_dir_for_any_env, config_paths_in_dir, config_paths_in_dir_with_filenames,
    environments_for_config_path, is_conf_d_folder_file, load_config_hierarchy_from_dir,
    load_config_paths, project_config_files, register_reset_hook,
};
pub(crate) use discovery::{
    config_dir_is_ignored, config_path_is_ignored, is_tool_versions_file, load_config_paths_from,
    project_glob, project_glob_in_dir, skip_workspace_glob_on_share, watch_glob_off_shares,
};
use env_resolution::load_vars;
pub(crate) use env_resolution::resolve_vars_from_config_files;
pub(crate) use filenames::enabled_version_filenames;
pub use filenames::{
    ALL_CONFIG_FILES, DEFAULT_CONFIG_FILENAMES, IGNORED_CONFIG_FILES, config_paths_in_load_order,
    has_own_config_filename, trust_config_filenames,
};
use filenames::{TOML_CONFIG_FILENAMES, discover_config_paths, idiomatic_version_file_disabled};
use global_config::{
    GLOBAL_CONFIG_FILES, OVERRIDE_CONFIG_FILES, SYSTEM_CONFIG_FILES, TASK_ENV_GLOBAL_CONFIG_FILES,
    TASK_ENV_SYSTEM_CONFIG_FILES, global_folder_fragment,
};
pub(crate) use global_config::{
    config_files_with_incoming, discovered_global_config, discovered_global_spelling,
    global_config_files, global_config_files_for_task, override_config_files, system_config_files,
};
pub use global_config::{
    is_global_config, is_global_config_by_name, is_global_config_for_any_env,
    is_global_config_write, is_override_config, is_project_link_to_global_config, is_system_config,
    safe_mode_ignores_bootstrap, write_reaches_global_config_through_link,
};
pub(crate) use monorepo::{ActingConfig, monorepo_lockfile_root_from_dir};
pub use monorepo::{
    BackendPreference, MonorepoUnion, SettleOptions, SharedPlace, monorepo_lockfile_dir,
    warn_other_backend_used,
};
use monorepo::{
    MONOREPO_LOCKFILE_DIRS, resolve_monorepo_config_at_root,
    warn_if_monorepo_lockfile_default_changes,
};
pub(crate) use rebuild::rebuild_links_and_shims;
pub use rebuild::{
    LockedProjects, generate_lockfiles_after_changes, leave_inactive_env_lockfile,
    leave_other_backends_lockfile, lock_command, rebuild_shims_and_runtime_symlinks,
    rebuild_shims_and_runtime_symlinks_after_removal, rebuild_shims_and_runtime_symlinks_for_scope,
    rebuild_shims_and_runtime_symlinks_targeting, saved_configs_elsewhere,
};
pub(crate) use tasks::TaskPackagesDiscovered;
pub use tasks::declared::is_declared_task_script;
pub use tasks::definitions::TASK_INPUT_GROUP_PREFIX;
pub(crate) use tasks::definitions::resolve_template_for_late_task;
pub use tasks::include_glob::is_glob_pattern;
pub(crate) use tasks::includes::{
    default_task_includes, local_global_task_packages, local_task_packages_for_dir,
    take_remote_task_include_artifacts, task_creation_dir_for_dir,
};
pub use tasks::includes::{
    is_task_path_excluded, skip_remote_task_includes, task_excludes_for_dir,
    task_includes_and_bounds_for_dir, task_includes_for_dir, use_cached_remote_task_includes,
};
pub use tasks::load_tasks_in_dir;
#[cfg(all(test, windows))]
pub(crate) use tasks::trust::clear_safe_mode_skipped_source;
pub(crate) use tasks::trust::{
    default_task_dirs_trusted_from, ensure_remote_task_source_pinned,
    global_task_include_dir_spellings, has_default_task_dir, holds_project_task_dir,
    is_global_task_include_path, path_is_spelled_among, resolve_in_safe_mode,
    runs_only_trusted_tasks, safe_mode_outside_project, trust_check_remote_task_file,
};
pub use tasks::trust::{
    run_only_trusted_tasks, safe_mode_skipped_source, skip_task_file_outside, task_is_trusted,
    untrusted_task_reached,
};
pub use tracked_configs::{
    ReadProblem, TrackedConfigFiles, warn_quiet_tracked_problems, with_quiet_tracked_config_errors,
};
pub(crate) use tracked_configs::{
    TrackedProjects, WorkspaceGraphCache, count_quiet_tracked_problem, forget_tracked_parses,
    report_tracked_config_error, report_tracked_problem, route_project_tool_aliases,
    task_tool_requests, templated_backends, tracked_problems_reported,
};
use trust::{
    SKIP_UNTRUSTED_CONFIGS, declined_trust_prompt, record_safe_mode_project_tools,
    record_skipped_untrusted, untrusted_reason,
};
pub(crate) use trust::{
    is_safe_mode_global_tool, is_safe_mode_global_tool_url, is_safe_mode_project_tool,
    record_safe_mode_global_tool_urls, record_safe_mode_global_tools, record_safe_mode_tool,
    safe_mode_withholds_credentials, skip_untrusted_path, takes_other_project_options,
};
pub use trust::{
    record_other_project_options, skip_untrusted_configs, skip_untrusted_configs_for_shim,
    skipped_untrusted_configs, skipped_untrusted_configs_with_reasons,
};
pub use warnings::warn_use_toml_disabled;
use warnings::{warn_if_auto_env_files_exist, warn_if_use_toml_loads_home_tool_versions};
pub(crate) use windows_share::{avoids_network_shares, desymlink_project_root};
pub use windows_share::{config_is_on_share, moved_to_share, skip_config_on_share};
pub use write_target::{
    ALL_TOML_CONFIG_FILES, ConfigPathOptions, GlobalWriteSection, global_config_path,
    global_section_write_path, global_shared_config_path, local_toml_config_path,
    override_config_path, resolve_target_config_path, system_config_path, top_toml_config,
};

use crate::env_diff::EnvMap;
use crate::hook_env::WatchFilePattern;
use crate::hooks::Hook;
use crate::plugins::PluginType;
use crate::watch_files::WatchFile;
use crate::wildcard::wildcard_match;
pub use command_wrapper::{
    CommandWrapper, CommandWrapperOptions, WrapperDaemonCondition, WrapperDaemons,
};
use mise_util::env::env_key_eq;

pub(crate) type AliasMap = IndexMap<String, Alias>;
pub type ConfigMap = IndexMap<PathBuf, Arc<dyn ConfigFile>>;

/// `warn!` for a problem with a tracked config or stub: see [`report_tracked_problem`].
macro_rules! tracked_warn {
    ($($arg:tt)*) => {
        $crate::config::report_tracked_problem(&format!($($arg)*))
    };
}
pub(crate) use tracked_warn;

/// Whether the config root of the config at `path` sets `tool_config.locked`,
/// looking the root up among `config_files`. Callers that load more configs
/// than [`Config`] does, such as the sibling configs of a monorepo lockfile,
/// pass that larger map.
pub fn tool_config_locked_in(config_files: &ConfigMap, path: &Path) -> bool {
    if is_override_config(path) {
        return false;
    }
    let Some(root) = config_files.get(path).map(|cf| cf.config_root()) else {
        return false;
    };
    tool_config_locked_at_root(config_files, is_global_config(path), &root)
}
/// [`tool_config_locked_in`] for a config that may not be saved yet, such as the
/// one `mise use` is about to create: the policy it will be under once saved.
pub(crate) fn tool_config_locked_once_saved(config_files: &ConfigMap, path: &Path) -> bool {
    if is_override_config(path) || config_files.contains_key(path) {
        return tool_config_locked_in(config_files, path);
    }
    // Discovery does not list a global config that does not exist yet.
    let is_global = is_global_config_write(path);
    let root = if is_global {
        // A folder fragment is its own root, spelled as discovery will find it.
        // `config_root` would cache a project root for an undiscovered file.
        let spelled = global_folder_fragment(path).unwrap_or_else(|| path.to_path_buf());
        match spelled.parent() {
            Some(folder) if is_conf_d_folder_file(&spelled) => folder.to_path_buf(),
            _ => env::MISE_GLOBAL_CONFIG_ROOT.to_path_buf(),
        }
    } else {
        config_file::config_root::config_root(path)
    };
    tool_config_locked_at_root(config_files, is_global, &root)
}
fn tool_config_locked_at_root(config_files: &ConfigMap, is_global: bool, root: &Path) -> bool {
    // The global config root defaults to $HOME, which can also be the
    // config_root of a local config stored directly in $HOME. Keep those
    // conceptual roots separate even when their path values coincide.
    config_files.values().any(|cf| {
        is_global_config(cf.get_path()) == is_global
            && cf.config_root() == root
            && cf.tool_config().locked
    })
}
pub(crate) type EnvWithSources = IndexMap<String, (String, PathBuf)>;

pub(crate) struct CachedTasks {
    visible: Arc<BTreeMap<String, Task>>,
    // An override changes the runnable task, but the original owner still
    // vouches for its own lock alongside other inherited tasks.
    shadowed_package_tasks: Vec<Task>,
}

impl CachedTasks {
    pub(crate) fn package_declarations(&self) -> impl Iterator<Item = &Task> {
        self.visible.values().chain(&self.shadowed_package_tasks)
    }
}

pub struct Config {
    pub config_files: ConfigMap,
    bootstrap_config_maps: Vec<BootstrapConfigMap>,
    /// Vars a bootstrap dry run leaves out of `tera_ctx` because resolving them
    /// needs something a dry run must not do, such as running `exec()`.
    bootstrap_dry_run_unresolved_vars: IndexSet<String>,
    pub project_root: Option<PathBuf>,
    /// The dotenv files of another directory, for a config that views it.
    /// `None` uses the current directory's.
    dir_view: Option<settings::DirView>,
    pub all_aliases: AliasMap,
    pub repo_urls: HashMap<String, String>,
    pub vars: IndexMap<String, String>,
    pub tera_ctx: tera::Context,
    /// Built on first use by [`Self::shorthands`]: most configs never read it.
    shorthands: std::sync::OnceLock<Shorthands>,
    /// The settings in effect at load, so a lazily built map matches them even
    /// if settings are rebuilt later.
    shorthands_settings: Arc<Settings>,
    pub shell_aliases: EnvWithSources,
    /// Files accessed by tera template functions (read_file, hash_file, etc.)
    /// during shell alias template rendering, used to watch for changes in hook-env.
    pub tera_files: Vec<PathBuf>,
    aliases: AliasMap,
    env: OnceCell<EnvResults>,
    env_with_sources: OnceCell<EnvWithSources>,
    hooks: OnceCell<Vec<(PathBuf, Option<PathBuf>, Hook)>>,
    tasks_cache: Arc<DashMap<crate::task::TaskLoadContext, Arc<CachedTasks>>>,
    /// Lenient graph shared across task-loading and strict inspection contexts.
    /// Provider errors remain on the graph so strict consumers can reject it.
    workspace_project_graph_cache:
        Mutex<Option<Arc<crate::task::workspace::WorkspaceProjectGraph>>>,
    daemons: once_cell::sync::OnceCell<crate::daemons::DaemonSet>,
    /// The directory `config_files` is the hierarchy of, when it is not the
    /// current one.
    daemons_dir: Option<PathBuf>,
    /// The directory of a [`Self::with_daemons_dir`] view of another than the current
    /// project, whose tool templates have yet to see it.
    unseen_dir: Option<PathBuf>,
    tool_request_set: OnceCell<ToolRequestSet>,
    toolset: OnceCell<Toolset>,
    vars_results: OnceCell<EnvResults>,
    /// The lockfile paths this config resolves to (which key the shared
    /// lockfile cache) plus the monorepo discovery behind them. Deriving them
    /// walks every config path and dedups the results, and backend-identity
    /// lookups ask for them hundreds of times per invocation, so derive once
    /// per config.
    lockfile_discovery: std::sync::OnceLock<Arc<crate::lockfile::LockfileDiscovery>>,
    /// [`Self::monorepo_lockfile_root`], derived once. Finding the monorepo
    /// config globs every `conf.d` directory, and lockfile lookups ask for
    /// the root once or more per tool.
    monorepo_lockfile_root: std::sync::OnceLock<Option<PathBuf>>,
}

pub use mise_config::alias::{Alias, AliasMetadata};

static _CONFIG: RwLock<Option<Arc<Config>>> = RwLock::new(None);
use mise_util::redactions::GLOBAL_REDACTOR as _REDACTOR;
use mise_util::redactions::secret_patterns;
/// Set when a `redact` entry from config or task env registered a non-empty value.
static CONFIG_REDACTIONS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// See `Config::add_secret_redactions`.
pub(crate) fn add_secret_redactions(values: impl IntoIterator<Item = String>) {
    let mut r = _REDACTOR.lock().unwrap();
    *r = r.with_additional(values);
}

/// Whether any configured (not secret-grant) redaction exists in this process.
pub(crate) fn has_config_redactions() -> bool {
    CONFIG_REDACTIONS.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn is_loaded() -> bool {
    _CONFIG.read().unwrap().is_some()
}

/// Whether mise loads `path` when run from its own config root.
async fn loads_from_own_root(path: &Path) -> Result<bool> {
    let path = path.absolutize()?;
    let root = config_file::config_root::config_root(&path);
    let (paths, _) = load_config_hierarchy_from_dir(&root).await?;
    Ok(paths
        .iter()
        .any(|loaded| crate::lockfile::same_file_path(loaded, &path)))
}

impl Config {
    /// [`Self::invocation_locked_for`] for a request, which may borrow the
    /// lockfile of another source, as a tool named on the command line does.
    pub fn invocation_locked_for_request(
        &self,
        request: &ToolRequest,
        invocation_locked: bool,
    ) -> bool {
        // No lockfile holds these, so requiring an entry could never succeed.
        let owner = request.lockfile_owner_source();
        if !Settings::get().lockfile_idiomatic_version_files
            && (owner.is_idiomatic_version_file()
                || owner.path().is_none()
                    && crate::lockfile::tools_pinned_by_version_files(self)
                        .contains(&request.ba().short))
        {
            return false;
        }
        self.invocation_locked_for(request.source(), invocation_locked)
    }

    /// Whether invocation-wide locked mode applies to a tool's config scope.
    /// Sources outside configuration files remain locked because they have no
    /// scope that can be excluded.
    pub fn invocation_locked_for(&self, source: &ToolSource, invocation_locked: bool) -> bool {
        if !invocation_locked {
            return false;
        }
        let Some(path) = source.path() else {
            return true;
        };
        // A tool the global override file declares is the user's own choice and shadows
        // whatever the project locked, so invocation-wide locking does not apply to it.
        // Every other tool is still enforced.
        if is_override_config(path) {
            return false;
        }
        let scope = match provenance::ConfigProvenance::from_path(path).scope() {
            provenance::ConfigFileScope::System => "system",
            provenance::ConfigFileScope::User => "global",
            provenance::ConfigFileScope::Project => "project",
        };
        Settings::get().locked_scopes.contains(scope)
    }

    /// Whether the config root that owns this tool request opted it into strict
    /// lockfile enforcement. Non-config sources remain governed only by the
    /// invocation-wide `locked` setting/flag.
    pub(crate) fn tool_config_locked(&self, source: &ToolSource) -> bool {
        let (ToolSource::MiseToml(path) | ToolSource::MiseTomlDaemon(path)) = source else {
            return false;
        };
        tool_config_locked_in(&self.config_files, path)
    }

    pub async fn get() -> Result<Arc<Self>> {
        if let Some(config) = &*_CONFIG.read().unwrap() {
            return Ok(config.clone());
        }
        measure!("load config", { Self::load().await })
    }
    pub(crate) fn maybe_get() -> Option<Arc<Self>> {
        _CONFIG.read().unwrap().as_ref().cloned()
    }
    pub(crate) fn get_() -> Arc<Self> {
        (*_CONFIG.read().unwrap()).clone().unwrap()
    }
    pub async fn reset() -> Result<Arc<Self>> {
        backend::reset().await?;
        timeout::run_with_timeout_async(
            async || {
                _CONFIG.write().unwrap().take();
                *GLOBAL_CONFIG_FILES.lock().unwrap() = None;
                *OVERRIDE_CONFIG_FILES.lock().unwrap() = None;
                *SYSTEM_CONFIG_FILES.lock().unwrap() = None;
                TASK_ENV_GLOBAL_CONFIG_FILES.lock().unwrap().clear();
                TASK_ENV_SYSTEM_CONFIG_FILES.lock().unwrap().clear();
                // Global-config membership follows symlinks, which may have
                // been retargeted since the last load.
                file::clear_desymlink_cache();
                config_file::clear_ignore_walks();
                clear_config_glob_cache();
                crate::lockfile::invalidate_caches();
                MONOREPO_LOCKFILE_DIRS.lock().unwrap().clear();
                crate::task::reset();
                for hook in RESET_HOOKS
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .iter()
                {
                    hook();
                }
                Ok(())
            },
            Duration::from_secs(5),
        )
        .await?;
        Settings::reload()?;
        Config::load().await
    }

    /// [`Self::with_config_files`] for a [`MonorepoUnion`], whose `[plugins]`
    /// precedence cannot be read from the order of its config files.
    pub fn with_monorepo_config_files(
        &self,
        config_files: ConfigMap,
        repo_urls: HashMap<String, String>,
    ) -> Arc<Self> {
        let mut config = self.with_config_files(config_files);
        Arc::get_mut(&mut config)
            .expect("a new config is not shared")
            .repo_urls = repo_urls;
        config
    }

    pub fn with_config_files(&self, config_files: ConfigMap) -> Arc<Self> {
        let project_root = get_project_root(&config_files).or_else(|| self.project_root.clone());
        let repo_urls = load_plugins(&config_files).unwrap_or_else(|_| self.repo_urls.clone());
        Arc::new(Self {
            tera_ctx: self.tera_ctx.clone(),
            config_files,
            bootstrap_config_maps: self.bootstrap_config_maps.clone(),
            bootstrap_dry_run_unresolved_vars: self.bootstrap_dry_run_unresolved_vars.clone(),
            env: OnceCell::new(),
            env_with_sources: OnceCell::new(),
            shorthands: self.shorthands.clone(),
            shorthands_settings: self.shorthands_settings.clone(),
            hooks: OnceCell::new(),
            tasks_cache: Arc::new(DashMap::new()),
            workspace_project_graph_cache: Mutex::new(None),
            daemons: Default::default(),
            daemons_dir: self.daemons_dir.clone(),
            unseen_dir: None,
            tool_request_set: OnceCell::new(),
            toolset: OnceCell::new(),
            all_aliases: self.all_aliases.clone(),
            aliases: self.aliases.clone(),
            project_root,
            repo_urls,
            shell_aliases: self.shell_aliases.clone(),
            dir_view: self.dir_view.clone(),
            tera_files: self.tera_files.clone(),
            vars: self.vars.clone(),
            vars_results: OnceCell::new(),
            lockfile_discovery: Default::default(),
            monorepo_lockfile_root: Default::default(),
        })
    }

    /// Lockfile paths and monorepo discovery this config resolves to, derived
    /// once. See [`Self::lockfile_discovery`]'s field docs.
    pub(crate) fn lockfile_discovery(
        &self,
        derive: impl FnOnce() -> crate::lockfile::LockfileDiscovery,
    ) -> Arc<crate::lockfile::LockfileDiscovery> {
        self.lockfile_discovery
            .get_or_init(|| Arc::new(derive()))
            .clone()
    }

    pub fn with_tool_request_set(&self, tool_request_set: ToolRequestSet) -> Arc<Self> {
        let config = self.with_config_files(self.config_files.clone());
        config.tool_request_set.set(tool_request_set).unwrap();
        config
    }

    /// This config of another directory for a hook taken from its files: with its env resolved
    /// again, to see what an earlier hook changed, and without the tools whose entries do not
    /// render, which are not the hook's.
    pub(crate) async fn for_hook(&self) -> Result<Arc<Self>> {
        let config = self.with_config_files(self.config_files.clone());
        // Not from the env cache, as in `view_from`.
        match config.load_env(false).await {
            Ok(env) => {
                let _ = config.env.set(env);
            }
            // An earlier hook broke it, which must not fail the tool this hook is for.
            Err(err) => {
                debug!("keeping the env that resolved last: {err:#}");
                if let Some(env) = self.env.get() {
                    let _ = config.env.set(env.clone());
                }
            }
        }
        let requests = ToolRequestSetBuilder::new()
            .skipping_unrenderable()
            .build(&config)
            .await?;
        let _ = config.tool_request_set.set(requests);
        Ok(config)
    }

    /// This config with its `[env]` resolved again, for a task that starts after something
    /// that may have changed what the values read.
    pub(crate) async fn with_env_resolved_again(&self) -> Result<Arc<Self>> {
        let config = self.without_env();
        let env = config.load_env(false).await?;
        Ok(config.set_uncached_env(env))
    }

    /// This config with the `[env]` it has, for a caller that must not read the env cache.
    pub(crate) fn with_env_uncached(&self, env: &EnvResults) -> Arc<Self> {
        self.without_env().set_uncached_env(env.clone())
    }

    fn without_env(&self) -> Arc<Self> {
        let config = self.with_config_files(self.config_files.clone());
        // Only the env is new: the daemons keep the ports they have, and the tools are the ones
        // this run already resolved.
        if let Some(daemons) = self.daemons.get() {
            let _ = config.daemons.set(daemons.clone());
        }
        if let Some(vars) = self.vars_results.get() {
            let _ = config.vars_results.set(vars.clone());
        }
        if let Some(requests) = self.tool_request_set.get() {
            let _ = config.tool_request_set.set(requests.clone());
        }
        config
    }

    /// Neither from the env cache nor into it: its key does not say what a command reads.
    fn set_uncached_env(self: Arc<Self>, mut env: EnvResults) -> Arc<Self> {
        env.has_uncacheable = true;
        let _ = self.env.set(env);
        self
    }

    #[async_backtrace::framed]
    pub async fn load() -> Result<Arc<Self>> {
        backend::load_tools().await?;
        let (config_paths, idiomatic_files) = discover_config_paths().await;
        trace!("config_paths: {config_paths:?}");
        let config_files = measure!("config::load config_files", {
            load_all_config_files(&config_paths, &idiomatic_files).await?
        });

        let config = Self::load_from_config_files(config_files, false).await?;
        *_CONFIG.write().unwrap() = Some(config.clone());
        Ok(config)
    }

    pub(crate) async fn load_from_config_files(
        config_files: ConfigMap,
        global_only: bool,
    ) -> Result<Arc<Self>> {
        let mut config = Self {
            tera_ctx: BASE_CONTEXT.clone(),
            config_files,
            bootstrap_config_maps: vec![],
            bootstrap_dry_run_unresolved_vars: Default::default(),
            env: OnceCell::new(),
            env_with_sources: OnceCell::new(),
            shorthands: Default::default(),
            shorthands_settings: Settings::get(),
            hooks: OnceCell::new(),
            tasks_cache: Arc::new(DashMap::new()),
            workspace_project_graph_cache: Mutex::new(None),
            daemons: Default::default(),
            daemons_dir: None,
            unseen_dir: None,
            tool_request_set: OnceCell::new(),
            toolset: OnceCell::new(),
            all_aliases: Default::default(),
            dir_view: None,
            aliases: Default::default(),
            project_root: Default::default(),
            repo_urls: Default::default(),
            shell_aliases: Default::default(),
            tera_files: Default::default(),
            vars: Default::default(),
            vars_results: OnceCell::new(),
            lockfile_discovery: Default::default(),
            monorepo_lockfile_root: Default::default(),
        };
        let vars_config = Arc::new(Self {
            tera_ctx: config.tera_ctx.clone(),
            config_files: config.config_files.clone(),
            bootstrap_config_maps: vec![],
            bootstrap_dry_run_unresolved_vars: Default::default(),
            env: OnceCell::new(),
            env_with_sources: OnceCell::new(),
            shorthands: config.shorthands.clone(),
            shorthands_settings: config.shorthands_settings.clone(),
            hooks: OnceCell::new(),
            tasks_cache: Arc::new(DashMap::new()),
            workspace_project_graph_cache: Mutex::new(None),
            daemons: Default::default(),
            daemons_dir: None,
            unseen_dir: None,
            tool_request_set: OnceCell::new(),
            toolset: OnceCell::new(),
            all_aliases: config.all_aliases.clone(),
            dir_view: config.dir_view.clone(),
            aliases: config.aliases.clone(),
            project_root: config.project_root.clone(),
            repo_urls: config.repo_urls.clone(),
            shell_aliases: config.shell_aliases.clone(),
            tera_files: config.tera_files.clone(),
            vars: config.vars.clone(),
            vars_results: OnceCell::new(),
            lockfile_discovery: Default::default(),
            monorepo_lockfile_root: Default::default(),
        });
        let vars_results = measure!("config::load vars_results", {
            let results = load_vars(&vars_config).await?;
            config.vars_results.set(results.clone()).ok();
            results
        });
        let vars: IndexMap<String, String> = vars_results
            .vars
            .iter()
            .map(|(k, (v, _))| (k.clone(), v.clone()))
            .collect();
        config.tera_ctx.insert("vars", &vars);

        config.vars = vars;
        config.aliases = load_aliases(&config.config_files)?;
        config.shell_aliases = load_shell_aliases(&config.config_files)?;
        // With those that `[vars]` read. `EnvResults::watch_files` has those of `[env]`.
        config.tera_files = tera_accessed_files();
        config.project_root = get_project_root(&config.config_files);
        config.repo_urls = load_plugins(&config.config_files)?;
        measure!("config::load validate", {
            config.validate()?;
        });
        config.bootstrap_config_maps = load_bootstrap_config_maps(&config).await?;

        config.all_aliases = measure!("config::load all_aliases", { config.load_all_aliases() });

        measure!("config::load redactions", {
            config.add_var_redactions_excluding(
                config
                    .redaction_keys()
                    .into_iter()
                    .chain(vars_results.redactions.iter().cloned()),
                &config.vars.clone().into_iter().collect(),
                &vars_results.redaction_exclusions,
            );
        });

        if log::log_enabled!(log::Level::Trace) {
            trace!("config: {config:#?}");
        }
        // A log file at trace must not take the short form away from a terminal at debug.
        if env::term_log_level() < log::LevelFilter::Trace && log::log_enabled!(log::Level::Debug) {
            for p in config.config_files.keys() {
                debug!("config: {}", display_path(p));
            }
        }

        warn_if_use_toml_loads_home_tool_versions(&config);
        if !global_only {
            warn_if_auto_env_files_exist();
            warn_if_monorepo_lockfile_default_changes(&config);
        }

        time!("load done");

        measure!("config::load install_state", {
            for (plugin, url) in &config.repo_urls {
                let (plugin_type, plugin) = PluginType::from_plugin_entry(plugin, url);
                install_state::add_plugin(plugin, plugin_type).await?;
            }
        });

        measure!("config::load remove_aliased_tools", {
            config.remove_aliased_tools();
        });

        let config = Arc::new(config);
        config.env_results().await?;
        Ok(config)
    }

    /// Forget the loaded tools this config names another backend or plugin for,
    /// so that they are added again with that one.
    fn remove_aliased_tools(&self) {
        for short in self
            .all_aliases
            .iter()
            .filter(|(_, a)| a.backend.is_some())
            .map(|(s, _)| s)
            .chain(self.repo_urls.keys())
        {
            backend::remove(short);
        }
    }

    /// Build the config view that remains when `environments` are deselected.
    ///
    /// Comparing the desired state with and without an environment is what lets
    /// `mise bootstrap unapply` remove a module's resources without recording
    /// what an earlier run applied, and keeps a resource the base configuration
    /// or another selected environment still declares.
    pub(crate) fn without_environments(&self, environments: &[String]) -> Arc<Self> {
        let declared_by_environment = |path: &Path| {
            environments_for_config_path(path)
                .iter()
                .any(|environment| environments.iter().any(|name| name == environment))
        };
        let mut config_files = self.config_files.clone();
        config_files.retain(|path, _| !declared_by_environment(path));
        let mut config = self.with_config_files(config_files);
        let config_mut = Arc::get_mut(&mut config).expect("new config Arc is uniquely owned");
        for map in &mut config_mut.bootstrap_config_maps {
            map.config_files
                .retain(|path, _| !declared_by_environment(path));
        }
        config
    }
    pub fn daemons(&self) -> Result<&crate::daemons::DaemonSet> {
        self.daemons.get_or_try_init(|| {
            match self.daemons_dir.as_deref().or(dirs::CWD.as_deref()) {
                Some(dir) => crate::daemons::glue::load_for_dir(&self.config_files, dir),
                None => crate::daemons::glue::load(&self.config_files),
            }
        })
    }

    /// [`Self::with_config_files`] for the hierarchy of `dir`, which decides what
    /// [`Self::daemons`] inherits, with the `[vars]` that hierarchy declares: its `[env]`
    /// refers to those, not to the current directory's.
    pub(crate) async fn with_daemons_dir(&self, config_files: ConfigMap, dir: &Path) -> Arc<Self> {
        let elsewhere = self.unseen_dir.is_some() || self.project_root.as_deref() != Some(dir);
        let vars = async {
            let mut view = settings::DirView::resolve_from(dir)?;
            view.tolerate_missing_required = true;
            self.vars_of(dir, config_files.clone(), view).await
        }
        .await;
        let mut config = self.with_config_files(config_files);
        let own = Arc::get_mut(&mut config).expect("a new config is not shared");
        own.daemons_dir = Some(dir.to_path_buf());
        own.unseen_dir = elsewhere.then(|| dir.to_path_buf());
        match vars {
            Ok(results) => config.set_own_vars(results),
            // The current directory's vars stay, and whatever needs others says so.
            Err(err) => debug!("failed to resolve vars of {}: {err:#}", display_path(dir)),
        }
        config
    }

    /// Gives the tool templates of a [`Self::with_daemons_dir`] view the vars and env of
    /// its own directory. Call before asking it for its tools: this runs that
    /// hierarchy's env scripts, which reading its daemons must not.
    pub(crate) async fn prepare_tool_templates(&self) {
        let Some(dir) = &self.unseen_dir else {
            return;
        };
        if let Err(err) = self.seen_from(dir, self.config_files.clone(), true).await {
            debug!("failed to see from {}: {err:#}", display_path(dir));
        }
    }

    /// The `[vars]` of `config_files`, the hierarchy of `dir`, resolved without those of
    /// the current directory.
    async fn vars_of(
        &self,
        dir: &Path,
        config_files: ConfigMap,
        view: settings::DirView,
    ) -> Result<EnvResults> {
        let mut config = self.with_config_files(config_files);
        let own = Arc::get_mut(&mut config).expect("a new config is not shared");
        own.tera_ctx.remove("vars");
        own.vars.clear();
        if let Some(envs) = &view.environments {
            envs.apply_to(&mut own.tera_ctx);
        }
        own.dir_view = Some(view);
        own.daemons_dir = Some(dir.to_path_buf());
        load_vars(&config).await
    }

    /// Takes on the vars resolved by [`Self::vars_of`], keeping their redactions.
    fn set_own_vars(self: &mut Arc<Self>, results: EnvResults) {
        let redactions = results.redactions;
        let redaction_exclusions = results.redaction_exclusions;
        let vars: IndexMap<String, String> = results
            .vars
            .into_iter()
            .map(|(key, (value, _))| (key, value))
            .collect();
        let own = Arc::get_mut(self).expect("a new config is not shared");
        own.tera_ctx.insert("vars", &vars);
        own.vars = vars;
        // As when a config loads: what is redacted here stays out of output.
        self.add_var_redactions_excluding(
            self.redaction_keys().into_iter().chain(redactions),
            &self.vars.clone().into_iter().collect(),
            &redaction_exclusions,
        );
    }

    /// Config files of the projects this config references with `project =`.
    /// Their ports feed the exported environment, so editing one is an input
    /// even though none of this config's own files changed.
    pub fn referenced_config_paths(&self) -> Vec<PathBuf> {
        let Ok(set) = self.daemons() else {
            return vec![];
        };
        set.references
            .values()
            .flat_map(|r| r.inputs.iter().cloned())
            .collect()
    }

    /// pitchfork's own files that the hostnames of this config's daemons are
    /// read from. Exported URLs name those hosts, so they are inputs too.
    /// Only the ones that exist.
    pub fn daemon_label_paths(&self) -> Vec<PathBuf> {
        self.daemon_label_inputs()
            .into_iter()
            .map(|(dir, name)| dir.join(name))
            .filter(|path| path.exists())
            .collect()
    }

    /// The same inputs as patterns, which `hook-env` matches again at each
    /// prompt, so it also notices one that is created later.
    pub fn daemon_label_watches(&self) -> impl Iterator<Item = WatchFilePattern> {
        self.daemon_label_inputs()
            .into_iter()
            .map(|(dir, name)| WatchFilePattern {
                root: Some(dir),
                patterns: vec![name.to_string()],
            })
    }

    fn daemon_label_inputs(&self) -> Vec<(PathBuf, &'static str)> {
        let Ok(set) = self.daemons() else {
            return vec![];
        };
        set.daemons
            .values()
            .map(|daemon| daemon.root.as_path())
            .unique()
            .flat_map(crate::daemons::urls::label_inputs)
            .unique()
            .collect()
    }

    /// Use `set` as this config's daemons instead of loading them from its files.
    /// A configuration reloaded for one project root still sees a daemon name a
    /// nearer project has taken over, so a caller that already resolved ownership
    /// seeds the answer here, keeping tool requests and exported environment to
    /// the daemons that project will actually register. Seeding after the daemons
    /// have been read does nothing, which is why callers seed on a fresh config.
    pub fn seed_daemons(&self, set: crate::daemons::DaemonSet) {
        let _ = self.daemons.set(set);
    }

    pub async fn get_tool_request_set(self: &Arc<Self>) -> jdx_err::Result<&ToolRequestSet> {
        self.tool_request_set
            .get_or_try_init(async || ToolRequestSetBuilder::new().build(self).await)
            .await
    }

    pub async fn get_toolset(self: &Arc<Self>) -> Result<&Toolset> {
        self.get_toolset_with_opts(&ResolveOptions::default()).await
    }

    pub async fn get_toolset_with_opts(
        self: &Arc<Self>,
        opts: &ResolveOptions,
    ) -> Result<&Toolset> {
        let opts = opts.clone();
        self.toolset
            .get_or_try_init(|| async {
                let mut ts = Toolset::from(self.get_tool_request_set().await?.clone());
                ts.resolve_with_opts(self, &opts).await?;
                Ok(ts)
            })
            .await
    }

    /// The directory this config is seen from: `cwd` in its templates.
    pub(crate) fn cwd(&self) -> Option<&Path> {
        match &self.dir_view {
            Some(view) => view.cwd.as_deref(),
            None => dirs::CWD.as_deref(),
        }
    }

    /// The backend a `[tool_alias]` gives the tool `short`.
    pub fn aliased_backend(&self, short: &str) -> Option<&str> {
        self.all_aliases.get(short)?.backend.as_deref()
    }

    /// What a `[tool_alias]` says about the tool `short`, besides its backend and versions.
    pub fn alias_metadata(&self, short: &str) -> Option<&AliasMetadata> {
        self.all_aliases.get(short).map(|alias| &alias.metadata)
    }

    fn has_tool_alias(&self, short: &str) -> bool {
        self.all_aliases
            .get(short)
            .is_some_and(|alias| alias.backend.is_some())
            || self.repo_urls.contains_key(short)
    }

    pub(crate) async fn get_tool_opts_with_overrides(
        self: &Arc<Self>,
        backend_arg: &Arc<BackendArg>,
    ) -> Result<ToolOptions> {
        Ok(self
            .resolve_tool_opts_with_overrides(backend_arg)
            .await?
            .into_effective())
    }

    /// [`Self::get_tool_opts_with_overrides`] for one version: the config
    /// layer is the entry for that version rather than the tool's first entry,
    /// so a later entry of a multi-entry tool does not inherit options it
    /// leaves out.
    pub(crate) async fn get_tool_opts_for_request(
        self: &Arc<Self>,
        backend_arg: &Arc<BackendArg>,
        request: &ToolRequest,
    ) -> Result<ToolOptions> {
        Ok(self
            .resolve_tool_opts_for(backend_arg, Some(request))
            .await?
            .into_effective())
    }

    /// A tool's effective options for choosing among its installed versions,
    /// for paths that cannot await and have no request of their own. The first
    /// config entry is included once the tool request set has been built.
    pub(crate) fn installed_tool_opts(backend_arg: &BackendArg) -> ToolOptions {
        let config_opts = Self::maybe_get().and_then(|config| {
            let trs = config.tool_request_set.get()?;
            let requests = config.configured_requests(trs, backend_arg)?;
            requests.first().map(|request| request.options())
        });
        backend_arg
            .resolve_opts_with_config_and_request(config_opts, None)
            .into_effective()
    }

    pub(crate) async fn resolve_tool_opts_with_overrides(
        self: &Arc<Self>,
        backend_arg: &Arc<BackendArg>,
    ) -> Result<ResolvedToolOptions> {
        self.resolve_tool_opts_for(backend_arg, None).await
    }

    /// The config entries for a tool, following a tool alias to the entry
    /// stored under the name it stands for.
    fn configured_requests<'a>(
        &self,
        trs: &'a ToolRequestSet,
        backend_arg: &'a BackendArg,
    ) -> Option<&'a Vec<ToolRequest>> {
        // The entries of this config are not those of another project.
        if let Some(project) = backend_arg.project() {
            return project.requests(&backend_arg.short);
        }
        let find = |short: &str| {
            trs.iter()
                .find(|tr| tr.0.short == short)
                .map(|(_, requests, _)| requests)
        };
        find(&backend_arg.short).or_else(|| {
            if !self.has_tool_alias(&backend_arg.short) {
                return None;
            }
            find(&BackendArg::new(backend_arg.full(), None).short)
        })
    }

    async fn resolve_tool_opts_for(
        self: &Arc<Self>,
        backend_arg: &Arc<BackendArg>,
        request: Option<&ToolRequest>,
    ) -> Result<ResolvedToolOptions> {
        let trs = self.get_tool_request_set().await?;
        let config_opts = self
            .configured_requests(trs, backend_arg)
            .and_then(|requests| {
                request
                    .and_then(|request| {
                        crate::toolset::configured_options_for_runtime_request(requests, request)
                    })
                    .or_else(|| requests.first().map(|req| req.options()))
            });
        let alias_opts = self.get_backend_alias_opts(backend_arg);
        Ok(backend_arg.resolve_opts_with_layers(alias_opts, config_opts, None))
    }

    fn get_backend_alias_opts(&self, backend_arg: &BackendArg) -> Option<ToolVersionOptions> {
        if backend_arg.has_env_backend_override() {
            return None;
        }
        if backend_arg.project().is_some() {
            return backend_arg.backend_alias_opts();
        }
        let short = backend::unalias_backend(&backend_arg.short);
        let short = short.as_ref();
        self.all_aliases
            .get(short)
            .and_then(|alias| alias.backend.as_deref())
            .and_then(|backend| split_bracketed_opts(backend).map(|(_, opts)| opts))
            .map(crate::toolset::parse_tool_options)
    }

    pub(crate) fn get_configured_plugin_type(&self, plugin_name: &str) -> Option<PluginType> {
        PluginType::configured(&self.repo_urls, plugin_name)
    }

    /// The source a `[plugins]` entry names for `plugin_name`, if any.
    ///
    /// Unlike [`Self::get_repo_url`], this ignores registry shorthands, so it
    /// only returns a source the user configured explicitly.
    pub fn configured_plugin_url(&self, plugin_name: &str) -> Option<String> {
        let url = self.repo_urls.get(plugin_name).or_else(|| {
            self.repo_urls
                .iter()
                .find(|(key, _)| {
                    key.split_once(':')
                        .is_some_and(|(_, name)| name == plugin_name)
                })
                .map(|(_, url)| url)
        })?;
        Some(
            if Path::new(url).is_absolute() || url.starts_with("file://") {
                url.clone()
            } else {
                plugin_entry_to_url(url)
            },
        )
    }

    /// The asdf and vfox shorthands, built on first use.
    pub fn shorthands(&self) -> &Shorthands {
        self.shorthands
            .get_or_init(|| get_shorthands(&self.shorthands_settings))
    }

    pub fn get_repo_url(&self, plugin_name: &str) -> Option<String> {
        if let Some(url) = self.repo_urls.get(plugin_name)
            && (Path::new(url).is_absolute()
                || url.starts_with("file://")
                || url.starts_with("packslip:"))
        {
            return Some(url.clone());
        }

        let plugin_name = self
            .all_aliases
            .get(plugin_name)
            .and_then(|a| a.backend.clone())
            .or_else(|| self.repo_urls.get(plugin_name).cloned())
            .unwrap_or(plugin_name.to_string());
        let plugin_name = plugin_name.strip_prefix("asdf:").unwrap_or(&plugin_name);
        let plugin_name = plugin_name.strip_prefix("vfox:").unwrap_or(plugin_name);

        if let Some(url) = self
            .repo_urls
            .keys()
            .find(|k| k.ends_with(&format!(":{plugin_name}")))
            .and_then(|k| self.repo_urls.get(k))
        {
            return Some(
                if Path::new(url).is_absolute()
                    || url.starts_with("file://")
                    || url.starts_with("packslip:")
                {
                    url.clone()
                } else {
                    plugin_entry_to_url(url)
                },
            );
        }

        self.shorthands()
            .get(plugin_name)
            .map(|full| registry::full_to_url(&full[0]))
            .or_else(|| {
                if registry::url_like(plugin_name) || plugin_name.split('/').count() == 2 {
                    Some(plugin_entry_to_url(plugin_name))
                } else {
                    None
                }
            })
    }

    /// The config as seen from the directory of `path`, a config file that need
    /// not be loaded here. `None` when mise would not load `path` from there,
    /// such as `other.toml` or the config of an environment that is not active.
    pub async fn seen_from_config(&self, path: &Path) -> Result<Option<Arc<Self>>> {
        if !loads_from_own_root(path).await? {
            return Ok(None);
        }
        let root = config_file::config_root::config_root(&path.absolutize()?);
        self.seen_from_root(&root, None).await.map(Some)
    }

    /// The config as mise sees it from `root`, loading `extra` too when the
    /// hierarchy of `root` does not include it. Vars and env that do not resolve
    /// are left out. Fails when a TOML config there is not trusted, except in safe mode.
    pub(crate) async fn seen_from_root(
        &self,
        root: &Path,
        extra: Option<&Path>,
    ) -> Result<Arc<Self>> {
        // Cleanup and lockfiles matter more than a complete env: what does not
        // resolve is left out.
        self.load_seen_from_root(root, extra, true).await
    }

    /// [`Self::seen_from_root`] for a caller that uses what the vars and env render to, so it
    /// fails when they do not resolve, as loading the config in `root` does.
    pub async fn seen_from_root_strict(
        &self,
        root: &Path,
        extra: Option<&Path>,
    ) -> Result<Arc<Self>> {
        self.load_seen_from_root(root, extra, false).await
    }

    async fn load_seen_from_root(
        &self,
        root: &Path,
        extra: Option<&Path>,
        best_effort: bool,
    ) -> Result<Arc<Self>> {
        let files = files_seen_from_root(root, extra).await?;
        self.seen_from(root, files, best_effort).await
    }

    /// Whether the `[tool_alias]` that gives `short` its backend here also does in `root`, with
    /// `extra` as a file of its own. The same text means the same credentials: templates in an
    /// alias render with the env mise was started with, not with a project's `[env]` or `[vars]`.
    pub async fn shares_tool_alias(
        &self,
        short: &str,
        root: &Path,
        extra: Option<&Path>,
    ) -> Result<bool> {
        // the closest config first
        let alias_in = |files: &ConfigMap| {
            files
                .values()
                .find_map(|cf| cf.backend_aliases().shift_remove(short))
        };
        let files = files_seen_from_root(root, extra).await?;
        let alias = alias_in(&self.config_files);
        Ok(alias.is_some() && alias == alias_in(&files))
    }

    /// Whether this is another directory's config, not the current one's.
    pub fn is_seen_from_elsewhere(&self) -> bool {
        self.dir_view.is_some()
    }

    /// The `lockfile` setting of the directory this config is seen from.
    pub fn lockfile_setting(&self) -> Option<bool> {
        match &self.dir_view {
            Some(view) => view.lockfile,
            None => Settings::get().lockfile,
        }
    }

    /// The config of `config_files`, the hierarchy of `dir`, seen from there rather than
    /// from the current directory: its vars, env, dotenv files and aliases.
    /// With `best_effort`, vars or env that do not resolve are left out with a warning.
    pub(crate) async fn seen_from(
        &self,
        dir: &Path,
        config_files: ConfigMap,
        best_effort: bool,
    ) -> Result<Arc<Self>> {
        self.view_from(dir, config_files, best_effort, None, false)
            .await
    }

    /// The config of `dir` as each of its files leaves it: with that file and those below it,
    /// but not with what replaces their values. The one with only the lowest file comes first.
    /// `wanted` tells whether a file can matter to the caller. What `env_file` names is left
    /// out, and a required variable can be missing.
    pub async fn seen_by_each_file(
        &self,
        dir: &Path,
        mut wanted: impl FnMut(&Path, &dyn ConfigFile) -> Result<bool>,
    ) -> Result<Vec<(PathBuf, Arc<Self>)>> {
        let files = files_seen_from_root(dir, None).await?;
        let mut views = vec![];
        for (index, (path, file)) in files.iter().enumerate().rev() {
            if wanted(path, file.as_ref())? {
                let these = files.iter().skip(index);
                let these = these.map(|(path, file)| (path.clone(), file.clone()));
                let view = self.view_from(dir, these.collect(), false, None, true);
                views.push((path.clone(), view.await?));
            }
        }
        Ok(views)
    }

    /// The process env that templates and commands of this config start from: in a
    /// view with a task's `mise_env`, the one naming those environments.
    pub(crate) fn base_env(&self) -> crate::env_diff::EnvMap {
        match &self.dir_view {
            Some(view) => view.base_env(),
            None => crate::env::PRISTINE_ENV.clone(),
        }
    }

    /// The environments a task's `mise_env` selected for this view, `None` where
    /// the invocation's apply.
    pub(crate) fn environment_names(&self) -> Option<&[String]> {
        Some(&self.task_environments()?.names)
    }

    /// The environments of a `mise_env` task's view.
    pub(crate) fn task_environments(&self) -> Option<&env::TaskEnvironments> {
        self.dir_view.as_ref()?.environments.as_ref()
    }

    /// Whether `[env]` is off in the folder of this view, and the files that its `env_file`
    /// setting selects.
    #[cfg(nix_store)]
    pub(crate) fn dotenv_files(&self) -> (bool, Vec<PathBuf>) {
        let view = self.dir_view.clone();
        let view = view.unwrap_or_else(settings::DirView::current);
        (Settings::no_env() || view.no_env, view.files)
    }

    pub(crate) fn is_dir_view(&self) -> bool {
        self.dir_view.is_some()
    }

    /// [`Self::seen_from`] for a task's `mise_env`: `config_files` is the hierarchy of
    /// `dir` with `envs` selected, and what it renders and runs sees them.
    pub(crate) async fn seen_with_environments(
        &self,
        dir: &Path,
        config_files: ConfigMap,
        envs: &env::TaskEnvironments,
    ) -> Result<Arc<Self>> {
        self.view_from(dir, config_files, false, Some(envs), false)
            .await
    }

    async fn view_from(
        &self,
        dir: &Path,
        config_files: ConfigMap,
        best_effort: bool,
        envs: Option<&env::TaskEnvironments>,
        only_files: bool,
    ) -> Result<Arc<Self>> {
        let mut view = settings::DirView::resolve_from(dir)?;
        view.tolerate_missing_required = best_effort || only_files;
        if only_files {
            view.names.clear();
            view.files.clear();
        }
        view.environments = envs.cloned();
        let vars = match self.vars_of(dir, config_files.clone(), view.clone()).await {
            Ok(results) => results,
            Err(err) if best_effort => {
                warn!("failed to resolve vars of {}: {err:#}", display_path(dir));
                EnvResults::default()
            }
            Err(err) => return Err(err),
        };
        let mut config = self.with_config_files(config_files);
        config.set_own_vars(vars);
        // Before the aliases, which render as they load.
        for cf in config.config_files.values() {
            cf.set_template_view(dir, &config.vars, envs);
        }
        let own = Arc::get_mut(&mut config).expect("a new config is not shared");
        if let Some(envs) = envs {
            envs.apply_to(&mut own.tera_ctx);
        }
        own.aliases = load_aliases(&own.config_files)?;
        own.all_aliases = own.load_all_aliases();
        own.dir_view = Some(view);
        own.daemons_dir = Some(dir.to_path_buf());
        // Not from the env cache, whose key does not tell directories apart.
        match config.load_env(false).await {
            Ok(env) => {
                for cf in config.config_files.values() {
                    cf.set_template_env(&env);
                }
                // Kept, so that nothing asking this config again reruns its scripts.
                let _ = config.env.set(env);
            }
            Err(err) if best_effort => {
                warn!("failed to resolve env of {}: {err:#}", display_path(dir));
                // Nothing, rather than a later ask reading the cache.
                let _ = config.env.set(EnvResults::default());
            }
            Err(err) => return Err(err),
        }
        Ok(config)
    }

    /// Whether `v` asks for the latest release: `latest` itself, or an alias
    /// for it loaded with the config or listed in the registry. It does not ask
    /// the backend for aliases, so it cannot fail.
    pub fn asks_for_latest(&self, ba: &BackendArg, v: &str) -> bool {
        v == "latest"
            || self
                .all_aliases
                .get(&ba.short)
                .and_then(|aliases| aliases.versions.get(v))
                .map(String::as_str)
                .or_else(|| ba.registry_version_alias(v))
                == Some("latest")
    }

    /// An alias that needs no network: a configured, backend-provided or
    /// registry one.
    pub fn resolve_static_alias(&self, backend: &ABackend, v: &str) -> Result<Option<String>> {
        if let Some(plugin_aliases) = self.all_aliases.get(&backend.ba().short)
            && let Some(alias) = plugin_aliases.versions.get(v)
        {
            return Ok(Some(alias.clone()));
        }
        if let Some(alias) = backend.get_aliases()?.get(v) {
            return Ok(Some(alias.clone()));
        }
        Ok(backend.ba().registry_version_alias(v).map(String::from))
    }

    pub async fn resolve_alias(&self, backend: &ABackend, v: &str) -> Result<String> {
        if let Some(alias) = self.resolve_static_alias(backend, v)? {
            return Ok(alias);
        }
        if let Some(alias) = backend.resolve_dynamic_alias(v).await? {
            return Ok(alias);
        }
        Ok(v.to_string())
    }

    fn load_all_aliases(&self) -> AliasMap {
        let mut aliases: AliasMap = self.aliases.clone();
        let plugin_aliases: Vec<_> = backend::alias_backends()
            .into_iter()
            .map(|backend| {
                let aliases = backend.get_aliases().unwrap_or_else(|err| {
                    warn!("get_aliases: {err}");
                    BTreeMap::new()
                });
                (backend.ba().clone(), aliases)
            })
            .collect();
        for (ba, plugin_aliases) in plugin_aliases {
            for (from, to) in plugin_aliases {
                aliases
                    .entry(ba.short.to_string())
                    .or_default()
                    .versions
                    .insert(from, to);
            }
        }

        for (short, plugin_aliases) in &self.aliases {
            let alias = aliases.entry(short.clone()).or_default();
            if let Some(full) = &plugin_aliases.backend {
                alias.backend = Some(full.clone());
            }
            for (from, to) in &plugin_aliases.versions {
                alias.versions.insert(from.clone(), to.clone());
            }
        }

        aliases
    }

    pub fn global_config(&self) -> Result<MiseToml> {
        let settings_path = global_config_path();
        match settings_path.exists() {
            false => {
                trace!("settings does not exist {:?}", settings_path);
                Ok(MiseToml::init(&settings_path))
            }
            true => MiseToml::from_file(&settings_path)
                .wrap_err_with(|| err!("Error parsing {}", display_path(&settings_path))),
        }
    }

    fn validate(&self) -> jdx_err::Result<()> {
        self.validate_versions()?;
        Ok(())
    }

    fn validate_versions(&self) -> jdx_err::Result<()> {
        for cf in self.config_files.values() {
            if let Some(spec) = cf.min_version() {
                Self::enforce_min_version_spec(spec)?;
            }
        }
        Ok(())
    }

    pub(crate) fn enforce_min_version_spec(spec: &MinVersionSpec) -> jdx_err::Result<()> {
        let cur = &*version::V;
        if let Some(required) = spec.hard_violation(cur) {
            let min = style::eyellow(required);
            let cur = style::eyellow(cur);
            let msg = format!("mise version {min} is required, but you are using {cur}");
            bail!(crate::upgrade_hint::append_self_update_instructions(msg));
        } else if let Some(recommended) = spec.soft_violation(cur) {
            let min = style::eyellow(recommended);
            let cur = style::eyellow(cur);
            let msg = format!("mise version {min} is recommended, but you are using {cur}");
            warn!(
                "{}",
                crate::upgrade_hint::append_self_update_instructions(msg)
            );
        }
        Ok(())
    }

    pub(crate) async fn hooks(&self) -> Result<&Vec<(PathBuf, Option<PathBuf>, Hook)>> {
        self.hooks
            .get_or_try_init(|| async {
                self.config_files
                    .values()
                    .map(|cf| {
                        let project_root = cf.project_root();
                        let is_global = project_root.is_none();
                        let config_root = cf.config_root();
                        let mut hooks = cf.hooks()?;
                        if is_global {
                            for h in &mut hooks {
                                h.global = true;
                            }
                        }
                        Ok((config_root, project_root, hooks))
                    })
                    .map_ok(|(config_root, project_root, hooks)| {
                        hooks
                            .into_iter()
                            .map(|h| (config_root.clone(), project_root.clone(), h))
                            .collect::<Vec<_>>()
                    })
                    .flatten_ok()
                    .collect()
            })
            .await
    }

    pub(crate) fn watch_file_hooks(&self) -> Result<IndexSet<(PathBuf, WatchFile)>> {
        Ok(self
            .config_files
            .values()
            // Idiomatic watches invalidate the environment; they are not executable hooks.
            .filter(|cf| !matches!(cf.source(), ToolSource::IdiomaticVersionFile(_)))
            .map(|cf| Ok((cf.project_root(), cf.watch_files()?)))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter_map(|(root, watch_files)| root.map(|r| (r.to_path_buf(), watch_files)))
            .flat_map(|(root, watch_files)| {
                watch_files
                    .iter()
                    .map(|wf| (root.clone(), wf.clone()))
                    .collect::<Vec<_>>()
            })
            .collect())
    }

    pub async fn watch_files(self: &Arc<Self>) -> Result<BTreeSet<WatchFilePattern>> {
        let env_results = self.env_results().await?;
        Ok(self
            .config_files
            .iter()
            .map(|(p, cf)| {
                let mut watch_files: Vec<WatchFilePattern> = vec![p.as_path().into()];
                if let Some(parent) = p.parent() {
                    let lockfile = parent.join("mise.lock");

                    // Only watch lockfiles that currently exist to prevent missing optional
                    // mise.lock files from keeping hook-env from stabilizing. If one is created
                    // later, should_exit_early_fast() will notice the parent directory mtime
                    // change, force a slow-path run, and this watch set will then include the new
                    // lockfile on that recomputation.
                    if crate::lockfile::lockfile_exists(&lockfile) {
                        watch_files.push(lockfile.into());
                    }
                }
                watch_files.extend(cf.watch_files()?.iter().map(|wf| WatchFilePattern {
                    root: cf.project_root().map(|pr| pr.to_path_buf()),
                    patterns: wf.patterns.clone(),
                }));
                Ok(watch_files)
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .chain(env_results.env_files.iter().map(|p| p.as_path().into()))
            .chain(env_results.env_scripts.iter().map(|p| p.as_path().into()))
            .chain(env_results.watch_files.iter().map(|p| p.as_path().into()))
            .chain(
                Settings::get()
                    .env_files()
                    .iter()
                    .map(|p| p.as_path().into()),
            )
            .chain(self.tera_files.iter().map(|p| p.as_path().into()))
            .chain(
                self.referenced_config_paths()
                    .into_iter()
                    .map(WatchFilePattern::from),
            )
            .chain(self.daemon_label_watches())
            .collect())
    }

    pub fn redaction_keys(&self) -> Vec<String> {
        self.config_files
            .values()
            .flat_map(|cf| cf.redactions().0.iter())
            .cloned()
            .collect()
    }
    /// Register values that must never reach a log line.
    ///
    /// Every log record is redacted through this (see `src/logger.rs`), so a
    /// secret registered here is scrubbed from the terminal, `MISE_LOG_FILE`,
    /// and the command lines `CmdLineRunner` debug-logs, without each call site
    /// having to remember.
    ///
    /// Append-only for the same reason as `add_redactions_excluding`: removing a
    /// value could expose a different key that happens to share it.
    pub(crate) fn add_redactions(&self, values: impl IntoIterator<Item = String>) {
        let values: Vec<String> = values
            .into_iter()
            .flat_map(|v| secret_patterns(&v))
            .collect();
        if values.iter().any(|v| !v.is_empty()) {
            CONFIG_REDACTIONS.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let mut r = _REDACTOR.lock().unwrap();
        *r = r.with_additional(values);
    }

    pub(crate) fn add_redactions_excluding(
        &self,
        redactions: impl IntoIterator<Item = String>,
        env: &EnvMap,
        exclusions: &BTreeSet<String>,
    ) {
        self.add_matching_redactions(redactions, env, exclusions, env_name_matches, env_key_eq);
    }

    /// [`Self::add_redactions_excluding`] for `[vars]`, whose names are exact on every platform.
    pub(crate) fn add_var_redactions_excluding(
        &self,
        redactions: impl IntoIterator<Item = String>,
        vars: &EnvMap,
        exclusions: &BTreeSet<String>,
    ) {
        self.add_matching_redactions(redactions, vars, exclusions, wildcard_match, |a, b| a == b);
    }

    fn add_matching_redactions(
        &self,
        redactions: impl IntoIterator<Item = String>,
        env: &EnvMap,
        exclusions: &BTreeSet<String>,
        matches: fn(&str, &str) -> bool,
        same_name: fn(&str, &str) -> bool,
    ) {
        let mut r = _REDACTOR.lock().unwrap();
        // Redactions are intentionally append-only. An exclusion prevents this key from
        // contributing its value, but removing an already registered value could expose a
        // different secret key (or concurrent task) that uses the same value.
        let new_redactions: Vec<String> = redactions
            .into_iter()
            .flat_map(|pattern| {
                env.iter()
                    .filter(|(k, _)| {
                        !exclusions.iter().any(|name| same_name(name, k)) && matches(k, &pattern)
                    })
                    .flat_map(|(_, v)| secret_patterns(v))
                    .collect::<Vec<_>>()
            })
            .collect();
        if new_redactions.iter().any(|v| !v.is_empty()) {
            CONFIG_REDACTIONS.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        *r = r.with_additional(new_redactions);
    }

    /// Get the current redaction patterns.
    pub(crate) fn redactions(&self) -> Arc<IndexSet<String>> {
        _REDACTOR.lock().unwrap().patterns_arc()
    }

    /// Redact sensitive values from a string using Aho-Corasick for efficiency.
    pub fn redact(&self, input: &str) -> String {
        _REDACTOR.lock().unwrap().redact(input)
    }
}

/// Whether the redaction `pattern` selects the environment variable `name`. Like the names
/// themselves, a pattern ignores case on Windows.
pub fn env_name_matches(name: &str, pattern: &str) -> bool {
    if !cfg!(windows) || !pattern.contains(['*', '?']) {
        return wildcard_match(name, pattern) || env_key_eq(name, pattern);
    }
    // Windows compares names one character at a time, so `ß` is not `SS`.
    let fold = |text: &str| -> String {
        text.chars()
            .map(|c| {
                let mut upper = c.to_uppercase();
                match (upper.next(), upper.next()) {
                    (Some(upper), None) => upper,
                    _ => c,
                }
            })
            .collect()
    };
    wildcard_match(&fold(name), &fold(pattern))
}

fn configs_at_root<'a>(dir: &Path, config_files: &'a ConfigMap) -> Vec<&'a Arc<dyn ConfigFile>> {
    // Highest precedence config files are returned first.
    let mut configs: Vec<&'a Arc<dyn ConfigFile>> = DEFAULT_CONFIG_FILENAMES
        .iter()
        .rev()
        .flat_map(|f| {
            if is_glob_pattern(f) {
                // Handle glob patterns by matching against actual config file paths
                load_config_glob(dir, f)
                    .into_iter()
                    .rev()
                    .filter_map(|path| config_files.get(&path))
                    .collect::<Vec<_>>()
            } else {
                // Handle regular filenames
                config_files
                    .get(&dir.join(f))
                    .into_iter()
                    .collect::<Vec<_>>()
            }
        })
        .collect();
    // Remove duplicates while preserving order
    let mut seen = std::collections::HashSet::new();
    configs.retain(|cf| seen.insert(cf.get_path().to_path_buf()));
    configs
}

fn get_project_root(config_files: &ConfigMap) -> Option<PathBuf> {
    let project_root = config_files
        .values()
        .find_map(|cf| cf.project_root())
        .map(|pr| pr.to_path_buf());
    trace!("project_root: {project_root:?}");
    project_root
}

async fn load_all_config_files(
    config_filenames: &[PathBuf],
    idiomatic_filenames: &BTreeMap<String, Vec<String>>,
) -> Result<ConfigMap> {
    backend::load_tools().await?;
    let mut groups = config_filenames
        .iter()
        .unique()
        .filter(|path| !path.is_dir())
        .fold(
            IndexMap::<PathBuf, Vec<&PathBuf>>::new(),
            |mut groups, path| {
                groups
                    .entry(config_trust_root(path))
                    .or_default()
                    .push(path);
                groups
            },
        )
        .into_iter()
        .collect_vec();
    // Resolve trusted ancestor roots before parsing descendants so a stale
    // monorepo marker cannot authorize a child after an overlay disables it.
    groups.sort_by_key(|(root, _)| root.components().count());

    let mut parsed = HashMap::new();
    for (_, paths) in groups {
        let mut root_configs = ConfigMap::new();
        for f in paths {
            let cf = match parse_config_file(f, idiomatic_filenames, None).await {
                Ok(cfg) => cfg,
                // Declining the trust prompt records an ignore marker, which
                // makes the config skipped on every later load. Skip it for
                // the run that was asked too, rather than failing it.
                Err(err) if declined_trust_prompt(f, &err) => {
                    debug!(
                        "skipping config file ignored at the trust prompt: {}",
                        display_path(f)
                    );
                    continue;
                }
                Err(err)
                    if SKIP_UNTRUSTED_CONFIGS.load(Ordering::Relaxed)
                        && untrusted_reason(&err).is_some() =>
                {
                    debug!("skipping untrusted config file: {}", display_path(f));
                    if let Some(why) = untrusted_reason(&err) {
                        record_skipped_untrusted(f, why);
                    }
                    continue;
                }
                Err(err) => {
                    return Err(err.wrap_err(format!(
                        "error parsing config file: {}",
                        style::ebold(style::display_path_escaped(f))
                    )));
                }
            };
            if let Err(err) = Tracker::track(f) {
                warn!("tracking config: {err:#}");
            }
            parsed.insert(f.clone(), cf.clone());
            root_configs.insert(f.clone(), cf);
        }

        if let Some(project_root) = root_configs.values().find_map(|cf| cf.project_root()) {
            let enabled = resolve_monorepo_config_at_root(&project_root, &root_configs).is_some();
            if let Some(source) = root_configs.values().next()
                && let Err(err) = config_file::set_monorepo_root_marker(source.get_path(), enabled)
            {
                warn!("failed to synchronize monorepo root marker: {err:#}");
            }
        }
    }

    Ok(config_filenames
        .iter()
        .filter_map(|path| parsed.remove(path).map(|cf| (path.clone(), cf)))
        .collect())
}

/// Load config files from a list of paths (for monorepo task config contexts)
/// Accepts a pre-computed idiomatic filenames map to avoid redundant computation
/// when called after load_config_hierarchy_from_dir.
pub async fn load_config_files_from_paths(
    config_paths: &[PathBuf],
    idiomatic_filenames: &BTreeMap<String, Vec<String>>,
) -> Result<ConfigMap> {
    load_config_files_for(config_paths, idiomatic_filenames, None).await
}

/// [`load_config_files_from_paths`] for the config of `cwd`, `None` for the current directory.
async fn load_config_files_for(
    config_paths: &[PathBuf],
    idiomatic_filenames: &BTreeMap<String, Vec<String>>,
    cwd: Option<&Path>,
) -> Result<ConfigMap> {
    backend::load_tools().await?;
    let mut config_map = ConfigMap::default();

    for f in config_paths.iter().unique() {
        if f.is_dir() {
            continue;
        }
        let cf = match parse_config_file(f, idiomatic_filenames, cwd).await {
            Ok(cfg) => cfg,
            Err(err) => {
                return Err(err.wrap_err(format!(
                    "error parsing config file: {}",
                    style::ebold(style::display_path_escaped(f))
                )));
            }
        };

        config_map.insert(f.clone(), cf);
    }
    Ok(config_map)
}

async fn parse_config_file(
    f: &PathBuf,
    idiomatic_filenames: &BTreeMap<String, Vec<String>>,
    cwd: Option<&Path>,
) -> Result<Arc<dyn ConfigFile>> {
    warn_on_dotted_conf_d_file(f);
    let plugins = matching_idiomatic_tools(f, idiomatic_filenames);
    if plugins.is_empty() {
        remote_include::apply(config_file::parse(f).await?, cwd).await
    } else {
        trace!("idiomatic version file: {}", display_path(f));
        // `config_file::parse` does this for every other kind of config file.
        if Settings::try_get().is_ok_and(|settings| settings.paranoid.config()) {
            trust_check(f)?;
        }
        let tools = backend::list()
            .into_iter()
            .filter(|backend| plugins.contains(&backend.to_string()))
            .collect::<Vec<_>>();
        IdiomaticVersionFile::parse(f.into(), tools)
            .await
            .map(|f| Arc::new(f) as Arc<dyn ConfigFile>)
    }
}

fn matching_idiomatic_tools(
    path: &Path,
    idiomatic_filenames: &BTreeMap<String, Vec<String>>,
) -> Vec<String> {
    config_file::matching_idiomatic_filenames(path, idiomatic_filenames.keys().map(String::as_str))
        .into_iter()
        .flat_map(|filename| idiomatic_filenames.get(filename).into_iter().flatten())
        .unique()
        .cloned()
        .collect()
}

/// The config files that apply in `root`, a directory other than the current one, with `extra` as
/// the closest of them. Fails when a TOML config among them is not trusted.
async fn files_seen_from_root(root: &Path, extra: Option<&Path>) -> Result<ConfigMap> {
    let (mut paths, idiomatic_filenames) = load_config_hierarchy_from_dir(root).await?;
    let extra = extra.filter(|extra| {
        extra.is_file()
            && !paths
                .iter()
                .any(|path| crate::lockfile::same_file_path(path, extra))
    });
    if let Some(extra) = extra {
        paths.insert(0, extra.to_path_buf());
    }
    // Loading another project's files must not trust them on this command's behalf.
    let mut trusted = vec![];
    for path in paths {
        // Some configs, such as one that only lists tools, load without trust, and
        // safe mode loads all of them, as nothing in them runs.
        if Settings::safe_mode()
            || is_global_config(&path)
            || config_file::is_path_trusted(&path)
            || !config_file::config_requires_trust(&path)
        {
            trusted.push(path);
        } else if path.extension().is_some_and(|ext| ext == "toml") {
            bail!("{} is not trusted", display_path(&path));
        }
        // Other untrusted files only pick versions, so they can be left out.
    }
    load_config_files_for(&trusted, &idiomatic_filenames, Some(root)).await
}

fn load_aliases(config_files: &ConfigMap) -> Result<AliasMap> {
    let mut aliases: AliasMap = AliasMap::new();

    // In safe mode a project (non-global) config cannot alias a version to a
    // `path:`, for the same reason its `path:` tool versions are ignored (see
    // `ToolRequest::ignored_in_safe_mode`). The request an alias rewrites can
    // come from global config, so this is checked here rather than per request.
    let safe_mode = Settings::safe_mode();
    // Nor can a project alias a tool that global config declares: that would
    // redirect the operator's tool to a backend, options or versions the project
    // chose.
    let declared_tools = |global: bool| -> BTreeSet<String> {
        if !safe_mode {
            return BTreeSet::new();
        }
        // `tool_backends` reads the tool keys without rendering any version,
        // which could fail this early and drop every tool of the file.
        config_files
            .values()
            .filter(|cf| is_global_config(cf.get_path()) == global)
            .flat_map(|cf| match global {
                true => cf.tool_backends(),
                // A project request that safe mode ignores is not the project's choice of
                // the tool, so it does not make global config's tool a project one.
                false => cf.safe_mode_project_tool_backends(),
            })
            .collect()
    };
    let mut global_tools = declared_tools(true);
    let mut project_tools = declared_tools(false);
    let mut global_alias_tools = BTreeSet::new();
    // The URLs those global tool keys and backend aliases fetch: a tool whose
    // name global config declares is vouched for only at the URL it declares,
    // not at the one an older install or a project alias saved for the name.
    let login_url = |tool: &str| {
        let tool = crate::args::split_bracketed_opts(tool).map_or(tool, |(name, _)| name);
        crate::backend::url_logins::tool_key_login_url_without_credentials(tool)
    };
    let mut global_urls = global_tools
        .iter()
        .filter_map(|tool| login_url(tool))
        .collect::<BTreeSet<_>>();

    // Iterate in reverse order (global -> local) so the closest config wins.
    for config_file in config_files.values().rev() {
        let project = safe_mode && !is_global_config(config_file.get_path());
        let ignore_path_versions = project;
        for (plugin, plugin_aliases) in config_file.aliases()? {
            if project && global_tools.contains(&plugin) {
                debug!(
                    "ignoring tool alias {plugin} in {}: global config declares the tool and safe mode (MISE_SAFE=1) is on",
                    display_path(config_file.get_path())
                );
                continue;
            }
            if project {
                project_tools.insert(plugin.clone());
            } else if safe_mode && plugin_aliases.backend.is_some() {
                // Only an alias that maps the tool to a backend chose where it
                // is fetched from; one that only maps versions vouches for no
                // remote.
                global_alias_tools.insert(plugin.clone());
                global_urls.extend(plugin_aliases.backend.as_deref().and_then(login_url));
            }
            if safe_mode
                && let Some(backend) = &plugin_aliases.backend
                && let Some((_, opts)) = crate::args::split_bracketed_opts(backend)
            {
                crate::toolset::record_safe_mode_credential_hosts(
                    &crate::toolset::parse_tool_options(opts).opts,
                    project,
                );
            }
            let alias = aliases.entry(plugin).or_default();
            let farther = std::mem::replace(
                alias,
                Alias {
                    backend: plugin_aliases.backend,
                    metadata: plugin_aliases.metadata,
                    versions: Default::default(),
                },
            );
            alias.versions = farther.versions;
            alias.fill_backend(farther.backend, farther.metadata);
            for (from, to) in plugin_aliases.versions {
                if ignore_path_versions && config_file::is_path_version(&to) {
                    debug!(
                        "ignoring tool alias version {from} = {to} in {}: safe mode (MISE_SAFE=1)",
                        display_path(config_file.get_path())
                    );
                    continue;
                }
                alias.versions.insert(from, to);
            }
        }
    }
    trace!("load_aliases: {}", aliases.len());
    record_safe_mode_project_tools(project_tools);
    global_tools.extend(global_alias_tools);
    record_safe_mode_global_tools(global_tools);
    record_safe_mode_global_tool_urls(global_urls);

    Ok(aliases)
}

fn load_shell_aliases(config_files: &ConfigMap) -> Result<EnvWithSources> {
    let mut shell_aliases: EnvWithSources = EnvWithSources::new();

    // In safe mode, shell aliases from project (non-global) config are ignored.
    // They are emitted through `hook-env` into the interactive shell, so an
    // untrusted config could otherwise redefine commands (e.g. `ls`, `git`) —
    // a code-execution vector now that safe mode loads untrusted config without
    // a trust prompt. Global/system config is operator-owned and still applies.
    let safe_mode = Settings::safe_mode();

    // Iterate in reverse order (global -> local) so child directories override parent configs
    for config_file in config_files.values().rev() {
        let path = config_file.get_path().to_path_buf();
        if safe_mode && !is_global_config(&path) {
            continue;
        }
        for (name, cmd) in config_file.shell_aliases()? {
            shell_aliases.insert(name, (cmd, path.clone()));
        }
    }
    trace!("load_shell_aliases: {}", shell_aliases.len());

    Ok(shell_aliases)
}

/// Load command wrappers from global through project scope.
pub fn load_command_wrappers<'a>(
    config_files: &ConfigMap,
    tools: impl IntoIterator<Item = &'a crate::toolset::ToolRequest>,
) -> Result<IndexMap<String, CommandWrapper>> {
    let mut wrappers = IndexMap::new();
    let safe_mode = Settings::safe_mode();
    for config_file in config_files.values().rev() {
        if safe_mode && !is_global_config(config_file.get_path()) {
            continue;
        }
        for (name, wrapper) in config_file.command_wrappers()? {
            if wrapper.command().trim().is_empty() {
                bail!("command wrapper for {name:?} must have a non-blank command");
            }
            wrappers.insert(name, wrapper);
        }
    }
    command_wrapper::add_rust_wrapper(&mut wrappers, tools)?;
    Ok(wrappers)
}

/// The config file whose `[wrappers]` entry for `name` wins in [`load_command_wrappers`]: the
/// most local one, skipping project files in safe mode. `None` for a wrapper no file declares.
pub fn command_wrapper_source(config_files: &ConfigMap, name: &str) -> Result<Option<PathBuf>> {
    let safe_mode = Settings::safe_mode();
    for config_file in config_files.values() {
        if safe_mode && !is_global_config(config_file.get_path()) {
            continue;
        }
        if config_file.command_wrappers()?.contains_key(name) {
            return Ok(Some(config_file.get_path().to_path_buf()));
        }
    }
    Ok(None)
}

/// Adds the template variables of a value declared in the config file at `path`, as its other
/// values get them: `config_root` and `config_source`.
pub fn insert_config_file_template_vars(ctx: &mut tera::Context, path: &Path) {
    ctx.insert(
        "config_root",
        &config_file::config_root::config_root(path).to_string_lossy(),
    );
    ctx.insert(
        "config_source",
        &config_file::config_root::config_source(path),
    );
}

/// Expands a `[plugins]` value to a URL, keeping any `#ref` outside the
/// expansion so `owner/repo#v1` doesn't become `…/repo#v1.git`.
fn plugin_entry_to_url(entry: &str) -> String {
    // A `git::` source names its repository, subdirectory and ref itself. Read
    // as a shorthand it would become `https://github.com/:ssh://….git`, which
    // the drift check compares against the installed origin and `--force`
    // installs from.
    if RemoteSource::parse_git(entry).is_some() {
        return entry.to_string();
    }
    match entry.split_once('#') {
        Some((source, git_ref)) => format!("{}#{git_ref}", registry::full_to_url(source)),
        None => registry::full_to_url(entry),
    }
}

/// Adds `entries` to `plugins`, replacing any entry for the same plugin whether
/// or not either key has a type prefix.
fn overlay_plugins(plugins: &mut HashMap<String, String>, entries: HashMap<String, String>) {
    let names: HashSet<&str> = entries
        .keys()
        .map(|key| PluginType::plugin_entry_name(key))
        .collect();
    plugins.retain(|key, _| !names.contains(PluginType::plugin_entry_name(key)));
    plugins.extend(entries);
}

/// The `[plugins]` entries of every config file, keyed as written. The closest
/// config that names a plugin wins, whether or not either entry has a type
/// prefix.
fn load_plugins(config_files: &ConfigMap) -> Result<HashMap<String, String>> {
    let mut plugins: HashMap<String, String> = HashMap::new();
    // Iterate in reverse order (global -> local) so the closest config wins.
    for config_file in config_files.values().rev() {
        overlay_plugins(&mut plugins, config_file.plugins()?);
    }
    trace!("load_plugins: {}", plugins.len());
    Ok(plugins)
}

impl Debug for Config {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let config_files = self
            .config_files
            .iter()
            .map(|(p, _)| display_path(p))
            .collect::<Vec<_>>();
        let mut s = f.debug_struct("Config");
        s.field("Config Files", &config_files);
        // Note: tasks are now lazily loaded and cached, so we can't access them synchronously here
        // Try to get the default (current hierarchy) cache entry
        let default_ctx = crate::task::TaskLoadContext::default();
        if let Some(tasks) = self.tasks_cache.get(&default_ctx) {
            s.field(
                "Tasks",
                &tasks.visible.values().map(|t| t.to_string()).collect_vec(),
            );
        }
        if let Some(env) = self.env_maybe()
            && !env.is_empty()
        {
            s.field("Env", &env);
            // s.field("Env Sources", &self.env_sources);
        }
        if let Some(env_results) = self.env.get() {
            if !env_results.env_files.is_empty() {
                s.field("Path Dirs", &env_results.env_paths);
                s.field("Path Dirs (append)", &env_results.env_paths_append);
            }
            if !env_results.env_scripts.is_empty() {
                s.field("Scripts", &env_results.env_scripts);
            }
            if !env_results.env_files.is_empty() {
                s.field("Files", &env_results.env_files);
            }
        }
        if !self.aliases.is_empty() {
            s.field("Aliases", &self.aliases);
        }
        s.finish()
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests;
