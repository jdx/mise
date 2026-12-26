//! Downloads and extracts cask archives ahead of the serial install loop.
//!
//! Each worker extracts as soon as its own download is verified, so unpacking
//! overlaps with the other downloads and extractions. Placement stays serial.
//!
//! This is only an optimisation: whatever fails here is left to the serial pass,
//! which does the work again and reports the error.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use eyre::{Result, WrapErr};
use mise_ui::progress_report::SingleReport;
use mise_util::file;
use mise_util::lock_file::LockFile;

use super::{Cask, cask_staging_dir, extract_archive_into, fetch_archive};

/// A cask staged for installation. Dropping it removes the tree, since
/// nothing else would: the serial pass extracts elsewhere, so a retry after a
/// failed install might never come back to this directory.
pub(super) struct Stage {
    path: PathBuf,
    /// Keeps another mise process from extracting over this tree while it
    /// waits for, and goes through, installation.
    _lock: fslock::LockFile,
}

impl Stage {
    /// Reuse an interrupted Git install's directory, skipping slots that
    /// another install still owns. The lock covers cleanup and consumption.
    pub(super) fn git(cask: &Cask, kind: &str) -> Result<Self> {
        let mut slot = 0;
        loop {
            let path = cask_staging_dir(cask, &format!("{kind}-{slot}"));
            if let Some(lock) = LockFile::new(&path).try_lock()? {
                file::remove_all(&path)?;
                file::create_dir_all(&path)?;
                return Ok(Self { path, _lock: lock });
            }
            slot += 1;
        }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Stage {
    // Runs before `_lock` is released.
    fn drop(&mut self) {
        if let Err(err) = file::remove_all(&self.path) {
            debug!(
                "brew-cask: failed to remove stage {}: {err:#}",
                self.path.display()
            );
        }
    }
}

/// The stages that are ready and not yet taken by an install.
#[derive(Default)]
pub(super) struct Prestaged(Mutex<HashMap<String, Stage>>);

impl Prestaged {
    pub(super) fn insert(&self, cask: &Cask, stage: Stage) {
        self.0.lock().unwrap().insert(key(cask), stage);
    }

    /// Hands over the stage for `cask`, if one was made from the same download
    /// and artifacts. Metadata is resolved again at install time, so a cask that
    /// changed in between is extracted afresh.
    pub(super) fn take(&self, cask: &Cask) -> Option<Stage> {
        self.0.lock().unwrap().remove(&key(cask))
    }
}

fn key(cask: &Cask) -> String {
    serde_json::json!([
        cask.manager.label(),
        cask.token,
        cask.version,
        cask.url,
        cask.sha256,
        cask.container.kind,
        cask.container.nested,
        cask.artifacts,
    ])
    .to_string()
}

/// Downloads, verifies and extracts one cask. Returns `None` when another
/// process holds this cask's stage.
pub(super) async fn prestage(cask: &Cask, pr: Arc<dyn SingleReport>) -> Result<Option<Stage>> {
    let archive = fetch_archive(cask, Some(&*pr)).await?;
    // Apart from the `cask-extract` tree the serial pass uses, which it removes
    // and recreates without regard for who else is reading it.
    let path = cask_staging_dir(cask, "cask-prestage");
    let mut lock_path = path.clone().into_os_string();
    lock_path.push(".lock");
    let Some(lock) = LockFile::at(Path::new(&lock_path)).try_lock()? else {
        return Ok(None);
    };
    let cask = cask.clone();
    // Extraction blocks, so it needs its own thread for the other downloads and
    // extractions to keep going.
    tokio::task::spawn_blocking(move || {
        // Made first, so a failed extraction leaves nothing behind.
        let stage = Stage { path, _lock: lock };
        extract_archive_into(&cask, &archive, &stage.path, Some(&*pr))?;
        Ok::<_, eyre::Report>(Some(stage))
    })
    .await
    .wrap_err("brew-cask extraction task failed")?
}
