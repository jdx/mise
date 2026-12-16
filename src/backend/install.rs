//! Helpers for installing and uninstalling a tool version: install directories,
//! install locks, progress weights and provenance checks.

use std::path::Path;

use crate::config::{Settings, SettingsExt};
use crate::file::{display_path, remove_all_with_warning};
use crate::lockfile::ProvenanceType;
use crate::toolset::ToolVersion;
use crate::{dirs, env, file};
use eyre::{Result, eyre};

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
) -> eyre::Result<bool> {
    #[cfg(unix)]
    if removes_with_sudo(install_path) {
        let manual = format!("mise uninstall {}@{}", tv.ba().short, tv.version);
        crate::system_install::remove(install_path, &manual)?;
        return Ok(true);
    }
    let _ = (tv, install_path);
    Ok(false)
}

pub(super) fn make_install_dirs(tv: &ToolVersion) -> eyre::Result<()> {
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
pub(super) const UNINSTALL_OPERATION_WEIGHT: f64 = 0.05;

/// Run a blocking lock acquisition without starving the async runtime. The
/// holder of an install lock is often another install in this same process
/// (parallel tasks sharing a tool); if the waiter blocks its worker thread, the
/// holder's tasks queued on that worker never run and neither side finishes.
/// `block_in_place` hands the worker's queued tasks to other workers first.
pub(super) fn block_on_lock<T>(f: impl FnOnce() -> T) -> T {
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
        return Err(eyre!(
            "Lockfile requires {provenance} provenance for {tv} but the corresponding \
             verification setting is disabled. This may indicate a downgrade attack. \
             Enable the setting or update the lockfile."
        ));
    }
    Ok(())
}
