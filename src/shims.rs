use std::borrow::Cow;
use std::cell::LazyCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::args::{BackendArg, ProjectTools, ToolArg};
use crate::backend::Backend;
use crate::backend::backend_type::BackendType;
use crate::config::config_file::ConfigFile;
use crate::config::{
    AliasMap, Config, ConfigMap, Settings, SettingsExt, TrackedConfigFiles, load_command_wrappers,
};
use crate::file::{GENERATED_SHELL_SHIM_HEADER, display_path, is_generated_shell_shim};
use crate::lock_file::LockFile;
use crate::toolset::{
    ToolRequest, ToolRequestSet, ToolSource, ToolVersion, ToolVersionList, ToolVersionOptions,
    Toolset,
};
use crate::{backend, dirs, env, fake_asdf, file};
use heck::ToKebabCase;
use indexmap::IndexMap;
#[cfg(windows)]
use indoc::formatdoc;
use itertools::Itertools;
use jdx_err::WrapErr;
use jdx_err::{Result, bail, err};
use path_absolutize::Absolutize;
use tokio::sync::OnceCell;
use tokio::task::JoinSet;

mod lazy_filters;
mod static_shims;

use lazy_filters::{LazyFilters, Usable};
use static_shims::{ProjectUse, Providers, StaticShims};
pub use static_shims::{ensure_static_shims, register_trusted_configs};

#[cfg(any(windows, test))]
const NATIVE_SHIM_MARKER: &[u8] = include_bytes!("assets/native-shim-marker");
/// Opens the `mise-shim-version:<release>\n` tag `crates/mise-shim/build.rs` embeds, shared with it
/// so the scan in `native_shim_version` cannot drift from what the shim carries.
#[cfg(any(windows, test))]
const NATIVE_SHIM_VERSION_PREFIX: &str = include_str!("assets/native-shim-version-prefix");
#[cfg(any(windows, test))]
const GENERATED_WINDOWS_CMD_SHIM_HEADER: &str = "@echo off\r\nrem mise generated shim\r\n";
#[cfg(any(windows, test))]
const GENERATED_WINDOWS_BASH_SHIM_HEADER: &str = "#!/bin/bash\n# mise generated shim\n";
const SHIM_SCRIPT_INSPECTION_LIMIT: u64 = 16 * 1024;
const WRAPPER_STAGING_PREFIX: &str = ".mise-wrappers-stage-";

pub const TASK_TOOL_ARGS_ENV: &str = "__MISE_TASK_TOOL_ARGS";

/// A JSON array of the command wrappers whose commands are running, inherited by their
/// descendants. A wrapper shim named in it runs the real command instead of the wrapper again,
/// so `mbx` finds the real `cargo` while a wrapped command's other wrappers still apply.
pub const ACTIVE_WRAPPERS_ENV: &str = "__MISE_ACTIVE_WRAPPERS";

/// Whether two command names find the same shim. Windows file names are case-insensitive, so a
/// shim can be invoked as `Cargo` for `[wrappers.cargo]`.
pub fn same_command_name(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        command_names_eq(a, b)
    }
}

fn parse_active_wrappers(value: &str) -> Vec<String> {
    serde_json::from_str(value).unwrap_or_default()
}

/// Whether the command wrapper for `name` is already running in this process tree.
pub fn is_active_command_wrapper(name: &str) -> bool {
    env::var(ACTIVE_WRAPPERS_ENV).is_ok_and(|value| lists_command_wrapper(&value, name))
}

/// Whether `value`, an `ACTIVE_WRAPPERS_ENV` value, names the wrapper for `name`.
pub fn lists_command_wrapper(value: &str, name: &str) -> bool {
    parse_active_wrappers(value)
        .iter()
        .any(|active| same_command_name(active, name))
}

/// The entry `ACTIVE_WRAPPERS_ENV` also holds for a running wrapper whose command is its own name.
/// A wrapper's name holds no `/`, so it matches none.
fn self_wrapper_entry(name: &str) -> String {
    format!("/{name}")
}

/// Whether a wrapper for `name` that runs `name` itself is running in this process tree. That was
/// decided when it was started: its `command` may render differently in what it starts.
pub fn is_active_self_wrapper(name: &str) -> bool {
    is_active_command_wrapper(&self_wrapper_entry(name))
}

/// Whether the wrapper for `name` runs `name` itself: on Windows also as `name.exe`.
pub fn is_self_command(command: &str, name: &str) -> bool {
    same_command_name(command_name_without_exe_suffix(command), name)
}

/// `wrapper_env` plus `name` in the active wrappers, for the command the wrapper runs. The value
/// is sorted and holds no PID, so it is the same for every run of a wrapped command.
pub fn with_active_command_wrapper(
    name: &str,
    command: &str,
    mut wrapper_env: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut active = env::var(ACTIVE_WRAPPERS_ENV)
        .map(|value| parse_active_wrappers(&value))
        .unwrap_or_default();
    let own_entry = is_self_command(command, name).then(|| self_wrapper_entry(name));
    for entry in std::iter::once(name.to_string()).chain(own_entry) {
        if !active
            .iter()
            .any(|active| same_command_name(active, &entry))
        {
            active.push(entry);
        }
    }
    active.sort();
    wrapper_env.insert(
        ACTIVE_WRAPPERS_ENV.to_string(),
        serde_json::to_string(&active).unwrap_or_default(),
    );
    wrapper_env
}

#[derive(serde::Deserialize, serde::Serialize)]
struct TaskToolArg {
    backend: String,
    version: Option<String>,
    options: crate::toolset::ToolVersionOptions,
}

/// Preserve runtime-only task tool requests for a shim process. A task's `tools`
/// entries are not part of the config that a shim reloads, so without this context
/// a bootstrap shim cannot find a lazy provider declared only on the task.
pub fn task_tool_args_env(tools: &[ToolArg]) -> Result<Option<String>> {
    let tools = tools
        .iter()
        .map(|tool| TaskToolArg {
            backend: tool.ba.short.clone(),
            version: tool.version.clone(),
            options: tool
                .tvr
                .as_ref()
                .map(|request| request.options())
                .unwrap_or_default(),
        })
        .collect_vec();
    if tools.is_empty() {
        Ok(None)
    } else {
        Ok(Some(serde_json::to_string(&tools)?))
    }
}

pub fn task_tool_args_from_env() -> Result<Vec<ToolArg>> {
    let Ok(serialized) = env::var(TASK_TOOL_ARGS_ENV) else {
        return Ok(vec![]);
    };
    serde_json::from_str::<Vec<TaskToolArg>>(&serialized)?
        .into_iter()
        .map(|tool| {
            let mut arg: ToolArg = match &tool.version {
                Some(version) => ToolArg::from_parts(&tool.backend, version)?,
                None => tool.backend.parse()?,
            };
            if !tool.options.is_empty() {
                Arc::make_mut(&mut arg.ba).set_opts(Some(tool.options));
            }
            arg.tvr = arg
                .version
                .as_ref()
                .map(|version| {
                    crate::toolset::ToolRequest::new(
                        arg.ba.clone(),
                        version,
                        crate::toolset::ToolSource::Argument,
                    )
                })
                .transpose()?;
            Ok(arg)
        })
        .collect()
}

// executes as if it was a shim if the command is not "mise", e.g.: "node"

/// A wrapper's command usually comes from another configured tool (cargo → mbx
/// from mr-boxington). Install a missing provider the way that command's own
/// shim would, or the wrapper execs a command that is not on PATH.
pub async fn install_missing_wrapper_command(
    config: &mut Arc<Config>,
    ts: &mut Toolset,
    command: &str,
) -> Result<()> {
    if command.contains(['/', '\\']) {
        return Ok(());
    }
    // Match which_shim: a configured registry provider wins over an incidental install.
    if Settings::get().not_found_auto_install
        && ts
            .should_install_missing_registry_bin_provider(config, command)
            .await?
    {
        ts.install_missing_bin(config, command, true).await?;
        return Ok(());
    }
    if ts.which(config, command).await.is_some() {
        return Ok(());
    }
    if ts.has_missing_lazy_bin_provider(config, command).await? {
        ts.install_missing_lazy_bin(config, command).await?;
    } else if Settings::get().not_found_auto_install {
        ts.install_missing_bin(config, command, true).await?;
    }
    Ok(())
}

pub async fn backend_which_shim(
    backend: &dyn Backend,
    config: &Arc<Config>,
    tv: &ToolVersion,
    shim_name: &str,
    bin_name: &str,
) -> Result<Option<PathBuf>> {
    // The extensionless name preserves normal Windows extension expansion (including `.cmd`),
    // while the original name is required for dotted stems such as `python3.12.exe`.
    for lookup_name in [shim_name, bin_name].into_iter().unique() {
        if let Some(bin) = backend.which(config, tv, lookup_name).await? {
            return Ok(Some(bin));
        }
    }
    Ok(None)
}

/// Build the actionable, `which_shim`-style resolution error for a bin that a
/// shim failed to resolve while dispatching through `mise x` (the exe-mode shim
/// on Windows, invoked with `__MISE_SHIM_PATH` set). Without this, that path
/// surfaces the opaque `cannot find binary path`; symlink shims already get
/// this message directly from `which_shim`. See discussion #11183.
#[cfg(not(test))]
pub async fn err_shim_not_found(bin_name: &str) -> jdx_err::Report {
    // Windows exe shims are invoked as `<tool>.exe`; name `<tool>` in the message.
    let bin_stem = bin_name
        .strip_suffix(std::env::consts::EXE_SUFFIX)
        .unwrap_or(bin_name);
    let build = async {
        let config = Config::get().await?;
        let ts = crate::toolset::ToolsetBuilder::new().build(&config).await?;
        let tvs = ts.list_rtvs_with_bin(&config, bin_stem).await?;
        // err_no_version_set always returns Err; map its Ok arm defensively.
        err_no_version_set(&config, ts, bin_stem, tvs)
            .await
            .map(|_| err!("cannot find binary path: {bin_stem}"))
    };
    match build.await {
        Ok(report) | Err(report) => report,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShimScope {
    User,
    System,
    Both,
}

/// The shim farms that serve as the lazy-install fallback boundary on PATH: the user
/// farm, plus the system farm when it exists as separate storage.
pub fn shim_farm_dirs() -> Vec<PathBuf> {
    let user_shims = dirs::shims();
    let system_shims = dirs::system_shims();
    let mut dirs = vec![user_shims];
    if system_shims.is_dir() && !file::storage_paths_eq(&dirs[0], &system_shims) {
        dirs.push(system_shims);
    }
    dirs
}

/// Add bootstrap shims for missing lazy declarations without pruning either farm.
///
/// A `lazy = true` entry written by hand has no shim until something rebuilds the farm.
/// An interactive shell still recovers, because its not-found handler installs the
/// tool, but a task or `mise x` child has no such handler and fails with "command not
/// found" (discussion #12678). `missing` is the toolset's already-computed missing
/// version list. Once every lazy declaration is installed there is nothing left to
/// write, and the function returns before locating the mise binary, so that steady
/// state costs only the option checks.
pub async fn ensure_lazy_shims(missing: &[ToolVersion]) -> Result<()> {
    let mut bins_by_dir = BTreeMap::<PathBuf, Vec<(Vec<String>, &ToolRequest)>>::new();
    let mut lazy_bins_error = None;
    for tv in missing {
        if tv.request.options().lazy != Some(true) || has_disabled_backend(&tv.request) {
            continue;
        }
        let bins = match tv.request.lazy_bins() {
            Ok(Some(bins)) => bins,
            Ok(None) => continue,
            Err(err) => {
                // One malformed lazy declaration must not prevent bootstrap shims
                // from being written for every other declaration in the toolset.
                lazy_bins_error.get_or_insert(err);
                continue;
            }
        };
        let shims_dir = if shim_scope_contains_request(ShimScope::System, &tv.request) {
            dirs::system_shims()
        } else {
            dirs::shims()
        };
        bins_by_dir
            .entry(shims_dir)
            .or_default()
            .push((bins, &tv.request));
    }
    if !bins_by_dir.is_empty() {
        // Locating the mise binary walks PATH, so defer it until a declaration
        // actually needs a shim.
        let Some(mise_bin) = shim_target()? else {
            return lazy_bins_error.map_or(Ok(()), Err);
        };
        let excluded = &Settings::get().shims.exclude;
        // Same in-process serialization as `reshim_for`: a bootstrap write that
        // blocks on the shims file lock would starve a reshim in this process
        // that holds it.
        let _in_process_lock = RESHIM_LOCK.lock().await;
        for (shims_dir, tools) in bins_by_dir {
            // Every config that lists a tool has a say in what it excludes. Reading them all
            // takes a while, so do it only when a tool here asks to exclude something.
            let tool_excluded = if tools
                .iter()
                .any(|(_, request)| !request.options().exclude_bins().is_empty())
            {
                let config = Config::get().await?;
                lazy_exclusions(&config, &shims_dir, &mise_bin).await?
            } else {
                ExcludedToolBins::default()
            };
            // Bootstrap shims are written outside the reshim path, so they need the
            // same exclusion filter get_desired_shims applies, or a `mise env`/`x`/`run`
            // for a missing lazy tool restores a name reshim had just removed. Filter
            // after platform expansion, exactly as get_desired_shims does: on Windows
            // `platform_shim_names` goes through `Path::with_extension`, which treats a
            // version-qualified bin like `python3.12` as having extension `.12` and
            // rewrites it to `python3.exe`. Filtering the pre-expansion name would let
            // that unversioned shim through.
            let shims = tools
                .iter()
                .flat_map(|(bins, request)| tool_excluded.lazy_shims(request, bins, &mise_bin))
                .filter(|name| !shim_name_excluded(excluded, name))
                .collect::<BTreeSet<String>>();
            match write_bootstrap_shims(&mise_bin, &shims_dir, &shims, false)? {
                None => {}
                // A shared farm such as `/usr/local/bin` may belong to root. No
                // command can write a bootstrap shim there for this user, so
                // warning on every `mise env`, `mise x` and `mise run` would only
                // be noise. Lazy tools in that farm still install through the
                // not-found handler or an explicit `mise install`.
                Some(err) => {
                    debug!(
                        "skipping bootstrap shims in {}: {err:#}",
                        display_path(&shims_dir)
                    );
                }
            }
        }
    }
    if let Some(err) = lazy_bins_error {
        Err(err)
    } else {
        Ok(())
    }
}

/// What the configs exclude from the bootstrap shims in `shims_dir`.
async fn lazy_exclusions(
    config: &Arc<Config>,
    shims_dir: &Path,
    mise_bin: &Path,
) -> Result<ExcludedToolBins> {
    let system = dirs::system_shims();
    let scope = if file::storage_paths_eq(&dirs::shims(), &system) {
        ShimScope::Both
    } else if shims_dir == system {
        ShimScope::System
    } else {
        ShimScope::User
    };
    match Box::pin(ConfiguredTools::load(config, shims_dir, mise_bin, scope)).await {
        Ok(configured) => Ok(configured.excluded),
        // The lazy tools need their shims all the same, so go by the configs that are loaded.
        Err(err) => {
            debug!("reading exclude_bins of other configs: {err:#}");
            let none = TrackedConfigFiles {
                files: Default::default(),
                unread: Default::default(),
            };
            Ok(ConfiguredTools::from_files(config, none, shims_dir, mise_bin, scope)?.excluded)
        }
    }
}

/// What the configs exclude from the bootstrap shims, read once for each shims directory.
#[derive(Default)]
pub struct LazyShimExclusions {
    user: OnceCell<ExcludedToolBins>,
    system: OnceCell<ExcludedToolBins>,
}

impl LazyShimExclusions {
    /// What applies to the directory that `request` has its shims in.
    async fn for_request(
        &self,
        config: &Arc<Config>,
        request: &ToolRequest,
        mise_bin: &Path,
    ) -> Result<&ExcludedToolBins> {
        let (cell, shims_dir) = if shim_scope_contains_request(ShimScope::System, request) {
            (&self.system, dirs::system_shims())
        } else {
            (&self.user, dirs::shims())
        };
        cell.get_or_try_init(|| lazy_exclusions(config, &shims_dir, mise_bin))
            .await
    }
}

/// The lock every writer of `shims_dir` takes. The wrapper directory is shared
/// by every mise process using this data directory, whatever its cache
/// directory, so its lock sits beside it rather than in the cache, and outside
/// it because a reshim removes the directory once no wrapper is wanted.
fn shim_dir_lock(shims_dir: &Path) -> LockFile {
    let wrappers_dir = &*dirs::COMMAND_WRAPPERS;
    match wrappers_dir.parent() {
        Some(parent) if shims_dir == wrappers_dir => LockFile::at(&parent.join("bin.lock")),
        _ => LockFile::new(shims_dir),
    }
}

fn write_bootstrap_shims(
    mise_bin: &Path,
    shims_dir: &Path,
    shims: &BTreeSet<String>,
    _prune_stale_windows_variants: bool,
) -> Result<Option<jdx_err::Report>> {
    // Taking the lock writes a file, so a farm that is already complete must
    // not take it: `mise x` and wrapper shims run on read-only filesystems
    // (#15296).
    if bootstrap_shims_current(shims_dir, shims, _prune_stale_windows_variants) {
        return Ok(None);
    }
    // Lock failures come from outside the target farm and must remain visible
    // to the user. The lock is taken first because a reshim may remove an
    // emptied wrapper directory while it holds it.
    let _lock = shim_dir_lock(shims_dir).lock()?;
    if let Err(err) = file::create_dir_all(shims_dir) {
        if is_permission_denied(&err) {
            return Ok(Some(err));
        }
        return Err(err);
    }

    #[cfg(windows)]
    if _prune_stale_windows_variants {
        remove_stale_windows_shim_variants(shims_dir, shims)?;
    }

    #[cfg(windows)]
    validate_windows_shim_source(mise_bin)?;

    for shim in shims {
        let path = shims_dir.join(shim);
        if !path.exists()
            && let Err(err) = add_shim(mise_bin, &path, shim)
        {
            if is_permission_denied(&err) {
                return Ok(Some(err));
            }
            return Err(err);
        }
    }

    // Marks the directory as mise's for a process whose settings do not name it (see
    // `file::is_mise_dispatch_dir`). `.version` is left to reshim, which rebuilds by it.
    // Only a directory called `shims` is looked into, and a marker anywhere else would keep an
    // emptied wrapper directory from being removed.
    #[cfg(windows)]
    {
        let named_shims = shims_dir
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("shims"));
        let mode = shims_dir.join(".mode");
        if named_shims
            && !mode.exists()
            && let Err(err) = file::write(&mode, &*effective_shim_mode(mise_bin))
        {
            debug!("failed to write {}: {err:#}", display_path(&mode));
        }
    }
    Ok(None)
}

/// Whether `write_bootstrap_shims` would change nothing in `shims_dir`.
fn bootstrap_shims_current(
    shims_dir: &Path,
    shims: &BTreeSet<String>,
    prune_stale_windows_variants: bool,
) -> bool {
    shims.iter().all(|shim| shims_dir.join(shim).exists())
        && !(prune_stale_windows_variants && has_stale_windows_shim_variants(shims_dir, shims))
}

#[cfg(windows)]
fn has_stale_windows_shim_variants(shims_dir: &Path, desired: &BTreeSet<String>) -> bool {
    // The prune also deletes a variant's `.old` copy, and `symlink_metadata`
    // sees a dangling symlink that `exists` does not.
    stale_windows_shim_variants(desired).any(|variant| {
        let path = shims_dir.join(variant);
        path.symlink_metadata().is_ok()
            || (0..OLD_SHIM_GENERATIONS).any(|n| old_shim_path(&path, n).symlink_metadata().is_ok())
    })
}

#[cfg(not(windows))]
fn has_stale_windows_shim_variants(_shims_dir: &Path, _desired: &BTreeSet<String>) -> bool {
    false
}

#[cfg(windows)]
fn stale_windows_shim_variants(desired: &BTreeSet<String>) -> impl Iterator<Item = String> + '_ {
    let stems = desired
        .iter()
        .map(|shim| {
            Path::new(shim)
                .with_extension("")
                .to_string_lossy()
                .to_string()
        })
        .collect::<BTreeSet<_>>();
    stems
        .into_iter()
        .flat_map(|stem| [stem.clone(), format!("{stem}.cmd"), format!("{stem}.exe")])
        .filter(|variant| !desired.contains(variant))
}

#[cfg(windows)]
fn remove_stale_windows_shim_variants(shims_dir: &Path, desired: &BTreeSet<String>) -> Result<()> {
    for variant in stale_windows_shim_variants(desired) {
        // A held variant must not fail the `mise x`, task or shim that got here.
        remove_wrapper_unless_locked(&shims_dir.join(variant))?;
    }
    Ok(())
}

#[cfg(windows)]
fn validate_windows_shim_source(mise_bin: &Path) -> Result<()> {
    match effective_shim_mode(mise_bin).as_ref() {
        "exe" => {
            let source =
                find_mise_shim_bin(mise_bin).ok_or_else(|| err!("mise-shim.exe not found"))?;
            fs::File::open(&source)
                .wrap_err_with(|| err!("Failed to open shim source {}", display_path(&source)))?;
        }
        "hardlink" => {
            fs::metadata(mise_bin).wrap_err_with(|| {
                err!("Failed to access shim source {}", display_path(mise_bin))
            })?;
        }
        _ => {}
    }
    Ok(())
}

fn is_permission_denied(err: &jdx_err::Report) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            )
        })
    })
}

static RESHIM_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn reshim_for(
    config: &Arc<Config>,
    ts: &Toolset,
    force: bool,
    requested_scope: ShimScope,
) -> Result<()> {
    reshim_reporting(config, ts, force, requested_scope).await?;
    Ok(())
}

/// [`reshim_for`], returning why tools that ask for static shims did not get them.
pub async fn reshim_reporting(
    config: &Arc<Config>,
    ts: &Toolset,
    force: bool,
    requested_scope: ShimScope,
) -> Result<Vec<String>> {
    let user_shims = dirs::shims();
    let system_shims = dirs::system_shims();
    let collocated = file::storage_paths_eq(&user_shims, &system_shims);
    let scope = if collocated {
        ShimScope::Both
    } else {
        requested_scope
    };
    let shims_dir = match requested_scope {
        ShimScope::User | ShimScope::Both => user_shims,
        ShimScope::System => system_shims,
    };
    // The file lock below blocks its thread and is held across awaits. Concurrent
    // reshims in this process (parallel tasks installing tools) can share a
    // thread, so a second one blocking in `lock()` would starve the first, which
    // holds the lock, of the thread it needs to finish. Serialize them here
    // first, awaiting instead of blocking.
    let _in_process_lock = RESHIM_LOCK.lock().await;
    let _lock = LockFile::new(&shims_dir)
        .with_callback(|l| {
            trace!("reshim callback {}", l.display());
        })
        .lock();

    let Some(mise_bin) = shim_target()? else {
        return Ok(vec![]);
    };

    #[cfg(windows)]
    let shim_mode = effective_shim_mode(&mise_bin);
    #[cfg(not(windows))]
    let shim_mode = String::new();
    // "exe" shims are copies of the template, so say why rebuilding them changes nothing when the
    // template is the problem (`mise doctor` reports the same). A stale template still works for
    // most tools, so this is a warning, not a failed reshim.
    #[cfg(windows)]
    if shim_mode == "exe"
        && let Some(stale) = stale_native_shim_template(&mise_bin)
    {
        warn_once!("{}", stale.message());
    }
    let shim_mode_changed = cfg!(windows) && {
        let mode_file = shims_dir.join(".mode");
        mode_file
            .exists()
            .then(|| fs::read_to_string(&mode_file).unwrap_or_default())
            .is_some_and(|prev| prev.trim() != shim_mode)
    };
    // On Windows, "exe"/"hardlink" shims are literal copies of the mise(-shim)
    // binary, so they go stale when mise is updated (by self-update or an
    // external package manager) until a forced reshim. Track the mise version
    // that generated the shims in a `.version` marker (mirroring `.mode`) and
    // rebuild from scratch whenever it changes. The marker is written by
    // whichever binary runs reshim, so after an update the new binary stamps
    // the new version. See discussion #10022.
    let shim_version = env!("CARGO_PKG_VERSION");
    let shim_version_changed = cfg!(windows) && {
        let version_file = shims_dir.join(".version");
        let prev = fs::read_to_string(&version_file).ok();
        shim_version_stale(prev.as_deref(), shim_version, &shim_mode)
    };
    let full_rebuild = force || shim_mode_changed || shim_version_changed;
    #[cfg(unix)]
    if matches!(requested_scope, ShimScope::System)
        && crate::system_install::needs_elevation(&shims_dir)
    {
        // The root helper publishes symlinks to `mise_bin` and removes the
        // mise-owned shims that no installed tool provides any more. The
        // directory itself may not exist yet; the helper creates it.
        let (desired, extra) = if shims_dir.is_dir() {
            let diffs = get_shim_diffs(config, &mise_bin, ts, &shims_dir, scope, false).await?;
            (diffs.desired, diffs.extra.into_iter().collect())
        } else {
            let configured = ConfiguredTools::load(config, &shims_dir, &mise_bin, scope).await?;
            let desired =
                get_desired_shims(config, &configured, &mise_bin, ts, scope, force).await?;
            (desired.names.into_iter().collect(), vec![])
        };
        crate::system_install::links(
            &shims_dir,
            desired
                .into_iter()
                .map(|name| (name, mise_bin.to_path_buf()))
                .collect(),
            extra,
            vec![],
        )?;
        return Ok(vec![]);
    }
    file::create_dir_all(&shims_dir)?;

    let dedicated = is_dedicated_shims_dir(&shims_dir);
    let (desired, launchers, statics, shims_to_stage, known_owned, prune_entries) = if full_rebuild
    {
        let configured = ConfiguredTools::load(config, &shims_dir, &mise_bin, scope).await?;
        let desired = get_desired_shims(config, &configured, &mise_bin, ts, scope, force).await?;
        let mut statics =
            Box::pin(StaticShims::plan(config, &configured, &desired, &shims_dir)).await?;
        let desired = desired.names;
        let launchers = plugin_launchers(scope, &desired, &configured.excluded)?;
        for (name, _) in &launchers {
            statics.remove(name);
        }
        let shims_to_stage = desired.iter().cloned().collect();
        if dedicated {
            (
                desired,
                launchers,
                statics,
                shims_to_stage,
                HashSet::new(),
                HashSet::new(),
            )
        } else {
            let actual = get_actual_shims(&mise_bin, &shims_dir).await?;
            let prune_entries = actual.owned.difference(&desired).cloned().collect();
            (
                desired,
                launchers,
                statics,
                shims_to_stage,
                actual.owned,
                prune_entries,
            )
        }
    } else {
        let diffs = get_shim_diffs(config, &mise_bin, ts, &shims_dir, scope, false).await?;
        (
            diffs.desired,
            diffs.launchers,
            diffs.statics,
            diffs.missing,
            diffs.owned,
            diffs.extra.into_iter().collect(),
        )
    };
    let staging = stage_shim_farm(
        &shims_dir,
        &mise_bin,
        &shims_to_stage,
        launchers,
        &statics,
        &shim_mode,
        shim_version,
    )
    .await?;
    publish_staged_shim_farm(
        &shims_dir,
        &mise_bin,
        staging,
        desired,
        known_owned,
        prune_entries,
        full_rebuild && dedicated,
    )?;

    if scope != ShimScope::System {
        statics.save(&shims_dir)?;
    }
    if matches!(requested_scope, ShimScope::User | ShimScope::Both) {
        let mode_marker = shims_dir.join(".mode");
        sync_command_wrapper_shims(config, ts, &mise_bin, full_rebuild, &mode_marker).await?;
    }

    Ok(statics.problems)
}

async fn stage_shim_farm(
    shims_dir: &Path,
    mise_bin: &Path,
    to_stage: &BTreeSet<String>,
    launchers: Vec<(String, PathBuf)>,
    statics: &StaticShims,
    shim_mode: &str,
    shim_version: &str,
) -> Result<tempfile::TempDir> {
    let staging = tempfile::Builder::new()
        .prefix(".mise-shims-stage-")
        .tempdir_in(shims_dir)
        .wrap_err_with(|| {
            format!(
                "failed to create shim staging directory in {}",
                display_path(shims_dir)
            )
        })?;
    write_shim_metadata(staging.path(), shim_mode, shim_version)?;
    for shim in to_stage {
        let path = staging.path().join(shim);
        if !statics.write(shims_dir, shim, &path, mise_bin)? {
            add_shim(mise_bin, &path, shim)?;
        }
    }
    add_plugin_shims(staging.path(), launchers).await?;
    Ok(staging)
}

fn write_shim_metadata(shims_dir: &Path, shim_mode: &str, shim_version: &str) -> Result<()> {
    if cfg!(windows) {
        // Written for every shim mode even though `.version` is only consulted
        // for exe/hardlink shims. Keeping both markers current makes later mode
        // transitions deterministic.
        file::write(shims_dir.join(".mode"), shim_mode)?;
        file::write(shims_dir.join(".version"), shim_version)?;
    }
    Ok(())
}

/// The launchers reshim publishes for plugins' own `shims/`, as (shim name, script to run).
///
/// A plugin keeps them while no version of it is installed, unless the name is in `desired`
/// because another tool provides it: that name gets an ordinary mise shim instead.
fn plugin_launchers(
    scope: ShimScope,
    desired: &HashSet<String>,
    tool_excluded: &ExcludedToolBins,
) -> Result<Vec<(String, PathBuf)>> {
    let mut launchers = Vec::new();
    if !matches!(scope, ShimScope::User | ShimScope::Both) {
        return Ok(launchers);
    }
    let excluded = &Settings::get().shims.exclude;
    let desired: HashSet<String> = desired.iter().map(|name| shim_name_key(name)).collect();
    // A plugin of a tool that a tool or backend filter excludes keeps its shims, as
    // other excluded tools do (see `get_desired_shims`).
    // One name can list two backends, the recorded one and the replacement a backend filter
    // resolves it to. Both are looked at, and the launchers written once.
    let plugins = backend::list()
        .into_iter()
        .chain(backend::list_installed_excluded_by_settings())
        .into_group_map_by(|plugin| plugin.id().to_string());
    for (id, backends) in plugins {
        let Some(plugin_shims) = plugin_shims_dir(&dirs::PLUGINS, &id) else {
            continue;
        };
        let Ok(files) = plugin_shims.read_dir() else {
            continue;
        };
        // Versions another backend installed under the same name are not the plugin's.
        let installed = backends.iter().any(|backend| {
            matches!(backend.get_type(), BackendType::Asdf | BackendType::Vfox)
                && has_installed_version(backend.as_ref())
        });
        for bin in files {
            let bin = bin?;
            let Ok(bin_name) = bin.file_name().into_string() else {
                continue;
            };
            // Plugins publish straight into the shim farm without going through
            // get_desired_shims, so an excluded name would reappear on reshim.
            if shim_name_excluded(excluded, &bin_name)
                || backends
                    .iter()
                    .any(|backend| tool_excluded.contains(backend.ba(), &[bin_name.as_str()]))
                || (!installed && desired.contains(&shim_name_key(&bin_name)))
            {
                continue;
            }
            launchers.push((bin_name, bin.path()));
        }
    }
    Ok(launchers)
}

/// Whether any version listed for `backend` is really there. The listing keeps a `mise link`
/// whose target is gone, so that it can still be seen and uninstalled.
///
/// A listed name is a directory name, not a version request (`system` or `a:b` are only names
/// here), so it is looked up as it is.
fn has_installed_version(backend: &dyn Backend) -> bool {
    let ba = backend.ba();
    backend.list_installed_versions().iter().any(|v| {
        crate::install_layout::resolver::physical_dir(ba, v)
            .unwrap_or_else(|| {
                env::find_in_shared_installs(ba.installs_path().join(v), &ba.tool_dir_name(), v)
            })
            .exists()
    })
}

async fn add_plugin_shims(shims_dir: &Path, launchers: Vec<(String, PathBuf)>) -> Result<()> {
    let mut jset = JoinSet::new();
    for (bin_name, target) in launchers {
        let symlink_path = shims_dir.join(bin_name);
        jset.spawn(async move { make_shim(&target, &symlink_path).await });
    }
    jset.join_all()
        .await
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
    Ok(())
}

/// The `shims/` directory an asdf plugin ships for the tool `id`.
///
/// `id` is the tool name as a config file spells it, which may be path-shaped (`/abs/dir`,
/// `../x`); joined raw, an absolute one would replace the plugins directory. It gets the same
/// encoding as the plugin's own directory (see `AsdfBackend::from_arg`), and a name that encodes
/// to nothing has no plugin directory at all.
fn plugin_shims_dir(plugins_dir: &Path, id: &str) -> Option<PathBuf> {
    let name = id.to_kebab_case();
    file::is_plain_file_name(&name).then(|| plugins_dir.join(name).join("shims"))
}

fn publish_staged_shim_farm(
    shims_dir: &Path,
    mise_bin: &Path,
    staging: tempfile::TempDir,
    mut desired: HashSet<String>,
    known_owned: HashSet<String>,
    prune_entries: HashSet<String>,
    prune_unmanaged: bool,
) -> Result<()> {
    let mut entries = staging
        .path()
        .read_dir()
        .wrap_err_with(|| {
            format!(
                "failed to read staged shim directory: {}",
                display_path(staging.path())
            )
        })?
        .collect::<std::io::Result<Vec<_>>>()?;
    // Publish metadata last. If publication is interrupted, an old marker makes
    // the next reshim retry instead of treating a partially published farm as
    // current.
    entries.sort_by_key(|entry| is_hidden_shim_name(&entry.file_name()));
    desired.extend(
        entries
            .iter()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .map(shim_filename_key),
    );
    let metadata_start = entries.partition_point(|entry| !is_hidden_shim_name(&entry.file_name()));
    let metadata = entries.split_off(metadata_start);
    // Windows can refuse to replace or delete a shim another process holds.
    // That must not keep the other shims from being published.
    let mut skipped = false;
    let mut remove_unless_locked = |path: &Path| -> Result<bool> {
        match remove_shim_with_rename_fallback(path) {
            Ok(()) => Ok(true),
            Err(err) if cfg!(windows) && is_windows_lock_error(&err) => {
                let system = dirs::system_shims();
                let flags = if file::storage_paths_eq(shims_dir, &system)
                    && !file::storage_paths_eq(&dirs::shims(), &system)
                {
                    "--system --force"
                } else {
                    "--force"
                };
                warn!("{err:#}. Close any process using it, then run `mise reshim {flags}`.");
                skipped = true;
                // Written now so that a later failure cannot leave the old
                // markers in charge. No shim mode has this name, so the next
                // reshim rebuilds the farm.
                file::write(shims_dir.join(".mode"), "incomplete")?;
                Ok(false)
            }
            Err(err) => Err(err),
        }
    };
    for entry in &entries {
        let source = entry.path();
        let destination = shims_dir.join(entry.file_name());
        let destination_exists = destination.exists() || destination.is_symlink();
        let destination_owned = is_hidden_shim_name(&entry.file_name())
            || known_owned.contains(&shim_filename_key(
                entry.file_name().to_string_lossy().into_owned(),
            ))
            || (destination_exists
                && (is_mise_shim(&destination, mise_bin)?
                    || symlink_target_names_mise(&destination)?));
        if destination_exists
            && !prune_unmanaged
            && !destination_owned
            && !files_identical(&source, &destination).unwrap_or(false)
        {
            warn!(
                "not replacing unmanaged file in shims directory: {}",
                display_path(&destination)
            );
            continue;
        }
        if cfg!(windows) && destination_exists && !remove_unless_locked(&destination)? {
            continue;
        }
        // Rename replaces a same-named file atomically. A publication error
        // therefore leaves that live shim untouched; an interrupted rebuild can
        // leave a mixture of old and new shims, but never evacuates the farm.
        fs::rename(&source, &destination).wrap_err_with(|| {
            format!(
                "failed to publish shim {} to {}",
                display_path(&source),
                display_path(&destination)
            )
        })?;
    }

    // A shared executable directory can contain arbitrary user and package
    // manager files. Only prune entries that can be identified as mise shims.
    // Mise's default, dedicated farms retain their historical full cleanup.
    for shim in list_shims_in(shims_dir)?.difference(&desired) {
        let path = shims_dir.join(shim);
        if prune_unmanaged || prune_entries.contains(shim) {
            if cfg!(windows) {
                remove_unless_locked(&path)?;
            } else {
                file::remove_all(&path)?;
            }
        }
    }
    if !skipped {
        for entry in &metadata {
            let destination = shims_dir.join(entry.file_name());
            if cfg!(windows) && destination.exists() {
                remove_shim_with_rename_fallback(&destination)?;
            }
            fs::rename(entry.path(), &destination)
                .wrap_err_with(|| format!("failed to publish {}", display_path(&destination)))?;
        }
    }

    if let Err(err) = staging.close() {
        warn!("failed to remove shim staging directory: {err}");
    }
    Ok(())
}

fn is_dedicated_shims_dir(path: &Path) -> bool {
    matches_unredirected_dedicated_dir(path, &dirs::DATA.join("shims"))
        || matches_unredirected_dedicated_dir(path, &env::MISE_SYSTEM_DATA_DIR.join("shims"))
}

fn matches_unredirected_dedicated_dir(path: &Path, dedicated: &Path) -> bool {
    if !file::paths_eq(path, dedicated) {
        return false;
    }
    let Some((parent, file_name)) = path.parent().zip(path.file_name()) else {
        return false;
    };
    match (dunce::canonicalize(path), dunce::canonicalize(parent)) {
        (Ok(resolved), Ok(resolved_parent)) => {
            file::paths_eq(&resolved, &resolved_parent.join(file_name))
        }
        _ => false,
    }
}

fn files_identical(a: &Path, b: &Path) -> Result<bool> {
    if a.is_symlink() || b.is_symlink() {
        return Ok(a.is_symlink() && b.is_symlink() && fs::read_link(a)? == fs::read_link(b)?);
    }
    if !a.is_file() || !b.is_file() {
        return Ok(false);
    }
    if fs::metadata(a)?.len() != fs::metadata(b)?.len() {
        return Ok(false);
    }
    Ok(fs::read(a)? == fs::read(b)?)
}

fn read_file_prefix(path: &Path) -> Result<Vec<u8>> {
    let mut contents = Vec::new();
    fs::File::open(path)?
        .take(SHIM_SCRIPT_INSPECTION_LIMIT)
        .read_to_end(&mut contents)?;
    Ok(contents)
}

fn is_mise_dispatcher_name(name: &str) -> bool {
    if cfg!(windows) {
        name.eq_ignore_ascii_case("mise") || name.eq_ignore_ascii_case("mise.exe")
    } else {
        name == "mise"
    }
}

fn resolved_symlink_target(path: &Path) -> Result<Option<PathBuf>> {
    if !path.is_symlink() {
        return Ok(None);
    }
    let target = fs::read_link(path)?;
    Ok(Some(if target.is_absolute() {
        target
    } else {
        path.parent().unwrap_or_else(|| Path::new(".")).join(target)
    }))
}

fn symlink_target_names_mise(path: &Path) -> Result<bool> {
    Ok(resolved_symlink_target(path)?.is_some_and(|target| {
        // After an install-script pin change the previous binary may already be gone.
        // Only recognize pins in the default, localized and legacy cache locations, never
        // arbitrary links to commands such as mise-wrapper.sh in a shared bin dir.
        #[cfg(target_os = "linux")]
        if is_bootstrap_binary(&target)
            && let Some(parent) = target.parent()
            && [
                dirs::DATA.join("bootstrap"),
                dirs::DATA.to_path_buf(),
                env::XDG_CACHE_HOME.join("mise"),
            ]
            .iter()
            .any(|dir| file::same_file(parent, dir))
        {
            return true;
        }
        target
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_mise_dispatcher_name)
    }))
}

/// Whether `path` is one of mise's shims, judged by the file itself. The shims directory can be
/// a shared one such as `~/.local/bin`, so the directory a file is in does not say.
///
/// The native launcher of a `mise generate task-stubs` stub is the same executable as an `exe`
/// shim. It runs its task, not a tool, so it is not a shim.
pub fn is_shim_file(path: &Path) -> bool {
    (is_mise_shim(path, &env::MISE_BIN).unwrap_or(false)
        || symlink_target_names_mise(path).unwrap_or(false))
        && !is_task_stub_launcher(path)
}

/// Whether starting `path`, a program other than mise, starts one of mise's shims: it is one, or
/// leads to one or to mise through links.
pub fn leads_to_shim(path: &Path) -> bool {
    if is_shim_file(path) {
        return true;
    }
    let resolved = file::canonicalize_or_self(path);
    is_shim_file(&resolved)
        || resolved
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_mise_dispatcher_name)
        || same_file::is_same_file(&resolved, &*env::MISE_BIN).unwrap_or(false)
}

/// Whether `program` is a rustup `rust-analyzer` proxy. What it runs depends on whether the active
/// toolchain has that component, see [`rust_analyzer_proxy_path`].
pub fn is_rust_analyzer_proxy(program: &Path) -> bool {
    // A bare name is one no lookup resolved. The files of that name in the working directory are
    // not what it would run.
    let is_path = program
        .parent()
        .is_some_and(|dir| !dir.as_os_str().is_empty());
    is_path
        && program
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| command_name_without_exe_suffix(name) == RUST_ANALYZER)
        && crate::plugins::core::rust::is_rustup_proxy(program, &rustup_beside(program))
}

const RUST_ANALYZER: &str = "rust-analyzer";

fn rustup_beside(program: &Path) -> PathBuf {
    program.with_file_name(format!("rustup{}", std::env::consts::EXE_SUFFIX))
}

/// The `PATH` to run `proxy`, a rustup `rust-analyzer` proxy, with when its toolchain has no
/// rust-analyzer: `path` without the directories where that name is one of mise's shims. None
/// when `proxy` can run with `path` as it is.
///
/// Such a proxy runs the first other `rust-analyzer` on `PATH`. For mise's shim that is no
/// fallback: the shim resolves to the same proxy, and the two start each other until rustup gives
/// up. A proxy whose toolchain has the component keeps the shims, which rust-analyzer's own
/// children may need.
///
/// Asks rustup with this process's environment, so call it once that is the program's. `args` are
/// the proxy's, whose first may select a toolchain, as in `rust-analyzer +nightly`. A `sandboxed`
/// proxy goes without the shims either way: asking would run rustup outside the sandbox.
pub fn rust_analyzer_proxy_path(
    proxy: &Path,
    args: &[OsString],
    sandboxed: bool,
    path: &OsStr,
) -> Option<OsString> {
    let shimless = path_without_shims_of(RUST_ANALYZER, path)?;
    let toolchain = args
        .first()
        .and_then(|arg| arg.to_str())
        .and_then(|arg| arg.strip_prefix('+'));
    if !sandboxed
        && crate::plugins::core::rust::rustup_has_bin(
            &rustup_beside(proxy),
            toolchain,
            RUST_ANALYZER,
        )
    {
        return None;
    }
    debug!("hiding mise's rust-analyzer shim from rustup");
    Some(shimless)
}

/// `path` without the directories where `name` is one of mise's shims, or None if it has none.
/// Also None if it has no others: many programs take an empty `PATH` for the working directory.
/// On Windows a shim is `name` with any of the extensions the shim modes give it.
fn path_without_shims_of(name: &str, path: &OsStr) -> Option<OsString> {
    let extensions: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd"]
    } else {
        &[""]
    };
    let dirs = std::env::split_paths(path).collect_vec();
    let kept = dirs
        .iter()
        .filter(|dir| {
            !extensions.iter().any(|ext| {
                let bin = dir.join(format!("{name}{ext}"));
                bin.is_file() && leads_to_shim(&bin)
            })
        })
        .collect_vec();
    if kept.is_empty() || kept.len() == dirs.len() {
        return None;
    }
    std::env::join_paths(kept).ok()
}

/// Whether `path` is the native launcher of a `mise generate task-stubs` stub. The launcher is a
/// copy of `mise-shim.exe`, which tells its two jobs apart by the stub beside it, named as the
/// launcher is without its extension. This reads the same file, and only for an `.exe`: no other
/// shim is a launcher, and a `file`-mode `.cmd` shim has its shell script under that name.
fn is_task_stub_launcher(path: &Path) -> bool {
    let is_native = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
    if !is_native || path.is_symlink() {
        return false;
    }
    // A file that fills the limit is not a stub the launcher can run, so it is not read further.
    let mut contents = String::new();
    fs::File::open(path.with_extension(""))
        .and_then(|stub| stub.take(TASK_STUB_MAX_LEN).read_to_string(&mut contents))
        .is_ok_and(|len| (len as u64) < TASK_STUB_MAX_LEN)
        && is_generated_task_stub(&contents)
}

/// More bytes than a task stub the native launcher can run has. The launcher starts
/// `<mise-bin> run <task>`, and a Windows command line holds 32,767 UTF-16 units. One unit is at
/// most three bytes of UTF-8 in the stub, or four for a `'` the stub writes as `'\''`. The rest
/// of the stub is under a hundred bytes.
const TASK_STUB_MAX_LEN: u64 = 4 * 32_767 + 1024;

/// Whether `contents` is a stub `mise generate task-stubs` wrote.
pub fn is_generated_task_stub(contents: &str) -> bool {
    let mut lines = contents.lines();
    matches!(lines.next(), Some("#!/bin/sh"))
        && matches!(lines.next(), Some("# generated by mise task-stubs"))
        && lines
            .next()
            .and_then(|line| line.strip_prefix("exec "))
            .and_then(|line| line.strip_suffix(" \"$@\""))
            .is_some_and(|line| line.contains(" run "))
        && lines.next().is_none()
}

fn is_mise_shim(path: &Path, mise_bin: &Path) -> Result<bool> {
    let dedicated = path.parent().is_some_and(is_dedicated_shims_dir);
    is_mise_shim_in(path, mise_bin, dedicated)
}

fn is_mise_shim_in(path: &Path, mise_bin: &Path, dedicated: bool) -> Result<bool> {
    if !dedicated
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_mise_dispatcher_name)
    {
        // A package manager may install mise itself as a symlink in a shared
        // directory. It is the dispatcher, not one of its shims. In mise's own
        // dedicated shims dir nothing else can live there, so a `mise` entry
        // is a shim (a tool may legitimately provide a `mise` binary) and must
        // be recognized or doctor reports it as missing forever.
        return Ok(false);
    }
    if path.is_symlink() {
        let target = resolved_symlink_target(path)?.expect("symlink target");
        return Ok(file::paths_eq(
            &file::canonicalize_or_self(&target),
            &file::canonicalize_or_self(mise_bin),
        ));
    }

    #[cfg(windows)]
    {
        if !path.is_file() {
            return Ok(false);
        }
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        if is_dedicated_shims_dir(parent) {
            // Preserve the existing upgrade behavior in mise's dedicated
            // farms. Native copies from an older mise cannot be identified by
            // their contents after mise-shim.exe changes. Use the same
            // unredirected check as pruning so a junction to a shared bin
            // directory never grants ownership of every regular file there.
            return Ok(true);
        }

        let is_script = path.extension().is_none()
            || path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd"));
        let contents = if is_script {
            read_file_prefix(path).unwrap_or_default()
        } else {
            Vec::new()
        };
        if is_generated_shell_shim(&contents)
            || is_generated_windows_file_shim_contents(path, &contents)
        {
            return Ok(true);
        }
        let matches_mise = files_identical(path, mise_bin).unwrap_or(false);
        let matches_launcher = find_mise_shim_bin(mise_bin)
            .is_some_and(|launcher| files_identical(path, &launcher).unwrap_or(false));
        if matches_mise || matches_launcher {
            return Ok(true);
        }
        let contents = if is_script {
            contents
        } else {
            fs::read(path).unwrap_or_default()
        };
        Ok(has_mise_native_shim_fingerprint(&contents))
    }

    #[cfg(not(windows))]
    {
        if !path.is_file() {
            return Ok(false);
        }
        Ok(is_generated_shell_shim(
            &read_file_prefix(path).unwrap_or_default(),
        ))
    }
}

#[cfg(any(windows, test))]
fn bytes_contain(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

#[cfg(any(windows, test))]
fn has_mise_native_shim_fingerprint(contents: &[u8]) -> bool {
    bytes_contain(contents, NATIVE_SHIM_MARKER)
        // Transition shims made by mise versions predating the stable marker.
        || (bytes_contain(
            contents,
            b"mise-shim: failed to determine executable path",
        ) && bytes_contain(contents, b"mise-shim: failed to execute mise"))
        || (bytes_contain(contents, b"__MISE_SHIM_PATH")
            && bytes_contain(contents, b"recursive shim invocation detected")
            && bytes_contain(contents, b"mise x --"))
}

#[cfg(test)]
fn is_generated_windows_file_shim(path: &Path) -> bool {
    fs::read(path).is_ok_and(|contents| is_generated_windows_file_shim_contents(path, &contents))
}

#[cfg(any(windows, test))]
fn is_generated_windows_file_shim_contents(path: &Path, contents: &[u8]) -> bool {
    let Some(name) = path.file_stem().and_then(|name| name.to_str()) else {
        return false;
    };
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd"))
    {
        contents.starts_with(GENERATED_WINDOWS_CMD_SHIM_HEADER.as_bytes())
            || contents == windows_file_shim_body(name).as_bytes()
            || is_legacy_windows_cmd_shim(contents)
    } else if path.extension().is_none() {
        if contents.starts_with(GENERATED_WINDOWS_BASH_SHIM_HEADER.as_bytes()) {
            return true;
        }
        #[cfg(windows)]
        return contents == bash_shim_script(name).as_bytes();
        #[cfg(not(windows))]
        return false;
    } else {
        false
    }
}

#[cfg(any(windows, test))]
fn is_legacy_windows_cmd_shim(contents: &[u8]) -> bool {
    let normalized = String::from_utf8_lossy(contents).replace("\r\n", "\n");
    matches!(
        normalized.as_str(),
        "@echo off\nsetlocal\nmise x -- %*\n" | "@echo off\nsetlocal\nmise x -- %*"
    )
}

/// Create wrappers needed by a runtime toolset without removing another task's wrappers.
pub fn ensure_command_wrapper_shims(config: &Config, ts: &Toolset) -> Result<()> {
    ensure_command_wrapper_shims_for(&config.config_files, ts)
}

/// `ensure_command_wrapper_shims` for the wrappers of a given set of config files, such as a
/// monorepo task's own config hierarchy.
pub fn ensure_command_wrapper_shims_for(
    config_files: &crate::config::ConfigMap,
    ts: &Toolset,
) -> Result<()> {
    let wrappers = load_command_wrappers(
        config_files,
        ts.versions.values().flat_map(|versions| &versions.requests),
    )?;
    validate_wrapper_names(wrappers.keys())?;
    if wrappers.is_empty() {
        return Ok(());
    }
    // Every `mise x`, task and shim comes through here, nearly always with nothing to write.
    // Finding the mise executable walks `PATH`, so it waits until a shim is missing. Only
    // Windows names a shim after the executable (its shim mode), so only there it comes first.
    #[cfg(not(windows))]
    if bootstrap_shims_current(
        &dirs::COMMAND_WRAPPERS,
        &wrappers
            .keys()
            .flat_map(|name| platform_shim_names(Path::new(""), name))
            .collect(),
        false,
    ) {
        return Ok(());
    }
    let Some(mise_bin) = shim_target()? else {
        return Ok(());
    };
    let shims = wrappers
        .keys()
        .flat_map(|name| platform_shim_names(&mise_bin, name))
        .collect();
    if let Some(error) =
        write_bootstrap_shims(&mise_bin, &dirs::COMMAND_WRAPPERS, &shims, cfg!(windows))?
    {
        return Err(error);
    }
    Ok(())
}

/// Wrappers defined by tracked configs outside the current directory.
struct TrackedWrappers {
    wrappers: IndexMap<String, crate::config::CommandWrapper>,
    /// A tracked config whose wrappers could not be read: one this process does not trust, or
    /// one that fails to load. It may want any wrapper, so none may be removed.
    unknown: Option<PathBuf>,
}

/// Wrappers defined by tracked configs outside the current directory. Explicit
/// `[wrappers]` are read per file. The built-in rust wrapper looks at the tool
/// requests of every config together, since `mr-boxington` may be declared in a
/// different file (e.g. globally) than `rust`. A tracked config that fails to
/// load is skipped: it must not break a reshim run from somewhere else. It is
/// reported as `unknown` instead.
async fn tracked_command_wrappers(
    config: &Config,
    current_requests: Vec<&crate::toolset::ToolRequest>,
) -> Result<TrackedWrappers> {
    let tracked = config.get_tracked_config_files_quietly().await?;
    let mut unknown = tracked
        .unread
        .into_keys()
        .find(|path| !config.config_files.contains_key(path));
    let tracked = tracked.files;
    let mut out = IndexMap::new();
    let mut request_sets = vec![];
    for (path, cf) in &tracked {
        if config.config_files.contains_key(path) {
            continue;
        }
        let one: ConfigMap = std::iter::once((path.clone(), cf.clone())).collect();
        match load_command_wrappers(&one, std::iter::empty()) {
            Ok(wrappers) => out.extend(wrappers),
            Err(err) => {
                debug!("skipping wrappers of {}: {err:#}", display_path(path));
                unknown.get_or_insert_with(|| path.clone());
            }
        }
        // Tools may fail to resolve here (e.g. templates that need that
        // project's env); the explicit wrappers above are kept regardless.
        match cf.to_tool_request_set() {
            Ok(set) => request_sets.push((path, set)),
            Err(err) => {
                debug!("ignoring tools of {}: {err:#}", display_path(path));
                unknown.get_or_insert_with(|| path.clone());
            }
        }
    }
    // `add_rust_wrapper` decides per toolset, so judge each project's own `rust`; only the
    // `mr-boxington` provider may come from another config (e.g. the global one).
    let mbx = crate::args::BackendArg::from("mr-boxington");
    let is_mbx = |tool: &crate::toolset::ToolRequest| {
        tool.ba().short == mbx.short || tool.ba().full() == mbx.full()
    };
    // `add_rust_wrapper` only needs to know that some supported provider exists, so find one
    // once; passing every provider request to every set is quadratic in tracked configs.
    let mbx_request = current_requests
        .into_iter()
        .chain(
            request_sets
                .iter()
                .flat_map(|(_, set)| set.tools.values().flatten()),
        )
        .find(|tool| is_mbx(tool) && tool.is_os_supported());
    for (path, set) in &request_sets {
        let own: Vec<&crate::toolset::ToolRequest> = set.tools.values().flatten().collect();
        let requests = own.iter().copied().chain(mbx_request);
        // Its `mr-boxington` may come from a config this process cannot see, so
        // whether it wants `cargo` is unknown.
        if let Err(err) = crate::config::command_wrapper::add_rust_wrapper(&mut out, requests) {
            debug!(
                "skipping tracked rust wrapper of {}: {err:#}",
                display_path(path)
            );
            unknown.get_or_insert_with(|| (*path).clone());
        }
    }
    Ok(TrackedWrappers {
        wrappers: out,
        unknown,
    })
}

async fn sync_command_wrapper_shims(
    config: &Config,
    ts: &Toolset,
    mise_bin: &Path,
    force: bool,
    mode_marker: &Path,
) -> Result<()> {
    let mut wrappers = load_command_wrappers(
        &config.config_files,
        ts.versions.values().flat_map(|versions| &versions.requests),
    )?;
    // Wrappers live in one shared directory, so a reshim must keep those other
    // projects define, as it does for their tool shims (#14277). A shim left
    // behind for a project that is not active falls through to the next PATH
    // entry. Only wrapper names matter here, so the first definition wins.
    validate_wrapper_names(wrappers.keys())?;
    let tracked = tracked_command_wrappers(
        config,
        ts.versions
            .values()
            .flat_map(|versions| &versions.requests)
            .collect(),
    )
    .await?;
    for (name, wrapper) in tracked.wrappers {
        if wrappers.contains_key(&name) {
            continue;
        }
        // Another project's bad name must not fail this project's reshim.
        let candidate = wrappers.keys().chain(std::iter::once(&name));
        if let Err(err) = validate_wrapper_names(candidate) {
            debug!("skipping tracked command wrapper {name:?}: {err:#}");
            continue;
        }
        wrappers.insert(name, wrapper);
    }
    // Every mise process on the machine execs wrappers from this one
    // directory, so it is never removed or emptied while a wrapper is still
    // wanted: writers take its lock, a forced rebuild replaces each wanted
    // shim with a rename, and only unwanted shims are deleted.
    let wrappers_dir = &*dirs::COMMAND_WRAPPERS;
    if wrappers.is_empty() && !wrappers_dir.is_dir() {
        return Ok(());
    }
    let _lock = shim_dir_lock(wrappers_dir).lock()?;
    file::create_dir_all(wrappers_dir)?;
    remove_stale_wrapper_staging(wrappers_dir);

    let mut desired = HashSet::new();
    for name in wrappers.keys() {
        desired.extend(platform_shim_names(mise_bin, name));
    }
    let actual = list_shims_in(wrappers_dir)?;
    let mut to_publish = BTreeSet::new();
    for name in &desired {
        if force
            || !actual.contains(name)
            || !is_current_owned_mise_shim(&wrappers_dir.join(name), mise_bin)?
        {
            to_publish.insert(name);
        }
    }
    if !to_publish.is_empty() {
        let staging = tempfile::Builder::new()
            .prefix(WRAPPER_STAGING_PREFIX)
            .tempdir_in(wrappers_dir)
            .wrap_err_with(|| {
                format!(
                    "failed to create wrapper staging directory in {}",
                    display_path(wrappers_dir)
                )
            })?;
        for shim in to_publish {
            let source = staging.path().join(shim);
            add_shim(mise_bin, &source, shim)?;
            let destination = wrappers_dir.join(shim);
            // Rename replaces a same-named wrapper atomically, so a concurrent
            // exec finds either the old wrapper or the new one. Windows refuses
            // to replace a wrapper that is running; only then is it moved
            // aside first.
            let publish = || fs::rename(&source, &destination);
            let mut published = publish();
            if published.is_err() && cfg!(windows) && destination.exists() {
                if !remove_wrapper_unless_locked(&destination)? {
                    // The stale wrapper stays, so only a rebuild replaces it. Record
                    // that now, before a later wrapper can fail.
                    file::write(mode_marker, "incomplete")?;
                    continue;
                }
                published = publish();
            }
            published.wrap_err_with(|| {
                format!(
                    "failed to publish wrapper {} to {}",
                    display_path(&source),
                    display_path(&destination)
                )
            })?;
        }
        if let Err(err) = staging.close() {
            warn!("failed to remove wrapper staging directory: {err}");
        }
    }
    // A project this process cannot read may be running one of the wrappers it
    // does not know about: a reshim from another directory, or by a process that
    // does not share the trust given to that project through
    // `MISE_TRUSTED_CONFIG_PATHS`, used to delete a running task's `cargo`.
    // Leaving an unwanted wrapper costs nothing, since a project without it
    // skips the shim, so keep them all until every tracked config can be read.
    if let Some(path) = &tracked.unknown {
        debug!(
            "keeping every command wrapper: the wrappers of {} are unknown",
            display_path(path)
        );
        return Ok(());
    }
    for shim in actual.difference(&desired) {
        let path = wrappers_dir.join(shim);
        if cfg!(windows) {
            remove_wrapper_unless_locked(&path)?;
        } else {
            file::remove_all(&path)?;
        }
    }
    // With no wrapper wanted, drop the directory so activation stops putting it
    // on PATH. Writers create it under the same lock, so none is mid-write. On
    // Unix it goes whole, with any hidden wrapper the listing skips; on Windows
    // a running wrapper's `.old` copy cannot be deleted and keeps it.
    if !desired.is_empty() {
        return Ok(());
    }
    if !cfg!(windows) {
        return file::remove_all(wrappers_dir);
    }
    // The shim listing skips `.old` copies, so drop them here; one whose
    // wrapper is still running stays locked and is left.
    if let Ok(entries) = wrappers_dir.read_dir() {
        for entry in entries.flatten() {
            if entry.path().extension().is_some_and(|ext| ext == "old") {
                let _ = fs::remove_file(entry.path()); // best-effort
            }
        }
    }
    if let Err(err) = fs::remove_dir(wrappers_dir)
        && !matches!(
            err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
        )
    {
        return Err(err).wrap_err_with(|| {
            format!(
                "failed to remove wrapper directory: {}",
                display_path(wrappers_dir)
            )
        });
    }
    Ok(())
}

/// Only a reshim holding the wrapper directory's lock stages wrappers, so a
/// staging directory found under that lock was left by a reshim that died
/// mid-publish. Left alone it would also keep the directory from ever being
/// removed once no wrapper is wanted.
fn remove_stale_wrapper_staging(wrappers_dir: &Path) {
    let Ok(entries) = fs::read_dir(wrappers_dir) else {
        return;
    };
    for entry in entries.flatten() {
        // A wrapper may itself be named with the prefix; only a directory is
        // staging.
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(WRAPPER_STAGING_PREFIX)
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        if let Err(err) = file::remove_all(entry.path()) {
            warn!("failed to remove stale wrapper staging directory: {err:#}");
        }
    }
}

pub fn command_names_eq(a: &str, b: &str) -> bool {
    if cfg!(macos) {
        a.to_lowercase() == b.to_lowercase()
    } else {
        a == b
    }
}

pub fn command_name_without_exe_suffix(bin_name: &str) -> &str {
    let suffix = std::env::consts::EXE_SUFFIX;
    if suffix.is_empty() {
        return bin_name;
    }
    let suffix_start = bin_name.len().saturating_sub(suffix.len());
    match (bin_name.get(..suffix_start), bin_name.get(suffix_start..)) {
        (Some(name), Some(actual_suffix)) if actual_suffix.eq_ignore_ascii_case(suffix) => name,
        _ => bin_name,
    }
}

fn validate_wrapper_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        bail!("invalid command wrapper name: {name:?}");
    }
    if cfg!(windows) && name.contains('.') {
        bail!("command wrapper names cannot contain dots on Windows: {name:?}");
    }
    Ok(())
}

pub fn validate_wrapper_names<'a>(names: impl IntoIterator<Item = &'a String>) -> Result<()> {
    let mut normalized = HashSet::new();
    for name in names {
        validate_wrapper_name(name)?;
        if cfg!(macos) && !normalized.insert(name.to_lowercase()) {
            bail!("command wrapper names collide on macOS after case normalization: {name:?}");
        }
    }
    Ok(())
}

/// The mise executable to re-invoke from a subprocess.
///
/// [`env::MISE_BIN`] already follows a tool shim's link back to mise. A shim it cannot follow (a
/// Windows hardlink) still names the tool, so look for mise on PATH then.
pub fn running_mise_bin() -> PathBuf {
    let mise_bin = env::MISE_BIN.clone();
    if env::is_mise_path(&mise_bin) {
        return mise_bin;
    }
    mise_bin_for_shims()
}

/// The mise executable to write shims for, made absolute (a relative shim target does not
/// work), or `None` after a warning when that is not mise.
///
/// Every shim runs this path, so a target that is not mise breaks every command at once: a tool
/// shim as the target makes each shim a link to itself (#15742). Leaving the shims as they are
/// is better than that.
fn shim_target() -> Result<Option<PathBuf>> {
    let mise_bin = mise_bin_for_shims().absolutize()?.into_owned();
    if env::is_mise_path(&mise_bin) {
        return Ok(Some(mise_bin));
    }
    warn!(
        "not writing shims: {} is not the mise executable; put mise on PATH and run `mise reshim`",
        display_path(&mise_bin)
    );
    Ok(None)
}

/// Resolve the mise executable that Unix symlink shims should target.
///
/// Snap exposes applications through `/snap/bin`, where each command is a symlink to the
/// `snap` dispatcher. That dispatcher identifies the application from argv[0], so invoking it
/// through a mise shim named `node`, `python`, etc. runs the snap CLI instead of mise. Point Snap
/// shims at the payload beneath its refresh-stable `current` symlink instead. For other package
/// managers, retain the PATH-visible executable so their stable launcher survives upgrades.
pub fn mise_bin_for_shims() -> PathBuf {
    if let Some(snap) = env::var_path("SNAP")
        && let Some(bin) = snap_mise_bin(&env::MISE_BIN, &snap)
    {
        return bin;
    }
    let Some(launcher) = file::which_no_shims("mise") else {
        return env::MISE_BIN.clone();
    };
    // The generated install script runs mise-<version> with its own path as argv[0].
    // A shim through that script fails Linux's same-file check in with_executed_name
    // (#18210). Check the launcher itself: a shim-triggered install or re-exec
    // can rebuild these links without passing through the wrapper again.
    #[cfg(target_os = "linux")]
    if let Ok(exe) = env::current_exe()
        && is_bootstrap_binary(&exe)
        && is_install_script(&launcher, &exe).unwrap_or(false)
    {
        return exe;
    }
    launcher
}

#[cfg(target_os = "linux")]
fn is_bootstrap_binary(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.strip_prefix("mise-"))
        .is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()))
}

#[cfg(target_os = "linux")]
fn is_install_script(path: &Path, exe: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::FileExt;

    let script = file::open_regular_file(path)?;
    let mut magic = [0; 2];
    script.read_exact_at(&mut magic, 0)?;
    if &magic != b"#!" {
        return Ok(false);
    }
    // Only the final exec matters. Never evaluate the script or take a target path from it.
    let len = script.metadata()?.len();
    let mut tail = [0; 256];
    let offset = len.saturating_sub(tail.len() as u64);
    let tail = &mut tail[..(len - offset) as usize];
    script.read_exact_at(tail, offset)?;
    let last = tail
        .trim_ascii_end()
        .rsplit(|&c| c == b'\n')
        .next()
        .unwrap_or_default();
    if last == br#"exec -a "$0" "$MISE_INSTALL_PATH" "$@""# {
        return Ok(true);
    }
    // Vendored wrappers may spell out the cached executable directly.
    let Some(words) = std::str::from_utf8(last)
        .ok()
        .and_then(|line| shell_words::split(line).ok())
    else {
        return Ok(false);
    };
    let [exec, flag, argv0, bin, args] = words.as_slice() else {
        return Ok(false);
    };
    let bin = Path::new(bin);
    Ok(exec == "exec"
        && flag == "-a"
        && argv0 == "$0"
        && args == "$@"
        && bin.is_absolute()
        && file::same_file(bin, exe))
}

fn snap_mise_bin(mise_bin: &Path, snap: &Path) -> Option<PathBuf> {
    let relative = mise_bin
        .strip_prefix(snap)
        .map(Path::to_path_buf)
        .or_else(|_| {
            let mise_bin = file::canonicalize_or_self(mise_bin);
            let snap = file::canonicalize_or_self(snap);
            mise_bin.strip_prefix(snap).map(Path::to_path_buf)
        })
        .ok()?;
    let snap_mount = snap.parent()?;
    Some(snap_mount.join("current").join(relative))
}

/// Removes a Windows command wrapper. One that another process holds is left in place with a
/// warning, returning `false`, so that the other wrappers are still handled.
fn remove_wrapper_unless_locked(path: &Path) -> Result<bool> {
    match remove_shim_with_rename_fallback(path) {
        Ok(()) => Ok(true),
        Err(err) if cfg!(windows) && is_windows_lock_error(&err) => {
            warn!("{err:#}. Close any process using it, then run `mise reshim --force`.");
            Ok(false)
        }
        Err(err) => Err(err),
    }
}

/// Remove a single shim file. On Windows, if deletion fails (e.g. because the
/// `.exe` is locked by another process), rename it to `<name>.old` so the path
/// is freed for a new shim. Old copies are cleaned up the next time the shim is
/// replaced, once nothing holds them.
fn remove_shim_with_rename_fallback(path: &Path) -> Result<()> {
    // First, try to clean up any leftover .old files from previous runs.
    // Unguarded, so a dangling `.old` link goes too.
    let mut free_old_path = None;
    for generation in 0..OLD_SHIM_GENERATIONS {
        let old_path = old_shim_path(path, generation);
        let _ = fs::remove_file(&old_path); // best-effort
        if free_old_path.is_none() && old_path.symlink_metadata().is_err() {
            free_old_path = Some(old_path);
        }
    }

    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if cfg!(windows) && is_lock_os_error(&e) => {
            // The file is locked by another process, rename it instead.
            trace!(
                "cannot delete locked shim {}, renaming to .old",
                display_path(path)
            );
            // An earlier copy that is still running keeps its name, so
            // each update takes the first name nothing holds.
            let old_path = free_old_path.unwrap_or_else(|| old_shim_path(path, 0));
            fs::rename(path, &old_path).wrap_err_with(|| {
                format!(
                    "failed to rename locked shim {} to {}",
                    display_path(path),
                    display_path(&old_path)
                )
            })?;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).wrap_err_with(|| format!("failed to remove shim: {}", display_path(path))),
    }
}

/// ERROR_ACCESS_DENIED (5) or ERROR_SHARING_VIOLATION (32): Windows' answers
/// for a file another process holds.
fn is_lock_os_error(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(5) | Some(32))
}

fn is_windows_lock_error(err: &jdx_err::Report) -> bool {
    err.chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(is_lock_os_error)
}

/// How many copies of one shim can be held open by processes at once.
const OLD_SHIM_GENERATIONS: u32 = 10;

/// `<name>.old`, then `<name>.mise-1.old`, `<name>.mise-2.old`, ... The numbered
/// names carry `mise` so that cleanup in a shared directory cannot match another
/// owner's file.
fn old_shim_path(path: &Path, generation: u32) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    if generation > 0 {
        name.push(format!(".mise-{generation}"));
    }
    name.push(".old");
    path.with_file_name(name)
}

/// Find the `mise-shim.exe` that ships beside the real `mise_bin` — following
/// symlinks/junctions — if there is one.
///
/// Not `#[cfg(windows)]`, unlike the shim code around it: `mise generate task-stubs
/// --windows-launcher=exe` asks the same question, and on a host where the answer is always `None`
/// that is the honest answer to report rather than a compile error to route around.
pub fn find_mise_shim_bin(mise_bin: &Path) -> Option<PathBuf> {
    // mise-shim.exe ships beside the real mise.exe, which may sit behind a
    // symlink or junction (dunce avoids the `\\?\` verbatim prefix)
    let real_bin = dunce::canonicalize(mise_bin).unwrap_or_else(|_| mise_bin.to_path_buf());
    if let Some(parent) = real_bin.parent() {
        let candidate = parent.join("mise-shim.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    // Fall back to searching PATH
    // Note: file::which on Windows checks extension only, not file existence,
    // so we must verify the file actually exists.
    file::which("mise-shim.exe").filter(|p| p.is_file())
}

/// A `mise-shim.exe` template older than the mise that copies "exe" shims from it.
///
/// Package managers replace `mise.exe` without always refreshing the `mise-shim.exe` beside it, and
/// `mise reshim --force` copies whatever template it finds, so every rebuilt shim keeps the old
/// launcher and its bugs (one older than 2026.7.8 has no recursion guard and loops forever through
/// a command wrapper, discussion #14494). Nothing else reports this: the `.version` marker in the
/// shims dir tracks the mise that ran reshim, not the template.
#[cfg(any(windows, test))]
pub struct StaleNativeShimTemplate {
    pub path: PathBuf,
    /// The mise release the template shipped with; `None` for a build older than the tag itself.
    pub version: Option<String>,
}

#[cfg(any(windows, test))]
impl StaleNativeShimTemplate {
    pub fn message(&self) -> String {
        let mise_version = env!("CARGO_PKG_VERSION");
        let age = match &self.version {
            Some(version) => format!("it is from mise {version}"),
            None => "it has no version tag, so it predates this check".to_string(),
        };
        format!(
            "mise-shim.exe at {} is older than mise {mise_version}: {age}\n\
             shims copied from it keep the old launcher, however often `mise reshim --force` runs\n\
             update mise with the package manager that installed it (or `mise self-update`) so mise-shim.exe is replaced too, then run `mise reshim --force`",
            display_path(&self.path)
        )
    }
}

/// The mise release embedded in a `mise-shim.exe`, or `None` for a shim built before mise tagged it.
#[cfg(any(windows, test))]
fn native_shim_version(contents: &[u8]) -> Option<String> {
    let prefix = NATIVE_SHIM_VERSION_PREFIX.trim().as_bytes();
    let is_release = |version: &str| {
        !version.is_empty()
            && version
                .split('.')
                .all(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
    };
    contents
        .windows(prefix.len())
        .enumerate()
        .filter(|(_, window)| *window == prefix)
        .find_map(|(start, _)| {
            let rest = &contents[start + prefix.len()..];
            let end = rest.iter().take(64).position(|b| *b == b'\n')?;
            std::str::from_utf8(&rest[..end])
                .ok()
                .filter(|version| is_release(version))
                .map(str::to_string)
        })
}

/// Whether the template at `path`, with these `contents`, is older than `mise_version`.
#[cfg(any(windows, test))]
fn stale_native_shim_template_from(
    path: &Path,
    contents: &[u8],
    mise_version: &str,
) -> Option<StaleNativeShimTemplate> {
    let version = native_shim_version(contents);
    let stale = version
        .as_deref()
        .is_none_or(|version| crate::version::version_lt(version, mise_version));
    stale.then(|| StaleNativeShimTemplate {
        path: path.to_path_buf(),
        version,
    })
}

/// The `mise-shim.exe` that "exe" shims for `mise_bin` are copied from, when it is older than this
/// mise. `None` outside "exe" mode, without a template (`effective_shim_mode` reports that), or when
/// the template is current.
#[cfg(windows)]
pub fn stale_native_shim_template(mise_bin: &Path) -> Option<StaleNativeShimTemplate> {
    if Settings::get().windows_shim_mode != "exe" {
        return None;
    }
    let path = find_mise_shim_bin(mise_bin)?;
    let contents = fs::read(&path).ok()?;
    stale_native_shim_template_from(&path, &contents, env!("CARGO_PKG_VERSION"))
}

/// Resolve the effective Windows shim mode, falling back to "file" if "exe" is
/// requested but mise-shim.exe is not available.
#[cfg(windows)]
fn effective_shim_mode(mise_bin: &Path) -> String {
    let mode = Settings::get().windows_shim_mode.clone();
    if mode == "exe" && find_mise_shim_bin(mise_bin).is_none() {
        // Once, not once per shim: this runs for every desired shim and for every shim written.
        warn_once!(
            "mise-shim.exe not found next to {} or on PATH, falling back to \"file\" shim mode",
            display_path(mise_bin)
        );
        return "file".to_string();
    }
    mode
}

/// Build the extension-less bash shim used on Windows in "file" mode (for Git
/// Bash/Cygwin). "exe" mode does not emit this — its native <tool>.exe is found
/// by those shells via `.exe` magic — so only "file" mode reaches this code.
///
/// The shim's directory can leak into WSL via the default Windows-PATH interop
/// (it is mounted under /mnt/c where every file is treated as executable), so WSL
/// runs this script natively. Calling the Windows `mise` from there either fails
/// with `exec: mise: not found` or, with a Linux mise present, recurses forever --
/// mise's loop guard only recognises its own shims dir, not the Windows one under
/// /mnt/c. So detect WSL, drop this shim's own directory from PATH, and exec a
/// native tool instead (or fail with a clear `<tool>: not found`). Outside WSL the
/// guard is inert, so Git Bash/Cygwin behaviour is unchanged. (#10299)
#[cfg(windows)]
fn bash_shim_script(tool: &str) -> String {
    formatdoc! {r#"
        #!/bin/bash
        # mise generated shim

        shim_dir=$(cd -- "$(dirname -- "$0")" && pwd -P)
        shim_path="$shim_dir/${{0##*/}}"
        if [ "${{__MISE_SHIM_PATH:-}}" = "$shim_path" ]; then
          echo "mise: recursive shim invocation detected for {tool}: $shim_path" >&2
          exit 1
        fi

        if [ -n "${{WSL_DISTRO_NAME:-}}" ] || [ -n "${{WSL_INTEROP:-}}" ] || [ -e /proc/sys/fs/binfmt_misc/WSLInterop ]; then
          new_path=
          # disable globbing so a PATH entry containing * ? [ is not expanded
          set -f
          IFS=:
          for p in $PATH; do
            [ "$p" = "$shim_dir" ] && continue
            new_path="${{new_path:+$new_path:}}$p"
          done
          unset IFS
          set +f
          export PATH="$new_path"
          exec {tool} "$@"
        fi

        export __MISE_SHIM_PATH="$shim_path"
        exec mise x -- {tool} "$@"
        "#}
}

/// The `.cmd` body for a `"file"`-mode shim: run `mise x -- <tool>` with the caller's arguments.
///
/// `%*` alone does not carry them. cmd.exe parses the whole command line before a batch file runs,
/// so calling one from PowerShell loses `& ^ | " < >` and expands `%VAR%` before `%*` ever expands.
/// Measured through a shim, every shape that arrives intact in `"exe"` mode arrives different here:
/// `c&d` runs `d` as a second command, `i^j` becomes `ij`, `a>b` writes a file called `b`, `e%OS%f`
/// becomes `eWindows_NTf`. The other three modes are native executables and are handed argv
/// directly, so this is the only mode that needs it.
///
/// The recovery is the one `windows_launcher_body` in `cli/generate` documents in full: what
/// cmd destroys on the way in it also keeps, in its `CMDCMDLINE` pseudo-variable, so the body
/// copies that out — `!CMDCMDLINE!` rather than `%CMDCMDLINE%`, which is substituted before special
/// characters are parsed and truncates at the first `&` — and passes it through the environment,
/// where cmd gets no second chance to parse it. mise re-splits it with the rules a native program's
/// runtime uses and substitutes the result for everything after [`env::LAUNCHER_ARGS_SENTINEL`].
///
/// The guard decides whether cmd was spawned *for* this shim. When it was not — an interactive
/// prompt, a `call` from another batch file — the shell already split the arguments as it would for
/// a native program, so `%*` is correct and the script must not `exit`, which would close the
/// caller's shell. When it was, `exit` (rather than `exit /b`) also stops cmd running whatever it
/// queued from the same line, which would otherwise be reported as the tool's exit code.
///
/// Kept separate from the launcher body rather than shared: this one runs its recursion guard
/// first, and the launcher's line layout is pinned by `is_generated_launcher`, which has no
/// business tracking shim changes. The names come from the same constants, and
/// `the_shim_body_carries_the_same_recovery` fails if the shapes drift.
///
/// Compiled on every platform, unlike the shim code around it, so the body itself is unit-tested
/// everywhere. It is public so that comparison can live beside the launcher, in the `mise` binary's
/// own tests, which `cfg(test)` on this library does not reach.
pub fn windows_file_shim_body(shim: &str) -> String {
    let raw = env::LAUNCHER_RAW_CMDLINE_ENV;
    let path = env::LAUNCHER_PATH_ENV;
    let sentinel = env::LAUNCHER_ARGS_SENTINEL;
    let shim_env = env::MISE_SHIM_PATH_ENV;
    let run = format!("mise x -- {shim} {sentinel} %*");
    [
        "@echo off",
        "rem mise generated shim",
        // `%~f0` is captured before delayed expansion is on, so a `!` in the path survives.
        "setlocal DisableDelayedExpansion",
        "set \"shim_path=%~f0\"",
        &format!("if /I \"%{shim_env}%\"==\"%shim_path%\" ("),
        &format!("  echo mise: recursive shim invocation detected for {shim}: %shim_path% 1>&2"),
        "  exit /b 1",
        ")",
        &format!("set \"{shim_env}=%shim_path%\""),
        "setlocal EnableDelayedExpansion",
        &format!("set \"{path}=!shim_path!\""),
        &format!("set \"{raw}=!CMDCMDLINE!\""),
        &format!("if \"!{raw}!\"==\"!{raw}:%{path}%=!\" goto mise_shim_fallback"),
        &run,
        "exit !ERRORLEVEL!",
        ":mise_shim_fallback",
        // Cleared, or a value inherited from an outer launcher would be recovered as this one's.
        &format!("set \"{raw}=\""),
        &format!("set \"{path}=\""),
        &run,
    ]
    .join("\r\n")
        + "\r\n"
}

#[cfg(windows)]
fn add_shim(mise_bin: &Path, symlink_path: &Path, shim: &str) -> Result<()> {
    match effective_shim_mode(mise_bin).as_ref() {
        "exe" => {
            // In "exe" mode every desired shim is a native <tool>.exe copy of
            // mise-shim.exe (see get_desired_shims). No extension-less bash shim is
            // emitted: Git Bash / Cygwin resolve a bare name to the .exe via their
            // `.exe` magic, so emitting one is redundant and only pollutes WSL via
            // /mnt/c PATH interop (#10299).
            let mise_shim_bin =
                find_mise_shim_bin(mise_bin).ok_or_else(|| err!("mise-shim.exe not found"))?;
            // Copy mise-shim.exe as <tool>.exe
            fs::copy(&mise_shim_bin, symlink_path).wrap_err_with(|| {
                err!(
                    "Failed to copy {} to {}",
                    display_path(&mise_shim_bin),
                    display_path(symlink_path)
                )
            })?;
            Ok(())
        }
        "file" => add_file_shim(symlink_path, shim),
        "hardlink" => fs::hard_link(mise_bin, symlink_path).wrap_err_with(|| {
            err!(
                "Failed to create hardlink from {} to {}",
                display_path(mise_bin),
                display_path(symlink_path)
            )
        }),
        "symlink" => {
            std::os::windows::fs::symlink_file(mise_bin, symlink_path).wrap_err_with(|| {
                err!(
                    "Failed to create symlink from {} to {}",
                    display_path(mise_bin),
                    display_path(symlink_path)
                )
            })
        }
        mode => bail!(
            "invalid windows_shim_mode value {mode:?}; expected one of: {}",
            mise_settings::setting_choices("windows_shim_mode").join(", ")
        ),
    }
}

/// Write one of the two scripts of a shim: `shim` is `<name>.cmd`, or `<name>` for Git
/// Bash/Cygwin. The other one is a file of its own (see [`shim_file_names`]). Any other dot is
/// part of the name.
#[cfg(windows)]
fn add_file_shim(symlink_path: &Path, shim: &str) -> Result<()> {
    let body = match shim.strip_suffix(".cmd") {
        Some(name) => windows_file_shim_body(name),
        None => bash_shim_script(shim),
    };
    file::write(symlink_path, body)
        .wrap_err_with(|| err!("Failed to write shim {}", display_path(symlink_path)))
}

#[cfg(unix)]
fn add_shim(mise_bin: &Path, symlink_path: &Path, _shim: &str) -> Result<()> {
    file::make_symlink(mise_bin, symlink_path).wrap_err_with(|| {
        err!(
            "Failed to create symlink from {} to {}",
            display_path(mise_bin),
            display_path(symlink_path)
        )
    })?;
    Ok(())
}

pub struct ShimDiffs {
    pub missing: BTreeSet<String>,
    pub extra: BTreeSet<String>,
    pub desired: HashSet<String>,
    statics: StaticShims,
    launchers: Vec<(String, PathBuf)>,
    owned: HashSet<String>,
}

impl ShimDiffs {
    /// Why tools that ask for static shims do not get them.
    pub fn static_problems(&self) -> &[String] {
        &self.statics.problems
    }
}

struct ActualShims {
    current: HashSet<String>,
    dedicated_present: HashSet<String>,
    owned: HashSet<String>,
    occupied: HashSet<String>,
    repairable: HashSet<String>,
}

fn calculate_shim_diffs(
    actual: &ActualShims,
    desired: &HashSet<String>,
    dedicated: bool,
) -> (BTreeSet<String>, BTreeSet<String>) {
    // In a shared executable directory, a same-named unmanaged entry is an
    // intentional collision, not a missing shim that reshim can repair. Treat
    // it as occupied so doctor and automatic post-install reshims stay quiet.
    let (missing, extra) = if dedicated {
        (
            desired
                .difference(&actual.dedicated_present)
                .cloned()
                .collect(),
            actual
                .dedicated_present
                .difference(desired)
                .cloned()
                .collect(),
        )
    } else {
        (
            desired
                .iter()
                .filter(|name| {
                    !actual.current.contains(*name)
                        && (!actual.occupied.contains(*name)
                            || actual.owned.contains(*name)
                            || actual.repairable.contains(*name))
                })
                .cloned()
                .collect(),
            actual.owned.difference(desired).cloned().collect(),
        )
    };
    (missing, extra)
}

// get_shim_diffs contrasts the actual shims on disk
// with the desired shims specified by the Toolset
pub async fn get_shim_diffs(
    config: &Arc<Config>,
    mise_bin: impl AsRef<Path>,
    toolset: &Toolset,
    shims_dir: &Path,
    scope: ShimScope,
    strict_lazy_bins: bool,
) -> Result<ShimDiffs> {
    let mise_bin = mise_bin.as_ref();
    let configured = ConfiguredTools::load(config, shims_dir, mise_bin, scope).await?;
    let (actual_shims, desired_shims) = tokio::join!(
        get_actual_shims(mise_bin, shims_dir),
        get_desired_shims(
            config,
            &configured,
            mise_bin,
            toolset,
            scope,
            strict_lazy_bins
        )
    );
    let (mut actual_shims, desired_shims) = (actual_shims?, desired_shims?);
    let mut statics = Box::pin(StaticShims::plan(
        config,
        &configured,
        &desired_shims,
        shims_dir,
    ))
    .await?;
    statics.keep_current(shims_dir);
    let desired_shims = desired_shims.names;
    // A plugin launcher that reshim would no longer publish is not the shim its name needs.
    let launchers = plugin_launchers(scope, &desired_shims, &configured.excluded)?;
    let launcher_names: HashSet<String> = launchers
        .iter()
        .map(|(name, _)| shim_name_key(name))
        .collect();
    for (name, _) in &launchers {
        statics.remove(name);
    }
    let stale: Vec<String> = desired_shims
        .iter()
        .filter(|name| {
            !launcher_names.contains(&shim_name_key(name))
                && (is_plugin_launcher(&shims_dir.join(name))
                    || statics.is_stale(shims_dir, name, mise_bin))
        })
        .cloned()
        .collect();
    for name in stale {
        actual_shims.current.remove(&name);
        actual_shims.dedicated_present.remove(&name);
    }
    let (missing, extra) = calculate_shim_diffs(
        &actual_shims,
        &desired_shims,
        is_dedicated_shims_dir(shims_dir),
    );
    time!("get_shim_diffs sizes: ({},{})", missing.len(), extra.len());
    Ok(ShimDiffs {
        missing,
        extra,
        desired: desired_shims,
        statics,
        launchers,
        owned: actual_shims.owned,
    })
}

async fn get_actual_shims(mise_bin: impl AsRef<Path>, shims_dir: &Path) -> Result<ActualShims> {
    let mise_bin = mise_bin.as_ref();
    let occupied = list_shims_in(shims_dir)?;
    let mut current = HashSet::new();
    let mut dedicated_present = HashSet::new();
    let mut owned = HashSet::new();
    let mut repairable = HashSet::new();
    for bin in &occupied {
        let path = shims_dir.join(bin);
        if is_mise_shim(&path, mise_bin).unwrap_or(false) {
            owned.insert(bin.clone());
            if is_current_owned_mise_shim(&path, mise_bin).unwrap_or(false) {
                current.insert(bin.clone());
            }
        } else if symlink_target_names_mise(&path).unwrap_or(false) {
            repairable.insert(bin.clone());
        }
        if !path.is_symlink() || current.contains(bin) {
            dedicated_present.insert(bin.clone());
        }
    }
    Ok(ActualShims {
        current,
        dedicated_present,
        owned,
        occupied,
        repairable,
    })
}

fn is_current_owned_mise_shim(path: &Path, mise_bin: &Path) -> Result<bool> {
    if !path.is_symlink() {
        return Ok(true);
    }
    let target = resolved_symlink_target(path)?.expect("symlink target");
    Ok(is_same_launcher(&target, mise_bin))
}

/// The standard directories for executables. Merged-usr distributions make some of them links to
/// others (`/usr/sbin -> bin`), so which one mise is found in depends only on the order of PATH.
const SYSTEM_BIN_DIRS: [&str; 6] = [
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
];

/// Whether a shim that points at `target` is as good as one that points at `mise_bin`.
///
/// Resolving both paths would be too loose. A shim that points through to the same binary but
/// bypasses the stable package-manager launcher must be migrated before the versioned path
/// disappears during an upgrade, and the same goes for a versioned directory behind a `current`
/// link. The paths therefore have to be equal, or the same file name in two system directories
/// that are one directory: an upgrade removes neither of those.
fn is_same_launcher(target: &Path, mise_bin: &Path) -> bool {
    is_same_launcher_in(target, mise_bin, &SYSTEM_BIN_DIRS.map(Path::new))
}

fn is_same_launcher_in(target: &Path, mise_bin: &Path, system_dirs: &[&Path]) -> bool {
    if file::paths_eq(target, mise_bin) {
        return true;
    }
    let (Some(target_dir), Some(mise_dir)) = (target.parent(), mise_bin.parent()) else {
        return false;
    };
    target.file_name() == mise_bin.file_name()
        && system_dirs.contains(&target_dir)
        && system_dirs.contains(&mise_dir)
        && file::same_file(target_dir, mise_dir)
}

pub(crate) fn list_executables_in_dir(dir: &Path) -> Result<HashSet<String>> {
    Ok(dir
        .read_dir()?
        .map(|bin| {
            let bin = bin?;
            let name = bin.file_name();
            if is_hidden_shim_name(&name) {
                return Ok(None);
            }
            // Executable files and symlinks to them. A symlink to a directory is not a command,
            // though the directory has the execute bit.
            let path = bin.path();
            if path.is_file() && file::is_executable(&path) {
                Ok(name.into_string().ok())
            } else {
                Ok(None)
            }
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect())
}

fn shim_filename_key(name: String) -> String {
    if cfg!(windows) {
        name.to_ascii_lowercase()
    } else {
        name
    }
}

fn list_shims_in(dir: &Path) -> Result<HashSet<String>> {
    Ok(dir
        .read_dir()?
        .map(|bin| {
            let bin = bin?;
            let name = bin.file_name();
            // skip dotfiles (e.g. .mode) — these are metadata, not shims
            if is_hidden_shim_name(&name) {
                return Ok(None);
            }
            // files and symlinks which are executable or extensionless files (Git Bash/Cygwin)
            if (file::is_executable(&bin.path()) || bin.path().extension().is_none())
                && (bin.file_type()?.is_file() || bin.file_type()?.is_symlink())
            {
                Ok(name.into_string().ok().map(shim_filename_key))
            } else {
                Ok(None)
            }
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect())
}

fn is_hidden_shim_name(name: &std::ffi::OsStr) -> bool {
    name.to_string_lossy().starts_with('.')
}

/// Whether existing shims were generated by a different mise version AND the
/// current shim mode produces version-dependent shim files. "exe"/"hardlink"
/// embed a literal copy of the mise/mise-shim binary; "file" writes a bash script
/// whose contents are baked into the mise binary as well (e.g. the WSL guard added
/// in #10299), so all three must rebuild on a version change to pick up script
/// changes — otherwise a normal reshim leaves the old script in place. "symlink"
/// only points at the mise binary (no embedded content), so it is never
/// version-stale. `prev == None` (no `.version` marker yet) heals installs that
/// predate the marker by forcing a one-time rebuild. See discussions #10022 and
/// #10299.
fn shim_version_stale(prev: Option<&str>, current: &str, shim_mode: &str) -> bool {
    if !matches!(shim_mode, "exe" | "hardlink" | "file") {
        return false;
    }
    prev.map(|p| p.trim() != current).unwrap_or(true)
}

fn shim_scope_contains_install(scope: ShimScope, install_path: &Path) -> bool {
    if scope == ShimScope::Both {
        return true;
    }
    let system_installs = Settings::get().system_installs_dir().to_path_buf();
    if file::storage_paths_eq(&system_installs, &dirs::INSTALLS) {
        return true;
    }
    let is_system = install_path.starts_with(system_installs);
    matches!(scope, ShimScope::System) == is_system
}

fn is_system_config(path: &Path) -> bool {
    crate::config::provenance::ConfigProvenance::from_path(path).scope()
        == crate::config::provenance::ConfigFileScope::System
}

/// Whether this process may not install the backend `request` names. Unlike a tool that
/// `disable_tools` lists, such a request stays in the toolset.
fn has_disabled_backend(request: &ToolRequest) -> bool {
    backend::is_disabled_backend_type(&request.ba().backend_type())
}

fn shim_scope_contains_request(scope: ShimScope, request: &crate::toolset::ToolRequest) -> bool {
    if scope == ShimScope::Both {
        return true;
    }
    let is_system = request.source().path().is_some_and(is_system_config);
    matches!(scope, ShimScope::System) == is_system
}

/// The names each tool's `exclude_bins` option keeps out of the shims directory, by the
/// tool's installs directory.
///
/// The directory serves every project, so one project must not take a shim away from
/// another: a name is excluded only when every config entry for the tool lists it.
#[derive(Default)]
struct ExcludedToolBins {
    /// The names each config entry for a tool lists, as [`shim_name_key`]s.
    by_tool: HashMap<PathBuf, Vec<BTreeSet<String>>>,
    /// Names that keep the shim they have, whatever the known entries exclude.
    kept: HashSet<String>,
}

impl ExcludedToolBins {
    /// Take one config entry for a tool into account.
    fn add_entry(&mut self, installs_path: &Path, bins: &BTreeSet<String>) {
        self.by_tool
            .entry(installs_path.to_path_buf())
            .or_default()
            .push(bins.iter().map(|bin| shim_name_key(bin)).collect());
    }

    /// Whether every config that lists the tool excludes the shim that goes by `names`.
    fn contains(&self, ba: &BackendArg, names: &[&str]) -> bool {
        let keys: Vec<String> = names.iter().map(|name| shim_name_key(name)).collect();
        !keys.iter().any(|key| self.kept.contains(key))
            && self.by_tool.get(ba.installs_path()).is_some_and(|entries| {
                entries
                    .iter()
                    .all(|excluded| keys.iter().any(|key| excluded.contains(key)))
            })
    }

    /// Whether `request`, of a config, a task or the command line, gets no shim that goes by
    /// `names`: it has to exclude it itself, and so does every config that lists the tool.
    fn excludes(&self, request: &ToolRequest, names: &[&str]) -> bool {
        let own = request.options().exclude_bins();
        if !names.iter().any(|name| shim_name_excluded(&own, name))
            || names
                .iter()
                .any(|name| self.kept.contains(&shim_name_key(name)))
        {
            return false;
        }
        let ba = installed_as(request);
        !self.by_tool.contains_key(ba.installs_path()) || self.contains(&ba, names)
    }

    /// The bootstrap shims of a lazy `request` that provides `bins`.
    ///
    /// Each config can name the command or its shim, which differ on Windows for a command
    /// with a dot: the shim of `python3.12` is `python3.exe`.
    fn lazy_shims(&self, request: &ToolRequest, bins: &[String], mise_bin: &Path) -> Vec<String> {
        bins.iter()
            .flat_map(|bin| {
                platform_shim_names(mise_bin, bin)
                    .into_iter()
                    .filter(move |name| !self.excludes(request, &[bin.as_str(), name.as_str()]))
            })
            .collect()
    }

    /// The shims of an installed tool that provides `bins`. The option can name a command in
    /// full: the shim of `nodevars.bat` is `nodevars.exe`.
    fn installed_shims(&self, ba: &BackendArg, bins: &[String], mise_bin: &Path) -> Vec<String> {
        bins.iter()
            .flat_map(|bin| {
                platform_shim_names(mise_bin, bin)
                    .into_iter()
                    .filter(move |name| !self.contains(ba, &[bin.as_str(), name.as_str()]))
            })
            .collect()
    }

    /// Let no option exclude a name that `shims_dir` already has a shim for.
    fn keep_existing(&mut self, shims_dir: &Path, mise_bin: &Path) -> Result<()> {
        if !shims_dir.is_dir() {
            return Ok(());
        }
        for name in list_shims_in(shims_dir)? {
            let path = shims_dir.join(&name);
            // The directory can be shared with files that are not mise's.
            if is_mise_shim(&path, mise_bin)?
                || symlink_target_names_mise(&path)?
                || is_plugin_launcher(&path)
            {
                self.kept.insert(shim_name_key(&name));
            }
        }
        Ok(())
    }
}

/// The backend `request` is installed under, which is what the installed versions are listed
/// by. It can differ from the one requested, as with `nix.prefer`.
fn installed_as(request: &ToolRequest) -> BackendArg {
    ToolVersion::new(request.clone(), request.version())
        .ba()
        .clone()
}

/// The tools of the loaded configs and of every other tracked one.
struct ConfiguredTools {
    files: Vec<(PathBuf, Arc<dyn ConfigFile>, ToolRequestSet)>,
    excluded: ExcludedToolBins,
    /// The lazy tools of all these configs that can be used somewhere, each as its own project
    /// resolves it.
    lazy: Vec<ToolRequest>,
    /// Shims already in the directory that a lazy tool may need whose declaration this
    /// process cannot resolve. They are kept, never created.
    kept_lazy: HashSet<String>,
    /// What the config of each project says, when these shims can be static and global config
    /// asks for one.
    projects: Option<Vec<ProjectUse>>,
}

/// The tools of `cf`, and when some could not be resolved, the names of those left out.
///
/// A tool whose version uses a template (such as `{{ vars.x }}`) may need the project's own
/// context; the tools that do not are still known.
fn readable_tools(cf: &dyn ConfigFile) -> (ToolRequestSet, Option<Vec<String>>) {
    match cf.to_tool_request_set() {
        Ok(set) => (set, None),
        Err(_) => match cf.to_tool_request_set_skipping_templated() {
            Ok(set) => (set, Some(cf.templated_tool_backends())),
            Err(err) => {
                debug!("ignoring tools of {}: {err:#}", display_path(cf.get_path()));
                (ToolRequestSet::default(), Some(cf.tool_backends()))
            }
        },
    }
}

/// The shims a directory should have.
struct DesiredShims {
    names: HashSet<String>,
    /// The tools that provide each command, whether or not it gets a shim for them.
    providers: Providers,
    /// The tools whose commands could not be listed, so that they may provide any.
    unlisted: BTreeSet<PathBuf>,
}

impl ConfiguredTools {
    /// Read the configs, for the shims in `shims_dir`. Only system config has a say in what
    /// the system shims leave out, since they serve every account.
    async fn load(
        config: &Arc<Config>,
        shims_dir: &Path,
        mise_bin: &Path,
        scope: ShimScope,
    ) -> Result<Self> {
        let tracked = config
            .get_tracked_config_files_quietly()
            .await
            .wrap_err("failed to load tracked configs for shims")?;
        Self::from_files(config, tracked, shims_dir, mise_bin, scope)
    }

    fn from_files(
        config: &Config,
        tracked: TrackedConfigFiles,
        shims_dir: &Path,
        mise_bin: &Path,
        scope: ShimScope,
    ) -> Result<Self> {
        let TrackedConfigFiles {
            files: tracked,
            unread,
        } = tracked;
        let config_files = config
            .config_files
            .iter()
            .chain(
                tracked
                    .iter()
                    .filter(|(path, _)| !config.config_files.contains_key(*path)),
            )
            .collect_vec();
        // Most reshims have no lazy tool to judge.
        let filters =
            LazyCell::new(|| LazyFilters::new(config_files.iter().copied(), unread.keys()));
        let mut files: Vec<(PathBuf, Arc<dyn ConfigFile>, ToolRequestSet)> = vec![];
        let mut left_out = vec![];
        let mut lazy = vec![];
        let mut maybe_lazy = vec![];
        let mut unresolved = vec![];
        let global_aliases = global_aliases(config);
        let mut excluded = ExcludedToolBins::default();
        let has_say = |path: &Path| scope != ShimScope::System || is_system_config(path);
        for (path, cf) in config_files.iter().copied() {
            // Keep the tools that can be resolved, so their shims survive. The tools left out
            // exclude nothing, as their options are not known.
            let read = || readable_tools(cf.as_ref());
            // This project's aliases say nothing about the tools of another one. A request
            // takes in the options of its alias when it is built.
            let other = (!config.config_files.contains_key(path)).then(|| {
                let aliases = with_global_aliases(cf.aliases_without_versions(), &global_aliases);
                other_project_tools(path, aliases)
            });
            let (set, unknown) = match &other {
                Some(project) => project.scope(read),
                None => read(),
            };
            if unknown.is_some() {
                unresolved.push(path);
            }
            let unknown = unknown.unwrap_or_default();
            for request in set.tools.values().flatten() {
                let request = match &other {
                    Some(project) => Cow::Owned(request.clone().in_project(project)),
                    None => Cow::Borrowed(request),
                };
                let request = request.as_ref();
                if request.options().lazy == Some(true) && request.is_os_supported() {
                    match filters.usable(request.ba(), path) {
                        Usable::Yes => lazy.push(request.clone()),
                        Usable::Maybe => maybe_lazy.push(request.clone()),
                        Usable::No => {}
                    }
                }
                // Safe mode leaves out a project's `path:` tools, and their options with them.
                if has_say(path) && request.is_os_supported() && !request.ignored_in_safe_mode() {
                    excluded.add_entry(
                        installed_as(request).installs_path(),
                        &request.options().exclude_bins(),
                    );
                }
            }
            for short in unknown.iter().filter(|_| has_say(path)) {
                let ba = BackendArg::from(short.as_str());
                let ba = ba.with_registry_install().unwrap_or(ba);
                excluded.add_entry(ba.installs_path(), &BTreeSet::new());
            }
            files.push((path.clone(), cf.clone(), set));
            left_out.push(unknown);
        }
        // A project this process cannot read, such as one trusted only through another
        // process's `MISE_TRUSTED_CONFIG_PATHS`, may be using a command the others exclude.
        // Take no shim away until it can be read, as `sync_command_wrapper_shims` does.
        if let Some(path) = unread
            .keys()
            .find(|path| has_say(path) && !config.config_files.contains_key(*path))
        {
            debug!(
                "keeping the shims exclude_bins names: the tools of {} are unknown",
                display_path(path)
            );
            excluded.keep_existing(shims_dir, mise_bin)?;
        }
        unresolved.extend(
            unread
                .keys()
                .filter(|path| !config.config_files.contains_key(*path)),
        );
        unresolved.retain(|path| {
            let in_scope = match scope {
                ShimScope::Both => true,
                ShimScope::System => is_system_config(path),
                ShimScope::User => !is_system_config(path),
            };
            // Safe mode gives the lazy tools of project config no shims.
            in_scope && (!Settings::safe_mode() || crate::config::is_global_config(path))
        });
        let maybe_wanted = maybe_lazy
            .iter()
            .filter(|request| shim_scope_contains_request(scope, request))
            .filter_map(|request| Some((request, request.lazy_bins().ok()??)))
            .flat_map(|(request, bins)| excluded.lazy_shims(request, &bins, mise_bin))
            .map(|name| shim_name_key(&name))
            .collect();
        // What a config that is not loaded declares may be used, whatever else applies there.
        let usable = |path: &Path, tool: &BackendArg| {
            unread.contains_key(path) || filters.usable(tool, path) != Usable::No
        };
        let kept_lazy = existing_lazy_shims(
            &unresolved,
            maybe_wanted,
            usable,
            &global_aliases,
            shims_dir,
            mise_bin,
        )?;
        // Working out what every project says about each command takes a while, so do it only
        // when something needs to know. System shims are never static.
        let global_sets = files
            .iter()
            .filter(|(path, ..)| static_shims::is_global(path))
            .map(|(_, _, set)| set);
        let mut projects = None;
        if scope != ShimScope::System && static_shims::any_requested(global_sets) {
            let mut found = vec![];
            for ((path, cf, set), unknown) in files.iter().zip(&left_out) {
                if static_shims::is_global(path) {
                    continue;
                }
                let requests = set.tools.values().flatten();
                found.push(if config.config_files.contains_key(path) {
                    ProjectUse::new(cf.as_ref(), requests, unknown)
                } else {
                    let aliases =
                        with_global_aliases(cf.aliases_without_versions(), &global_aliases);
                    let project = other_project_tools(path, aliases);
                    let requests = requests
                        .map(|request| request.clone().in_project(&project))
                        .collect_vec();
                    project.scope(|| ProjectUse::new(cf.as_ref(), requests.iter(), unknown))
                });
            }
            found.extend(
                unread
                    .keys()
                    .filter(|path| {
                        !config.config_files.contains_key(*path) && !static_shims::is_global(path)
                    })
                    .map(|path| static_shims::unread_project(path, &global_aliases)),
            );
            static_shims::apply_path_aliases(&mut found, Some(config));
            static_shims::add_miserc_projects(&mut found, static_shims::listed_projects(shims_dir));
            projects = Some(found);
        }
        Ok(Self {
            files,
            excluded,
            lazy,
            kept_lazy,
            projects,
        })
    }
}

/// Add what `lower`, of a config with less precedence, says about each tool.
fn fill_aliases(aliases: &mut AliasMap, lower: AliasMap) {
    for (short, alias) in lower {
        aliases
            .entry(short)
            .or_default()
            .fill_backend(alias.backend, alias.metadata);
    }
}

/// The aliases of global config, which apply to every project.
fn global_aliases(config: &Config) -> AliasMap {
    let mut aliases = AliasMap::new();
    // The closest config comes first.
    for (path, cf) in &config.config_files {
        if crate::config::is_global_config(path) {
            fill_aliases(&mut aliases, cf.aliases_without_versions());
        }
    }
    aliases
}

/// The aliases that apply in a project whose config has `aliases` of its own.
fn with_global_aliases(mut aliases: AliasMap, global_aliases: &AliasMap) -> AliasMap {
    fill_aliases(&mut aliases, global_aliases.clone());
    aliases
}

/// How the project of the config at `path` resolves its tool names, given the `aliases` that
/// apply there.
fn other_project_tools(path: &Path, aliases: AliasMap) -> Arc<ProjectTools> {
    Arc::new(ProjectTools::new(
        path.to_path_buf(),
        aliases.into_iter().collect(),
        Default::default(),
        Arc::new(|_, _| None),
    ))
}

/// The shims `shims_dir` already has that a lazy tool of one of `configs` may need, as far as it
/// is `usable` there, and those with a name in `wanted`.
fn existing_lazy_shims(
    configs: &[&PathBuf],
    wanted: HashSet<String>,
    usable: impl Fn(&Path, &BackendArg) -> bool,
    global_aliases: &AliasMap,
    shims_dir: &Path,
    mise_bin: &Path,
) -> Result<HashSet<String>> {
    let mut kept = HashSet::new();
    if configs.is_empty() && wanted.is_empty() || !shims_dir.is_dir() {
        return Ok(kept);
    }
    let mut wanted = Some(wanted);
    for path in configs {
        let usable = |tool: &BackendArg| usable(path, tool);
        match (written_lazy_bins(path, global_aliases, usable), &mut wanted) {
            (Some(bins), Some(wanted)) => {
                wanted.extend(
                    bins.iter()
                        .flat_map(|bin| platform_shim_names(mise_bin, bin))
                        .map(|name| shim_name_key(&name)),
                );
            }
            _ => {
                debug!(
                    "keeping every existing shim: the lazy tools of {} are unknown",
                    display_path(path)
                );
                wanted = None;
                break;
            }
        }
    }
    let scripts = shims_are_scripts(mise_bin);
    for name in list_shims_in(shims_dir)? {
        let key = shim_name_key(&name);
        let path = shims_dir.join(&name);
        if wanted.as_ref().is_none_or(|wanted| wanted.contains(&key))
            // The directory can be shared with files that are not mise's.
            && is_mise_shim(&path, mise_bin).unwrap_or(false)
            // `plugin_launchers` decides on these.
            && !is_plugin_launcher(&path)
        {
            kept.extend(kept_shim_names(&name, is_script_shim(&path), scripts));
        }
    }
    Ok(kept)
}

/// The commands of the `usable` lazy tools written in a config that this process does not trust
/// or cannot resolve, or `None` when the text does not tell. Nothing in it is rendered or run.
fn written_lazy_bins(
    path: &Path,
    global_aliases: &AliasMap,
    usable: impl Fn(&BackendArg) -> bool,
) -> Option<BTreeSet<String>> {
    // This format cannot declare a lazy tool. Any other name can be a mise.toml: another
    // process may have chosen it with `MISE_OVERRIDE_CONFIG_FILENAMES`.
    if path.file_name().is_some_and(|name| {
        name == ".tool-versions" || name == env::MISE_DEFAULT_TOOL_VERSIONS_FILENAME.as_str()
    }) {
        return Some(BTreeSet::new());
    }
    let text = file::read_config_to_string(path).ok()?;
    // Paranoid mode does not go by a config that is not trusted. The check is on the text
    // parsed below, as the file can change at any time.
    if Settings::get().paranoid.config()
        && !crate::config::is_global_config(path)
        && !crate::config::config_file::is_path_trusted_for_content(path, &text)
    {
        return None;
    }
    let written: toml::Table = toml::from_str(&text).ok()?;
    let aliases = written_aliases(&written)?;
    let aliases = with_global_aliases(aliases, global_aliases);
    other_project_tools(path, aliases.clone())
        .scope(|| lazy_bins_in_toml(&written, &aliases, usable))
}

/// The `[tool_alias]` in the text of a config, without the versions, or `None` when it does not
/// tell.
fn written_aliases(config: &toml::Table) -> Option<AliasMap> {
    let mut aliases = AliasMap::new();
    for key in ["alias", "tool_alias"] {
        let Some(entries) = config.get(key) else {
            continue;
        };
        for (short, entry) in entries.as_table()? {
            let mut entry = entry.clone();
            // The versions are not needed, and reading their old spelling warns.
            if let Some(table) = entry.as_table_mut() {
                table.retain(|key, _| matches!(key, "backend" | "os"));
            }
            aliases.insert(short.clone(), entry.try_into().ok()?);
        }
    }
    Some(aliases)
}

/// Whether `tool` sets a lazy option in brackets, as in `dummy[lazy=true]`.
fn has_inline_lazy_option(tool: &str) -> bool {
    crate::args::split_bracketed_opts(tool).is_some_and(|(_, opts)| opts.contains("lazy"))
}

/// The commands of the `usable` lazy tools in the text of a config, in whose project `aliases`
/// apply. The [`ProjectTools::scope`] of that project has to be current.
fn lazy_bins_in_toml(
    config: &toml::Table,
    aliases: &AliasMap,
    usable: impl Fn(&BackendArg) -> bool,
) -> Option<BTreeSet<String>> {
    // An included fragment can declare tools of its own.
    if config.contains_key("include") {
        return None;
    }
    let is_template = |text: &String| text.contains("{{") || text.contains("{%");
    let mut bins = BTreeSet::new();
    let Some(tools) = config.get("tools") else {
        return Some(bins);
    };
    for (tool, value) in tools.as_table()? {
        // Not left to `BackendArg`, which parses the options in brackets and warns about them.
        let name = crate::args::split_bracketed_opts(tool).map_or(tool.as_str(), |(name, _)| name);
        let ba = BackendArg::from(name);
        if !usable(&ba) {
            continue;
        }
        // An alias can make its tool lazy too. It goes by the short name: `nodejs` and
        // `node[exclude_bins=x]` are both `node`.
        let alias = aliases
            .get(mise_config::tools::unalias_backend(name).as_ref())
            .and_then(|alias| alias.backend.as_deref());
        if has_inline_lazy_option(tool) || alias.is_some_and(has_inline_lazy_option) {
            return None;
        }
        let entries = match value {
            toml::Value::Array(entries) => entries.as_slice(),
            entry => std::slice::from_ref(entry),
        };
        for entry in entries.iter().filter_map(|entry| entry.as_table()) {
            let mut options = ToolVersionOptions::default();
            for key in ["lazy", "lazy_bins", "os"] {
                if let Some(value) = entry.get(key) {
                    options.insert_option(key.to_string(), value.clone()).ok()?;
                }
            }
            let on_this_os = ba.is_os_supported()
                && options.os.as_ref().is_none_or(|os| {
                    os.iter()
                        .any(|os| is_template(os) || crate::platform::os_selector_matches(os))
                });
            if options.lazy != Some(true) || !on_this_os {
                continue;
            }
            // As in `ToolRequest::lazy_bins`, an empty list means the registry's.
            if !options.lazy_bins.is_empty() {
                bins.extend(options.lazy_bins.clone());
            } else if let Some(tool) = ba.registry_tool() {
                bins.extend(tool.bins.iter().map(|bin| bin.to_string()));
            }
        }
    }
    // A templated name is only known to the config's own project.
    (!bins.iter().any(is_template)).then_some(bins)
}

async fn get_desired_shims(
    config: &Arc<Config>,
    configured: &ConfiguredTools,
    mise_bin: &Path,
    toolset: &Toolset,
    scope: ShimScope,
    strict_lazy_bins: bool,
) -> Result<DesiredShims> {
    let mut shims = HashSet::new();
    let mut providers = Providers::new();
    let mut unlisted = BTreeSet::new();
    let mut provides = |tv: &ToolVersion, bins: &[String]| {
        for bin in bins {
            providers
                .entry(shim_name_key(bin))
                .or_default()
                .insert(tv.ba().installs_path().to_path_buf());
        }
    };
    let system_installs = Settings::get().system_installs_dir().to_path_buf();
    // `enable_tools`, `disable_tools`, `enable_backends` and `disable_backends` narrow what
    // this process uses, but the shims directory serves every process. A tool they exclude
    // keeps its shims while it is installed, as another project's tools do (#14277, #16069).
    let mut installed = toolset.list_installed_versions(config).await?;
    installed.extend(toolset.list_installed_versions_excluded_by_settings()?);
    for (t, tv) in installed {
        // The listing names the user's copy of a version installed in both
        // directories, and the system shims still need its system copy.
        let tv = match scope {
            ShimScope::System => {
                crate::toolset::system_copy_of(&tv, &system_installs).unwrap_or(tv)
            }
            ShimScope::User | ShimScope::Both => tv,
        };
        if !shim_scope_contains_install(scope, &tv.install_path()) {
            continue;
        }
        let bins = list_tool_bins(config, t.clone(), &tv)
            .await
            .unwrap_or_else(|e| {
                warn!("Error listing bin paths for {}: {:#}", tv, e);
                unlisted.insert(tv.ba().installs_path().to_path_buf());
                Vec::new()
            });
        provides(&tv, &bins);
        shims.extend(
            configured
                .excluded
                .installed_shims(tv.ba(), &bins, mise_bin),
        );
    }
    // A `path:` version is an external directory, so it has no install directory for the
    // listing above to find. Its bins still need shims. Reshim prunes every shim it cannot
    // account for, so tracked configs outside the current directory count too: a reshim from
    // project B must not delete the shims of project A's `path:` tools.
    // Loaded configs count as well as tracked ones: `Toolset::merge` keeps one entry per
    // backend, so a project's `path:` entry can hide the global config's for the same tool.
    let mut path_versions = toolset.list_current_versions();
    // Safe mode also ignores every project alias of a tool that global config declares
    // (see `load_aliases`), so those fall back to the global alias.
    let global_tools: BTreeSet<String> = if Settings::safe_mode() {
        configured
            .files
            .iter()
            .filter(|(path, ..)| crate::config::is_global_config(path))
            .flat_map(|(_, cf, _)| cf.tool_backends())
            .collect()
    } else {
        BTreeSet::new()
    };
    for (path, cf, set) in &configured.files {
        let file_aliases = cf.aliases().ok();
        for request in set.tools.values().flatten() {
            // An alias such as `node = "local"` can stand for a `path:` version.
            // A path from a config-level alias is not the request file's to name: the global
            // config's alias stays valid in safe mode even when a project selects it.
            let mut global_alias = false;
            let request = match request {
                crate::toolset::ToolRequest::Version { version, .. } => request
                    .backend()
                    .ok()
                    .and_then(|b| {
                        // The project's own aliases first: they are not in the current config.
                        let own = file_aliases
                            .as_ref()
                            .and_then(|a| a.get(&b.ba().short))
                            .and_then(|a| a.versions.get(version))
                            .cloned()
                            // Safe mode ignores a project's `path:` alias (see `load_aliases`),
                            // so the global alias of the same name applies instead.
                            .filter(|v| {
                                !(Settings::safe_mode()
                                    && !crate::config::is_global_config(path)
                                    && (global_tools.contains(&b.ba().short)
                                        || crate::config::config_file::is_path_version(v)))
                            });
                        global_alias = own.is_none();
                        own.or_else(|| config.resolve_static_alias(&b, version).ok().flatten())
                    })
                    .filter(|v| v.starts_with("path:"))
                    // Parsed against the request's source, so `~` and relative paths follow
                    // that config rather than the current directory.
                    .and_then(|v| {
                        crate::toolset::ToolRequest::new(
                            request.ba().clone(),
                            &v,
                            request.source().clone(),
                        )
                        .ok()
                    })
                    .and_then(|r| match r {
                        // Keep the original request's options and lockfile scope.
                        crate::toolset::ToolRequest::Path { path, .. } => {
                            Some(request.to_path(path))
                        }
                        _ => None,
                    }),
                crate::toolset::ToolRequest::Path { .. } => Some(request.clone()),
                _ => None,
            };
            let Some(request) = request else { continue };
            if request.is_os_supported()
                && (global_alias || !request.ignored_in_safe_mode())
                && let Ok(backend) = request.backend()
            {
                let tv = ToolVersion::new(request.clone(), request.version());
                path_versions.push((backend, tv));
            }
        }
    }
    for (t, tv) in path_versions {
        if !matches!(tv.request, crate::toolset::ToolRequest::Path { .. })
            || !shim_scope_contains_request(scope, &tv.request)
        {
            continue;
        }
        let bins = list_tool_bins(config, t.clone(), &tv)
            .await
            .unwrap_or_else(|e| {
                warn!("Error listing bin paths for {}: {:#}", tv, e);
                unlisted.insert(tv.ba().installs_path().to_path_buf());
                Vec::new()
            });
        provides(&tv, &bins);
        shims.extend(
            configured
                .excluded
                .installed_shims(tv.ba(), &bins, mise_bin),
        );
    }
    for request in toolset.list_current_requests() {
        if !shim_scope_contains_request(scope, request) || has_disabled_backend(request) {
            continue;
        }
        match request.lazy_bins() {
            Ok(Some(bins)) => {
                shims.extend(configured.excluded.lazy_shims(request, &bins, mise_bin));
            }
            Ok(None) => {}
            Err(err) if strict_lazy_bins => return Err(err),
            Err(err) => warn!("Skipping invalid lazy shim declaration: {err:#}"),
        }
    }
    // The directory serves every project, so a lazy tool that only another tracked config
    // declares, or that this project's config overrides, keeps its bootstrap shims too, unless
    // it is disabled wherever that config applies (#18313). A mistake in such a declaration is
    // not this toolset's to report.
    let scripts = shims_are_scripts(mise_bin);
    for request in &configured.lazy {
        if !shim_scope_contains_request(scope, request) {
            continue;
        }
        match request.lazy_bins() {
            Ok(Some(bins)) => {
                let names = configured.excluded.lazy_shims(request, &bins, mise_bin);
                shims.extend(
                    names
                        .into_iter()
                        .filter(|name| can_name_a_shim(name, scripts)),
                );
            }
            Ok(None) => {}
            Err(err) => debug!("skipping lazy shim declaration: {err:#}"),
        }
    }
    shims.extend(configured.kept_lazy.iter().cloned());
    // A task's own lazy tools are not in the config a nested `mise install` reloads,
    // so keep their bootstrap shims instead of pruning them as extra.
    for request in task_tool_args_from_env()?
        .iter()
        .filter_map(|arg| arg.tvr.as_ref())
        .filter(|request| shim_scope_contains_request(scope, request))
        .filter(|request| !toolset.is_disabled(request.ba()) && !has_disabled_backend(request))
    {
        match request.lazy_bins() {
            Ok(Some(bins)) => {
                shims.extend(configured.excluded.lazy_shims(request, &bins, mise_bin));
            }
            Ok(None) => {}
            Err(err) if strict_lazy_bins => return Err(err),
            Err(err) => warn!("Skipping invalid lazy shim declaration: {err:#}"),
        }
    }
    let excluded = &Settings::get().shims.exclude;
    if !excluded.is_empty() {
        shims.retain(|name| !shim_name_excluded(excluded, name));
    }
    Ok(DesiredShims {
        names: shims,
        providers,
        unlisted,
    })
}

/// Normalize a shim name so every variant [`platform_shim_names`] can generate for a
/// single command compares equal. Windows "file" mode emits both an extensionless shim
/// and a `.cmd` shim, so stripping only `EXE_SUFFIX` would leave `python.cmd` behind
/// when `python` is excluded. Case is folded where the filesystem is case-insensitive.
///
/// Suffixes are stripped repeatedly. `platform_shim_names` cannot produce a compound
/// name (`Path::with_extension` replaces rather than appends), but plugin farms
/// contribute arbitrary filenames from disk, so `python.exe.cmd` still normalizes.
fn shim_name_key(name: &str) -> String {
    let mut name = name;
    loop {
        let mut stripped = command_name_without_exe_suffix(name);
        if cfg!(windows)
            && let Some((stem, ext)) = stripped.rsplit_once('.')
            && ext.eq_ignore_ascii_case("cmd")
        {
            stripped = stem;
        }
        // each pass strictly shortens the name or changes nothing, so this terminates
        if stripped == name {
            break;
        }
        name = stripped;
    }
    if cfg!(windows) || cfg!(macos) {
        name.to_lowercase()
    } else {
        name.to_string()
    }
}

/// Whether `shims.exclude` and the `exclude_bins` of every config leave a bootstrap shim for
/// at least one of the `bins` of a lazy `request`, as [`ensure_lazy_shims`] decides it.
pub(crate) async fn lazy_bins_keep_a_shim(
    config: &Arc<Config>,
    exclusions: &LazyShimExclusions,
    request: &ToolRequest,
    bins: &[String],
) -> Result<bool> {
    let excluded = &Settings::get().shims.exclude;
    let excludes_bins = !request.options().exclude_bins().is_empty();
    if excluded.is_empty() && !excludes_bins {
        return Ok(!bins.is_empty());
    }
    // Locating the mise binary walks PATH. Windows reads it for its shim mode.
    let mise_bin = if cfg!(windows) || excludes_bins {
        mise_bin_for_shims()
    } else {
        PathBuf::new()
    };
    let none = ExcludedToolBins::default();
    let tool_excluded = if excludes_bins {
        exclusions.for_request(config, request, &mise_bin).await?
    } else {
        &none
    };
    Ok(tool_excluded
        .lazy_shims(request, bins, &mise_bin)
        .iter()
        .any(|name| !shim_name_excluded(excluded, name)))
}

/// Whether a list of excluded command names covers this shim name.
pub(crate) fn shim_name_excluded(excluded: &BTreeSet<String>, name: &str) -> bool {
    let key = shim_name_key(name);
    excluded.iter().any(|e| shim_name_key(e) == key)
}

fn platform_shim_names(mise_bin: &Path, bin: &str) -> Vec<String> {
    // Loading settings rejects any other mode, and add_shim errors on one.
    let scripts = shims_are_scripts(mise_bin);
    if cfg!(windows) {
        let stem = Path::new(bin).with_extension("");
        shim_file_names(&stem.to_string_lossy(), scripts)
    } else {
        shim_file_names(bin, scripts)
    }
}

/// Whether each shim is a script with the command's name in it.
#[cfg(windows)]
fn shims_are_scripts(mise_bin: &Path) -> bool {
    effective_shim_mode(mise_bin) == "file"
}

#[cfg(not(windows))]
fn shims_are_scripts(_mise_bin: &Path) -> bool {
    false
}

/// Whether to write a shim with this name for another project. One that no file can have would
/// fail the write of every shim, and a hidden one may be mise's own `.mode`. The `scripts` hold
/// the name unquoted, so there it may only have characters that mean nothing to Bash and cmd.
fn can_name_a_shim(name: &str, scripts: bool) -> bool {
    name.len() <= 255
        && !name.contains('\0')
        && !is_hidden_shim_name(name.as_ref())
        && Path::new(name).file_name() == Some(name.as_ref())
        && (!cfg!(windows)
            || crate::install_tree::ensure_windows_name(name.as_ref(), Path::new(name)).is_ok())
        && (!scripts
            || !name.starts_with('-')
                && name
                    .chars()
                    .all(|c| c.is_alphanumeric() || "-_.+@".contains(c)))
}

/// Whether the shim at `path` is a script of the Windows "file" mode. The Git Bash one of a
/// command called `tool.exe` has the name of the native shim of `tool`, so its text decides.
fn is_script_shim(path: &Path) -> bool {
    cfg!(windows)
        && (path.extension().is_none_or(|ext| ext != "exe")
            || read_file_prefix(path).is_ok_and(|text| text.starts_with(b"#!")))
}

/// The files to keep for the existing shim `file` of another project.
fn kept_shim_names(file: &str, is_script: bool, scripts: bool) -> Vec<String> {
    // One of the current Windows shim mode stays as it is. Its name does not tell which command
    // it is for: `tool.cmd` belongs to `tool`, or is the Git Bash script of `tool.cmd`.
    if is_script == scripts {
        return vec![file.to_string()];
    }
    // Another mode named it differently. Any other dot is part of the name.
    let suffix = if is_script { ".cmd" } else { ".exe" };
    shim_file_names(file.strip_suffix(suffix).unwrap_or(file), scripts)
        .into_iter()
        .filter(|name| can_name_a_shim(name, scripts))
        .collect()
}

/// The files of the shim called `name`, which has no executable suffix. A dot in it is part
/// of the name.
fn shim_file_names(name: &str, scripts: bool) -> Vec<String> {
    if cfg!(windows) {
        // Windows resolves ASCII case variants to the same file. Match lazy
        // declarations (JQ.EXE) to installed tool names (jq.exe) before diffing,
        // so installing through a hardlink never replaces the executing shim.
        let name = name.to_ascii_lowercase();
        if scripts {
            vec![name.clone(), format!("{name}.cmd")]
        } else {
            vec![format!("{name}.exe")]
        }
    } else if cfg!(macos) {
        vec![name.to_lowercase()]
    } else {
        vec![name.to_string()]
    }
}

// lists all the paths to bins in a tv that shims will be needed for
async fn list_tool_bins(
    config: &Arc<Config>,
    t: Arc<dyn Backend>,
    tv: &ToolVersion,
) -> Result<Vec<String>> {
    Ok(t.list_bin_paths(config, tv)
        .await?
        .into_iter()
        .filter(|p| p.parent().is_some())
        .filter(|path| path.exists())
        .map(|dir| list_executables_in_dir(&dir))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect())
}

/// The `sh` script that runs a plugin's own shim through `mise x`. The target is quoted: it is a
/// path, and a directory name may hold shell syntax. Like the Windows shims, it names itself in
/// `__MISE_SHIM_PATH`, so `mise x` knows the user did not type `mise x` and does not trust the
/// active config on their behalf.
fn plugin_shim_contents(data_dir: &Path, fake_asdf_dir: &Path, target: &Path) -> String {
    format!(
        "{GENERATED_SHELL_SHIM_HEADER}export ASDF_DATA_DIR={data_dir}\nexport PATH=\"{fake_asdf_dir}:$PATH\"\nexport {shim_env}=\"$0\"\nmise x -- {target} \"$@\"\n",
        shim_env = env::MISE_SHIM_PATH_ENV,
        data_dir = data_dir.display(),
        fake_asdf_dir = fake_asdf_dir.display(),
        target = shell_escape::unix::escape(target.to_string_lossy()),
    )
}

/// Whether `path` is a launcher written by [`make_shim`].
fn is_plugin_launcher(path: &Path) -> bool {
    !path.is_symlink()
        && path.is_file()
        && read_file_prefix(path).is_ok_and(|contents| {
            is_generated_shell_shim(&contents)
                && String::from_utf8_lossy(&contents).contains("export ASDF_DATA_DIR=")
        })
}

async fn make_shim(target: &Path, shim: &Path) -> Result<()> {
    file::remove_file_async_if_exists(shim).await?;
    file::write_async(
        shim,
        plugin_shim_contents(&dirs::DATA, &fake_asdf::setup()?, target),
    )
    .await?;
    file::make_executable_async(shim).await?;
    trace!(
        "shim created from {} to {}",
        target.display(),
        shim.display()
    );
    Ok(())
}

pub async fn err_no_version_set(
    config: &Arc<Config>,
    ts: Toolset,
    bin_name: &str,
    tvs: Vec<ToolVersion>,
) -> Result<PathBuf> {
    if tvs.is_empty() {
        // A shim left over from an older version: the configured tool may now ship the
        // executable under another name, which is more useful to say than "invalid shim".
        if let Some(msg) = unavailable_configured_tool_message(config, &ts, bin_name).await {
            return Err(err!(msg));
        }
        if is_active_command_wrapper(bin_name) {
            return Err(err!(reentered_wrapper_message(config, &ts, bin_name).await));
        }
        bail!(
            "{bin_name} is not a valid shim. This likely means you uninstalled a tool and the shim does not point to anything. Run `mise use <TOOL>` to reinstall the tool."
        );
    }
    let missing_plugins = tvs.iter().map(|tv| tv.ba()).collect::<HashSet<_>>();
    let mut missing_tools = ts
        .list_missing_versions(config)
        .await
        .into_iter()
        .filter(|t| missing_plugins.contains(t.ba()))
        .collect_vec();
    if missing_tools.is_empty() {
        let lacks = active_version_lacks_bin_message(&ts, bin_name, &missing_plugins, &tvs);
        // Naming the installed version that does provide the executable beats a generic hint.
        if let Some(msg) = lacks.as_ref().filter(|m| m.contains("is provided by:")) {
            return Err(err!(msg.clone()));
        }
        if let Some(msg) = unavailable_configured_tool_message(config, &ts, bin_name).await {
            return Err(err!(msg));
        }
        if let Some(msg) = lacks {
            return Err(err!(msg));
        }
        Err(err!(no_version_message(bin_name, &tvs)))
    } else {
        let mut msg = format!(
            "Tool{} not installed for shim: {}\n",
            if missing_tools.len() > 1 { "s" } else { "" },
            bin_name
        );
        for t in missing_tools.drain(..) {
            msg.push_str(&format!("Missing tool version: {t}\n"));
        }
        msg.push_str("Install all missing tools with: mise install\n");
        Err(err!(msg.trim().to_string()))
    }
}

/// Why a wrapped command has nothing to run once its wrapper's command calls it again.
///
/// While a wrapper runs, its own shim skips it (`ACTIVE_WRAPPERS_ENV`), so the command has to come
/// from a tool or from further down PATH. When neither has it, "not a valid shim" blames an
/// uninstalled tool, but the shim is the wrapper's and is still wanted (#16017).
async fn reentered_wrapper_message(config: &Arc<Config>, ts: &Toolset, bin_name: &str) -> String {
    let wrapper = load_command_wrappers(&config.config_files, std::iter::empty())
        .ok()
        .and_then(|wrappers| {
            wrappers
                .into_iter()
                .find(|(name, _)| same_command_name(name, bin_name))
        });
    let mut msg = match &wrapper {
        Some((name, wrapper)) => {
            let source = crate::config::command_wrapper_source(&config.config_files, name)
                .ok()
                .flatten()
                .map(|path| format!(" in {}", display_path(path)))
                .unwrap_or_default();
            format!(
                "[wrappers.{name}]{source} runs `{}`, which ran {bin_name} again",
                wrapper.command()
            )
        }
        None => format!("the command wrapper for {bin_name} ran {bin_name} again"),
    };
    // Only installed versions reach `tvs`, and a configured version that may provide the command
    // keeps the shim from falling back to PATH, so name it rather than deny it exists.
    let missing = ts
        .list_missing_versions(config)
        .await
        .into_iter()
        .filter(|tv| {
            tv.ba().matches_bin_name(bin_name)
                || crate::registry::REGISTRY
                    .get(&tv.ba().short)
                    .is_some_and(|tool| tool.provides_bin(bin_name))
        })
        .map(|tv| format!("{}@{}", tv.ba(), tv.version))
        .collect_vec();
    if !missing.is_empty() {
        msg.push_str(&format!(
            ", but {} is not installed.\nInstall it with: mise install",
            missing.join(", ")
        ));
        return msg;
    }
    msg.push_str(&format!(
        ", but no configured tool provides {bin_name} and there is no other {bin_name} on PATH."
    ));
    let settings = Settings::get();
    let enable_tools = settings.enable_tools();
    let disable_tools = settings.disable_tools();
    let filtered = crate::registry::REGISTRY
        .values()
        .unique_by(|rt| rt.short)
        .filter(|rt| rt.short == bin_name || rt.provides_bin(bin_name))
        .map(|rt| rt.short.to_string())
        .filter(|short| {
            !crate::registry::tool_enabled(enable_tools.as_ref(), &disable_tools, short)
        })
        .collect_vec();
    if !filtered.is_empty() {
        // enable_tools is authoritative when set, so it is the list that left the tool out.
        let reason = if enable_tools.is_some() {
            "is not in enable_tools"
        } else {
            "is in disable_tools"
        };
        msg.push_str(&format!(
            "\n{} {reason}, so mise does not install it.",
            filtered.join(", ")
        ));
    }
    let name = wrapper.as_ref().map_or(bin_name, |(name, _)| name.as_str());
    msg.push_str(&format!(
        "\nPut a {bin_name} on PATH for the wrapper to run, or remove [wrappers.{name}]."
    ));
    msg
}

/// The installed version a shim without a configured version should use or suggest: the
/// backend's own latest installed version of the first tool that provides the executable,
/// or that tool's last listed version when the backend names none among `tvs`. Ordering is
/// the backend's call; versions are not assumed to be semver.
fn preferred_installed_version(tvs: &[ToolVersion]) -> Option<&ToolVersion> {
    let first = tvs.first()?;
    let same_tool = tvs.iter().filter(|tv| tv.ba() == first.ba()).collect_vec();
    let latest = first.backend().ok().and_then(|b| {
        b.latest_installed_version_for(None, &first.request.options())
            .ok()
            .flatten()
    });
    latest
        .and_then(|v| {
            same_tool
                .iter()
                .find(|tv| tv.version == v || tv.tv_pathname() == v)
                .copied()
        })
        .or_else(|| same_tool.last().copied())
}

/// One line that names the fix, using an installed version. `--verbose` adds every installed
/// version that provides the executable.
fn no_version_message(bin_name: &str, tvs: &[ToolVersion]) -> String {
    let Some(tv) = preferred_installed_version(tvs) else {
        return format!("No version is set for shim: {bin_name}");
    };
    let (ba, version) = (tv.ba(), &tv.version);
    let mut msg = format!(
        "No version is set for shim: {bin_name}. Run `mise use -g {ba}@{version}` to set a default, or `mise x {ba}@{version} -- {bin_name}` to run it once."
    );
    if Settings::get().verbose {
        msg.push_str("\nInstalled versions that provide it:");
        for tv in tvs {
            msg.push_str(&format!("\n  {}@{}", tv.ba(), tv.version));
        }
        msg.push_str(
            "\nTo run the latest installed version without configuring one, set `shims.fallback_to_installed = true`.",
        );
    }
    msg
}

/// With `shims.fallback_to_installed`, the executable of the preferred installed version of a tool
/// that no config mentions. A tool a config does select is never substituted: a missing or
/// mismatched configured version must still fail, not run something nobody chose.
pub async fn installed_fallback_bin(
    config: &Arc<Config>,
    ts: &mut Toolset,
    tvs: &[ToolVersion],
    shim_name: &str,
    bin_name: &str,
) -> Result<Option<PathBuf>> {
    // `task_config.project_tools_only` leaves out what the project does not declare, installed
    // or not.
    if !Settings::get().shims.fallback_to_installed || ts.project_tools_only {
        return Ok(None);
    }
    // A configured tool that is named like the command owns it, even when its version is missing
    // and another installed tool (Node for a pinned npm) also ships the executable.
    if ts
        .versions
        .keys()
        .any(|ba| ba.matches_bin_name(shim_name) || ba.matches_bin_name(bin_name))
    {
        return Ok(None);
    }
    let unconfigured = tvs
        .iter()
        .filter(|tv| !ts.versions.keys().any(|ba| ba.short == tv.ba().short))
        .cloned()
        .collect_vec();
    let Some(tv) = preferred_installed_version(&unconfigured).cloned() else {
        return Ok(None);
    };
    let backend = tv.backend()?;
    // Run the documented latest or nothing: when the backend's latest installed version lacks the
    // executable, `preferred_installed_version` picked another one, which nobody chose.
    // The install directory name counts too: a ref install is `ref:main` in `tv.version` but
    // `ref-main` on disk, where the backend reads its latest from.
    let latest = backend.latest_installed_version(None).ok().flatten();
    let dir_name = tv.tv_pathname();
    if latest.as_deref() != Some(tv.version.as_str())
        && latest.as_deref() != Some(dir_name.as_str())
    {
        return Ok(None);
    }
    let bin = backend_which_shim(backend.as_ref(), config, &tv, shim_name, bin_name).await?;
    if let Some(bin) = &bin {
        // Put the chosen version in the toolset so the child gets its environment and PATH.
        let mut tvl = ToolVersionList::new(tv.request.ba().clone(), ToolSource::Argument);
        tvl.requests.push(tv.request.clone());
        tvl.versions.push(tv.clone());
        ts.versions.insert(tv.request.ba().clone(), tvl);
        debug!(
            "shim[{bin_name}] no version configured, using installed {tv} (shims.fallback_to_installed): {}",
            display_path(bin)
        );
    }
    Ok(bin)
}

/// A config selects a version of the tool that is installed but does not provide `bin_name`, while
/// other installed versions do (e.g. a Ruby gem executable after a Ruby upgrade). Naming the active
/// version keeps the user from reading this as a missing config and from `mise use -g`-ing an
/// older version just to run one executable.
fn active_version_lacks_bin_message(
    ts: &Toolset,
    bin_name: &str,
    providers: &HashSet<&BackendArg>,
    tvs: &[ToolVersion],
) -> Option<String> {
    let active = ts
        .list_current_versions()
        .into_iter()
        .map(|(_, tv)| tv)
        .filter(|tv| providers.contains(tv.ba()))
        .collect_vec();
    if active.is_empty() {
        return None;
    }

    let mut msg = String::new();
    for tv in &active {
        msg.push_str(&format!(
            "{bin_name} is not provided by the active {}@{} (set by {})\n",
            tv.ba(),
            tv.version,
            tv.request.source()
        ));
    }
    // Installs are told apart by directory: the same name and version can be installed more than
    // once with different options, and only one of them may provide the executable.
    let others = tvs
        .iter()
        .filter(|tv| {
            !active
                .iter()
                .any(|a| a.ba() == tv.ba() && a.install_path() == tv.install_path())
        })
        .map(|tv| {
            let label = format!("{}@{}", tv.ba(), tv.version);
            let ambiguous = active
                .iter()
                .any(|a| a.ba() == tv.ba() && a.version == tv.version);
            if ambiguous {
                format!("{label} ({})", display_path(tv.install_path()))
            } else {
                label
            }
        })
        .collect_vec();
    if !others.is_empty() {
        msg.push_str(&format!(
            "{bin_name} is provided by: {}\n",
            others.join(", ")
        ));
    }
    msg.push_str("Install it for the active version, or switch to a version that provides it.");
    Some(msg)
}

/// Executables a version's bin dirs hold on disk. `None` when a listing failed, which says nothing
/// about what the version ships.
async fn offered_bins(
    config: &Arc<Config>,
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
) -> Option<BTreeSet<String>> {
    let mut bins = BTreeSet::new();
    for dir in backend.list_bin_paths(config, tv).await.ok()? {
        // Backends list candidate dirs; one that does not exist holds nothing, unlike one that
        // cannot be read.
        if dir.parent().is_none() || !dir.exists() {
            continue;
        }
        bins.extend(list_executables_in_dir(&dir).ok()?);
    }
    Some(bins)
}

pub async fn unavailable_configured_tool_message(
    config: &Arc<Config>,
    ts: &Toolset,
    bin_name: &str,
) -> Option<String> {
    let versions = ts
        .list_current_versions()
        .into_iter()
        .filter(|(backend, tv)| {
            tv.ba().matches_bin_name(bin_name) && backend.is_version_installed(config, tv, true)
        })
        .collect_vec();
    if versions.is_empty() {
        return None;
    }

    // Other executables beside a missing one point at a rename (an upstream rename, a registry
    // alias), where reinstalling yields the same install. The files on disk cannot tell that from
    // a damaged install, so the message names both rather than promising either.
    let mut reinstall = vec![];
    let mut lacking = vec![];
    for (backend, tv) in versions {
        match offered_bins(config, &backend, &tv).await {
            Some(bins) if !bins.is_empty() && !offers_bin(&bins, bin_name) => {
                lacking.push((tv, bins));
            }
            _ => reinstall.push(tv),
        }
    }

    if reinstall.is_empty() {
        let mut msg = String::new();
        for (tv, bins) in &lacking {
            msg.push_str(&format!(
                "{}@{} does not provide {bin_name} (it provides: {})\n",
                tv.ba(),
                tv.version,
                bins.iter().join(", ")
            ));
        }
        let others = ts
            .list_rtvs_with_bin(config, bin_name)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|tv| format!("{}@{}", tv.ba(), tv.version))
            .collect_vec();
        if !others.is_empty() {
            msg.push_str(&format!(
                "{bin_name} is provided by: {}\n",
                others.join(", ")
            ));
            msg.push_str("Switch to a version that provides it, or if the install is damaged, restore it with:\n");
        } else {
            msg.push_str("If the install is damaged, restore it with:\n");
        }
        for (tv, _) in &lacking {
            msg.push_str(&format!(
                "mise install --force {}@{}\n",
                tv.ba(),
                tv.version
            ));
        }
        return Some(msg.trim().to_string());
    }

    let mut msg = format!("No executable found for configured tool: {bin_name}\n");
    msg.push_str(
        "The installed version does not provide this executable with its current backend metadata.\n",
    );
    msg.push_str("Reinstall it with:\n");
    for tv in reinstall {
        msg.push_str(&format!(
            "mise install --force {}@{}\n",
            tv.ba(),
            tv.version
        ));
    }
    Some(msg.trim().to_string())
}

/// Whether an executable the install offers answers to `bin_name` the way the real lookup does:
/// an explicit extension must match exactly, a bare name also matches its Windows extensions.
fn offers_bin(bins: &BTreeSet<String>, bin_name: &str) -> bool {
    file::executable_names(bin_name).iter().any(|name| {
        bins.iter()
            .any(|b| shim_filename_key(b.clone()) == shim_filename_key(name.clone()))
    })
}

/// `mise install <tool>` deliberately writes to no config file, so the tool's
/// bin dir never joins the PATH `mise exec` builds and resolution fails with an
/// opaque error (`cannot find binary path` on Windows, `couldn't exec process`
/// on unix). When an installed-but-unconfigured tool would have supplied the
/// bin, name it and say how to activate it. See discussion #4407.
///
/// Returns `None` when a configured tool already matches the bin: that failure
/// has a different cause, and `err_no_version_set` /
/// `unavailable_configured_tool_message` already explain it.
///
/// Matching is by tool name, so a bin that shares no name with the tool
/// providing it (`npm` from `node`) is not recognized. Those callers fall back
/// to the existing message rather than getting a wrong one.
pub(crate) fn inactive_installed_tool_message(
    ts: &Toolset,
    installed_shorts: &[String],
    bin_name: &str,
) -> Option<String> {
    // Every tool declared in config is a key here, even one that failed version
    // resolution, is unsupported on this OS, or whose backend could not be
    // built. `list_current_versions()` drops all three, which would let a
    // configured tool be reported as "not in any config file".
    if ts.versions.keys().any(|ba| ba.matches_bin_name(bin_name)) {
        return None;
    }
    let shorts = installed_shorts
        .iter()
        .filter(|short| BackendArg::from(short.as_str()).matches_bin_name(bin_name))
        .collect_vec();
    if shorts.is_empty() {
        return None;
    }
    let mut msg =
        format!("{bin_name} is installed but not activated — it is not in any config file.\n");
    msg.push_str("To activate it, run:\n");
    for short in &shorts {
        msg.push_str(&format!("  mise use {short}\n"));
    }
    msg.push_str("To run it without changing any config file, run:\n");
    for short in &shorts {
        msg.push_str(&format!("  mise exec {short} -- {bin_name}\n"));
    }
    Some(msg.trim().to_string())
}

/// Name the registry tool that provides `bin_name` on other platforms but not this one.
///
/// `registry/<tool>.toml` carries an `os` list, and a tool whose list omits the running OS is
/// dropped by `ToolRequestSetBuilder::is_disabled` before any version is resolved. That drop is
/// silent by design — the tool is not unknown, and the user has not disabled it — so nothing is
/// installed and the bin is simply absent. `mise install` and `mise use` reach the backend and
/// report the reason; `mise exec` only ever saw the missing bin. mise has the answer in its own
/// registry, so say it rather than leaving the user with `cannot find binary path`.
///
/// Matched on `bins` and on the tool's own name, so `mise x aws-cli -- aws` is recognised through
/// either. Returns `None` when the OS list is empty or includes this one, which is the normal case.
pub(crate) fn os_unsupported_tool_message(bin_name: &str) -> Option<String> {
    let shorts = crate::registry::REGISTRY
        .values()
        .unique_by(|rt| rt.short)
        .filter(|rt| !rt.is_supported_os())
        .filter(|rt| rt.short == bin_name || rt.bins.contains(&bin_name))
        .map(|rt| (rt.short, rt.os.join(", ")))
        .collect_vec();
    if shorts.is_empty() {
        return None;
    }
    let mut msg = String::new();
    for (short, oses) in &shorts {
        let provides = if *short == bin_name {
            String::new()
        } else {
            format!(", which provides {bin_name},")
        };
        msg.push_str(&format!(
            "{short}{provides} is not available on {}: mise's registry lists it for {oses} only.\n",
            std::env::consts::OS,
        ));
    }
    Some(msg.trim().to_string())
}

/// Gather what [`inactive_installed_tool_message`] needs. Only called once a
/// binary has definitively failed to resolve, so the config/toolset load lands
/// on a path that is about to abort anyway.
#[cfg(not(test))]
pub async fn exec_resolution_hint(bin_name: &str) -> Option<String> {
    // Windows invokes binaries as `<tool>.exe`; name `<tool>` in the message.
    let bin_stem = bin_name
        .strip_suffix(std::env::consts::EXE_SUFFIX)
        .unwrap_or(bin_name);
    let config = Config::get().await.ok()?;
    let ts = crate::toolset::ToolsetBuilder::new()
        .build(&config)
        .await
        .ok()?;
    // A disabled tool is skipped by `Toolset::add_version`, so it never reaches
    // the configured-tool check above. Suggesting `mise use` for one would be
    // wrong twice over: it may well be in a config file, and mise has been told
    // not to manage it.
    let settings = Settings::get();
    let enable_tools = settings.enable_tools();
    let disable_tools = settings.disable_tools();
    let installed_shorts = crate::toolset::install_state::list_tools()
        .values()
        .filter(|t| !t.versions.is_empty())
        .map(|t| t.short.clone())
        .filter(|short| crate::registry::tool_enabled(enable_tools.as_ref(), &disable_tools, short))
        .collect_vec();
    inactive_installed_tool_message(&ts, &installed_shorts, bin_stem)
        // Checked second because the two cannot both apply: a tool this OS is excluded from is
        // never installed here, so there is nothing to be "installed but not activated".
        .or_else(|| os_unsupported_tool_message(bin_stem))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::BackendArg;
    use crate::toolset::{ToolRequest, ToolSource, ToolVersionList};

    #[test]
    fn active_wrappers_ignore_a_value_that_is_not_a_name_list() {
        assert_eq!(parse_active_wrappers(r#"["a","b"]"#), ["a", "b"]);
        for value in ["", "cargo", "{}", "[1]"] {
            assert!(parse_active_wrappers(value).is_empty(), "{value:?}");
        }
    }

    #[test]
    fn plugin_shims_stay_inside_the_plugins_dir() {
        let plugins = Path::new("/data/plugins");
        assert_eq!(
            plugin_shims_dir(plugins, "node"),
            Some(PathBuf::from("/data/plugins/node/shims"))
        );
        // A path-shaped tool key from a config file must not pick the directory.
        for id in ["/proc/self/cwd/;id>x;#", "/abs/dir", "../x", "..", ""] {
            let dir = plugin_shims_dir(plugins, id);
            assert!(
                dir.as_ref()
                    .is_none_or(|d| d.parent().and_then(Path::parent) == Some(plugins)),
                "{id:?} resolved to {dir:?}"
            );
        }
    }

    #[test]
    fn plugin_shim_quotes_its_target() {
        let contents = plugin_shim_contents(
            Path::new("/data"),
            Path::new("/data/.fake-asdf"),
            Path::new("/data/plugins/a;id>x;#/shims/ls"),
        );
        assert!(
            contents.contains("mise x -- '/data/plugins/a;id>x;#/shims/ls' \"$@\"\n"),
            "{contents}"
        );
        // names itself, so `mise x` does not take the dispatch for a typed command
        assert!(
            contents.contains("export __MISE_SHIM_PATH=\"$0\"\n"),
            "{contents}"
        );
        assert!(is_generated_shell_shim(contents.as_bytes()));
    }

    #[cfg(windows)]
    #[test]
    fn publishing_uppercase_plugin_shim_keeps_it_in_the_farm() {
        let dir = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir_in(dir.path()).unwrap();
        std::fs::write(staging.path().join("PLUGIN.EXE"), b"fixture").unwrap();
        publish_staged_shim_farm(
            dir.path(),
            Path::new("mise.exe"),
            staging,
            HashSet::new(),
            HashSet::new(),
            HashSet::new(),
            true,
        )
        .unwrap();
        assert!(dir.path().join("PLUGIN.EXE").is_file());
    }

    #[cfg(windows)]
    #[test]
    fn existing_uppercase_shim_satisfies_lowercase_installed_tool() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("JQ.EXE"), b"fixture").unwrap();
        let present = list_shims_in(dir.path()).unwrap();
        assert_eq!(present, HashSet::from(["jq.exe".to_string()]));
        let desired = platform_shim_names(Path::new("mise.exe"), "JQ.EXE");
        assert!(desired.iter().all(|name| name.starts_with("jq")));
        let actual = ActualShims {
            current: present.clone(),
            dedicated_present: present.clone(),
            owned: present.clone(),
            occupied: present,
            repairable: HashSet::new(),
        };
        let (missing, extra) =
            calculate_shim_diffs(&actual, &HashSet::from(["jq.exe".to_string()]), true);
        assert!(missing.is_empty());
        assert!(extra.is_empty());
    }

    #[test]
    fn shims_exclude_matches_regardless_of_exe_suffix() {
        let excluded: BTreeSet<String> = ["python", "pip3"].iter().map(|s| s.to_string()).collect();
        assert!(shim_name_excluded(&excluded, "python"));
        assert!(shim_name_excluded(&excluded, "pip3"));
        // the generated name carries the platform suffix on Windows; a bare entry still covers it
        assert!(shim_name_excluded(
            &excluded,
            &format!("python{}", std::env::consts::EXE_SUFFIX)
        ));
        // and an entry written with the suffix covers the bare name
        let with_suffix: BTreeSet<String> =
            [format!("python{}", std::env::consts::EXE_SUFFIX)].into();
        assert!(shim_name_excluded(&with_suffix, "python"));
    }

    #[test]
    fn a_tool_bin_is_excluded_only_when_every_entry_excludes_it() {
        let bins = |names: &[&str]| names.iter().map(|s| s.to_string()).collect();
        let (dummy, tiny) = (BackendArg::from("dummy"), BackendArg::from("tiny"));
        let mut excluded = ExcludedToolBins::default();
        assert!(!excluded.contains(&dummy, &["a"]));
        excluded.add_entry(dummy.installs_path(), &bins(&["a", "b"]));
        assert!(excluded.contains(&dummy, &["a"]));
        assert!(!excluded.contains(&tiny, &["a"]), "another tool's command");
        excluded.add_entry(tiny.installs_path(), &bins(&["x3.12"]));
        excluded.add_entry(tiny.installs_path(), &bins(&["x3"]));
        assert!(!excluded.contains(&tiny, &["x3"]));
        assert!(
            excluded.contains(&tiny, &["x3.12", "x3"]),
            "one shim, two names"
        );
        excluded.add_entry(dummy.installs_path(), &bins(&["b", "c"]));
        assert!(!excluded.contains(&dummy, &["a"]));
        assert!(excluded.contains(&dummy, &["b"]));
        assert!(!excluded.contains(&dummy, &["c"]));
        excluded.add_entry(dummy.installs_path(), &bins(&[]));
        assert!(!excluded.contains(&dummy, &["b"]));
    }

    fn lazy_request(exclude_bins: &str) -> ToolRequest {
        let mut request = ToolRequest::new(
            Arc::new(BackendArg::from("dummy")),
            "1.0.0",
            ToolSource::Argument,
        )
        .unwrap();
        let mut options = request.options();
        options.opts.insert(
            "exclude_bins".to_string(),
            toml::Value::String(exclude_bins.to_string()),
        );
        request.set_options(options);
        request
    }

    #[test]
    fn a_lazy_command_with_a_dot_is_excluded_by_its_own_name() {
        // Windows writes its shim as `python3.exe`
        let request = lazy_request("python3.12");
        let bins = ["python3.12".to_string(), "pip".to_string()];
        let shims = ExcludedToolBins::default().lazy_shims(&request, &bins, Path::new("mise"));
        assert_eq!(shims, platform_shim_names(Path::new("mise"), "pip"));
    }

    #[test]
    fn an_installed_command_is_excluded_by_its_full_name() {
        // Windows writes its shim as `nodevars.exe`
        let dummy = BackendArg::from("dummy");
        let bins = ["nodevars.bat".to_string(), "node".to_string()];
        let mut excluded = ExcludedToolBins::default();
        excluded.add_entry(
            dummy.installs_path(),
            &BTreeSet::from(["nodevars.bat".to_string()]),
        );
        let shims = excluded.installed_shims(&dummy, &bins, Path::new("mise"));
        assert_eq!(shims, platform_shim_names(Path::new("mise"), "node"));
    }

    #[cfg(windows)]
    #[test]
    fn configs_can_exclude_a_lazy_command_by_different_names() {
        let request = lazy_request("python3.12");
        let bins = ["python3.12".to_string()];
        let mise_bin = Path::new("mise");
        let entry = |name: &str| BTreeSet::from([name.to_string()]);
        let installs_path = installed_as(&request).installs_path().to_path_buf();
        let mut excluded = ExcludedToolBins::default();
        excluded.add_entry(&installs_path, &entry("python3.12"));
        excluded.add_entry(&installs_path, &entry("python3"));
        assert!(excluded.lazy_shims(&request, &bins, mise_bin).is_empty());
        excluded.add_entry(&installs_path, &BTreeSet::new());
        assert!(!excluded.lazy_shims(&request, &bins, mise_bin).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn an_existing_shim_is_kept_for_a_tool_no_config_lists() {
        let dir = tempfile::tempdir().unwrap();
        let mise_bin = dir.path().join("mise");
        file::write(&mise_bin, "").unwrap();
        let shims_dir = dir.path().join("shims");
        file::create_dir_all(&shims_dir).unwrap();
        std::os::unix::fs::symlink(&mise_bin, shims_dir.join("a")).unwrap();

        let request = lazy_request("a,b");
        let mut excluded = ExcludedToolBins::default();
        assert!(excluded.excludes(&request, &["a"]));
        excluded.keep_existing(&shims_dir, &mise_bin).unwrap();
        assert!(!excluded.excludes(&request, &["a"]));
        assert!(
            excluded.excludes(&request, &["b"]),
            "it has no shim to keep"
        );
    }

    #[test]
    fn lazy_bins_are_read_from_unresolved_toml() {
        let bins = |text| {
            let config = toml::from_str(text).unwrap();
            lazy_bins_in_toml(&config, &AliasMap::new(), |_| true)
                .map(|bins| bins.into_iter().collect::<Vec<_>>())
        };
        assert_eq!(
            bins(
                r#"
                [tools]
                a = { version = "{{ vars.v }}", lazy = true, lazy_bins = ["a1", "a2"] }
                b = [{ version = "1", lazy = true, lazy_bins = "b" }, "2"]
                c = { version = "1", lazy = false, lazy_bins = ["c"] }
                tiny = { version = "1", lazy = true, lazy_bins = [] }
                e = { version = "1", lazy = true, lazy_bins = ["e"], os = ["plan9"] }
                f = { version = "1", lazy = true, lazy_bins = ["f"], os = ["{{ x }}"] }
                d = "1"
                "#
            )
            .unwrap(),
            ["a1", "a2", "b", "f", "rtx-tiny"]
        );
        assert_eq!(bins("[env]\nA = '1'\n"), Some(vec![]));
        for unknown in [
            "include = ['x']\n",
            "[tools]\n'a[lazy=true]' = '1'\n",
            "[tools]\na = { version = '1', lazy = true, lazy_bins = ['{{ x }}'] }\n",
            "[tools]\na = { version = '1', lazy = '{{ x }}', lazy_bins = ['a'] }\n",
            "[tools]\na = { version = '1', lazy = true, lazy_bins = 7 }\n",
        ] {
            assert_eq!(bins(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn names_another_project_cannot_have_are_told_apart() {
        for name in ["a", "tool.part", "g++", "python3.12", "a_b-c@2", "é"] {
            assert!(can_name_a_shim(name, false), "{name}");
            assert!(can_name_a_shim(name, true), "{name}");
        }
        let long = "a".repeat(256);
        for name in ["", ".", "..", ".mode", "a/b", "a\0b", &long] {
            assert!(!can_name_a_shim(name, false), "{name:?}");
        }
        for name in ["a:b", "a\tb", "nul.exe", "COM1.cmd", "con", "a.", "a "] {
            assert_eq!(can_name_a_shim(name, false), !cfg!(windows), "{name:?}");
        }
        // Fine as the name of a file, but not in a script.
        for name in [
            "a&b", "a b", "$(a)", "`a`", "a;b", "%a%", "a!b", "a^b", "'a'", "-a",
        ] {
            assert!(can_name_a_shim(name, false), "{name:?}");
            assert!(!can_name_a_shim(name, true), "{name:?}");
        }
    }

    #[test]
    fn written_lazy_bins_go_by_content_except_for_tool_versions() {
        let global = AliasMap::new();
        let dir = tempfile::tempdir().unwrap();
        let bins = |name: &str, text: &str| {
            let path = dir.path().join(name);
            fs::write(&path, text).unwrap();
            written_lazy_bins(&path, &global, |_| true)
        };
        assert_eq!(bins("project.conf", "include = ['x']\n"), None);
        assert_eq!(bins("mise.toml", "[tools\n"), None);
        assert_eq!(
            bins(".tool-versions", "dummy 1.0.0\n"),
            Some(BTreeSet::new())
        );
        let lazy = "[tools]\na = { version = '1', lazy = true, lazy_bins = ['a'] }\n";
        assert_eq!(bins("mise.toml", lazy), Some(["a".to_string()].into()));
        // The config's own aliases apply.
        let limited = format!("{lazy}[tool_alias.a]\nos = ['plan9']\n");
        assert_eq!(bins("mise.toml", &limited), Some(BTreeSet::new()));
        let lazy_alias = "[tools]\na = '1'\n[tool_alias]\na = 'asdf:a[lazy=true]'\n";
        assert_eq!(bins("mise.toml", lazy_alias), None);
        // Whatever way the tool's name is written.
        for (tool, short) in [("'a[exclude_bins=b]'", "a"), ("nodejs", "node")] {
            let text =
                format!("[tools]\n{tool} = '1'\n[tool_alias]\n{short} = 'asdf:a[lazy=true]'\n");
            assert_eq!(bins("mise.toml", &text), None, "{tool}");
        }
        // So do global ones, where the config sets none, and only for the tools it has.
        let global = AliasMap::from([(
            "a".to_string(),
            crate::config::Alias {
                backend: Some("asdf:a[lazy=true]".to_string()),
                ..Default::default()
            },
        )]);
        let path = dir.path().join("mise.toml");
        fs::write(&path, "[tools]\na = '1'\n").unwrap();
        assert_eq!(written_lazy_bins(&path, &global, |_| true), None);
        fs::write(&path, "[tools]\nb = '1'\n").unwrap();
        assert_eq!(
            written_lazy_bins(&path, &global, |_| true),
            Some(BTreeSet::new())
        );
        // Not a regular file.
        assert_eq!(written_lazy_bins(dir.path(), &global, |_| true), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_kept_shim_goes_on_running_the_same_command() {
        // `files` are the shims of a command: one native, or a pair of scripts.
        let kept = |files: &[&str], scripts: bool| {
            let dir = tempfile::tempdir().unwrap();
            files
                .iter()
                .flat_map(|file| {
                    let path = dir.path().join(file);
                    if files.len() == 1 {
                        fs::write(&path, "MZ").unwrap();
                        // Says nothing about the shim next to it.
                        fs::write(dir.path().join(format!("{file}.cmd")), "").unwrap();
                    } else {
                        add_file_shim(&path, file).unwrap();
                    }
                    kept_shim_names(file, is_script_shim(&path), scripts)
                })
                .collect::<BTreeSet<_>>()
        };
        let names = |files: &[&str]| files.iter().map(|file| file.to_string()).collect();
        for name in ["tool", "tool.part", "tool.cmd", "tool.exe"] {
            let exe = format!("{name}.exe");
            let cmd = format!("{name}.cmd");
            let files: BTreeSet<_> = names(&[name, &cmd]);
            // Of the current mode, so kept as it is on every reshim.
            assert_eq!(kept(&[name, &cmd], true), files);
            assert_eq!(kept(&[&exe], false), names(&[&exe]));
            // Of another mode.
            assert_eq!(kept(&[&exe], true), files);
        }
        for name in ["tool", "tool.part", "tool.exe"] {
            let exe = format!("{name}.exe");
            assert_eq!(kept(&[name, &format!("{name}.cmd")], false), names(&[&exe]));
        }
        // No new script gets a name that Bash or cmd would act on.
        assert_eq!(kept(&["a&b", "a&b.cmd"], true), names(&["a&b", "a&b.cmd"]));
        assert!(kept(&["a&b.exe"], true).is_empty());
        for file in platform_shim_names(Path::new("mise.exe"), "Python3.12") {
            assert_eq!(shim_name_key(&file), "python3");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_file_shim_keeps_the_dots_in_its_name() {
        let dir = tempfile::tempdir().unwrap();
        for shim in ["tool.part", "tool.part.cmd"] {
            add_file_shim(&dir.path().join(shim), shim).unwrap();
        }
        let script = fs::read_to_string(dir.path().join("tool.part.cmd")).unwrap();
        assert_eq!(script, windows_file_shim_body("tool.part"));
        let script = fs::read_to_string(dir.path().join("tool.part")).unwrap();
        assert_eq!(script, bash_shim_script("tool.part"));
        let names: BTreeSet<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            names,
            ["tool.part", "tool.part.cmd"].map(String::from).into()
        );
    }

    #[cfg(windows)]
    #[test]
    fn shims_exclude_covers_windows_cmd_and_exe_variants() {
        let excluded: BTreeSet<String> = ["python"].iter().map(|s| s.to_string()).collect();
        // "file" shim mode generates both of these for one command
        assert!(shim_name_excluded(&excluded, "python"));
        assert!(shim_name_excluded(&excluded, "python.cmd"));
        assert!(shim_name_excluded(&excluded, "python.exe"));
        // Windows command lookup is case-insensitive, so matching must be too
        assert!(shim_name_excluded(&excluded, "Python.CMD"));
        let upper: BTreeSet<String> = ["PYTHON.cmd"].iter().map(|s| s.to_string()).collect();
        assert!(shim_name_excluded(&upper, "python"));
        // compound suffixes normalize too; only a plugin farm can produce one, since
        // platform_shim_names replaces extensions rather than appending them
        assert!(shim_name_excluded(&excluded, "python.exe.cmd"));
        assert!(shim_name_excluded(&excluded, "python.cmd.exe"));
        // a different command that merely shares a prefix is untouched
        assert!(!shim_name_excluded(&excluded, "python3.cmd"));
    }

    #[test]
    fn shims_exclude_does_not_match_version_qualified_names() {
        let excluded: BTreeSet<String> = ["python", "python3"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // excluding the unversioned commands must leave python3.12 dispatching normally,
        // which is the whole point of the setting
        assert!(!shim_name_excluded(&excluded, "python3.12"));
        assert!(!shim_name_excluded(&excluded, "python3.12-config"));
        assert!(!shim_name_excluded(&excluded, "pythonx"));
    }

    #[cfg(windows)]
    #[test]
    fn locked_wrapper_is_left_in_place() {
        let temp = tempfile::tempdir().unwrap();
        let wrapper = temp.path().join("foo.exe");
        std::fs::write(&wrapper, "old").unwrap();
        let held = hold(&wrapper);
        assert!(!remove_wrapper_unless_locked(&wrapper).unwrap());
        assert!(wrapper.exists());
        drop(held);
        assert!(remove_wrapper_unless_locked(&wrapper).unwrap());
        assert!(!wrapper.exists());
    }

    #[cfg(windows)]
    #[test]
    fn locked_stale_wrapper_variant_does_not_fail_bootstrap() {
        let temp = tempfile::tempdir().unwrap();
        let locked = temp.path().join("foo");
        let free = temp.path().join("foo.cmd");
        std::fs::write(&locked, "old").unwrap();
        std::fs::write(&free, "old").unwrap();
        let _held = hold(&locked);
        let desired = BTreeSet::from(["foo.exe".to_string()]);

        remove_stale_windows_shim_variants(temp.path(), &desired).unwrap();

        assert!(locked.exists());
        assert!(!free.exists());
    }

    #[test]
    fn locked_windows_shims_get_distinct_old_paths() {
        assert_eq!(old_shim_path(Path::new("foo"), 0), PathBuf::from("foo.old"));
        assert_eq!(
            old_shim_path(Path::new("foo.cmd"), 0),
            PathBuf::from("foo.cmd.old")
        );
        assert_eq!(
            old_shim_path(Path::new("foo.exe"), 2),
            PathBuf::from("foo.exe.mise-2.old")
        );
    }

    /// Open `path` the way a running executable is held: readable, but neither
    /// deletable nor renamable.
    #[cfg(windows)]
    fn hold(path: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn locked_shim_does_not_block_the_other_shims() {
        let dir = tempfile::tempdir().unwrap();
        let shims = dir.path();
        let staging = tempfile::tempdir_in(shims).unwrap();
        for (name, contents) in [("a.exe", "new"), ("b.exe", "new"), (".version", "2")] {
            std::fs::write(staging.path().join(name), contents).unwrap();
        }
        std::fs::write(shims.join("a.exe"), "old").unwrap();
        std::fs::write(shims.join(".version"), "1").unwrap();
        let _held = hold(&shims.join("a.exe"));

        publish_staged_shim_farm(
            shims,
            Path::new("mise.exe"),
            staging,
            HashSet::new(),
            HashSet::new(),
            HashSet::new(),
            true,
        )
        .unwrap();

        let read = |name: &str| std::fs::read_to_string(shims.join(name)).unwrap();
        assert_eq!(read("a.exe"), "old");
        assert_eq!(read("b.exe"), "new");
        // the next reshim rebuilds whatever the settings are then
        assert_eq!(read(".mode"), "incomplete");
        assert_eq!(read(".version"), "1");
    }

    #[cfg(windows)]
    #[test]
    fn held_old_copy_does_not_block_removing_a_locked_shim() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("a.exe");
        let ping = Path::new(&std::env::var_os("SystemRoot").unwrap()).join("System32/ping.exe");
        std::fs::copy(ping, &shim).unwrap();
        std::fs::write(old_shim_path(&shim, 0), "").unwrap();
        let _held = hold(&old_shim_path(&shim, 0));
        // a running executable can be renamed but not deleted
        let mut child = std::process::Command::new(&shim)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();

        let result = remove_shim_with_rename_fallback(&shim);
        let _ = child.kill();
        let _ = child.wait();

        result.unwrap();
        assert!(!shim.exists());
        assert!(old_shim_path(&shim, 1).exists());
    }

    #[cfg(windows)]
    #[test]
    fn command_wrappers_remove_stale_windows_shim_variants() {
        let dir = tempfile::tempdir().unwrap();
        for shim in ["cargo", "cargo.cmd", "cargo.exe", "cargo.exe.old"] {
            fs::write(dir.path().join(shim), "shim").unwrap();
        }

        let desired = BTreeSet::from(["cargo".to_string(), "cargo.cmd".to_string()]);
        remove_stale_windows_shim_variants(dir.path(), &desired).unwrap();

        assert!(dir.path().join("cargo").exists());
        assert!(dir.path().join("cargo.cmd").exists());
        assert!(!dir.path().join("cargo.exe").exists());
        assert!(!dir.path().join("cargo.exe.old").exists());
    }

    #[cfg(macos)]
    #[test]
    fn case_colliding_macos_wrapper_names_are_rejected() {
        let names = ["Foo".to_string(), "foo".to_string()];
        assert!(validate_wrapper_names(&names).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn dotted_windows_wrapper_names_are_rejected() {
        let names = ["foo.bar".to_string()];
        assert!(validate_wrapper_names(&names).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_shim_command_names_drop_exe_suffix_case_insensitively() {
        assert_eq!(command_name_without_exe_suffix("dummy.exe"), "dummy");
        assert_eq!(command_name_without_exe_suffix("DUMMY.EXE"), "DUMMY");
        assert_eq!(
            command_name_without_exe_suffix("python3.12.exe"),
            "python3.12"
        );
        assert_eq!(command_name_without_exe_suffix("dummy.cmd"), "dummy.cmd");
    }

    #[test]
    fn snap_mise_bin_uses_refresh_stable_current_path() {
        assert_eq!(
            snap_mise_bin(
                Path::new("/snap/mise/189/bin/mise"),
                Path::new("/snap/mise/189")
            ),
            Some(PathBuf::from("/snap/mise/current/bin/mise"))
        );
    }

    #[test]
    fn snap_mise_bin_rejects_unrelated_executable() {
        assert_eq!(
            snap_mise_bin(
                Path::new("/home/user/.local/bin/mise"),
                Path::new("/snap/mise/189")
            ),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn snap_mise_bin_handles_symlinked_snap_mount() {
        let temp = tempfile::tempdir().unwrap();
        let canonical_mount = temp.path().join("var/lib/snapd/snap");
        let canonical_snap = canonical_mount.join("mise/189");
        let mise_bin = canonical_snap.join("bin/mise");
        fs::create_dir_all(mise_bin.parent().unwrap()).unwrap();
        fs::write(&mise_bin, "").unwrap();

        let snap_mount = temp.path().join("snap");
        std::os::unix::fs::symlink(&canonical_mount, &snap_mount).unwrap();
        let snap = snap_mount.join("mise/189");

        assert_eq!(
            snap_mise_bin(&mise_bin, &snap),
            Some(snap_mount.join("mise/current/bin/mise"))
        );
    }

    #[tokio::test]
    async fn unavailable_tool_message_prefers_matching_configured_tool() {
        let config = Config::get().await.unwrap();
        let temp = tempfile::tempdir().unwrap();
        let mut ts = Toolset::new(ToolSource::Argument);

        for name in ["codex", "node"] {
            let ba = Arc::new(BackendArg::from(name));
            let request = ToolRequest::new(ba.clone(), "1.0.0", ToolSource::Argument).unwrap();
            let mut tv = ToolVersion::new(request.clone(), "1.0.0".into());
            let install_path = temp.path().join(name);
            file::create_dir_all(&install_path).unwrap();
            tv.install_path = Some(install_path);

            let mut tvl = ToolVersionList::new(ba.clone(), ToolSource::Argument);
            tvl.requests.push(request);
            tvl.versions.push(tv);
            ts.versions.insert(ba, tvl);
        }

        let msg = unavailable_configured_tool_message(&config, &ts, "codex")
            .await
            .unwrap();
        assert!(msg.contains("mise install --force codex@1.0.0"));
        assert!(!msg.contains("node@1.0.0"));
    }

    #[tokio::test]
    async fn unavailable_tool_message_skips_reinstall_when_version_ships_other_bins() {
        let config = Config::get().await.unwrap();
        let temp = tempfile::tempdir().unwrap();
        let mut ts = Toolset::new(ToolSource::Argument);

        let ba = Arc::new(BackendArg::from("codex"));
        let request = ToolRequest::new(ba.clone(), "1.0.0", ToolSource::Argument).unwrap();
        let mut tv = ToolVersion::new(request.clone(), "1.0.0".into());
        let install_path = temp.path().join("codex");
        let bin_dir = install_path.join("bin");
        file::create_dir_all(&bin_dir).unwrap();
        let renamed = bin_dir.join(if cfg!(windows) { "dekit.exe" } else { "dekit" });
        fs::write(&renamed, "").unwrap();
        file::make_executable(&renamed).unwrap();
        tv.install_path = Some(install_path);

        let mut tvl = ToolVersionList::new(ba.clone(), ToolSource::Argument);
        tvl.requests.push(request);
        tvl.versions.push(tv);
        ts.versions.insert(ba, tvl);

        let msg = unavailable_configured_tool_message(&config, &ts, "codex")
            .await
            .unwrap();
        assert!(!msg.contains("No executable found"), "{msg}");
        assert!(msg.contains("does not provide codex"), "{msg}");
        assert!(msg.contains("dekit"), "{msg}");
    }

    #[tokio::test]
    async fn unavailable_tool_message_keeps_reinstall_when_version_ships_the_bin() {
        let config = Config::get().await.unwrap();
        let temp = tempfile::tempdir().unwrap();
        let mut ts = Toolset::new(ToolSource::Argument);

        let ba = Arc::new(BackendArg::from("codex"));
        let request = ToolRequest::new(ba.clone(), "1.0.0", ToolSource::Argument).unwrap();
        let mut tv = ToolVersion::new(request.clone(), "1.0.0".into());
        let install_path = temp.path().join("codex");
        let bin_dir = install_path.join("bin");
        file::create_dir_all(&bin_dir).unwrap();
        for name in ["codex", "dekit"] {
            let bin = bin_dir.join(if cfg!(windows) {
                format!("{name}.exe")
            } else {
                name.to_string()
            });
            fs::write(&bin, "").unwrap();
            file::make_executable(&bin).unwrap();
        }
        tv.install_path = Some(install_path);

        let mut tvl = ToolVersionList::new(ba.clone(), ToolSource::Argument);
        tvl.requests.push(request);
        tvl.versions.push(tv);
        ts.versions.insert(ba, tvl);

        // The bin is on disk, so the failure is not a rename and a reinstall is the advice.
        let msg = unavailable_configured_tool_message(&config, &ts, "codex")
            .await
            .unwrap();
        assert!(msg.contains("mise install --force codex@1.0.0"), "{msg}");
        assert!(!msg.contains("does not provide codex"), "{msg}");
    }

    #[tokio::test]
    async fn stale_shim_for_renamed_bin_names_what_the_version_provides() {
        let config = Config::get().await.unwrap();
        let temp = tempfile::tempdir().unwrap();
        let mut ts = Toolset::new(ToolSource::Argument);

        let ba = Arc::new(BackendArg::from("codex"));
        let request = ToolRequest::new(ba.clone(), "1.0.0", ToolSource::Argument).unwrap();
        let mut tv = ToolVersion::new(request.clone(), "1.0.0".into());
        let install_path = temp.path().join("codex");
        let bin_dir = install_path.join("bin");
        file::create_dir_all(&bin_dir).unwrap();
        let renamed = bin_dir.join(if cfg!(windows) { "dekit.exe" } else { "dekit" });
        fs::write(&renamed, "").unwrap();
        file::make_executable(&renamed).unwrap();
        tv.install_path = Some(install_path);

        let mut tvl = ToolVersionList::new(ba.clone(), ToolSource::Argument);
        tvl.requests.push(request);
        tvl.versions.push(tv);
        ts.versions.insert(ba, tvl);

        // No installed version provides the bin, so the shim has no providers at all.
        let err = err_no_version_set(&config, ts, "codex", vec![])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not provide codex"), "{err}");
        assert!(!err.contains("No executable found"), "{err}");
    }

    #[test]
    fn no_version_message_is_one_line_without_installed_versions() {
        let msg = no_version_message("rg", &[]);
        assert_eq!(msg, "No version is set for shim: rg");
    }

    #[tokio::test]
    async fn no_version_message_names_an_installed_version_on_one_line() {
        let _config = Config::get().await.unwrap();
        let ba = Arc::new(BackendArg::from("gh"));
        let request = ToolRequest::new(ba, "1.0.0", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "1.0.0".into());
        let msg = no_version_message("gh", &[tv]);
        assert_eq!(msg.lines().count(), 1, "{msg}");
        assert!(msg.contains("`mise use -g gh@1.0.0`"), "{msg}");
        assert!(msg.contains("`mise x gh@1.0.0 -- gh`"), "{msg}");
    }

    #[tokio::test]
    async fn inactive_tool_message_names_the_installed_tool() {
        let _config = Config::get().await.unwrap();
        let ts = Toolset::new(ToolSource::Argument);

        let msg = inactive_installed_tool_message(&ts, &["gh".to_string()], "gh").unwrap();
        assert!(msg.contains("installed but not activated"));
        assert!(msg.contains("mise use gh"));
        assert!(msg.contains("mise exec gh -- gh"));
    }

    #[tokio::test]
    async fn inactive_tool_message_is_none_for_configured_tool() {
        let _config = Config::get().await.unwrap();
        let mut ts = Toolset::new(ToolSource::Argument);
        let ba = Arc::new(BackendArg::from("gh"));
        let request = ToolRequest::new(ba.clone(), "1.0.0", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request.clone(), "1.0.0".into());
        let mut tvl = ToolVersionList::new(ba.clone(), ToolSource::Argument);
        tvl.requests.push(request);
        tvl.versions.push(tv);
        ts.versions.insert(ba, tvl);

        // A configured tool that still fails to resolve has a different cause;
        // err_no_version_set/unavailable_configured_tool_message own that case.
        assert!(inactive_installed_tool_message(&ts, &["gh".to_string()], "gh").is_none());
    }

    /// A tool can be declared in config and still be absent from
    /// `list_current_versions()` -- version resolution failed, the OS is not
    /// supported, or its backend could not be built. It must not then be
    /// reported as "not in any config file".
    #[tokio::test]
    async fn inactive_tool_message_is_none_for_a_configured_tool_with_no_resolved_versions() {
        let _config = Config::get().await.unwrap();
        let mut ts = Toolset::new(ToolSource::Argument);
        let ba = Arc::new(BackendArg::from("gh"));
        ts.versions.insert(
            ba.clone(),
            ToolVersionList::new(ba, ToolSource::Argument), // no versions resolved
        );

        assert!(inactive_installed_tool_message(&ts, &["gh".to_string()], "gh").is_none());
    }

    #[tokio::test]
    async fn inactive_tool_message_is_none_when_bin_does_not_name_the_tool() {
        let _config = Config::get().await.unwrap();
        let ts = Toolset::new(ToolSource::Argument);

        // Matching is by tool name, so a bin like npm (provided by node) is not
        // recognized and the caller keeps its existing message.
        assert!(inactive_installed_tool_message(&ts, &["node".to_string()], "npm").is_none());
    }

    #[test]
    fn os_unsupported_tool_message_names_the_tool_and_this_platform() {
        // Taken from the registry rather than hardcoded: which tools are excluded depends on the
        // platform the test runs on, and a hardcoded name would pass for the wrong reason
        // wherever it happens to be supported. Every platform has some — the registry carries
        // `["macos"]`, `["linux"]` and `["windows"]` entries.
        let rt = crate::registry::REGISTRY
            .values()
            .unique_by(|rt| rt.short)
            .find(|rt| !rt.is_supported_os() && !rt.bins.is_empty())
            .expect("the registry lists no tool this platform is excluded from");

        let msg = os_unsupported_tool_message(rt.bins[0])
            .expect("a bin only an excluded tool provides should be explained");
        assert!(msg.contains(rt.short), "{msg}");
        assert!(msg.contains(std::env::consts::OS), "{msg}");
        // and it must say where the tool *is* available, or the user learns nothing actionable
        assert!(msg.contains(rt.os[0]), "{msg}");
    }

    #[test]
    fn os_unsupported_tool_message_is_silent_when_nothing_is_excluded() {
        // The control. Without it a message that fired for every name would satisfy the test
        // above. `node` carries no `os` list, so it is supported everywhere.
        assert_eq!(os_unsupported_tool_message("node"), None);
        assert_eq!(os_unsupported_tool_message("not-a-registry-bin-9f3a"), None);
    }

    // `e2e-win/exec_os_unsupported_tool.Tests.ps1` observes this message by running
    // `mise x docker-slim -- mint` on a Windows runner, and it can only observe it while
    // `docker-slim` is still restricted away from Windows and still provides a bin under another
    // name. A registry edit that takes either away leaves that file green with nothing to assert,
    // and a full Windows e2e run to notice. The same strings are pinned here so `windows-unit`
    // fails first, saying which one went.
    //
    // Windows-only because everywhere else `docker-slim` is supported and `None` is the right
    // answer, so the assertions could not run at all.
    #[cfg(windows)]
    #[test]
    fn os_unsupported_tool_message_still_backs_the_windows_e2e_fixture() {
        let msg = os_unsupported_tool_message("mint")
            .expect("docker-slim provides mint and its os list omits windows");
        for expected in [
            "docker-slim",
            "not available on windows",
            "mint",
            "linux",
            "macos",
        ] {
            assert!(msg.contains(expected), "{expected:?} missing from {msg:?}");
        }
    }

    #[test]
    fn windows_file_shim_body_recovers_the_arguments_cmd_destroys() {
        let body = windows_file_shim_body("gh");
        let lines: Vec<&str> = body.lines().collect();
        let enable = lines
            .iter()
            .position(|l| l.contains("EnableDelayedExpansion"))
            .unwrap();

        // `%~f0` is captured before delayed expansion is on, or a `!` in the path would be eaten.
        let capture = lines.iter().position(|l| l.contains("%~f0")).unwrap();
        assert!(capture < enable, "{body}");

        // `!CMDCMDLINE!`, not `%CMDCMDLINE%`: the percent form is substituted before special
        // characters are parsed and truncates the line at the first `&`.
        assert!(
            body.contains(r#"set "__MISE_RAW_CMDLINE=!CMDCMDLINE!""#),
            "{body}"
        );
        assert!(!body.contains("%CMDCMDLINE%"), "{body}");

        // The recursion guard is unchanged, and still decides before anything else runs.
        let guard = lines
            .iter()
            .position(|l| l.contains("%__MISE_SHIM_PATH%"))
            .unwrap();
        assert!(guard < enable, "{body}");
        assert!(
            body.contains("recursive shim invocation detected for gh"),
            "{body}"
        );
        assert!(body.contains("exit /b 1"), "{body}");

        // Both arms hand mise the same command; the sentinel marks where `%*` begins, so a run
        // that cannot recover the raw line still gets what cmd managed to deliver.
        let run = format!("mise x -- gh {} %*", env::LAUNCHER_ARGS_SENTINEL);
        assert_eq!(lines.iter().filter(|l| **l == run).count(), 2, "{body}");

        // The recovering arm exits rather than `exit /b`, so cmd does not go on to run whatever it
        // queued from the same line -- given `gh c&d`, that is `d`.
        assert!(body.contains("goto mise_shim_fallback"), "{body}");
        assert!(body.contains("exit !ERRORLEVEL!"), "{body}");
    }

    #[test]
    fn windows_file_shim_body_clears_the_launcher_variables_when_it_declines() {
        let body = windows_file_shim_body("gh");
        let after: Vec<&str> = body
            .lines()
            .skip_while(|l| *l != ":mise_shim_fallback")
            .collect();
        assert!(!after.is_empty(), "{body}");
        // Or a value inherited from an outer launcher would be recovered as this shim's arguments.
        assert!(after.contains(&r#"set "__MISE_RAW_CMDLINE=""#), "{body}");
        assert!(after.contains(&r#"set "__MISE_LAUNCHER=""#), "{body}");
    }

    #[test]
    fn windows_file_shim_body_is_crlf_terminated() {
        // A label reached by `goto` is the classic thing a lone `\n` breaks in a batch file.
        let body = windows_file_shim_body("gh");
        assert!(body.ends_with("\r\n"));
        assert_eq!(body.matches('\n').count(), body.matches("\r\n").count());
    }

    #[test]
    fn windows_file_shim_detection_uses_stable_markers_and_legacy_body() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("gh.cmd");
        fs::write(&shim, windows_file_shim_body("gh")).unwrap();
        assert!(is_generated_windows_file_shim(&shim));

        fs::write(
            &shim,
            format!("{GENERATED_WINDOWS_CMD_SHIM_HEADER}echo future body\r\n"),
        )
        .unwrap();
        assert!(is_generated_windows_file_shim(&shim));

        fs::write(&shim, "@echo off\r\nsetlocal\r\nmise x -- %*\r\n").unwrap();
        assert!(is_generated_windows_file_shim(&shim));

        fs::write(&shim, "@echo off\r\necho user script\r\n").unwrap();
        assert!(!is_generated_windows_file_shim(&shim));

        let bash_shim = dir.path().join("gh");
        fs::write(
            &bash_shim,
            format!("{GENERATED_WINDOWS_BASH_SHIM_HEADER}echo future body\n"),
        )
        .unwrap();
        assert!(is_generated_windows_file_shim(&bash_shim));
    }

    #[cfg(windows)]
    #[test]
    fn bash_shim_script_includes_wsl_guard() {
        let script = bash_shim_script("gh");
        assert!(script.starts_with("#!/bin/bash"));
        // WSL detection
        assert!(script.contains("WSL_DISTRO_NAME"));
        assert!(script.contains("WSL_INTEROP"));
        assert!(script.contains("/proc/sys/fs/binfmt_misc/WSLInterop"));
        assert!(script.contains(r#"shim_dir=$(cd -- "$(dirname -- "$0")" && pwd -P)"#));
        // globbing disabled while splitting PATH so wildcard entries are not expanded
        assert!(script.contains("set -f"));
        // The shim identifies its actual location even if MISE_DATA_DIR is absent.
        assert!(script.contains(r#"shim_path="$shim_dir/${0##*/}""#));
        assert!(script.contains(r#"export __MISE_SHIM_PATH="$shim_path""#));
        assert!(script.contains("recursive shim invocation detected"));
        // In WSL: drop the shim dir and run the native tool directly.
        assert!(script.contains(r#"exec gh "$@""#));
        // Outside WSL: defer to mise as before.
        assert!(script.contains(r#"exec mise x -- gh "$@""#));
    }

    #[test]
    fn list_executables_in_dir_skips_dotfiles() {
        let dir = tempfile::tempdir().unwrap();
        let visible_name = if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        };
        let visible = dir.path().join(visible_name);
        let hidden = dir.path().join(".librsvg-post-link.exe");

        fs::write(&visible, "").unwrap();
        fs::write(&hidden, "").unwrap();
        file::make_executable(&visible).unwrap();
        file::make_executable(&hidden).unwrap();

        let bins = list_executables_in_dir(dir.path()).unwrap();

        assert!(bins.contains(visible_name));
        assert!(!bins.contains(".librsvg-post-link.exe"));
    }

    #[cfg(unix)]
    #[test]
    fn list_executables_in_dir_skips_directory_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let bins_dir = root.path().join("bins");
        let lib = root.path().join("lib");
        let tool = root.path().join("tool");
        fs::create_dir(&bins_dir).unwrap();
        fs::create_dir(&lib).unwrap();
        fs::write(&tool, "").unwrap();
        file::make_executable(&tool).unwrap();
        std::os::unix::fs::symlink(&lib, bins_dir.join("lib")).unwrap();
        std::os::unix::fs::symlink(&tool, bins_dir.join("tool")).unwrap();

        let bins = list_executables_in_dir(&bins_dir).unwrap();

        assert_eq!(bins, HashSet::from(["tool".to_string()]));
    }

    #[test]
    fn staged_shim_publication_preserves_unmanaged_and_modified_files() {
        let live = tempfile::tempdir().unwrap();
        let mise_bin = live.path().join("mise");
        fs::write(&mise_bin, "mise").unwrap();
        let unmanaged = live.path().join("unmanaged");
        fs::write(&unmanaged, "from another package manager").unwrap();
        file::make_executable(&unmanaged).unwrap();

        let staging = tempfile::Builder::new()
            .prefix(".mise-shims-stage-")
            .tempdir_in(live.path())
            .unwrap();
        fs::write(staging.path().join("unmanaged"), "mise shim").unwrap();
        fs::write(
            staging.path().join("owned"),
            "#!/bin/sh\n# mise generated shim\nmise x -- owned \"$@\"\n",
        )
        .unwrap();
        publish_staged_shim_farm(
            live.path(),
            &mise_bin,
            staging,
            HashSet::new(),
            HashSet::new(),
            HashSet::new(),
            false,
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(&unmanaged).unwrap(),
            "from another package manager"
        );
        assert_eq!(
            fs::read_to_string(live.path().join("owned")).unwrap(),
            "#!/bin/sh\n# mise generated shim\nmise x -- owned \"$@\"\n"
        );

        // Once an owned shim is changed outside mise, an otherwise empty
        // reshim cedes ownership instead of deleting the replacement.
        fs::write(live.path().join("owned"), "user replacement").unwrap();
        let empty_staging = tempfile::Builder::new()
            .prefix(".mise-shims-stage-")
            .tempdir_in(live.path())
            .unwrap();
        publish_staged_shim_farm(
            live.path(),
            &mise_bin,
            empty_staging,
            HashSet::new(),
            HashSet::new(),
            HashSet::new(),
            false,
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(live.path().join("owned")).unwrap(),
            "user replacement"
        );
    }

    #[test]
    fn staged_shim_publication_removes_unchanged_owned_shims() {
        let live = tempfile::tempdir().unwrap();
        let mise_bin = live.path().join("mise");
        fs::write(&mise_bin, "mise").unwrap();
        let staging = tempfile::Builder::new()
            .prefix(".mise-shims-stage-")
            .tempdir_in(live.path())
            .unwrap();
        fs::write(
            staging.path().join("owned"),
            "#!/bin/sh\n# mise generated shim\nmise x -- owned \"$@\"\n",
        )
        .unwrap();
        publish_staged_shim_farm(
            live.path(),
            &mise_bin,
            staging,
            HashSet::new(),
            HashSet::new(),
            HashSet::new(),
            false,
        )
        .unwrap();

        let empty_staging = tempfile::Builder::new()
            .prefix(".mise-shims-stage-")
            .tempdir_in(live.path())
            .unwrap();
        publish_staged_shim_farm(
            live.path(),
            &mise_bin,
            empty_staging,
            HashSet::new(),
            HashSet::from(["owned".to_string()]),
            HashSet::from(["owned".to_string()]),
            false,
        )
        .unwrap();

        assert!(!live.path().join("owned").exists());
    }

    #[test]
    fn staged_shim_publication_prunes_unmanaged_files_in_dedicated_farm() {
        let live = tempfile::tempdir().unwrap();
        let mise_bin = live.path().join("mise");
        fs::write(&mise_bin, "mise").unwrap();
        let orphan = live.path().join("orphan");
        fs::write(&orphan, "not a mise shim").unwrap();
        file::make_executable(&orphan).unwrap();
        let staging = tempfile::Builder::new()
            .prefix(".mise-shims-stage-")
            .tempdir_in(live.path())
            .unwrap();
        let collision = live.path().join("collision");
        fs::write(&collision, "unmanaged old file").unwrap();
        fs::write(staging.path().join("collision"), "replacement shim").unwrap();

        publish_staged_shim_farm(
            live.path(),
            &mise_bin,
            staging,
            HashSet::new(),
            HashSet::new(),
            HashSet::new(),
            true,
        )
        .unwrap();

        assert!(!orphan.exists());
        assert_eq!(fs::read_to_string(collision).unwrap(), "replacement shim");
    }

    #[test]
    fn staged_shim_publication_updates_metadata_in_shared_directory() {
        let live = tempfile::tempdir().unwrap();
        let mise_bin = live.path().join("mise");
        fs::write(&mise_bin, "mise").unwrap();
        fs::write(live.path().join(".version"), "old").unwrap();
        let staging = tempfile::Builder::new()
            .prefix(".mise-shims-stage-")
            .tempdir_in(live.path())
            .unwrap();
        fs::write(staging.path().join(".version"), "new").unwrap();

        publish_staged_shim_farm(
            live.path(),
            &mise_bin,
            staging,
            HashSet::new(),
            HashSet::new(),
            HashSet::new(),
            false,
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(live.path().join(".version")).unwrap(),
            "new"
        );
    }

    #[test]
    fn shared_collision_is_not_missing_or_extra() {
        let actual = ActualShims {
            current: HashSet::new(),
            dedicated_present: HashSet::new(),
            owned: HashSet::new(),
            occupied: HashSet::from(["black".to_string()]),
            repairable: HashSet::new(),
        };
        let desired = HashSet::from(["black".to_string()]);

        let (missing, extra) = calculate_shim_diffs(&actual, &desired, false);

        assert!(missing.is_empty());
        assert!(extra.is_empty());
    }

    #[test]
    fn dedicated_diff_reports_the_same_entries_incremental_pruning_removes() {
        let actual = ActualShims {
            current: HashSet::from(["node".to_string()]),
            dedicated_present: HashSet::from(["node".to_string(), "orphan".to_string()]),
            owned: HashSet::from(["node".to_string()]),
            occupied: HashSet::from([
                "node".to_string(),
                "orphan".to_string(),
                "foreign-symlink".to_string(),
            ]),
            repairable: HashSet::new(),
        };
        let desired = HashSet::from(["node".to_string()]);

        let (missing, extra) = calculate_shim_diffs(&actual, &desired, true);

        assert!(missing.is_empty());
        assert_eq!(extra, BTreeSet::from(["orphan".to_string()]));
    }

    #[test]
    fn dangling_desired_mise_symlink_remains_missing_in_shared_directory() {
        let actual = ActualShims {
            current: HashSet::new(),
            dedicated_present: HashSet::new(),
            owned: HashSet::new(),
            occupied: HashSet::from(["node".to_string()]),
            repairable: HashSet::from(["node".to_string()]),
        };
        let desired = HashSet::from(["node".to_string()]);

        let (missing, extra) = calculate_shim_diffs(&actual, &desired, false);

        assert_eq!(missing, BTreeSet::from(["node".to_string()]));
        assert!(extra.is_empty());
    }

    #[test]
    fn stale_owned_shim_is_missing_in_shared_directory() {
        let actual = ActualShims {
            current: HashSet::new(),
            dedicated_present: HashSet::new(),
            owned: HashSet::from(["node".to_string()]),
            occupied: HashSet::from(["node".to_string()]),
            repairable: HashSet::new(),
        };
        let desired = HashSet::from(["node".to_string()]);

        let (missing, extra) = calculate_shim_diffs(&actual, &desired, false);

        assert_eq!(missing, BTreeSet::from(["node".to_string()]));
        assert!(extra.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_dedicated_farm_is_treated_as_shared() {
        let root = tempfile::tempdir().unwrap();
        let shared = root.path().join("shared");
        let dedicated = root.path().join("shims");
        fs::create_dir(&shared).unwrap();
        std::os::unix::fs::symlink(&shared, &dedicated).unwrap();

        assert!(!matches_unredirected_dedicated_dir(&dedicated, &dedicated));
        assert!(matches_unredirected_dedicated_dir(&shared, &shared));
    }

    #[test]
    fn staged_shim_publication_preserves_unstaged_desired_shims() {
        let live = tempfile::tempdir().unwrap();
        let mise_bin = live.path().join("mise");
        fs::write(&mise_bin, "mise").unwrap();
        let existing = live.path().join("existing");
        fs::write(
            &existing,
            "#!/bin/sh\n# mise generated shim\nmise x -- existing \"$@\"\n",
        )
        .unwrap();
        file::make_executable(&existing).unwrap();
        let staging = tempfile::Builder::new()
            .prefix(".mise-shims-stage-")
            .tempdir_in(live.path())
            .unwrap();

        publish_staged_shim_farm(
            live.path(),
            &mise_bin,
            staging,
            HashSet::from(["existing".to_string()]),
            HashSet::from(["existing".to_string()]),
            HashSet::new(),
            false,
        )
        .unwrap();

        assert!(existing.exists());
    }

    #[cfg(unix)]
    #[test]
    fn mise_shim_detection_distinguishes_symlink_targets() {
        let dir = tempfile::tempdir().unwrap();
        let mise_bin = dir.path().join("bin/mise");
        fs::create_dir_all(mise_bin.parent().unwrap()).unwrap();
        let other_bin = dir.path().join("other");
        fs::write(&mise_bin, "mise").unwrap();
        fs::write(&other_bin, "other").unwrap();
        let shim = dir.path().join("shim");

        std::os::unix::fs::symlink(&mise_bin, &shim).unwrap();
        assert!(is_mise_shim(&shim, &mise_bin).unwrap());

        fs::remove_file(&shim).unwrap();
        std::os::unix::fs::symlink(&other_bin, &shim).unwrap();
        assert!(!is_mise_shim(&shim, &mise_bin).unwrap());

        // A dangling target name alone is not proof of ownership: an unrelated
        // symlink in a shared directory may also point at a file named `mise`.
        // Publication uses this weaker signal only for a desired collision.
        fs::remove_file(&shim).unwrap();
        std::os::unix::fs::symlink(dir.path().join("old/bin/mise"), &shim).unwrap();
        assert!(!is_mise_shim(&shim, &mise_bin).unwrap());
        assert!(symlink_target_names_mise(&shim).unwrap());
        assert!(!is_current_owned_mise_shim(&shim, &mise_bin).unwrap());

        fs::remove_file(&shim).unwrap();
        std::os::unix::fs::symlink(dir.path().join("scripts/mise-wrapper.sh"), &shim).unwrap();
        assert!(!is_mise_shim(&shim, &mise_bin).unwrap());
        assert!(!symlink_target_names_mise(&shim).unwrap());

        // The real mise dispatcher may itself be installed as a symlink in a
        // shared bin directory; its own name keeps it out of shim pruning.
        let dispatcher = dir.path().join("mise");
        std::os::unix::fs::symlink(&other_bin, &dispatcher).unwrap();
        assert!(!is_mise_shim(&dispatcher, &mise_bin).unwrap());
        assert!(!is_mise_shim_in(&dispatcher, &mise_bin, false).unwrap());

        // In mise's dedicated shims dir a `mise` entry is a real shim (a tool
        // can provide a `mise` binary) and must not be reported missing.
        fs::remove_file(&dispatcher).unwrap();
        std::os::unix::fs::symlink(&mise_bin, &dispatcher).unwrap();
        assert!(is_mise_shim_in(&dispatcher, &mise_bin, true).unwrap());
        assert!(is_current_owned_mise_shim(&dispatcher, &mise_bin).unwrap());
    }

    #[test]
    fn a_task_stub_launcher_is_not_a_shim() {
        let dir = tempfile::tempdir().unwrap();
        // What a generated shell shim starts with and what a native one holds, so the file reads
        // as a shim on every platform.
        let mut shim = GENERATED_SHELL_SHIM_HEADER.as_bytes().to_vec();
        shim.extend_from_slice(NATIVE_SHIM_MARKER);
        let launcher = dir.path().join("build.exe");
        fs::write(&launcher, &shim).unwrap();
        assert!(is_shim_file(&launcher));

        // A file beside it that mise did not generate does not make it a launcher.
        let stub = dir.path().join("build");
        fs::write(&stub, "#!/bin/sh\nexec mise run build \"$@\"\n").unwrap();
        assert!(is_shim_file(&launcher));

        let generated = "#!/bin/sh\n# generated by mise task-stubs\nexec mise run build \"$@\"\n";
        fs::write(&stub, generated).unwrap();
        assert!(!is_shim_file(&launcher));

        // The stub is for the launcher named as it is, and no other file in the directory.
        let other = dir.path().join("test.exe");
        fs::write(&other, &shim).unwrap();
        assert!(is_shim_file(&other));

        // Only an `.exe` is a launcher. A `file`-mode shim keeps its shell script under the name
        // a stub would have.
        let cmd = dir.path().join("build.cmd");
        fs::write(&cmd, &shim).unwrap();
        assert!(is_shim_file(&cmd));

        // A long path to mise makes a long stub, which the launcher reads all the same.
        let long = "m".repeat(SHIM_SCRIPT_INSPECTION_LIMIT as usize);
        let long_path = generated.replace("exec mise", &format!("exec {long}"));
        fs::write(&stub, long_path).unwrap();
        assert!(!is_shim_file(&launcher));

        // Only the start of the file is read, and no stub the launcher can run is that long.
        let limit = TASK_STUB_MAX_LEN as usize;
        let long = "m".repeat(limit);
        let too_long = generated.replace("exec mise", &format!("exec {long}"));
        assert!(is_generated_task_stub(&too_long));
        fs::write(&stub, too_long).unwrap();
        assert!(is_shim_file(&launcher));

        // A file that reads as a stub only because the read stopped there is not one.
        let fill = "m".repeat(limit - generated.len());
        let cut_short = generated.replace("exec mise", &format!("exec mise{fill}"));
        assert_eq!(cut_short.len(), limit);
        assert!(is_generated_task_stub(&cut_short));
        fs::write(&stub, format!("{cut_short}more\n")).unwrap();
        assert!(is_shim_file(&launcher));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn current_shim_check_migrates_to_stable_launcher_path() {
        let dir = tempfile::tempdir().unwrap();
        let versioned = dir.path().join("Cellar/mise/1/bin/mise");
        fs::create_dir_all(versioned.parent().unwrap()).unwrap();
        fs::write(&versioned, "mise").unwrap();
        let launcher = dir.path().join("bin/mise");
        fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&versioned, &launcher).unwrap();
        let shim = dir.path().join("shims/node");
        fs::create_dir_all(shim.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&versioned, &shim).unwrap();

        assert!(is_mise_shim(&shim, &launcher).unwrap());
        assert!(!is_current_owned_mise_shim(&shim, &launcher).unwrap());

        let actual = get_actual_shims(&launcher, shim.parent().unwrap())
            .await
            .unwrap();
        let desired = HashSet::from(["node".to_string()]);
        let (missing, extra) = calculate_shim_diffs(&actual, &desired, false);
        assert_eq!(missing, BTreeSet::from(["node".to_string()]));
        assert!(extra.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn same_launcher_through_merged_system_dirs() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let dir = |name: &str| root.path().join(name);
        for name in ["usr/bin", "usr/local/bin", "opt/mise/1"] {
            fs::create_dir_all(dir(name)).unwrap();
        }
        fs::write(dir("usr/bin/mise"), "mise").unwrap();
        fs::write(dir("opt/mise/1/mise"), "mise").unwrap();
        symlink("bin", dir("usr/sbin")).unwrap();
        symlink("1", dir("opt/mise/current")).unwrap();
        symlink(dir("usr/bin/mise"), dir("usr/local/bin/mise")).unwrap();
        let system_dirs = [dir("usr/bin"), dir("usr/sbin"), dir("usr/local/bin")];
        let system_dirs = system_dirs.each_ref().map(PathBuf::as_path);
        let same = |a: &str, b: &str| is_same_launcher_in(&dir(a), &dir(b), &system_dirs);

        assert!(same("usr/bin/mise", "usr/sbin/mise"));
        assert!(same("usr/sbin/mise", "usr/bin/mise"));
        // Another file name in the same directory is another launcher.
        assert!(!same("usr/bin/mise-1", "usr/sbin/mise"));
        // These are two directory entries, and one can go away without the other.
        assert!(!same("usr/bin/mise", "usr/local/bin/mise"));
        // An upgrade removes the versioned directory, so its shims have to move to the link.
        assert!(!same("opt/mise/1/mise", "opt/mise/current/mise"));
    }

    #[test]
    fn mise_shim_detection_recognizes_current_and_legacy_plugin_scripts() {
        let dir = tempfile::tempdir().unwrap();
        let mise_bin = dir.path().join("mise");
        fs::write(&mise_bin, "mise").unwrap();
        let shim = dir.path().join("shim");

        fs::write(
            &shim,
            format!("{GENERATED_SHELL_SHIM_HEADER}mise x -- foo \"$@\"\n"),
        )
        .unwrap();
        assert!(is_mise_shim(&shim, &mise_bin).unwrap());

        fs::write(
            &shim,
            "#!/bin/sh\nexport ASDF_DATA_DIR=/tmp/mise\necho user-wrapper\nmise x -- foo \"$@\"\n",
        )
        .unwrap();
        assert!(!is_mise_shim(&shim, &mise_bin).unwrap());

        fs::write(
            &shim,
            "#!/bin/sh\nexport ASDF_DATA_DIR=/tmp/mise\nexport PATH=\"x:$PATH\"\nmise x -- foo \"$@\"\n",
        )
        .unwrap();
        assert!(is_mise_shim(&shim, &mise_bin).unwrap());

        fs::write(&shim, "#!/bin/sh\necho user-script\n").unwrap();
        assert!(!is_mise_shim(&shim, &mise_bin).unwrap());
    }

    #[test]
    fn native_shim_version_reads_the_embedded_tag() {
        let tagged = |version: &str| {
            format!(
                "\0junk{}{version}\n\0more",
                NATIVE_SHIM_VERSION_PREFIX.trim()
            )
            .into_bytes()
        };
        assert_eq!(
            native_shim_version(&tagged("2026.10.13")).as_deref(),
            Some("2026.10.13")
        );
        // The prefix alone, as mise's own binary carries it, is not a version.
        assert_eq!(native_shim_version(&tagged("")), None);
        assert_eq!(native_shim_version(&tagged("latest")), None);
        assert_eq!(native_shim_version(NATIVE_SHIM_MARKER), None);
        assert_eq!(
            native_shim_version(b"mise-shim: failed to execute mise"),
            None
        );
        // An unterminated tag is not trusted: the bytes after it could be anything.
        let unterminated = format!("{}2026.10.13", NATIVE_SHIM_VERSION_PREFIX.trim());
        assert_eq!(native_shim_version(unterminated.as_bytes()), None);
    }

    #[test]
    fn stale_native_shim_template_compares_the_tag_with_mise() {
        let path = Path::new("C:\\mise\\bin\\mise-shim.exe");
        let tagged = |version: &str| {
            format!("{}{version}\n", NATIVE_SHIM_VERSION_PREFIX.trim()).into_bytes()
        };
        let stale = |contents: &[u8]| stale_native_shim_template_from(path, contents, "2026.10.13");

        assert!(stale(&tagged("2026.10.13")).is_none());
        assert!(stale(&tagged("2026.11.0")).is_none());
        let older = stale(&tagged("2026.7.0")).expect("an older tag is stale");
        assert_eq!(older.version.as_deref(), Some("2026.7.0"));
        assert_eq!(older.path, path);
        assert!(older.message().contains("it is from mise 2026.7.0"));
        let untagged = stale(NATIVE_SHIM_MARKER).expect("a build without the tag is stale");
        assert_eq!(untagged.version, None);
        assert!(untagged.message().contains("no version tag"));
        assert!(untagged.message().contains("mise reshim --force"));
    }

    #[test]
    fn native_shim_fingerprint_recognizes_current_and_transition_binaries() {
        assert!(has_mise_native_shim_fingerprint(
            b"PE\0mise generated native shim v1\n\0"
        ));
        assert!(has_mise_native_shim_fingerprint(
            b"mise-shim: failed to determine executable path\0mise-shim: failed to execute mise"
        ));
        assert!(has_mise_native_shim_fingerprint(
            b"__MISE_SHIM_PATH\0recursive shim invocation detected\0mise x --"
        ));
        assert!(!has_mise_native_shim_fingerprint(
            b"an unrelated executable mentioning mise x --"
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn list_executables_in_dir_skips_non_utf8_names() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let dir = tempfile::tempdir().unwrap();
        let non_utf8 = dir.path().join(OsString::from_vec(vec![0xff]));

        fs::write(&non_utf8, "").unwrap();
        file::make_executable(&non_utf8).unwrap();

        let bins = list_executables_in_dir(dir.path()).unwrap();

        assert!(bins.is_empty());
    }

    #[test]
    fn shim_version_stale_detects_version_changes() {
        // exe/hardlink copies embed the binary: a version change makes them stale
        assert!(shim_version_stale(Some("2026.5.13"), "2026.5.16", "exe"));
        assert!(shim_version_stale(
            Some("2026.5.13"),
            "2026.5.16",
            "hardlink"
        ));
        // file mode writes a versioned bash script (e.g. the WSL guard, #10299),
        // so a version change must rebuild it too
        assert!(shim_version_stale(Some("2026.5.13"), "2026.5.16", "file"));
        // matching version is not stale
        assert!(!shim_version_stale(Some("2026.5.16"), "2026.5.16", "exe"));
        assert!(!shim_version_stale(Some("2026.5.16"), "2026.5.16", "file"));
        // surrounding whitespace in the marker is ignored
        assert!(!shim_version_stale(Some("2026.5.16\n"), "2026.5.16", "exe"));
        // no marker yet: heal once (covers installs created before this marker)
        assert!(shim_version_stale(None, "2026.5.16", "exe"));
        assert!(shim_version_stale(None, "2026.5.16", "file"));
        // symlink shims only point at the mise binary, so never version-stale
        assert!(!shim_version_stale(
            Some("2026.5.13"),
            "2026.5.16",
            "symlink"
        ));
    }

    /// Create a file symlink, or return `false` when the platform refuses
    /// (e.g. Windows without the symlink privilege) so the caller can skip
    /// itself. Any other failure panics: swallowing it would silently turn the
    /// new coverage into a no-op.
    fn try_symlink_file(target: &Path, link: &Path) -> bool {
        let result = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(target, link)
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(target, link)
            }
        };
        match result {
            Ok(()) => true,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
                ) =>
            {
                false
            }
            Err(err) => panic!("failed to create file symlink: {err}"),
        }
    }

    /// A single-link mise layout: the PATH-visible `mise.exe` is a link, and
    /// `mise-shim.exe` ships only beside the real binary. Returns the linked
    /// mise and the real shim, or `None` when symlinks cannot be created on
    /// this host.
    fn single_link_layout(temp: &Path) -> Option<(PathBuf, PathBuf)> {
        let real_dir = temp.join("real").join("bin");
        let links_dir = temp.join("links");
        fs::create_dir_all(&real_dir).unwrap();
        fs::create_dir_all(&links_dir).unwrap();
        let real_mise = real_dir.join("mise.exe");
        fs::write(&real_mise, "mise").unwrap();
        let real_shim = real_dir.join("mise-shim.exe");
        fs::write(&real_shim, "mise-shim").unwrap();
        let linked_mise = links_dir.join("mise.exe");
        if !try_symlink_file(&real_mise, &linked_mise) {
            return None;
        }
        Some((linked_mise, real_shim))
    }

    #[test]
    fn find_mise_shim_bin_finds_the_shim_beside_the_binary() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("mise.exe"), "mise").unwrap();
        let shim = bin.join("mise-shim.exe");
        fs::write(&shim, "mise-shim").unwrap();

        let found = find_mise_shim_bin(&bin.join("mise.exe")).expect("shim beside the binary");
        assert_eq!(
            dunce::canonicalize(&found).unwrap(),
            dunce::canonicalize(&shim).unwrap()
        );
    }

    #[test]
    fn find_mise_shim_bin_follows_a_symlinked_mise_bin() {
        let temp = tempfile::tempdir().unwrap();
        let Some((linked_mise, real_shim)) = single_link_layout(temp.path()) else {
            return;
        };

        // Regression: the old lookup checked only beside the link and on PATH.
        let found = find_mise_shim_bin(&linked_mise).expect("shim beside the real binary");
        assert_eq!(
            dunce::canonicalize(&found).unwrap(),
            dunce::canonicalize(&real_shim).unwrap()
        );
    }

    #[test]
    fn find_mise_shim_bin_follows_chained_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let Some((linked_mise, real_shim)) = single_link_layout(temp.path()) else {
            return;
        };
        let redirect_dir = temp.path().join("redirect");
        fs::create_dir_all(&redirect_dir).unwrap();
        let redirected = redirect_dir.join("mise.exe");
        if !try_symlink_file(&linked_mise, &redirected) {
            return;
        }

        let found = find_mise_shim_bin(&redirected).expect("shim through two links");
        assert_eq!(
            dunce::canonicalize(&found).unwrap(),
            dunce::canonicalize(&real_shim).unwrap()
        );
    }

    #[test]
    fn find_mise_shim_bin_prefers_the_shim_beside_the_real_binary() {
        let temp = tempfile::tempdir().unwrap();
        let Some((linked_mise, real_shim)) = single_link_layout(temp.path()) else {
            return;
        };
        let beside_link = temp.path().join("links").join("mise-shim.exe");
        fs::write(&beside_link, "another shim").unwrap();

        let found = find_mise_shim_bin(&linked_mise).expect("a shim beside the real binary");
        assert_eq!(
            dunce::canonicalize(&found).unwrap(),
            dunce::canonicalize(&real_shim).unwrap()
        );
        assert_ne!(
            dunce::canonicalize(&found).unwrap(),
            dunce::canonicalize(&beside_link).unwrap()
        );
    }

    #[test]
    fn find_mise_shim_bin_returns_none_when_no_shim_exists() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let mise = bin.join("mise.exe");
        fs::write(&mise, "mise").unwrap();

        // A mise-shim.exe on PATH happens in dev environments that build it, so
        // the assertion is scoped to what this test controls. `file::which` on
        // Windows matches the extension only, so filter to existing files the
        // same way the resolver does before deciding to skip.
        let found = find_mise_shim_bin(&mise);
        if file::which("mise-shim.exe")
            .filter(|p| p.is_file())
            .is_none()
        {
            assert_eq!(found, None);
        }
    }

    #[test]
    fn a_path_without_a_command_shim_keeps_the_other_directories() {
        let root = tempfile::tempdir().unwrap();
        let [shims, other_shim, system] =
            ["shims", "other-shim", "system"].map(|name| root.path().join(name));
        for dir in [&shims, &other_shim, &system] {
            fs::create_dir(dir).unwrap();
        }
        let write_shim = |dir: &Path, name: &str| {
            if cfg!(windows) {
                // What `windows_shim_mode = "file"` writes: no file has the proxy's `.exe` name.
                let shim = format!("{GENERATED_WINDOWS_CMD_SHIM_HEADER}mise x -- {name} %*\r\n");
                fs::write(dir.join(format!("{name}.cmd")), shim).unwrap();
            } else {
                file::make_symlink(&env::MISE_BIN, &dir.join(name)).unwrap();
            }
        };
        write_shim(&shims, "rust-analyzer");
        write_shim(&other_shim, "node");
        let program = format!("rust-analyzer{}", std::env::consts::EXE_SUFFIX);
        fs::write(system.join(program), "system").unwrap();

        let path = std::env::join_paths([&shims, &other_shim, &system]).unwrap();
        let kept = std::env::join_paths([&other_shim, &system]).unwrap();
        assert_eq!(
            path_without_shims_of("rust-analyzer", &path),
            Some(kept.clone())
        );
        assert_eq!(path_without_shims_of("rust-analyzer", &kept), None);
        assert_eq!(
            path_without_shims_of("rust-analyzer", shims.as_os_str()),
            None
        );
    }
}
