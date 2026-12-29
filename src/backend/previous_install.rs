//! Keeps the installation a reinstall replaces until its replacement is in place.
//!
//! It is renamed to a hidden sibling, which costs no copy and stays on the same filesystem,
//! rather than installing the new version elsewhere: many tools write their own path into what
//! they install, so an install has to be made where it will live. Putting the old one back
//! returns it to the path it was made for.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use jdx_err::WrapErr;

use super::Backend;
use super::install::removes_with_sudo;
use crate::args::BackendArg;
use crate::config::{Config, Settings};
use crate::file::{self, display_path, remove_all_with_warning};
use crate::install_layout::record::IdentityRecord;
use crate::install_layout::{catalog, resolver};
use crate::tool_uninstall_hooks;
use crate::toolset::{ToolVersion, install_state};

/// An installation moved out of the way of its replacement. Dropping it puts the installation
/// back, so that an error, a panic or Ctrl-C at any point does too; [`Self::discard`] deletes
/// it once the replacement is installed.
///
/// The version's install locks have to be held for as long as this exists.
pub(super) struct PreviousInstall {
    ba: BackendArg,
    state_key: String,
    name: String,
    /// What `mise install` takes to install this version, in a config or not.
    install_arg: String,
    install_path: PathBuf,
    aside: PathBuf,
    /// What mise records about the installation outside its directory.
    receipt: Option<String>,
    record: Option<IdentityRecord>,
    links: Vec<(PathBuf, PathBuf)>,
    uninstall_hooks: (PathBuf, Option<String>),
    kept: bool,
}

impl PreviousInstall {
    /// Moves the complete installation of `tv` aside. `None` leaves it where it is, to be
    /// removed before the reinstall: when it could not be put back as it was, or moved.
    pub(super) async fn set_aside<B: Backend + ?Sized>(
        backend: &B,
        config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Option<Self> {
        let install_path = tv.install_path();
        // `always_keep_install` asks for what a failed install left, at its own path.
        if Settings::get().always_keep_install
            || removes_with_sudo(&install_path)
            || !backend.can_restore_install(config, tv).await
        {
            return None;
        }
        let aside = aside_path(&install_path)?;
        // Left by a mise that was killed. The installation in place is complete, so it is
        // the newer one.
        remove_all_with_warning(&aside).ok()?;
        let record = tool_uninstall_hooks::record_of(&install_path);
        let previous = Self {
            ba: tv.ba().clone(),
            state_key: tv.state_key(),
            name: tv.style(),
            install_arg: format!("{}@{}", tv.ba().short, tv.version),
            receipt: catalog::receipt_text(&install_path),
            record: resolver::record_of(&install_path),
            links: resolver::version_links(&install_path),
            uninstall_hooks: (record.clone(), std::fs::read_to_string(record).ok()),
            install_path,
            aside,
            kept: true,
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
            return None;
        }
        // The removal that follows asks this again, without the directory to judge by.
        // Dropping `previous` moves it back.
        resolver::guard_removal(&previous.install_path).ok()?;
        Some(previous)
    }

    /// Deletes the previous installation, once another has taken its place.
    pub(super) fn discard(mut self) {
        self.kept = false;
        let _ = remove_all_with_warning(&self.aside);
    }

    fn restore(&self) -> jdx_err::Result<()> {
        // The uninstall cleared the marker, and the new install may have failed before it set
        // one. Files that are back without the rest must not pass for a complete install, but
        // are worth having back even when that cannot be recorded.
        if let Err(err) = install_state::mark_incomplete(&self.ba, &self.state_key) {
            warn!("{}: could not mark it incomplete: {err:#}", self.name);
        }
        file::remove_all(&self.install_path)?;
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
        let restored = self.restore();
        resolver::reset_cache();
        install_state::reset_tools();
        match restored {
            Ok(()) => info!("{}: kept the previous installation", self.name),
            Err(err) if self.aside.symlink_metadata().is_err() => warn!(
                "{}: the previous installation is back in {}, but not completely; run `mise install --force {}` to replace it: {err:#}",
                self.name,
                display_path(&self.install_path),
                self.install_arg
            ),
            Err(err) => warn!(
                "{}: could not put the previous installation back from {}: {err:#}",
                self.name,
                display_path(&self.aside)
            ),
        }
    }
}

/// Where the installation at `install_path` waits. Every listing of installed versions skips
/// hidden names.
fn aside_path(install_path: &Path) -> Option<PathBuf> {
    let name = install_path.file_name()?.to_str()?;
    Some(install_path.with_file_name(format!(".{name}.mise-previous")))
}

/// Deletes what a killed mise left aside for `install_path`, whose install locks are held.
/// Returns whether there was anything.
pub(super) fn remove_leftover(install_path: &Path) -> bool {
    let Some(aside) = aside_path(install_path).filter(|aside| aside.symlink_metadata().is_ok())
    else {
        return false;
    };
    let _ = remove_all_with_warning(aside);
    true
}
