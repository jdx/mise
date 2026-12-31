use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use jdx_err::{Result, ensure};

use crate::backend::backend_type::BackendType;
use crate::config::config_file::is_project_dir_trusted;
use crate::config::env_directive::venv::seen_venvs;
use crate::config::env_directive::{
    EnvResolveOptions, EnvResults, ToolsFilter, add_caller_spellings, extend_env, remove_name,
    remove_unset,
};
use crate::config::{Config, Settings, SettingsExt};
use crate::env::{PATH_KEY, WARN_ON_MISSING_REQUIRED_ENV};
use crate::env_diff::EnvMap;
use crate::install_context::InstallDependencyContext;
use crate::path_env::PathEnv;
use crate::toolset::env_cache::{CachedEnv, caller_values, compute_settings_hash, get_file_mtime};
use crate::toolset::tool_request::ToolRequest;
use crate::toolset::{Toolset, nixpkgs_env};
use crate::{dirs, env, file, github, parallel, uv};
use mise_util::env::env_key_eq;

/// Whether a tool could not say what it adds to the environment. The command goes on without it,
/// but the next one has to ask that tool again, so nothing is kept of this process's result.
static TOOL_ENV_FAILED: AtomicBool = AtomicBool::new(false);

pub(super) fn tool_env_failed() {
    TOOL_ENV_FAILED.store(true, Ordering::Relaxed);
}

/// PATH without the mise-managed install dirs that would sit ahead of the ones mise adds.
/// mise re-adds the current toolset's bin dirs below, so a stale `installs/<tool>/<ver>/bin`
/// left ahead of mise's shims (e.g. carried in from a frozen env snapshot) does not outrank
/// the version that `mise x`/`run`/`env` selects for the whole process tree. Mirrors the
/// hook-env reactivation filter from #10162. (#10345)
///
/// An install dir behind the shims, or on a PATH with none, already comes after every
/// directory mise adds, so it keeps its place. That is where a package manager installing a
/// tool puts the install's own `node_modules/.bin`, for the lifecycle scripts it runs: bun
/// appends it, and a shim or `mise x` in such a script must not take it away. (#16946)
fn pristine_path_without_install_dirs() -> Vec<PathBuf> {
    let install_dirs = crate::path_env::mise_install_dirs();
    let ahead = crate::path_env::entries_ahead_of_mise(&env::PATH);
    env::PATH
        .iter()
        .enumerate()
        .filter(|(i, p)| {
            *i >= ahead || !crate::path_env::is_mise_install_path(p.as_path(), &install_dirs)
        })
        .map(|(_, p)| p.clone())
        .collect()
}

/// Whether `path` is a `node_modules/.bin` of the package `cwd` is in: what a package
/// manager adds for the lifecycle scripts it runs while installing a tool. (#16946)
fn is_own_package_bin(path: &Path, cwd: &Path) -> bool {
    path.ends_with("node_modules/.bin")
        && path
            .ancestors()
            .nth(2)
            .is_some_and(|root| cwd.starts_with(root))
}

/// The part of `Toolset::env_with_path`'s PATH that does not depend on any tool:
/// the `_.path` entries and the inherited PATH. For looking up a command before
/// tools are installed, without running anything that may expect them.
pub(crate) async fn path_without_tools(config: &Arc<Config>) -> Result<String> {
    let mut path_env = PathEnv::from_iter(pristine_path_without_install_dirs());
    let mut added = config.path_dirs().await?.clone();
    added.extend(config.path_dirs_append().await?.clone());
    // An entry may hold several PATH components, which `add` splits.
    for part in added.iter().flat_map(std::env::split_paths) {
        path_env.add(part);
    }
    Ok(path_env.to_string())
}

impl Toolset {
    /// The inherited PATH the toolset's own entries go in front of. A project-only toolset
    /// takes every install dir out of it: one kept from a saved environment would still offer
    /// a tool the project does not declare.
    fn inherited_path(&self) -> Vec<PathBuf> {
        let mut path = pristine_path_without_install_dirs();
        if self.project_tools_only {
            let install_dirs = crate::path_env::mise_install_dirs();
            let cwd = env::current_dir().ok();
            path.retain(|p| {
                !crate::path_env::is_mise_install_path(p, &install_dirs)
                    || cwd.as_deref().is_some_and(|cwd| is_own_package_bin(p, cwd))
            });
        }
        path
    }

    /// A flake layer depends on a capture the env cache does not key on.
    fn env_cache_enabled(&self) -> bool {
        CachedEnv::is_enabled() && self.flake.is_none()
    }

    /// The cache key does not tell directories apart, so a view's env is never cached. Nor is
    /// one on top of an `[env]` that must not be, which no entry in the cache can be for.
    fn env_cache_enabled_for(&self, config: &Config) -> bool {
        self.env_cache_enabled()
            && !config.is_dir_view()
            && !config
                .env_results_cached()
                .is_some_and(|env| env.has_uncacheable)
    }

    /// PATH for an environment mise hands to a child process or prints (`mise x`,
    /// `mise run`, `mise env`): the pristine PATH with the given mise-managed paths
    /// ahead of it.
    ///
    /// The pristine PATH never contains a shim farm that PATH activation added on its
    /// own, and a shell without activation may not have one at all. A `lazy = true`
    /// tool relies on its bootstrap shim being found, so when the toolset declares one
    /// the farms follow the tool paths, mirroring the fallback boundary hook-env retains
    /// in the interactive shell. Installed tools still resolve to their real bin
    /// directories first. A farm already on the pristine PATH keeps its place: `PathEnv`
    /// already puts tool paths ahead of it, and a shared directory such as
    /// `~/.local/bin` must not be reordered.
    fn child_path_env(&self, paths: impl IntoIterator<Item = PathBuf>) -> PathEnv {
        let mut pristine = self.inherited_path();
        let mut shim_farms = Vec::new();
        let mut shim_boundary = None;
        let mut inserted_farms = Vec::new();
        if self.has_lazy_declarations() {
            shim_farms = crate::shims::shim_farm_dirs();
            for (index, path) in pristine.iter().enumerate() {
                if shim_farms.iter().any(|farm| {
                    file::paths_eq(
                        &file::canonicalize_or_self(path),
                        &file::canonicalize_or_self(farm),
                    )
                }) {
                    shim_boundary.get_or_insert(index);
                }
            }
            if let Some(boundary) = shim_boundary {
                // A farm the inherited PATH lacks is placed there by mise, so it is
                // managed even though it keeps the inherited entries' position.
                inserted_farms = shim_farms
                    .iter()
                    .filter(|farm| {
                        !pristine.iter().any(|path| {
                            file::paths_eq(
                                &file::canonicalize_or_self(path),
                                &file::canonicalize_or_self(farm),
                            )
                        })
                    })
                    .cloned()
                    .collect();
                pristine.retain(|path| {
                    !shim_farms.iter().any(|farm| {
                        file::paths_eq(
                            &file::canonicalize_or_self(path),
                            &file::canonicalize_or_self(farm),
                        )
                    })
                });
                pristine.splice(boundary..boundary, shim_farms.iter().cloned());
            }
        }
        let mut path_env = PathEnv::from_iter(pristine.iter().cloned());
        for farm in inserted_farms {
            path_env.mark_managed(farm);
        }
        // An explicit flake shell is the top layer: its entries lead, ahead
        // of the command wrappers and the inherited entries.
        for path in self
            .explicit_flake()
            .into_iter()
            .flat_map(|layer| layer.path())
        {
            path_env.add_leading(path);
        }
        for p in paths {
            // mise lists the wrapper directory as an entry of its own when the config has
            // wrappers. A project's commands run with this PATH, so the wrappers lead it.
            if p == *dirs::COMMAND_WRAPPERS {
                path_env.add_command_wrappers();
            } else {
                path_env.add(p);
            }
        }
        if shim_boundary.is_none() {
            for dir in shim_farms {
                path_env.add(dir);
            }
        }
        path_env
    }

    pub(crate) fn child_path(&self, paths: impl IntoIterator<Item = PathBuf>) -> String {
        self.child_path_env(paths).to_string()
    }

    /// The entries mise puts on PATH ahead of the inherited ones, in the order
    /// they take in the PATH `env_with_path` returns. A directory the inherited
    /// PATH already had, such as `~/.cargo/bin`, is included when mise moves it
    /// forward.
    pub async fn managed_path_entries(&self, config: &Arc<Config>) -> Result<Vec<PathBuf>> {
        // The cache-aware lookup `mise env` uses, so the two cannot disagree.
        let SplitEnv {
            user_paths,
            tool_paths,
            ..
        } = self.env_with_path_and_split(config).await?;
        Ok(self
            .child_path_env(user_paths.into_iter().chain(tool_paths))
            .managed_entries())
    }

    pub async fn full_env(&self, config: &Arc<Config>) -> Result<EnvMap> {
        Ok(self.full_env_with_removals(config).await?.0)
    }

    pub(crate) async fn full_env_with_removals(
        &self,
        config: &Arc<Config>,
    ) -> Result<(EnvMap, BTreeSet<String>)> {
        let FullEnv {
            mut env,
            mut env_remove,
            ..
        } = self.full_env_for_task(config).await?;
        self.nixpkgs_fallbacks(config)
            .decide(&mut env, &mut env_remove);
        Ok((env, env_remove))
    }

    /// Like `full_env_with_removals`, for a task, whose own env goes on top. So it is without
    /// `Self::nixpkgs_fallbacks`, and says which keys mise set and which it must not redact.
    pub(crate) async fn full_env_for_task(&self, config: &Arc<Config>) -> Result<FullEnv> {
        let SplitEnv {
            env: mise_env,
            env_remove,
            redaction_exclusions,
            caller_env_keys,
            ..
        } = self.child_split_before_certificates(config).await?;
        let keys = mise_env.keys().cloned().collect();
        let mut env = config.base_env();
        remove_unset(&mut env, &env_remove);
        extend_env(&mut env, mise_env);
        let config_env = config.env_results().await?;
        add_caller_spellings(
            &mut env,
            config_env.caller_env_keys.iter().chain(&caller_env_keys),
        );
        Ok(FullEnv {
            env,
            env_remove,
            keys,
            redaction_exclusions,
        })
    }

    /// The environment a task of another monorepo project starts from: the process env with
    /// this toolset's tool env and bin directories, the command wrappers `files` declare, and
    /// the uv venv of the current directory when `task_dir` is inside that uv project.
    /// Unlike `full_env_for_task`, nothing of the current project's config
    /// (`[env]`, `_.path`, unsets) is in it: the task's own config hierarchy is resolved over
    /// it, and `TaskBaseEnv::path` then puts that hierarchy's `_.path` entries around the
    /// tool paths.
    pub(crate) async fn task_base_env(
        &self,
        config: &Arc<Config>,
        files: &crate::config::ConfigMap,
        task_dir: &std::path::Path,
    ) -> Result<TaskBaseEnv> {
        let entries = self.env_from_tools(config).await;
        let tool_env = self.compose_tool_env(config, &entries)?;
        let mut tool_paths = Vec::new();
        let mut mise_env = EnvMap::new();
        // the uv project is found from the current directory; it is the task's too only when
        // the task's directory is inside it
        if let Some(venv) = uv::uv_venv(config, self).await?
            && let Some((uv_root, _)) = uv::uv_project(config)
            && task_dir.starts_with(&uv_root)
        {
            tool_paths.push(venv.venv_path.clone());
            extend_env(&mut mise_env, venv.env.clone());
        }
        let (added, below) = self.added_paths(config, &entries);
        tool_paths.extend(added);
        // as in `env()`, the venv's variables win over the tools'
        let venv_env = std::mem::replace(&mut mise_env, tool_env);
        extend_env(&mut mise_env, venv_env);
        self.prepend_packslip_manpaths(config, &mut mise_env)?;
        tool_paths.extend(self.list_paths_with(config, &below).await);
        let wrappers = !crate::config::load_command_wrappers(
            files,
            self.versions
                .values()
                .flat_map(|versions| &versions.requests),
        )?
        .is_empty();
        let mut base = TaskBaseEnv {
            env: EnvMap::new(),
            keys: BTreeSet::new(),
            wrappers,
            tool_paths,
        };
        mise_env.insert(PATH_KEY.to_string(), base.path(self, &[], &[]));
        github::oauth::inject_token_env(&mut mise_env);
        base.keys = mise_env.keys().cloned().collect();
        base.env = env::PRISTINE_ENV.clone().into_iter().collect::<EnvMap>();
        extend_env(&mut base.env, mise_env);
        Ok(base)
    }

    /// Like full_env but skips `tools=true` env directives (load_post_env).
    /// Used for preinstall hooks where tool-dependent env vars aren't available yet,
    /// and for dependency_env where resolving tools=true modules on a partial toolset
    /// would trigger spurious errors from modules expecting the full PATH.
    pub(crate) async fn full_env_without_tools(&self, config: &Arc<Config>) -> Result<EnvMap> {
        let mut env = env::PRISTINE_ENV.clone().into_iter().collect::<EnvMap>();
        remove_unset(&mut env, &config.env_results().await?.env_remove);
        extend_env(&mut env, self.env_with_path_without_tools(config).await?);
        let mut removed = config.env_results().await?.env_remove.clone();
        self.nixpkgs_fallbacks(config)
            .decide(&mut env, &mut removed);
        Ok(env)
    }
}

/// `existing` with the man roots of tools: `above` first, and `below` after the last entry of
/// the flake shell's own `MANPATH`, `ours`.
fn compose_manpath(
    (above, below): (Vec<PathBuf>, Vec<PathBuf>),
    existing: Option<&str>,
    ours: Option<&str>,
) -> Vec<PathBuf> {
    // An empty component asks `man` to retain its platform defaults.
    // Without it, merely activating one Packslip tool would hide the
    // operating system's own manual pages.
    let mut paths = existing.map_or_else(
        || vec![PathBuf::new()],
        |existing| std::env::split_paths(existing).collect(),
    );
    paths.retain(|path| !above.contains(path) && !below.contains(path));
    let ours: Vec<PathBuf> = ours
        .map(|ours| std::env::split_paths(ours).collect())
        .unwrap_or_default();
    let last = paths
        .iter()
        .rposition(|path| !path.as_os_str().is_empty() && ours.contains(path));
    let at = last.map_or(0, |last| last + 1);
    paths.splice(at..at, below);
    paths.splice(0..0, above);
    let mut seen = BTreeSet::new();
    paths.retain(|path| seen.insert(path.clone()));
    paths
}

/// Take what the activated shell that started this process set for its flake shell out of a
/// command's environment, where that no longer sets it: with `--no-flake`, or another shell. Only
/// the current shell's variables are undone, since the command inherits them.
fn leave_activated_flake(env: &mut EnvMap, env_remove: &mut BTreeSet<String>) {
    if crate::hook_env::PREV_SESSION.flake.is_none() {
        return;
    }
    let live: EnvMap = env::vars_safe().collect();
    restore_undone(
        // `Toolset::nixpkgs_fallbacks` decides about its own.
        env::__MISE_DIFF
            .new
            .keys()
            .filter(|key| !nixpkgs_env::inherited_from_mise(key)),
        (&live, &env::PRISTINE_ENV),
        env,
        env_remove,
    );
}

/// Set each of `keys` to its `pristine` value, or remove it, if it has another one in `live` and
/// `env` leaves it alone.
fn restore_undone<'a>(
    keys: impl Iterator<Item = &'a String>,
    (live, pristine): (&EnvMap, &EnvMap),
    env: &mut EnvMap,
    env_remove: &mut BTreeSet<String>,
) {
    for key in keys {
        if key.starts_with("__MISE_")
            || key == &*PATH_KEY
            || env.contains_key(key)
            || env_remove.contains(key)
            || live.get(key) == pristine.get(key)
        {
            continue;
        }
        match pristine.get(key) {
            Some(value) => {
                env.insert(key.clone(), value.clone());
            }
            None => {
                env_remove.insert(key.clone());
            }
        }
    }
}

/// What `Toolset::full_env_for_task` builds
pub(crate) struct FullEnv {
    /// the process env with the mise env over it
    pub(crate) env: EnvMap,
    /// the keys env directives unset
    pub(crate) env_remove: BTreeSet<String>,
    /// every key mise itself sets, whatever its value
    pub(crate) keys: BTreeSet<String>,
    /// the keys the config says not to redact
    pub(crate) redaction_exclusions: BTreeSet<String>,
}

/// What `Toolset::env_with_path_and_split` builds
pub struct SplitEnv {
    /// the mise env, with PATH
    pub env: EnvMap,
    /// the keys env directives unset
    pub env_remove: BTreeSet<String>,
    /// keys a `tools = true` directive leaves to the caller's value
    pub caller_env_keys: BTreeSet<String>,
    /// the keys the config says not to redact
    pub redaction_exclusions: BTreeSet<String>,
    /// `_.path` and other config-provided directories
    pub user_paths: Vec<PathBuf>,
    /// tool bin directories
    pub tool_paths: Vec<PathBuf>,
    /// files whose changes invalidate this env
    pub watch_files: Vec<PathBuf>,
    /// whether nothing in it is a decrypted or redacted value, or must be computed each time
    pub cacheable: bool,
}

/// What `Toolset::task_base_env` builds for a task of another monorepo project.
pub(crate) struct TaskBaseEnv {
    /// the process env with the toolset's env and PATH
    pub(crate) env: EnvMap,
    /// the keys mise set in `env`
    pub(crate) keys: BTreeSet<String>,
    /// the task's own config declares command wrappers
    wrappers: bool,
    /// the uv venv, `MISE_ADD_PATH` entries and tool bin directories, in PATH order
    tool_paths: Vec<PathBuf>,
}

impl TaskBaseEnv {
    /// The task's PATH, ordered as `Toolset::list_final_paths_split` orders the current
    /// project's: the command wrappers, then the hierarchy's `_.path` entries, the tool paths,
    /// its `position = "append"` entries, and the inherited PATH.
    pub(crate) fn path(&self, ts: &Toolset, paths: &[PathBuf], append: &[PathBuf]) -> String {
        let lead = self.wrappers.then(|| dirs::COMMAND_WRAPPERS.clone());
        ts.child_path(
            lead.into_iter()
                .chain(paths.iter().cloned())
                .chain(self.tool_paths.iter().cloned())
                .chain(append.iter().cloned()),
        )
    }
}

impl InstallDependencyContext {
    /// Build an install-hook base environment from this context's resolved
    /// dependency toolset and its already-validated paths. `tools = true`
    /// directives remain excluded because a partial install context cannot
    /// evaluate arbitrary modules.
    pub(crate) async fn base_env_for_install(&self, config: &Arc<Config>) -> Result<EnvMap> {
        let mut full_env = env::PRISTINE_ENV.clone().into_iter().collect::<EnvMap>();
        remove_unset(&mut full_env, &config.env_results().await?.env_remove);
        let (mut env, (add_paths, below)) = self.toolset.env(config).await?;
        let mut path_env = PathEnv::new();
        for path in &self.paths {
            path_env.add(path.clone());
        }
        for path in config.path_dirs().await?.clone() {
            path_env.add(path);
        }
        for path in add_paths.into_iter().chain(below) {
            path_env.add(path);
        }
        for path in config.path_dirs_append().await?.clone() {
            path_env.add(path);
        }
        for path in pristine_path_without_install_dirs() {
            path_env.add(path);
        }
        env.insert(PATH_KEY.to_string(), path_env.to_string());
        extend_env(&mut full_env, env);
        Ok(full_env)
    }
}

impl Toolset {
    /// Like env_with_path but skips `tools=true` env directives.
    /// Used during tool installation where tool-dependent env vars
    /// may reference tools that aren't installed yet, and in
    /// dependency_env to avoid triggering module hooks on a partial PATH.
    ///
    /// The command-wrapper directory is left out: a wrapper reroutes the commands a project
    /// runs, not the ones mise runs to install its tools. `[wrappers.cargo]` pointing at `mbx`
    /// would otherwise take over `cargo install` for a `cargo:` tool. (jdx/mr-boxington#919)
    pub(crate) async fn env_with_path_without_tools(&self, config: &Arc<Config>) -> Result<EnvMap> {
        let (mut env, (add_paths, below)) = self.env(config).await?;
        // The inherited PATH goes through `from_iter`, which keeps it behind the directories added
        // below; only the command-wrapper directory is dropped from every source.
        let mut path_env = PathEnv::from_iter(
            self.inherited_path()
                .into_iter()
                .filter(|p| !file::is_command_wrapper_dir(p)),
        );
        let mut added = config.path_dirs().await?.clone();
        added.extend(add_paths);
        added.extend(self.list_paths_with(config, &below).await);
        added.extend(config.path_dirs_append().await?.clone());
        // An entry may hold several PATH components, which `add` splits.
        for part in added.iter().flat_map(std::env::split_paths) {
            if !file::is_command_wrapper_dir(&part) {
                path_env.add(part);
            }
        }
        env.insert(PATH_KEY.to_string(), path_env.to_string());
        let mut removed = config.env_results().await?.env_remove.clone();
        self.nixpkgs_fallbacks(config)
            .decide(&mut env, &mut removed);
        Ok(env)
    }

    /// the full mise environment including all tool paths
    pub async fn env_with_path(&self, config: &Arc<Config>) -> Result<EnvMap> {
        Ok(self.env_with_path_and_removals(config).await?.0)
    }

    pub async fn env_with_path_and_removals(
        &self,
        config: &Arc<Config>,
    ) -> Result<(EnvMap, BTreeSet<String>)> {
        let (env, env_remove, _) = self.env_with_path_removals_and_paths(config).await?;
        Ok((env, env_remove))
    }

    /// Like `env_with_path_and_removals`, and also returns every directory mise put ahead of
    /// the inherited PATH (`_.path` entries, the uv venv, tool-added paths, tool bins), from the
    /// same environment build, so a caller can tell them from inherited ones without building
    /// the environment again.
    pub async fn env_with_path_removals_and_paths(
        &self,
        config: &Arc<Config>,
    ) -> Result<(EnvMap, BTreeSet<String>, Vec<PathBuf>)> {
        let (mut env, mut env_remove, paths) = self.env_before_certificates(config).await?;
        self.nixpkgs_fallbacks(config)
            .decide(&mut env, &mut env_remove);
        Ok((env, env_remove, paths))
    }

    /// `env_with_path_removals_and_paths` for a caller that adds more to the environment and
    /// then applies `Self::nixpkgs_fallbacks`.
    pub async fn env_before_certificates(
        &self,
        config: &Arc<Config>,
    ) -> Result<(EnvMap, BTreeSet<String>, Vec<PathBuf>)> {
        let split = self.child_split_before_certificates(config).await?;
        let paths = split.user_paths.into_iter().chain(split.tool_paths);
        Ok((split.env, split.env_remove, paths.collect()))
    }

    /// The environment of `env_with_path`, with what `env_with_path_and_split` says about it.
    pub async fn child_env_split(&self, config: &Arc<Config>) -> Result<SplitEnv> {
        let mut split = self.child_split_before_certificates(config).await?;
        self.nixpkgs_fallbacks(config)
            .decide(&mut split.env, &mut split.env_remove);
        Ok(split)
    }

    /// `split_before_certificates` for a child process: with the PATH of one, and without what
    /// an activated shell set for its flake shell.
    async fn child_split_before_certificates(&self, config: &Arc<Config>) -> Result<SplitEnv> {
        let mut split = self.split_before_certificates(config).await?;
        let paths = split.user_paths.iter().chain(&split.tool_paths).cloned();
        let path = self.child_path(paths);
        split.env.insert(PATH_KEY.to_string(), path);
        leave_activated_flake(&mut split.env, &mut split.env_remove);
        Ok(split)
    }

    /// Get environment with split paths (user_paths and tool_paths separate)
    /// This method uses the env cache when available and returns paths separately
    /// for proper handling in hook_env.
    pub async fn env_with_path_and_split(&self, config: &Arc<Config>) -> Result<SplitEnv> {
        let mut split = self.split_before_certificates(config).await?;
        self.nixpkgs_fallbacks(config)
            .decide(&mut split.env, &mut split.env_remove);
        // The user may choose something else while the shell is active.
        if cfg!(target_os = "macos") {
            let chosen_by = nixpkgs_env::chosen_by().map(String::from);
            split.caller_env_keys.extend(chosen_by);
        }
        Ok(split)
    }

    async fn split_before_certificates(&self, config: &Arc<Config>) -> Result<SplitEnv> {
        // Try to load from cache if enabled
        if self.env_cache_enabled_for(config)
            && let Some(cached) = self.try_load_env_cache_full(config).await?
        {
            trace!("env_cache: using cached environment with split paths");
            let mut env = cached.env;
            // Reconstruct PATH from cached paths
            let mut path_env = PathEnv::from_iter(self.inherited_path());
            for p in cached.user_paths.iter().chain(cached.tool_paths.iter()) {
                path_env.add(p.clone());
            }
            env.insert(PATH_KEY.to_string(), path_env.to_string());
            github::oauth::inject_token_env(&mut env);
            return Ok(SplitEnv {
                env,
                env_remove: cached.env_remove,
                caller_env_keys: cached.caller_env_keys,
                redaction_exclusions: cached.redaction_exclusions,
                user_paths: cached.user_paths,
                tool_paths: cached.tool_paths,
                watch_files: cached.watch_files,
                cacheable: true,
            });
        }

        Ok(Box::pin(self.env_split_with_tool_assignments(config))
            .await?
            .0)
    }

    /// `env_with_path_and_split` computed fresh, which can also name what the `tools = true`
    /// directives assigned, whatever the values. The env cache does not keep those names.
    pub(crate) async fn env_split_with_tool_assignments(
        &self,
        config: &Arc<Config>,
    ) -> Result<(SplitEnv, BTreeSet<String>)> {
        let (mut env, env_results) = self.final_env_before_certificates(config).await?;
        let (user_paths, tool_paths) = self
            .list_final_paths_split(config, env_results.clone())
            .await?;

        // Build PATH
        let mut path_env = PathEnv::from_iter(self.inherited_path());
        for p in user_paths.iter().chain(tool_paths.iter()) {
            path_env.add(p.clone());
        }
        env.insert(PATH_KEY.to_string(), path_env.to_string());

        let tool_failed = TOOL_ENV_FAILED.load(Ordering::Relaxed);
        // Save to cache if enabled and no uncacheable directives
        if self.env_cache_enabled_for(config) {
            if tool_failed {
                debug!("env_cache: not caching the environment: it lacks a tool that failed");
            } else if env_results.has_uncacheable {
                debug!(
                    "env_cache: not caching the environment: it has decrypted or redacted values \
                     (see env_cache_redacted) or a directive that is not cacheable"
                );
            } else if let Err(e) = self
                .save_env_cache_split(config, &env, &user_paths, &tool_paths, &env_results)
                .await
            {
                debug!("env_cache: failed to save: {}", e);
            }
        }

        // Inject GitHub OAuth token (if configured) after cache save so the
        // ephemeral token is never persisted to disk.
        github::oauth::inject_token_env(&mut env);

        let assigned = env_results.env.keys().cloned().collect();
        let split = SplitEnv {
            env,
            env_remove: env_results.env_remove,
            caller_env_keys: env_results.caller_env_keys,
            redaction_exclusions: env_results.redaction_exclusions,
            user_paths,
            tool_paths,
            // The files a `tools = true` directive loaded are listed nowhere else.
            watch_files: env_results
                .watch_files
                .into_iter()
                .chain(env_results.env_files)
                .chain(env_results.env_scripts)
                .collect(),
            cacheable: !env_results.has_uncacheable && !tool_failed,
        };
        Ok((split, assigned))
    }

    /// Try to load environment from cache (returns full CachedEnv)
    pub async fn try_load_env_cache_full(&self, config: &Arc<Config>) -> Result<Option<CachedEnv>> {
        config.env_results().await?;
        let cache_key = self.compute_env_cache_key(config)?;
        let cached = CachedEnv::load(&cache_key)?;
        if let Some(cached) = &cached {
            // A hit skips the directives that registered these, so mask them again. The values
            // left to the caller are not in the cached env.
            let mut values = cached.env.clone();
            for (name, value) in config.base_env() {
                // An assignment, in any spelling, replaces the caller's value.
                if cached
                    .caller_env_keys
                    .iter()
                    .any(|key| env_key_eq(key, &name))
                    && !cached.env.keys().any(|key| env_key_eq(key, &name))
                {
                    values.insert(name, value);
                }
            }
            config.add_redactions_excluding(
                config
                    .redaction_keys()
                    .into_iter()
                    .chain(cached.redactions.iter().cloned()),
                &values,
                &cached.redaction_exclusions,
            );
        }
        Ok(cached)
    }

    /// Save environment to cache with split paths
    async fn save_env_cache_split(
        &self,
        config: &Arc<Config>,
        env: &EnvMap,
        user_paths: &[PathBuf],
        tool_paths: &[PathBuf],
        env_results: &EnvResults,
    ) -> Result<()> {
        let cache_key = self.compute_env_cache_key(config)?;
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        // Collect all files to watch (config files + module watch_files + env_files)
        let mut watch_files: Vec<PathBuf> = config.config_files.keys().cloned().collect();
        watch_files.extend(env_results.watch_files.clone());
        watch_files.extend(env_results.env_files.clone());
        watch_files.extend(env_results.env_scripts.clone());

        // Add mise.lock files to watch_files
        for p in config.config_files.keys() {
            if let Some(parent) = p.parent() {
                let lockfile = parent.join("mise.lock");
                if crate::lockfile::lockfile_exists(&lockfile) {
                    watch_files.push(lockfile);
                }
            }
        }

        // Get mtimes for watch files
        let watch_file_mtimes: Vec<u64> = watch_files
            .iter()
            .map(|p| get_file_mtime(p).unwrap_or(0))
            .collect();

        // Remove PATH from env before caching (we store paths separately)
        let env_without_path: BTreeMap<String, String> = env
            .iter()
            .filter(|(k, _)| k.as_str() != PATH_KEY.as_str())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        // The non-tool env's caller keys count too: a `default` that yielded is not in
        // `env`, and has to render once the caller drops its value.
        let non_tool_results = config.env_results().await?;
        let caller_values = caller_values(
            env_without_path
                .keys()
                .chain(&env_results.caller_env_keys)
                .chain(&non_tool_results.caller_env_keys),
            &env::PRISTINE_ENV,
        );

        let cached = CachedEnv {
            env: env_without_path,
            env_remove: env_results.env_remove.clone(),
            user_paths: user_paths.to_vec(),
            tool_paths: tool_paths.to_vec(),
            redactions: env_results.redactions.clone(),
            redaction_exclusions: env_results.redaction_exclusions.clone(),
            caller_env_keys: env_results.caller_env_keys.clone(),
            caller_values,
            created_at: now,
            watch_files,
            watch_file_mtimes,
            venvs: seen_venvs(),
            mise_version: env!("CARGO_PKG_VERSION").to_string(),
            cache_key_debug: cache_key.clone(),
        };

        cached.save(&cache_key)
    }

    /// Compute the cache key for the current configuration
    fn compute_env_cache_key(&self, config: &Arc<Config>) -> Result<String> {
        // Collect config files with their mtimes
        // Included fragments are inputs too: editing one changes the env without
        // touching the file that includes it.
        let config_files: Vec<(PathBuf, u64)> = config
            .config_files
            .iter()
            .flat_map(|(p, cf)| std::iter::once(p.clone()).chain(cf.included_paths()))
            .chain(config.referenced_config_paths())
            .chain(config.daemon_label_paths())
            .map(|p| {
                let mtime = get_file_mtime(&p).unwrap_or(0);
                (p, mtime)
            })
            .collect();

        // Treat sibling mise.lock files as config inputs for cache invalidation
        // to ensure creation, deletion, and modification of lock files forces
        // a fresh env/watch_files computation.
        let config_lockfiles: Vec<(PathBuf, u64)> = config
            .config_files
            .keys()
            .filter_map(|p| {
                let lockfile = p.parent()?.join("mise.lock");
                if !crate::lockfile::lockfile_exists(&lockfile) {
                    return None;
                }
                let mtime = get_file_mtime(&lockfile)?;
                Some((lockfile, mtime))
            })
            .collect();

        // Runtime options can change tool environments and wrapper activation without
        // changing versions, so include them in the cache identity.
        let tool_versions: Vec<(String, String)> = self
            .list_current_versions()
            .into_iter()
            .map(|(b, tv)| {
                Ok((
                    b.id().to_string(),
                    serde_json::to_string(&(tv.version.clone(), tv.request.options()))?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        // A relative python `virtualenv` is activated only when the project is trusted, and
        // `mise trust` changes none of the files above, so the answer is an input too. The
        // name holds a space, which no backend id does.
        let project_trust = config.project_root.as_deref().map(|root| {
            (
                "project trust".to_string(),
                is_project_dir_trusted(config, root).to_string(),
            )
        });
        // A vfox env hook looks in the current directory, and in the one its
        // `MISE_PROJECT_ROOT` names, only when that directory is trusted. That root need
        // not be the project root above, and `mise trust --ignore` of a directory below
        // the project root changes none of the files above either. The root itself is
        // keyed too: the hook reads it, and pointing `MISE_PROJECT_ROOT` at another
        // trusted project changes no file either.
        let (cwd_trust, hook_root) = crate::backend::vfox::env_hook_trust(config);
        let hook_trust = (
            "env hook trust".to_string(),
            format!("{cwd_trust} {hook_root:?}"),
        );
        // A project-only toolset filters the inherited PATH even when it selects the same
        // tools, and `_.path` entries made from that PATH are cached.
        let project_tools_only = self
            .project_tools_only
            .then(|| ("project tools only".to_string(), String::new()));
        let tool_versions: Vec<(String, String)> = tool_versions
            .into_iter()
            .chain(project_trust)
            .chain([hook_trust])
            .chain(project_tools_only)
            .collect();

        // Get settings hash
        let settings_hash = compute_settings_hash();

        // Get base PATH using platform-appropriate separator
        let base_path = std::env::join_paths(env::PATH.iter())
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();

        // Include the auto-sourced uv venv (uv.lock + resolved venv) in the key so a venv
        // dir and a sibling sharing the same config files don't collide on one
        // cache entry, which would leak the venv across directories.
        let mut uv_venv_inputs: Vec<(PathBuf, u64)> = Vec::new();
        if Settings::get().python.uv_venv_auto.should_source()
            && let Some((uv_root, venv)) = uv::uv_project(config)
        {
            let lock = uv_root.join("uv.lock");
            let lock_mtime = get_file_mtime(&lock).unwrap_or(0);
            let venv_mtime = get_file_mtime(&venv).unwrap_or(0);
            uv_venv_inputs.push((lock, lock_mtime));
            uv_venv_inputs.push((venv, venv_mtime));
        }

        Ok(CachedEnv::compute_cache_key(
            &[config_files, config_lockfiles, uv_venv_inputs].concat(),
            &tool_versions,
            &settings_hash,
            &base_path,
            env::PRISTINE_ENV.get("MANPATH").map(String::as_str),
        ))
    }

    pub async fn env_from_tools(&self, config: &Arc<Config>) -> Vec<(String, String, String)> {
        let this = Arc::new(self.clone());
        let items: Vec<_> = self
            .list_current_installed_versions(config)
            .into_iter()
            .filter(|(_, tv)| !matches!(tv.request, ToolRequest::System { .. }))
            .map(|(b, tv)| (config.clone(), this.clone(), b, tv))
            .collect();

        let envs = parallel::parallel(items, |(config, this, b, tv)| async move {
            let backend_id = b.id().to_string();
            match b.exec_env(&config, &this, &tv).await {
                Ok(env) => Ok(env
                    .into_iter()
                    .map(|(k, v)| (k, v, backend_id.clone()))
                    .collect::<Vec<_>>()),
                Err(e) => {
                    warn!("Error running exec-env: {:#}", e);
                    tool_env_failed();
                    Ok(Vec::new())
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            tool_env_failed();
            Vec::new()
        });

        envs.into_iter()
            .flatten()
            .filter(|(k, _, _)| k.to_uppercase() != "PATH")
            .collect()
    }

    /// The variables and `PATH` directories of the installed tools alone, without those of
    /// `[env]`.
    pub(crate) async fn env_of_tools(
        &self,
        config: &Arc<Config>,
    ) -> Result<(EnvMap, Vec<PathBuf>)> {
        let entries = self.env_from_tools(config).await;
        let (mut paths, below) = self.added_paths(config, &entries);
        paths.extend(self.list_paths_with(config, &below).await);
        Ok((self.compose_tool_env(config, &entries)?, paths))
    }

    /// The variables of `entries` from [Self::env_from_tools], where the first tool to set
    /// one wins. A project's flake shell goes between the project's tools and the others.
    fn compose_tool_env(
        &self,
        config: &Arc<Config>,
        entries: &[(String, String, String)],
    ) -> Result<EnvMap> {
        let below = match self.project_flake() {
            Some(flake) => self.tools_below(config, flake),
            None => BTreeSet::new(),
        };
        let compose = |is_below: bool| {
            entries
                .iter()
                .filter(move |(k, _, _)| k != "MISE_ADD_PATH" && !k.starts_with("MISE_TOOL_OPTS__"))
                .filter(|(_, _, id)| below.contains(id) == is_below)
                .map(|(k, v, _)| (k.clone(), v.clone()))
                .rev()
                .collect::<EnvMap>()
        };
        let mut env = compose(true);
        if let Some(flake) = self.project_flake() {
            flake.apply_variables(&mut env, &mut BTreeSet::new())?;
        }
        extend_env(&mut env, compose(false));
        // Only mise sets it.
        env.remove(mise_util::user_go::HANDED_ON);
        Ok(env)
    }

    /// The ids of the installed tools a project's flake shell goes above.
    pub(super) fn tools_below(
        &self,
        config: &Arc<Config>,
        flake: &crate::toolset::FlakeEnv,
    ) -> BTreeSet<String> {
        self.list_current_installed_versions(config)
            .into_iter()
            .filter(|(_, tv)| flake.is_above(tv.request.source()))
            .map(|(backend, _)| backend.id().to_string())
            .collect()
    }

    /// The `MISE_ADD_PATH` directories of `entries` from [Self::env_from_tools]:
    /// those above a project's flake shell, and those below it.
    fn added_paths(
        &self,
        config: &Arc<Config>,
        entries: &[(String, String, String)],
    ) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let below = match self.project_flake() {
            Some(flake) => self.tools_below(config, flake),
            None => BTreeSet::new(),
        };
        let added = |is_below: bool| {
            entries
                .iter()
                .filter(|(k, _, id)| k == "MISE_ADD_PATH" && below.contains(id) == is_below)
                .flat_map(|(_, v, _)| env::split_paths(v))
                .collect()
        };
        (added(false), added(true))
    }

    /// Resolve tool and non-tool environment contributions needed before the
    /// tools-aware environment pass. The paths are those of [Self::added_paths].
    pub(crate) async fn env(
        &self,
        config: &Arc<Config>,
    ) -> Result<(EnvMap, (Vec<PathBuf>, Vec<PathBuf>))> {
        time!("env start");
        let entries = self.env_from_tools(config).await;

        // Collect and process MISE_ADD_PATH values into paths
        let paths_to_add = self.added_paths(config, &entries);

        let mut env = self.compose_tool_env(config, &entries)?;

        extend_env(&mut env, config.env().await?.clone());
        if let Some(venv) = uv::uv_venv(config, self).await? {
            extend_env(&mut env, venv.env.clone());
        }
        self.prepend_packslip_manpaths(config, &mut env)?;
        remove_unset(&mut env, &config.env_results().await?.env_remove);
        time!("env end");
        Ok((env, paths_to_add))
    }

    /// Prepend normalized man roots from the active Packslip installs. Those of
    /// tools below a project's flake shell go after the shell's own.
    fn prepend_packslip_manpaths(&self, config: &Arc<Config>, env: &mut EnvMap) -> Result<()> {
        let flake = self.project_flake();
        let (below, above): (Vec<_>, Vec<_>) = self
            .list_current_installed_versions(config)
            .into_iter()
            .filter(|(backend, _)| backend.get_type() == BackendType::Packslip)
            .filter_map(|(_, tv)| {
                let below = flake.is_some_and(|flake| flake.is_above(tv.request.source()));
                Some((below, crate::packslip::manpath(&tv.install_path())?))
            })
            .partition(|(below, _)| *below);
        if below.is_empty() && above.is_empty() {
            return Ok(());
        }
        let [above, below] = [above, below].map(|roots| roots.into_iter().map(|(_, root)| root));
        let existing = env
            .get("MANPATH")
            .or_else(|| crate::env::PRISTINE_ENV.get("MANPATH"));
        let ours = flake.and_then(|flake| flake.variables.get("MANPATH"));
        let paths = compose_manpath(
            (above.collect(), below.collect()),
            existing.map(String::as_str),
            ours.map(String::as_str),
        );
        env.insert(
            "MANPATH".into(),
            std::env::join_paths(paths)?.to_string_lossy().into_owned(),
        );
        Ok(())
    }

    /// What programs from nixpkgs, `nix:` tools and flake shells, need on macOS, for the
    /// complete environment of a child.
    pub fn nixpkgs_fallbacks(&self, config: &Arc<Config>) -> nixpkgs_env::Fallbacks {
        if !cfg!(target_os = "macos") {
            return nixpkgs_env::Fallbacks::new(false, std::iter::empty());
        }
        let tools = self.list_current_installed_versions(config);
        let mut slots = (tools.iter())
            .filter(|(backend, _)| backend.get_type() == BackendType::Nix)
            .map(|(_, tv)| tv.install_path())
            .peekable();
        let programs = self.flake.is_some() || slots.peek().is_some();
        let shell = self.flake.iter().flat_map(|flake| flake.packages());
        let packages = slots.flat_map(|slot| crate::backend::nix_backend::tool_packages(&slot));
        nixpkgs_env::Fallbacks::new(programs, packages.chain(shell))
    }

    /// Resolve the complete environment, including tools-aware directives.
    pub async fn final_env(&self, config: &Arc<Config>) -> Result<(EnvMap, EnvResults)> {
        let (mut env, mut env_results) = self.final_env_before_certificates(config).await?;
        self.nixpkgs_fallbacks(config)
            .decide(&mut env, &mut env_results.env_remove);
        Ok((env, env_results))
    }

    /// What the `tools = true` entries of `config` leave. None if not all of its tools are there,
    /// or if these entries are off. It has no flake shell and looks up no version online.
    #[cfg(nix_store)]
    pub(crate) async fn late_env(config: &Arc<Config>) -> Result<Option<EnvResults>> {
        let options = crate::toolset::ResolveOptions {
            offline: true,
            ..Default::default()
        };
        let builder = crate::toolset::ToolsetBuilder::new().with_resolve_options(options);
        let toolset = builder.build(config).await?;
        // A request that could not be resolved has no version.
        let resolved = toolset.versions.values().all(|list| {
            let requests = list.requests.iter().filter(|tool| tool.is_os_supported());
            let versions = (list.versions.iter()).filter(|tool| tool.request.is_os_supported());
            versions.count() >= requests.count()
        });
        if *crate::config::env_directive::SKIP_TOOLS_ENV
            || !resolved
            || !toolset.list_missing_versions(config).await.is_empty()
        {
            return Ok(None);
        }
        let late = toolset.final_env(config).await?.1;
        ensure!(
            !TOOL_ENV_FAILED.load(Ordering::Relaxed),
            "a tool can't say which variables it sets"
        );
        Ok(Some(late))
    }

    /// `final_env` as the env cache keeps it, whose key does not cover the certificates.
    async fn final_env_before_certificates(
        &self,
        config: &Arc<Config>,
    ) -> Result<(EnvMap, EnvResults)> {
        let (mut env, (add_paths, add_paths_below)) = self.env(config).await?;
        let non_tool_env = config.env_results().await?;
        let mut tera_env = config.base_env();
        remove_unset(&mut tera_env, &non_tool_env.env_remove);
        extend_env(&mut tera_env, env.clone());
        add_caller_spellings(&mut tera_env, &non_tool_env.caller_env_keys);
        let mut path_env = PathEnv::from_iter(self.inherited_path());

        for p in config.path_dirs().await?.clone() {
            path_env.add(p);
        }
        for p in &add_paths {
            path_env.add(p.clone());
        }
        for p in self.list_paths_with(config, &add_paths_below).await {
            path_env.add(p);
        }
        for p in config.path_dirs_append().await?.clone() {
            path_env.add(p);
        }
        tera_env.insert(PATH_KEY.to_string(), path_env.to_string());
        let mut ctx = config.tera_ctx.clone();
        ctx.insert("env", &tera_env);
        ctx.insert("tools", &self.build_tools_tera_map(config));
        let mut env_results = self
            .load_post_env(config, ctx, &tera_env, ToolsFilter::ToolsOnly)
            .await?;

        // Include watch_files from tools=false plugins so the env cache tracks all
        // plugin watch_files, not just tools=true ones. env_results_cached()
        // returns Some here because self.env(config) above always initialises
        // config.env via config.env_results().
        if let Some(non_tool_env) = config.env_results_cached() {
            env_results
                .watch_files
                .extend(non_tool_env.watch_files.clone());
        }

        // The non-tool env is merged into the final env too, so a module there
        // that returned cacheable = false must keep the combined env uncached.
        env_results.has_uncacheable |= non_tool_env.has_uncacheable;

        // Store add_paths separately to maintain consistent PATH ordering
        env_results.tool_add_paths = add_paths;
        env_results.tool_add_paths_below = add_paths_below;

        extend_env(
            &mut env,
            env_results
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.0.clone())),
        );
        remove_unset(&mut env, &env_results.env_remove);

        let mut effective_removals = non_tool_env.env_remove.clone();
        for key in env_results.env.keys() {
            remove_name(&mut effective_removals, key);
        }
        effective_removals.extend(env_results.env_remove.clone());
        env_results.env_remove = effective_removals;

        // A tools-aware directive may replace MANPATH after env() added the
        // Packslip roots. Compose it once more against the final value, while
        // continuing to honor an explicit unset from either environment pass.
        if !env_results.env_remove.contains("MANPATH") {
            self.prepend_packslip_manpaths(config, &mut env)?;
        }

        // An explicit flake shell is the top layer: its variables win over
        // every layer above, and list_final_paths puts its PATH entries first.
        if let Some(layer) = self.explicit_flake() {
            layer.apply_variables(&mut env, &mut env_results.env_remove)?;
        }

        // Like the removals above: a tools-aware directive for a key replaces what the
        // earlier pass said about not redacting it.
        let mut exclusions = non_tool_env.redaction_exclusions.clone();
        for key in env_results.env.keys().chain(&env_results.redactions) {
            remove_name(&mut exclusions, key);
        }
        env_results.redaction_exclusions.extend(exclusions);

        // Apply redactions from tools-only env vars (e.g. redact=true + tools=true). The
        // earlier pass registered the value it had for each of its own names, which a
        // tools-aware directive may have replaced with another secret.
        env_results
            .redactions
            .extend(non_tool_env.redactions.iter().cloned());
        let redact_keys: Vec<String> = config
            .redaction_keys()
            .into_iter()
            .chain(env_results.redactions.iter().cloned())
            .collect();
        if !redact_keys.is_empty() {
            // `env` has only what mise sets, and a `default` or `required` may have left the
            // value to the caller.
            let mut values = env_results.redactable_env(&tera_env);
            values.extend(env.clone());
            config.add_redactions_excluding(
                redact_keys,
                &values,
                &env_results.redaction_exclusions,
            );
        }

        Ok((env, env_results))
    }

    pub(crate) async fn load_post_env(
        &self,
        config: &Arc<Config>,
        ctx: tera::Context,
        env: &EnvMap,
        tools_filter: ToolsFilter,
    ) -> Result<EnvResults> {
        if Settings::no_env() || Settings::get().no_env.unwrap_or(false) {
            return Ok(EnvResults::default());
        }
        let entries = config
            .config_files
            .iter()
            .rev()
            .map(|(source, cf)| {
                cf.env_entries()
                    .map(|ee| ee.into_iter().map(|e| (e, source.clone())))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();
        // trace!("load_env: entries: {:#?}", entries);
        let env_results = EnvResults::resolve_with_toolset(
            config,
            ctx,
            env,
            entries,
            EnvResolveOptions {
                vars: false,
                tools: tools_filter,
                warn_on_missing_required: *WARN_ON_MISSING_REQUIRED_ENV,
            },
            // `_.python.venv` needs the *active* python, which is only knowable here: a
            // `--tool python@3.12` override lives in this toolset and never reaches `Config`.
            Some(self),
        )
        .await?;
        if log::log_enabled!(log::Level::Trace) {
            trace!("{env_results:#?}");
        }
        // A log file at trace must not take the short form away from a terminal at debug.
        if env::term_log_level() < log::LevelFilter::Trace && !env_results.is_empty() {
            debug!("{env_results:?}");
        }
        Ok(env_results)
    }

    /// Resolve only `tools = true` `[env]` *value* directives (plain
    /// `KEY = value` templates such as `{{ tools.python.path }}`) against this
    /// toolset's currently-installed tools, layered on top of `base_env`, and
    /// return just those vars. Env *modules* are skipped (see
    /// [`ToolsFilter::ToolsOnlyVals`]).
    ///
    /// Deliberately lean: it builds only the `tools.*` tera map (cheap; no
    /// `exec_env`) rather than recomputing the full env, so `dependency_env` can
    /// call it per-install without the cost/recursion of `final_env`. Used so a
    /// dependent tool's install picks up vars like `CLOUDSDK_PYTHON` during a
    /// combined `mise install`, mirroring what a re-activated shell exports
    /// between separate installs. (#10282)
    pub(crate) async fn tool_val_env(
        &self,
        config: &Arc<Config>,
        base_env: &EnvMap,
    ) -> Result<EnvMap> {
        let mut ctx = config.tera_ctx.clone();
        ctx.insert("env", base_env);
        ctx.insert("tools", &self.build_tools_tera_map(config));
        let env_results = self
            .load_post_env(config, ctx, base_env, ToolsFilter::ToolsOnlyVals)
            .await?;
        Ok(env_results
            .env
            .into_iter()
            .map(|(k, (v, _))| (k, v))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_package_being_installed_keeps_its_bins() {
        let bins = Path::new("/installs/npm-a/1/node_modules/.bin");
        assert!(is_own_package_bin(
            bins,
            Path::new("/installs/npm-a/1/node_modules/dep")
        ));
        assert!(!is_own_package_bin(bins, Path::new("/project")));
        assert!(!is_own_package_bin(
            Path::new("/installs/tiny/1/bin"),
            Path::new("/installs/tiny/1")
        ));
    }

    fn map(pairs: &[(&str, &str)]) -> EnvMap {
        let pairs = pairs.iter();
        pairs.map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[cfg(unix)]
    #[test]
    fn man_roots_of_global_tools_go_below_the_project_flake_shell() {
        let man = |existing, ours| {
            let roots = (vec!["/project".into()], vec!["/global".into()]);
            let paths = compose_manpath(roots, existing, ours);
            std::env::join_paths(paths).unwrap().into_string().unwrap()
        };
        assert_eq!(man(None, None), "/project:/global:");
        assert_eq!(man(Some("/a:"), None), "/project:/global:/a:");
        let composed = man(Some("/flake:/a"), Some("/flake"));
        assert_eq!(composed, "/project:/flake:/global:/a");
        // Composing again, as final_env does, changes nothing.
        assert_eq!(man(Some(&composed), Some("/flake")), composed);
    }

    #[test]
    fn a_command_without_the_flake_shell_does_not_inherit_its_variables() {
        let live = map(&[("ONLY", "x"), ("OLD", "x"), ("SET", "x"), ("USER", "own")]);
        let pristine = map(&[("OLD", "before"), ("USER", "own")]);
        let mut env = map(&[("SET", "y")]);
        let mut env_remove = BTreeSet::new();
        restore_undone(live.keys(), (&live, &pristine), &mut env, &mut env_remove);
        assert_eq!(env, map(&[("SET", "y"), ("OLD", "before")]));
        assert_eq!(env_remove, ["ONLY".to_string()].into());
    }
}
