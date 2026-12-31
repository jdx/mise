//! Keeps the installation a reinstall replaces until its replacement is in place.
//!
//! It is renamed to a hidden sibling, which costs no copy and stays on the same filesystem,
//! rather than installing the new version elsewhere: many tools write their own path into what
//! they install, so an install has to be made where it will live. Putting the old one back
//! returns it to the path it was made for.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use jdx_err::WrapErr;

use super::install::removes_with_sudo;
use super::{ABackend, Backend};
use crate::args::BackendArg;
use crate::config::{Config, Settings};
use crate::file::{self, display_path, remove_all_with_warning};
use crate::install_layout::record::IdentityRecord;
use crate::install_layout::{catalog, resolver};
use crate::tool_uninstall_hooks;
use crate::toolset::{ToolVersion, install_state};

/// An installation moved out of the way of its replacement. Dropping it puts the installation
/// back, so that an error, a panic or Ctrl-C at any point does too; after [`Self::discard`]
/// it stays aside for [`remove_leftover`], once the replacement is installed.
///
/// The version's install locks have to be held for as long as this exists.
pub(super) struct PreviousInstall {
    ba: BackendArg,
    backend: Option<ABackend>,
    state_key: String,
    name: String,
    install_path: PathBuf,
    aside: PathBuf,
    /// What mise records about the installation outside its directory.
    receipt: Option<String>,
    record: Option<IdentityRecord>,
    links: Vec<(PathBuf, PathBuf)>,
    uninstall_hooks: (PathBuf, Option<String>),
    kept: bool,
    /// Last, so that it is dropped after the installation is back.
    _guard: Option<Box<dyn std::any::Any + Send>>,
}

impl PreviousInstall {
    /// Moves the complete installation of `tv` aside. `None` leaves it where it is, to be
    /// removed before the reinstall: when it could not be put back as it was, or moved. An
    /// error changed nothing, and the installation has to stay.
    pub(super) async fn set_aside<B: Backend + ?Sized>(
        backend: &B,
        config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> jdx_err::Result<Option<Self>> {
        let install_path = tv.install_path();
        // `always_keep_install` asks for what a failed install left, at its own path.
        if Settings::get().always_keep_install
            || removes_with_sudo(&install_path)
            || !backend.can_restore_install(config, tv).await
        {
            return Ok(None);
        }
        let Some(aside) = hidden_path(&install_path, PREVIOUS) else {
            return Ok(None);
        };
        // Left by a mise that was killed. The installation in place is complete, so it is
        // the newer one.
        for name in [PREVIOUS, FAILED] {
            if let Some(leftover) = hidden_path(&install_path, name) {
                backend.cleanup_set_aside(&leftover, &install_path)?;
                if remove_all_with_warning(&leftover).is_err() {
                    return Ok(None);
                }
            }
        }
        let guard = backend.prepare_set_aside(tv, &aside)?;
        let record = tool_uninstall_hooks::record_of(&install_path);
        let previous = Self {
            ba: tv.ba().clone(),
            backend: tv.backend().ok(),
            state_key: tv.state_key(),
            name: tv.style(),
            receipt: catalog::receipt_text(&install_path),
            record: resolver::record_of(&install_path),
            links: resolver::version_links(&install_path),
            uninstall_hooks: (record.clone(), std::fs::read_to_string(record).ok()),
            install_path,
            aside,
            kept: true,
            _guard: guard,
        };
        // Not `file::rename`, which retries for a minute on Windows: a program running from
        // the installation keeps it from being moved for as long as it runs.
        if let Err(err) = std::fs::rename(&previous.install_path, &previous.aside) {
            debug!(
                "cannot move {} aside: {err}",
                display_path(&previous.install_path)
            );
            let mut previous = previous;
            previous.kept = false;
            return Ok(None);
        }
        // The removal that follows asks this again, without the directory to judge by.
        // Dropping `previous` moves it back.
        if resolver::guard_removal(&previous.install_path).is_err() {
            return Ok(None);
        }
        Ok(Some(previous))
    }

    /// Gives up the previous installation, once another has taken its place.
    pub(super) fn discard(mut self) {
        self.kept = false;
    }

    fn restore(&self) -> jdx_err::Result<()> {
        // The uninstall cleared the marker, and the new install may have failed before it set
        // one. Files that are back without the rest must not pass for a complete install, but
        // are worth having back even when that cannot be recorded.
        if let Err(err) =
            install_state::mark_incomplete(&self.ba, &self.state_key, &self.install_path)
        {
            warn!("{}: could not mark it incomplete: {err:#}", self.name);
        }
        // Deleted only when the previous one is back: an interrupted mise soon exits.
        let is_moved = hidden_path(&self.install_path, FAILED)
            .is_some_and(|failed| std::fs::rename(&self.install_path, failed).is_ok());
        if !is_moved {
            file::remove_all(&self.install_path)?;
        }
        file::rename(&self.aside, &self.install_path)?;
        // Each on its own: one that fails must not cost the installation the others.
        let receipt = self.receipt.as_ref().map_or(Ok(()), |receipt| {
            catalog::restore_receipt(&self.install_path, receipt)
        });
        let artifacts = self
            .record
            .as_ref()
            .map_or(Ok(()), resolver::restore_artifacts);
        let links = resolver::restore_version_links(&self.links);
        let (record, hooks) = &self.uninstall_hooks;
        let hooks = hooks
            .as_ref()
            .map_or(Ok(()), |hooks| file::write_atomic(record, hooks));
        receipt
            .wrap_err("could not restore its receipt")
            .and(artifacts.wrap_err("could not restore its checksum in the installs catalog"))
            .and(links.wrap_err("could not restore its version links"))
            .and(hooks.wrap_err("could not restore its uninstall hooks"))?;
        // Last: it was complete when it was moved, and is again from here on.
        install_state::clear_incomplete_marker(&self.ba, &self.state_key)
    }
}

impl Drop for PreviousInstall {
    fn drop(&mut self) {
        if !self.kept {
            return;
        }
        // The install has released this lock. Cleanup of the Nix store takes it too, and must not
        // look while the installation is in neither place. That of builds looks twice instead.
        let backend = self.backend.as_ref();
        let _publication = backend.and_then(|backend| backend.lock_install_publication(None).ok());
        let restored = self.restore();
        resolver::reset_cache();
        install_state::reset_tools();
        match restored {
            Ok(()) => info!("{}: kept the previous installation", self.name),
            // No command to copy: it would need the options and destination of this install.
            Err(err) if self.aside.symlink_metadata().is_err() => warn!(
                "{}: the previous installation is back in {}, but not completely; run the same install again with `--force` to replace it: {err:#}",
                self.name,
                display_path(&self.install_path)
            ),
            Err(err) => warn!(
                "{}: could not put the previous installation back from {}: {err:#}",
                self.name,
                display_path(&self.aside)
            ),
        }
        if let Some(backend) = &self.backend {
            remove_hidden(backend.as_ref(), &self.install_path, FAILED);
        }
    }
}

/// What the name of a previous installation ends with while it waits.
const PREVIOUS: &str = "mise-previous";
/// The same for what a failed reinstall left, until it is deleted.
const FAILED: &str = "mise-failed";

/// Where something of the installation at `install_path` waits. Every listing of installed
/// versions skips hidden names.
fn hidden_path(install_path: &Path, suffix: &str) -> Option<PathBuf> {
    let name = install_path.file_name()?.to_str()?;
    Some(install_path.with_file_name(format!(".{name}.{suffix}")))
}

/// Where the previous installation of `install_path` waits, and a failed one.
#[cfg(nix_store)]
pub(super) fn hidden_paths(install_path: &Path) -> Option<[PathBuf; 2]> {
    Some([
        hidden_path(install_path, PREVIOUS)?,
        hidden_path(install_path, FAILED)?,
    ])
}

/// Whether the installation at `install_path` waits for its replacement.
#[cfg(nix_store)]
pub(super) fn is_set_aside(install_path: &Path) -> bool {
    hidden_path(install_path, PREVIOUS).is_some_and(|aside| aside.symlink_metadata().is_ok())
}

/// Deletes what a reinstall has replaced, or a killed mise left aside, for `install_path`,
/// whose install locks are held. Returns whether there was anything.
pub(super) fn remove_leftover<B: Backend + ?Sized>(backend: &B, install_path: &Path) -> bool {
    // Not `any`, which would stop at the first.
    [PREVIOUS, FAILED]
        .map(|suffix| remove_hidden(backend, install_path, suffix))
        .contains(&true)
}

fn remove_hidden<B: Backend + ?Sized>(backend: &B, install_path: &Path, suffix: &str) -> bool {
    let Some(aside) =
        hidden_path(install_path, suffix).filter(|aside| aside.symlink_metadata().is_ok())
    else {
        return false;
    };
    // It stays if this fails, as nothing else says where those resources are.
    match backend.cleanup_set_aside(&aside, install_path) {
        Ok(()) => drop(remove_all_with_warning(aside)),
        Err(err) => warn!("could not clean up {}: {err:#}", display_path(&aside)),
    }
    true
}
