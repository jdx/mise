//! Installing and uninstalling a tool version: the default install flow, install directories,
//! install locks, progress weights and provenance checks.

use std::path::{Path, PathBuf};

use super::Backend;
use super::platform_target::PlatformTarget;
use super::previous_install::{self, PreviousInstall};
use crate::config::{Settings, SettingsExt};
use crate::file::{display_path, remove_all_with_warning};
use crate::install_context::InstallContext;
use crate::install_tree::{self, InstalledTree, TreeAudit};
use crate::lockfile::ProvenanceType;
use crate::toolset::{ToolVersion, install_state};
use crate::{dirs, env, file};
use jdx_err::{Result, bail, err};

/// Whether the version `tv` names is still installed somewhere other than
/// `install_path`: the user's own copy of a version also installed for the
/// system, or the other way round.
pub(super) fn other_copy_remains(tv: &ToolVersion, install_path: &Path) -> bool {
    let tool_dir = tv.ba().tool_dir_name();
    let pathname = tv.tv_pathname();
    let mut version = tv.clone();
    version.install_path = None;
    [
        version.install_path(),
        dirs::INSTALLS.join(&tool_dir).join(&pathname),
        Settings::get()
            .system_installs_dir()
            .join(&tool_dir)
            .join(&pathname),
    ]
    .into_iter()
    .any(|path| path != install_path && std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()))
}

/// Whether the installed copy of `tv` is the artifact the lockfile pins for this
/// platform. A rolling version that moved upstream is then up to date: reinstalling
/// it would install the pinned artifact again.
fn is_pinned_artifact_installed(tv: &ToolVersion, platform_key: &str) -> bool {
    let digest = |checksum: &str| {
        let checksum = checksum.trim();
        checksum
            .strip_prefix("sha256:")
            .unwrap_or(checksum)
            .to_ascii_lowercase()
    };
    let pinned = tv
        .lock_platforms
        .get(platform_key)
        .and_then(|info| info.checksum.as_deref());
    let installed = install_state::read_checksum(&tv.install_path());
    pinned.is_some_and(|pinned| installed.is_some_and(|i| digest(&i) == digest(pinned)))
}

/// Names of the cached entries of a version that describe one physical
/// installation: bin paths and a plugin's `exec-env` can name its path. Each
/// cache file gets a key suffix (`exec_env-<key>.msgpack.z`, vfox's
/// `exec_env_<hash>.msgpack.z`), so they are matched by prefix.
const INSTALL_CACHE_PREFIXES: [&str; 3] = ["bin_paths", "exec_env", "list_bin_paths"];

/// Drops the cached entries that describe one installation of `tv`. The user's
/// and the system copy of a version share its cache, so these go when either
/// copy is removed, while the other keeps the rest of the cache.
pub(super) fn forget_install_cache(tv: &ToolVersion) {
    let Ok(entries) = std::fs::read_dir(tv.cache_path()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if INSTALL_CACHE_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            let _ = remove_all_with_warning(entry.path());
        }
    }
}

/// With install verification on, whether the installed files are not the ones mise.lock
/// records, for an install about to be replaced: a failed reinstall must not put it back.
/// One with files the user added is put back, as `mise install` without `--force` keeps it.
fn known_to_differ<B: Backend + ?Sized>(
    backend: &B,
    ctx: &InstallContext,
    tv: &ToolVersion,
) -> bool {
    if !install_tree::enabled(ctx.verify) {
        return false;
    }
    let differs = matches!(
        backend.audit_installed_tree(tv),
        TreeAudit::Differs { kept: None, .. } | TreeAudit::Unreadable { kept: None, .. }
    );
    if differs {
        warn!(
            "{}: the installed files differ from mise.lock or cannot be read, so they will not be kept if the reinstall fails",
            tv.style()
        );
    }
    differs
}

/// Whether uninstalling `install_path` goes through the root helper, as a
/// version in a root-owned system installs directory does for a normal user.
/// Backend hooks run as this user then, and cannot change that installation.
pub(crate) fn removes_with_sudo(install_path: &Path) -> bool {
    env::install_path_category(install_path) == env::InstallPathCategory::System
        && crate::tool_purgatory::needs_sudo_to_remove(install_path)
}

/// Delete a system installation the user cannot write to through `sudo`, the
/// way `mise install --system` publishes one. Returns false for any other
/// installation, which the caller deletes itself.
pub(super) fn remove_system_install_with_sudo(
    tv: &ToolVersion,
    install_path: &Path,
) -> jdx_err::Result<bool> {
    #[cfg(unix)]
    if removes_with_sudo(install_path) {
        let manual = format!("mise uninstall {}@{}", tv.ba().short, tv.version);
        crate::system_install::remove(install_path, &manual)?;
        return Ok(true);
    }
    let _ = (tv, install_path);
    Ok(false)
}

pub(super) fn make_install_dirs(tv: &ToolVersion) -> jdx_err::Result<()> {
    let _ = remove_all_with_warning(tv.install_path());
    if !Settings::get().always_keep_download {
        let download_path = tv.download_path();
        if let Err(err) = crate::http::cleanup_download_dir(&download_path) {
            debug!(
                "failed to clean download directory {}: {err:#}",
                display_path(&download_path)
            );
        }
    }
    let _ = remove_all_with_warning(tv.cache_path());
    let _ = file::remove_file(tv.install_path()); // removes if it is a symlink
    file::create_dir_all(tv.install_path())?;
    file::create_dir_all(tv.download_path())?;
    file::create_dir_all(tv.cache_path())?;
    Ok(())
}

/// Helper function for calculating install operation count in HTTP/S3-style backends.
/// Used by HttpBackend and S3Backend to avoid code duplication.
/// Share of an install the initial fetch is assumed to take when a backend has
/// not said otherwise. Downloading is normally the long pole; verification and
/// extraction split what is left.
const DOWNLOAD_OPERATION_WEIGHT: f64 = 0.7;

/// Replacing an existing install before the new one is fetched.
const UNINSTALL_OPERATION_WEIGHT: f64 = 0.05;

/// Run a blocking lock acquisition without starving the async runtime. The
/// holder of an install lock is often another install in this same process
/// (parallel tasks sharing a tool); if the waiter blocks its worker thread, the
/// holder's tasks queued on that worker never run and neither side finishes.
/// `block_in_place` hands the worker's queued tasks to other workers first.
fn block_on_lock<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// What an install says while another process holds its tool-version lock.
/// Naming the PID matters: the holder is usually a shim auto-installing the
/// tool, and a shim's command line reads like the tool (`node app.js`), not
/// like mise.
pub(crate) fn install_lock_wait_message(holder_pid: Option<u32>) -> String {
    match holder_pid {
        Some(pid) => format!("waiting for install lock held by pid {pid}"),
        None => "waiting for install lock".to_string(),
    }
}

/// Weight the first operation as the fetch and split the remainder evenly over
/// whatever verification and unpacking steps the backend declared.
pub(crate) fn default_operation_weights(count: usize) -> Vec<f64> {
    match count {
        0 => vec![],
        1 => vec![1.0],
        n => {
            let rest = (1.0 - DOWNLOAD_OPERATION_WEIGHT) / (n - 1) as f64;
            std::iter::once(DOWNLOAD_OPERATION_WEIGHT)
                .chain(std::iter::repeat_n(rest, n - 1))
                .collect()
        }
    }
}

pub(crate) fn http_install_operation_count(
    has_checksum_opt: bool,
    platform_key: &str,
    tv: &ToolVersion,
) -> usize {
    let settings = Settings::get();
    let mut count = 2; // download + extraction
    if has_checksum_opt {
        count += 1;
    }
    let lockfile_enabled = settings.lockfile_enabled();
    let has_lockfile_checksum = tv
        .lock_platforms
        .get(platform_key)
        .and_then(|p| p.checksum.as_ref())
        .is_some();
    if lockfile_enabled || has_lockfile_checksum {
        count += 1;
    }
    count
}

/// Check that the provenance type recorded in the lockfile is still enabled in settings.
/// `is_disabled` receives the provenance type and returns `Ok(true)` when the corresponding
/// setting is off, or `Err` for provenance types unexpected in the calling backend.
pub(crate) fn ensure_provenance_setting_enabled(
    tv: &ToolVersion,
    platform_key: &str,
    is_disabled: impl FnOnce(&ProvenanceType) -> Result<bool>,
) -> Result<()> {
    let provenance = tv
        .lock_platforms
        .get(platform_key)
        .and_then(|pi| pi.provenance.as_ref());
    let Some(provenance) = provenance else {
        return Ok(());
    };
    if is_disabled(provenance)? {
        return Err(err!(
            "Lockfile requires {provenance} provenance for {tv} but the corresponding \
             verification setting is disabled. This may indicate a downgrade attack. \
             Enable the setting or update the lockfile."
        ));
    }
    Ok(())
}

/// Whether `tv` is a system install that this user can only replace through the
/// elevated path, because it cannot write the install or the directory it is in.
#[cfg(unix)]
fn replaced_through_elevation(tv: &ToolVersion) -> bool {
    tv.install_path_is_explicit
        && env::install_path_category(&tv.install_path()) == env::InstallPathCategory::System
        && (crate::system_install::needs_elevation(&tv.install_path())
            || crate::tool_purgatory::needs_sudo_to_remove(&tv.install_path()))
}

/// Reports the options of `request` that `backend` does not read: an error, or a warning for a
/// backend that only warns. `mise lock` checks them too, so that it does not lock a tool that
/// no install accepts.
pub fn check_request_options<B: Backend + ?Sized>(
    backend: &B,
    request: &crate::toolset::ToolRequest,
) -> jdx_err::Result<()> {
    let Some(spec) = backend.option_spec() else {
        return Ok(());
    };
    // A tool stub file adds its own `bin` field to the tool's options.
    let stub_keys: &[&str] = if matches!(request.source(), crate::toolset::ToolSource::ToolStub(_))
    {
        &["bin"]
    } else {
        &[]
    };
    spec.check(
        &crate::install_layout::resolver::redact_credentials(&backend.ba().short),
        &backend.get_type(),
        &request.options(),
        stub_keys,
    )
}

/// The default [`Backend::install_version`]: everything around a backend's own
/// [`Backend::install_version_`], from validating the request to recording the install.
pub(super) async fn install_version<B: Backend + ?Sized>(
    backend: &B,
    mut ctx: InstallContext,
    tv: ToolVersion,
) -> jdx_err::Result<ToolVersion> {
    // Before anything is keyed by the version: it names the install directory, which plugin
    // hooks put into shell commands, and backends format it into download URLs.
    if tv.request.uses_resolved_version_as_pathname() {
        crate::toolset::tool_request::validate_installable_version(&tv.version)?;
    }
    // Read through the BackendArg so a tool alias reaches the registry entry.
    if let Some((short, reason)) = backend.ba().registry_deprecation() {
        warn_once!("{short} is deprecated: {reason}");
    }
    // Toolset installs preflight these options before doing any work, but direct callers
    // such as `install-into` must be protected here too, before `prepare_install_version`,
    // which can already run a package manager with the request's `install_env`.
    tv.request.ensure_safe_install_options()?;
    let graph_install_is_current = !ctx.locked
        && !ctx.force
        && (tv.uv_lock.is_some() || tv.aube_lock.is_some())
        && backend
            .is_install_satisfied_or_false(&ctx.config, &tv, true)
            .await;
    let mut tv = if graph_install_is_current {
        if let Some(graph) = &tv.uv_lock {
            graph.warn_if_missing();
        }
        if let Some(graph) = &tv.aube_lock {
            graph.warn_if_missing();
        }
        tv
    } else {
        backend.prepare_install_version(&ctx, tv).await?
    };
    check_request_options(backend, &tv.request)?;

    // Check for --locked mode: if enabled and no lockfile URL exists, fail early
    // Exempt tool stubs from lockfile requirements since they are ephemeral
    // Also exempt backends that don't support URL locking (e.g., Rust uses rustup)
    // This must run before the dry-run check so that --locked --dry-run still validates
    let settings = Settings::get();
    if ctx.locked && settings.lockfile == Some(false) {
        bail!(
            "locked mode requires lockfile to be enabled\n\
            hint: Remove `lockfile = false` or set `lockfile = true`, or disable locked mode"
        );
    }
    if ctx.locked && backend.requires_lockfile_url(&tv) {
        if settings.locked_require_checksum.is_some() {
            deprecated_at!(
                "2027.10.0",
                "2028.10.0",
                "setting.locked_require_checksum",
                "locked_require_checksum is no longer needed: locked mode always requires a lockfile checksum. Remove the setting."
            );
        }
        let platform_key = backend.get_platform_key_for(&tv);
        let locked_platform = tv.lock_platforms.get(&platform_key);
        if let Some(err) = backend
            .locked_entry_error(&tv, &platform_key, locked_platform)
            .or_else(|| {
                let target = PlatformTarget::from_current();
                backend.locked_platform_error(&tv, &target, &platform_key, locked_platform)
            })
            .or_else(|| {
                backend.locked_dependencies_error(&ctx.config, &tv, &platform_key, locked_platform)
            })
        {
            return Err(err);
        }
    }

    // Without --locked, an entry whose URL is a build for another platform is resolved
    // again. Drop it before anything reads it: the checksum names the install directory, and
    // the lockfile is written from what this install returns, even one that does nothing.
    if !ctx.locked {
        let platform_key = backend.get_platform_key_for(&tv);
        let target = PlatformTarget::from_current();
        if let Some(info) = tv.lock_platforms.get_mut(&platform_key)
            && info
                .url
                .as_deref()
                .is_some_and(|url| !backend.locked_url_suits_platform(&target, url))
        {
            // The recorded provenance stays, and the new build has to meet it.
            info.url = None;
            info.url_api = None;
            info.checksum = None;
            info.size = None;
        }
    }

    // A rolling release (e.g. a `nightly` tag) keeps the same version string,
    // so its install dir already existing does NOT mean it's up-to-date.
    let rolling_reinstall = !ctx.force
        && backend.is_version_installed(&ctx.config, &tv, true)
        && !is_pinned_artifact_installed(&tv, &backend.get_platform_key_for(&tv))
        && backend.is_rolling_version_outdated(&ctx.config, &tv).await;

    // Handle dry-run mode early to avoid plugin installation
    if ctx.dry_run {
        use crate::ui::progress_report::ProgressIcon;
        let installed = !ctx.force
            && backend
                .is_install_satisfied_or_false(&ctx.config, &tv, true)
                .await
            && !rolling_reinstall;
        let tree_check = if installed {
            backend.check_installed_tree(&ctx, &tv)
        } else {
            InstalledTree::NotChecked
        };
        // The install itself would fail, not reinstall: the preview says so.
        if tree_check == InstalledTree::Refused {
            bail!(
                "{}: the installed files differ from mise.lock and would not be replaced",
                tv.style()
            );
        }
        let satisfied = installed && tree_check != InstalledTree::Differs;
        tv.install_satisfied = Some(satisfied);
        if satisfied {
            ctx.pr
                .finish_with_icon("already installed".into(), ProgressIcon::Skipped);
        } else {
            // Only when an install would actually happen. Asking whether an already-installed
            // tool *could* be installed is a different question, and answering it here would
            // start failing `--dry-run` on machines whose tools predate a registry
            // restriction -- for an install that is not going to be attempted.
            backend.verify_install_feasible(&ctx, &tv).await?;
            ctx.pr
                .finish_with_icon("would install".into(), ProgressIcon::Skipped);
        }
        return Ok(tv);
    }

    // Identity layout: choose (and reserve) the directory this install goes into
    // before anything is keyed by it. A legacy install, an explicit
    // destination, or a request the layout does not cover returns `None`
    // and keeps its legacy path.
    let allocated = crate::install_layout::resolver::allocate(&tv, ctx.force || rolling_reinstall)?;
    if let Some(allocated) = &allocated {
        tv.install_path = Some(allocated.dir.clone());
    } else if let Some(legacy) = crate::install_layout::resolver::legacy_in_place(&tv) {
        // A legacy install is refreshed where it is. Its path is fixed now: a
        // forced reinstall removes it first, and the path would otherwise
        // resolve to a hashed directory that nothing records.
        tv.install_path = Some(legacy);
    }

    #[cfg(unix)]
    if tv.install_path_is_explicit
        && env::install_path_category(&tv.install_path()) == env::InstallPathCategory::System
        && crate::system_install::needs_elevation(&tv.install_path())
        && (ctx.force
            || rolling_reinstall
            || !backend
                .is_install_satisfied_or_false(&ctx.config, &tv, true)
                .await)
    {
        let mut ctx = ctx;
        ctx.force |= rolling_reinstall;
        return crate::system_install::install(backend, ctx, tv).await;
    }

    if let Some(plugin) = backend.plugin() {
        plugin.is_installed_err()?;
    }

    // Incomplete markers are keyed by logical tool/version rather than by
    // the physical install path. Use the same logical key as link and
    // uninstall so shared and system installs cannot have their marker
    // cleared while an install is still in progress.
    let state_version = tv.state_key();
    // An identity-layout installation is shared by every spelling of its tool, so
    // it is locked by its own directory as well as by this tool's state below.
    let mut _identity_lock = block_on_lock(|| {
        crate::install_layout::resolver::lock_install(&tv.install_path(), &|pid| {
            ctx.pr.set_message(install_lock_wait_message(pid));
        })
    })?;
    // Another mise may be installing this exact version. Say so while we
    // wait on it: a row that sits in "resolving" for a minute looks hung.
    let mut _state_lock = Some(block_on_lock(|| {
        install_state::lock_tool_version_with_notice(tv.ba(), &state_version, &|pid| {
            ctx.pr.set_message(install_lock_wait_message(pid));
        })
    })?);
    // Another mise may have finished installing while we waited for the lock. The
    // installed versions this process memoized before then are stale, and the
    // configured install dependencies of later tools resolve against them.
    install_state::reset_tools();

    let mut install_satisfied = backend
        .is_install_satisfied_or_false(&ctx.config, &tv, true)
        .await
        && !rolling_reinstall;
    // With install verification on, an install whose files differ from the
    // digest mise.lock records is replaced, as a forced install would be.
    // It is checked under the locks, so it is the install another mise may
    // have just finished.
    let tree_check = if install_satisfied && !ctx.force {
        backend.check_installed_tree(&ctx, &tv)
    } else {
        InstalledTree::NotChecked
    };
    install_tree::note(tv.to_string(), tree_check);
    if tree_check == InstalledTree::Refused {
        bail!(
            "{}: the installed files differ from mise.lock and were not replaced",
            tv.style()
        );
    }
    let mut tree_differs = tree_check == InstalledTree::Differs;
    // A system install that this user cannot replace, because it cannot
    // write the install or the directory it is in (where removing it takes
    // sudo), is replaced through the elevated path, which stages the new
    // files before anything is removed and takes these locks itself.
    #[cfg(unix)]
    if tree_differs && replaced_through_elevation(&tv) {
        drop(_state_lock);
        drop(_identity_lock);
        let mut ctx = ctx;
        ctx.force = true;
        return crate::system_install::install(backend, ctx, tv).await;
    }
    install_satisfied &= !tree_differs;
    let mut force = ctx.force || tree_differs;

    // An identity-layout installation found in a read-only shared root, or a
    // variant standing in for a bare version, is used as it is; anything that
    // would write (a forced or incompatible install, or a postinstall hook that
    // runs even when nothing is installed) is allocated afresh in the primary
    // root first, before it can touch that directory.
    let mut allocated = allocated;
    let always_postinstall = tv
        .request
        .options()
        .postinstall()
        .is_some_and(|(_, always)| always);
    if allocated.as_ref().is_some_and(|a| a.read_only)
        && (force || rolling_reinstall || !install_satisfied || always_postinstall)
    {
        let mut bare = tv.clone();
        bare.install_path = None;
        allocated = crate::install_layout::resolver::allocate(&bare, true)?;
        tv.install_path = allocated.as_ref().map(|a| a.dir.clone());
        install_satisfied = false;
        // The destination is now the primary directory: lock that one before
        // anything is changed in it. Locks are always taken installation first,
        // then the tool's state, so the state lock is released and retaken
        // for the new destination. (A shared root is never locked.)
        _state_lock = None;
        _identity_lock = None;
        _identity_lock = block_on_lock(|| {
            crate::install_layout::resolver::lock_install(&tv.install_path(), &|pid| {
                ctx.pr.set_message(install_lock_wait_message(pid));
            })
        })?;
        _state_lock = Some(block_on_lock(|| {
            install_state::lock_tool_version_with_notice(tv.ba(), &tv.state_key(), &|pid| {
                ctx.pr.set_message(install_lock_wait_message(pid));
            })
        })?);
    }

    // Only an explicit --system/--shared request may replace a shared install.
    if (force || !install_satisfied || rolling_reinstall) && tv.install_path.is_none() {
        let destination = tv.install_path();
        if env::install_path_category(&destination) != env::InstallPathCategory::Local {
            tv.install_path = Some(tv.ba().installs_path().join(tv.tv_pathname()));
            install_satisfied = false;
        } else if tv.ba().install_short() != tv.ba().short {
            // Routed shorthands bypass the path cache. Removing the local slot
            // must not redirect a later lookup to a shared copy of that version.
            tv.install_path = Some(destination);
        }
    }

    let mut will_uninstall = (force
        || (rolling_reinstall && !backend.updates_rolling_version_in_place()))
        && backend.is_version_installed(&ctx.config, &tv, true);

    if install_satisfied && !will_uninstall {
        // A satisfied identity-layout install is shared: make sure this tool
        // has its version link, and remember a lockfile pin that adopted it.
        if let Err(err) = crate::install_layout::resolver::note_reuse(&tv) {
            warn!("could not record the use of {}: {err:#}", tv.style());
        }
        // Nothing was installed. With install verification on, every
        // installed version comes through here to be checked, and is not to
        // be reported (or passed to hooks) as installed. Without it, one that
        // comes through was asked for by name, and is reported as before.
        if install_tree::enabled(ctx.verify) {
            tv.install_satisfied = Some(true);
        }
        let message = if let Some((script, true)) = tv.request.options().postinstall() {
            tv.install_satisfied = Some(true);
            ctx.pr
                .set_message("running custom postinstall hook".to_string());
            ctx.prepare_install_dependencies(&tv.request).await?;
            backend.run_postinstall_hook(&ctx, &tv, script).await?;
            // A command the hook added joins the links mise generated earlier.
            if install_tree::generated_bins_marked(&tv.install_path()) {
                keep_receipt_off_path(&ctx, backend, &tv).await?;
            }
            "postinstall complete"
        } else {
            "already installed"
        };
        // The store can disappear after the initial health check, including
        // during an always-run hook. Recheck under the same lock as a fresh install.
        let completion = block_on_lock(|| backend.lock_install_publication(Some(&ctx.pr)))?;
        if completion.is_some() {
            backend.verify_install(&ctx, &tv).await?;
        }
        // Of a mise that was killed after it had replaced this version.
        previous_install::remove_leftover(backend, &tv.install_path());
        ctx.pr.finish_with_icon(
            message.into(),
            crate::ui::progress_report::ProgressIcon::Skipped,
        );
        return Ok(tv);
    }
    // The scheduler has released this tool only after its in-batch dependencies
    // succeeded. Validate configured dependencies before replacing the target or
    // creating any of its install directories, then reuse the stored context in
    // backend and tool-level hooks.
    ctx.prepare_install_dependencies(&tv.request).await?;

    // From here the install writes into its directory: repairing it in place
    // or installing it afresh.
    if let Some(allocated) = &allocated {
        crate::install_layout::resolver::note_writing(allocated)?;
    }

    // Repair in place before anything below removes the working install.
    if !force
        && !rolling_reinstall
        && !will_uninstall
        && backend.is_version_installed(&ctx.config, &tv, true)
        && backend.repair_install(&ctx, &tv).await?
    {
        // The installation is complete as it stands; make sure its version link and
        // any lockfile pin are recorded.
        crate::install_layout::resolver::note_satisfied(&tv);
        backend.finish_install_changes(&ctx, &tv).await?;
        backend.verify_repaired_install(&ctx, &tv).await?;
        // The check above skipped this install because it was not complete. The
        // repair changed none of the files that were there, so they are checked
        // now, unless something is still missing and the digest cannot match.
        let tree_check = if !install_tree::enabled(ctx.verify) {
            InstalledTree::NotChecked
        } else if backend.install_tree_complete(&tv) {
            backend.check_installed_tree(&ctx, &tv)
        } else {
            InstalledTree::NotVerified("it does not have every file its release lists")
        };
        install_tree::note(tv.to_string(), tree_check);
        if tree_check == InstalledTree::Refused {
            bail!(
                "{}: the installed files differ from mise.lock and were not replaced",
                tv.style()
            );
        }
        if tree_check != InstalledTree::Differs {
            install_state::clear_incomplete_marker_best_effort(tv.ba(), &tv.state_key());
            ctx.pr.finish_with_message("updated".to_string());
            return Ok(tv);
        }
        #[cfg(unix)]
        if replaced_through_elevation(&tv) {
            drop(_state_lock);
            drop(_identity_lock);
            let mut ctx = ctx;
            ctx.force = true;
            return crate::system_install::install(backend, ctx, tv).await;
        }
        force = true;
        tree_differs = true;
        will_uninstall = true;
    }

    // Query backend for its operation plan and set up progress tracking
    let mut weights = backend.install_operation_weights(&tv, &ctx).await;
    if will_uninstall {
        // Removing the old install is bookkeeping next to fetching the new
        // one, so it leads the plan with a small share.
        weights.insert(0, UNINSTALL_OPERATION_WEIGHT);
    }
    ctx.pr.start_operations_weighted(&weights);

    // A Nix uninstall authorizes a specific private copy before its hook.
    // Do not replace it while that claim is held. Never wait for a hook
    // while holding the slot lock, as the hook may itself invoke mise.
    let replacement = crate::tool_uninstall_hooks::claim_nix_slot(backend, &tv)?;

    // Put back by its drop if anything fails before the new install is in
    // place. An install whose files are not the ones mise.lock records is not
    // worth keeping: a failed reinstall must not leave it in use.
    let mut previous = None;
    if will_uninstall {
        // `--force` and rolling reinstalls skipped the check above.
        if !tree_differs && !known_to_differ(backend, &ctx, &tv) {
            previous = PreviousInstall::set_aside(backend, &ctx.config, &tv).await?;
        }
        if ctx.keep_unless_replaced && previous.is_none() {
            bail!("the installed version could not be put back if the new install failed");
        }
        // A reinstall runs no uninstall commands, and the old record goes with
        // the old files, so that a failed replacement is not left holding it.
        let install_path = tv.install_path();
        let record = crate::tool_uninstall_hooks::record_of(&install_path);
        let removed = backend
            .uninstall_version_unlocked(&ctx.config, &tv, ctx.pr.as_ref(), false)
            .await;
        // Also when it failed only after the files were gone.
        crate::tool_uninstall_hooks::forget_removed(&record, &install_path);
        removed?;
        ctx.pr.next_operation();
    }

    ctx.pr.set_message("install".into());

    let old_tv = tv.clone();
    // An in-place update leaves the installed version with the backend, so a
    // failed update must not also take away mise's link to it.
    let kept_symlink = (rolling_reinstall && backend.updates_rolling_version_in_place())
        .then(|| file::resolve_symlink(&tv.install_path()).ok().flatten())
        .flatten();
    let restore_kept_symlink = |tv: &ToolVersion| -> bool {
        let Some(target) = kept_symlink.as_ref() else {
            return false;
        };
        let install_path = tv.install_path();
        // A failure partway through create_install_dirs can leave a directory.
        let _ = file::remove_all(&install_path);
        let restored = install_path
            .parent()
            .map_or(Ok(()), file::create_dir_all)
            .and_then(|()| file::make_symlink(target, &install_path));
        if let Err(err) = &restored {
            warn!("failed to restore the install of {tv}: {err:#}");
        }
        restored.is_ok()
    };
    let publication = block_on_lock(|| backend.lock_install_publication(Some(&ctx.pr)))?;
    if let Err(e) = backend.create_install_dirs(&tv) {
        if restore_kept_symlink(&tv) {
            backend.settle_restored_install(&ctx, &tv).await;
        }
        return Err(e);
    }
    let install_env = tv.install_env();
    let install =
        crate::toolset::with_safe_mode_tool_scope(backend.ba(), backend.install_version_(&ctx, tv));
    let mut tv = match crate::env::with_install_env(install_env, install).await {
        Ok(tv) => tv,
        Err(e) => {
            if previous.is_some() {
                let _ = remove_all_with_warning(old_tv.cache_path());
                backend.cleanup_install_dirs(&old_tv);
            } else {
                backend.cleanup_install_dirs_on_error(&old_tv);
            }
            if restore_kept_symlink(&old_tv) {
                backend.settle_restored_install(&ctx, &old_tv).await;
            }
            // Pass through the error - it will be wrapped at a higher level
            return Err(e);
        }
    };
    // What the install unpacked, before a postinstall hook changes it.
    backend.record_install_tree(&ctx, &mut tv);

    let install_path = tv.install_path();
    // Identity layout: the receipt (it marks the install complete), the version
    // link for the requesting tool and the unlocked selection. A failure after
    // the receipt is written withdraws the install, as below.
    if let Some(allocated) = &allocated
        && let Err(err) =
            crate::install_layout::resolver::finish(&tv, allocated, force || rolling_reinstall)
    {
        crate::install_layout::resolver::unpublish(&install_path);
        return Err(err);
    }
    // Everything below that can fail runs with the install already published,
    // so a failure withdraws it again instead of leaving a receipt behind.
    let bookkeeping = (|| -> jdx_err::Result<()> {
        let mut update_install_state = false;
        if install_path.starts_with(*dirs::INSTALLS)
            || crate::install_layout::resolver::is_primary_install(&install_path)
        {
            install_state::write_backend_meta(backend.ba())?;
            update_install_state = true;
        } else if env::install_path_category(&install_path) != env::InstallPathCategory::Local {
            // For --system/--shared installs, write manifest to the target installs dir
            if let Some(installs_dir) = install_path.parent().and_then(|p| p.parent()) {
                let manifest = installs_dir.join(".mise-installs.toml");
                install_state::write_backend_meta_to(backend.ba(), &manifest)?;
                update_install_state = true;
            }
        }
        if update_install_state {
            install_state::add_tool_version(backend.ba(), &install_path, &tv.tv_pathname());
        }
        Ok(())
    })();
    if let Err(err) = bookkeeping {
        if allocated.is_some() {
            crate::install_layout::resolver::unpublish(&install_path);
        }
        return Err(err);
    }
    // The new install is in place, and stays even when a step below fails.
    if let Some(previous) = previous.take() {
        previous.discard();
    }
    // A prune scheduled for an earlier copy at this path does not apply to this
    // one, which can stay installed even when a step below fails.
    if let Err(err) = crate::tool_purgatory::forget_path(&install_path) {
        warn!(
            "failed to clear the scheduled prune of {}: {err:#}",
            tv.style()
        );
    }

    // A postinstall command may itself need the exclusive data lock.
    drop(publication);
    drop(replacement);
    backend.cleanup_install_dirs(&tv);
    // Reacquire after the hook and hold through verification, hook recording
    // and acknowledgment. An implode during the hook may have removed DATA.
    let _completion;
    let mut postinstalled = false;
    let finished = match backend
        .finish_install_changes(&ctx, &tv)
        .await
        .and_then(|()| block_on_lock(|| backend.lock_install_publication(Some(&ctx.pr))))
    {
        Ok(guard) => {
            _completion = guard;
            postinstalled = true;
            // After the postinstall hook, so a command it adds is linked too.
            if allocated.is_some()
                && let Err(err) = keep_receipt_off_path(&ctx, backend, &tv).await
            {
                warn!("{}: {err:#}", tv.style());
            }
            // Keep the incomplete marker through the postinstall hook, so a
            // failed hook leaves a version no later resolution selects. A
            // verification failure is the backend's to track (packslip keeps
            // a usable binary and marks only its skills incomplete).
            install_state::clear_incomplete_marker_best_effort(tv.ba(), &tv.state_key());
            // A scan that ran while the marker was still there skipped this version,
            // and a reset after `add_tool_version` can have cached that scan.
            install_state::reset_tools();
            backend.record_release_date(&ctx.config, &tv).await;
            backend.verify_install(&ctx, &tv).await
        }
        Err(err) => Err(err),
    };
    // Not before the marker is gone: deleting can take a while, and a mise that is stopped
    // meanwhile must not leave the new install incomplete with the old one half deleted.
    previous_install::remove_leftover(backend, &install_path);
    if let Err(err) = finished {
        // A failed postinstall or verification leaves a half-done install: take
        // it back out of the layout so it is not selected, linked, or taken for
        // complete, and the next install repairs it.
        if allocated.is_some() {
            crate::install_layout::resolver::unpublish(&install_path);
        } else if postinstalled && backend.is_install_path_healthy(&install_path) {
            // Only verification failed, and the version stays in use.
            crate::tool_uninstall_hooks::record_installed(&ctx.config, &tv).await;
        }
        return Err(err);
    }
    // Only now: a failed install must not leave commands behind to run later.
    crate::tool_uninstall_hooks::record_installed(&ctx.config, &tv).await;
    // A refresh of an unlocked request changes what every project that makes the
    // same request selects; say so rather than leave it implied.
    let selection_note = (ctx.force && allocated.as_ref().is_some_and(|a| a.selects.is_some()))
        .then_some("installed (updated the shared selection for this version)");
    ctx.pr
        .finish_with_message(selection_note.unwrap_or("installed").to_string());
    Ok(tv)
}

/// Identity layout: a tool whose executables sit at the top of the install
/// directory would put mise's records of the install (`.mise.published-at` and
/// the like) on `PATH` with them, where shells list them as commands. The
/// receipt is kept out of the installation for that reason. Give such an install a `.mise-bins`
/// directory that links only its executables. The link directory is kept only
/// when the backend puts it on `PATH`; a backend that does not read
/// `.mise-bins` for this install keeps its own layout.
async fn keep_receipt_off_path<B: Backend + ?Sized>(
    ctx: &InstallContext,
    backend: &B,
    tv: &ToolVersion,
) -> jdx_err::Result<()> {
    use crate::backend::MISE_BINS_DIR;
    // A link's target must not depend on the directory it is read from.
    let absolute = |path: PathBuf| std::path::absolute(&path).unwrap_or(path);
    // Windows copies instead of linking, and a copy cannot find the files beside
    // the original; the receipt is no command there either.
    if cfg!(windows) || crate::backend::static_helpers::unpacks_for_windows() {
        return Ok(());
    }
    let install_path = tv.install_path();
    let bins_dir = install_path.join(MISE_BINS_DIR);
    // What mise's own records are called; any other hidden entry may be a file a
    // program reads beside itself.
    let own = install_tree::is_own_name;
    let top_level = || -> Option<Vec<std::fs::DirEntry>> {
        Some(
            std::fs::read_dir(&install_path)
                .ok()?
                .flatten()
                .filter(|entry| !own(&entry.file_name()))
                .collect(),
        )
    };
    let only_executables = |entries: &[std::fs::DirEntry]| {
        !entries.is_empty()
            && entries.iter().all(|entry| {
                let path = entry.path();
                path.is_file() && file::is_executable(&path)
            })
    };
    // A later install of the same directory (an always-run postinstall): link the
    // commands the hook added. The directory stays as it is otherwise, so a shell
    // that already holds it on PATH keeps its commands.
    // Anything already named so, a dangling link included, is not ours to touch.
    if std::fs::symlink_metadata(&bins_dir).is_ok() {
        if install_tree::generated_bins_marked(&install_path)
            && let Some(entries) = top_level()
            // Only while the install is still nothing but executables: a script the
            // hook added next to a resource file would not find it from `.mise-bins`.
            && only_executables(&entries)
        {
            for entry in &entries {
                let link = bins_dir.join(entry.file_name());
                if std::fs::symlink_metadata(&link).is_err() {
                    super::mise_bins::link(&absolute(entry.path()), &link).map_err(|err| {
                        jdx_err::err!(
                            "could not link {} into {MISE_BINS_DIR}: {err:#}",
                            entry.file_name().to_string_lossy()
                        )
                    })?;
                }
            }
        }
        return Ok(());
    }
    // The install is already linked by now, so compare where paths lead.
    let same = |a: &Path, b: &Path| match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    let on_root = |paths: &[PathBuf]| paths.len() == 1 && same(&paths[0], &install_path);
    match backend.list_bin_paths(&ctx.config, tv).await {
        Ok(paths) if on_root(&paths) => {}
        _ => return Ok(()),
    }
    let Some(visible) = top_level() else {
        return Ok(());
    };
    // A program that looks for files beside itself (`$(dirname "$0")/lib`) would
    // not find them from `.mise-bins`, so only an install that is nothing but
    // executables is redirected.
    if !only_executables(&visible) {
        return Ok(());
    }
    let executables = visible.iter().collect::<Vec<_>>();
    // The marker is created, never written through: a file or link already there
    // belongs to the artifact.
    let marker = install_path.join(install_tree::GENERATED_BINS);
    if std::fs::symlink_metadata(&marker).is_ok() {
        return Ok(());
    }
    let linked = file::create_dir_all(&bins_dir).is_ok()
        && executables.iter().all(|entry| {
            super::mise_bins::link(&absolute(entry.path()), &bins_dir.join(entry.file_name()))
                .is_ok()
        });
    let used = linked
        && backend
            .list_bin_paths(&ctx.config, tv)
            .await
            .is_ok_and(|paths| paths.len() == 1 && same(&paths[0], &bins_dir));
    // Marked, so the install-tree digest leaves this directory out: unpacking the
    // artifact for `mise lock` does not make it.
    let marked = used
        && std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)
            .and_then(|mut f| {
                std::io::Write::write_all(&mut f, install_tree::GENERATED_BINS_TOKEN.as_bytes())
            })
            .is_ok();
    if !marked {
        let _ = std::fs::remove_file(&marker);
        if let Err(err) = file::remove_all(&bins_dir) {
            // Moved off the name the backends read, so a partial directory is
            // never taken for the command directory.
            let aside = install_path.join(format!(".mise-bins-partial-{}", std::process::id()));
            if std::fs::rename(&bins_dir, &aside).is_err() {
                warn!(
                    "{}: could not remove the partial {MISE_BINS_DIR}: {err:#}",
                    tv.style()
                );
            }
        }
    }
    Ok(())
}
