use super::settings::{Settings, SettingsExt};
use crate::toolset::{ToolVersion, Toolset};
use crate::{dirs, file, lockfile, runtime_symlinks, shims};
use eyre::{Context, Result};
use std::path::PathBuf;
use std::sync::Arc;

use super::Config;

#[async_backtrace::framed]
pub async fn rebuild_shims_and_runtime_symlinks(
    config: &Arc<Config>,
    ts: &Toolset,
    new_versions: &[ToolVersion],
    lockfile_update_mode: lockfile::LockfileUpdateMode,
) -> Result<()> {
    let changed_install_paths = new_versions
        .iter()
        .map(ToolVersion::install_path)
        .collect::<Vec<_>>();
    rebuild_shims_and_runtime_symlinks_for_changes(
        config,
        ts,
        new_versions,
        &changed_install_paths,
        &changed_install_paths,
        lockfile_update_mode,
    )
    .await?;
    generate_lockfiles_after_changes(config, new_versions, lockfile_update_mode).await
}

/// [`rebuild_shims_and_runtime_symlinks`] for a command pointed at a shared
/// install directory (`mise install --system`): runtime links in `targeted_dirs`
/// are repaired, with sudo if needed, even when nothing new was installed there.
pub async fn rebuild_shims_and_runtime_symlinks_targeting(
    config: &Arc<Config>,
    ts: &Toolset,
    new_versions: &[ToolVersion],
    targeted_dirs: &[PathBuf],
    lockfile_update_mode: lockfile::LockfileUpdateMode,
) -> Result<()> {
    let changed_install_paths = new_versions
        .iter()
        .map(ToolVersion::install_path)
        .collect::<Vec<_>>();
    let link_paths = [changed_install_paths.as_slice(), targeted_dirs].concat();
    rebuild_shims_and_runtime_symlinks_for_changes(
        config,
        ts,
        new_versions,
        &changed_install_paths,
        &link_paths,
        lockfile_update_mode,
    )
    .await?;
    generate_lockfiles_after_changes(config, new_versions, lockfile_update_mode).await
}

/// Run complete lockfile generation once the shim farm reflects the change.
///
/// `rebuild_shims_and_runtime_symlinks_for_changes` skips the merge-mode
/// lockfile update under `lockfile_mode = "generate"`, so every caller that can
/// change what the lockfile should contain has to run generation itself.
/// Without this, a config-only removal leaves the dropped tool's entry — and the
/// dependency sidecar it references — behind until the next install regenerates.
///
/// Call this only when the configuration actually changed. Generation resolves
/// and rewrites, so running it for a command that turned out to be a no-op would
/// both rewrite an unrelated stale lockfile and let a resolution failure fail a
/// command that had nothing to do.
pub async fn generate_lockfiles_after_changes(
    config: &Arc<Config>,
    new_versions: &[ToolVersion],
    lockfile_update_mode: lockfile::LockfileUpdateMode,
) -> Result<()> {
    if Settings::get().generate_lockfiles()
        && Settings::get().lockfile_enabled()
        && (!Settings::get().locked
            || lockfile_update_mode == lockfile::LockfileUpdateMode::AllowLocked)
    {
        lockfile::generate::ensure_install_succeeded()?;
        Box::pin(crate::frontend::generate_lockfiles_after_install(
            config.clone(),
            new_versions,
            lockfile_update_mode,
        ))
        .await?;
    }
    Ok(())
}

/// Reconcile runtime links and shim farms after versions have been removed.
/// Removed versions determine which physical farm changed, but are not passed
/// to lockfile update logic as newly installed versions.
pub async fn rebuild_shims_and_runtime_symlinks_after_removal(
    config: &Arc<Config>,
    ts: &Toolset,
    removed_install_paths: &[PathBuf],
) -> Result<()> {
    rebuild_shims_and_runtime_symlinks_for_changes(
        config,
        ts,
        &[],
        removed_install_paths,
        removed_install_paths,
        lockfile::LockfileUpdateMode::Normal,
    )
    .await
}

/// Reconcile a shim farm after a configuration-only change, where there is no
/// installed or removed tool path from which to infer ownership.
pub async fn rebuild_shims_and_runtime_symlinks_for_scope(
    config: &Arc<Config>,
    ts: &Toolset,
    scope: shims::ShimScope,
) -> Result<()> {
    let system_installs = Settings::get().system_installs_dir().to_path_buf();
    let changed_install_paths = match scope {
        shims::ShimScope::User => vec![dirs::INSTALLS.to_path_buf()],
        shims::ShimScope::System => vec![system_installs],
        shims::ShimScope::Both => vec![dirs::INSTALLS.to_path_buf(), system_installs],
    };
    rebuild_shims_and_runtime_symlinks_for_changes(
        config,
        ts,
        &[],
        &changed_install_paths,
        &changed_install_paths,
        lockfile::LockfileUpdateMode::Normal,
    )
    .await
}

/// Rebuild runtime symlinks and shims, and leave lockfiles alone. `ts` may have been
/// resolved offline, when a tool that is not installed has no version to lock.
pub(crate) async fn rebuild_links_and_shims(
    config: &Arc<Config>,
    ts: &Toolset,
    changed_install_paths: &[PathBuf],
    link_paths: &[PathBuf],
) -> Result<()> {
    crate::tool_uninstall_hooks::refresh(config, ts);
    measure!("rebuilding runtime symlinks", {
        runtime_symlinks::rebuild_for_toolset(config, ts, link_paths)
            .await
            .wrap_err("failed to rebuild runtime symlinks")?;
    });
    measure!("rebuilding shims", {
        let system_installs = Settings::get().system_installs_dir().to_path_buf();
        let installs_collocated = file::storage_paths_eq(&system_installs, &dirs::INSTALLS);
        let system_changed = installs_collocated
            || changed_install_paths
                .iter()
                .any(|path| path.starts_with(&system_installs));
        let user_changed = installs_collocated
            || changed_install_paths.is_empty()
            || changed_install_paths
                .iter()
                .any(|path| !path.starts_with(&system_installs));
        if user_changed {
            shims::reshim_for(config, ts, false, shims::ShimScope::User)
                .await
                .wrap_err("failed to rebuild user shims")?;
        }
        if system_changed {
            shims::reshim_for(config, ts, false, shims::ShimScope::System)
                .await
                .wrap_err("failed to rebuild system shims")?;
        }
    });
    Ok(())
}

async fn rebuild_shims_and_runtime_symlinks_for_changes(
    config: &Arc<Config>,
    ts: &Toolset,
    new_versions: &[ToolVersion],
    changed_install_paths: &[PathBuf],
    link_paths: &[PathBuf],
    lockfile_update_mode: lockfile::LockfileUpdateMode,
) -> Result<()> {
    rebuild_links_and_shims(config, ts, changed_install_paths, link_paths).await?;
    if Settings::get().generate_lockfiles() {
        return Ok(());
    }
    lockfile::migrate_tool_lockfiles(config)?;
    // Snapshot the lockfiles' platform keys BEFORE update_lockfiles writes
    // current-platform entries — auto-lock uses this to tell a curated lockfile
    // (existing entries are authoritative) from a fresh one (expand to common).
    let pre_install_platforms = if new_versions.is_empty() {
        Default::default()
    } else {
        lockfile::snapshot_pre_install_platforms(config, ts, new_versions)
    };
    let tool_config_locked =
        lockfile::tool_config_locked_lockfiles(config, lockfile_update_mode).await;
    let has_deferred_provenance = measure!("updating lockfiles", {
        lockfile::update_lockfiles(
            config,
            ts,
            new_versions,
            lockfile_update_mode,
            &tool_config_locked,
        )
        .await
        .wrap_err("failed to update lockfiles")?
    });
    if !new_versions.is_empty() || has_deferred_provenance {
        measure!("auto-locking platforms", {
            lockfile::auto_lock_new_versions(
                config,
                ts,
                new_versions,
                &pre_install_platforms,
                lockfile_update_mode,
                &tool_config_locked,
            )
            .await
            .wrap_err("failed to auto-lock platforms")?;
        });
    }

    Ok(())
}
