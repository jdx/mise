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

/// A cask extracted ahead of its install.
pub(super) struct Stage {
    path: PathBuf,
    /// Keeps another mise process from extracting over this tree while it
    /// waits for, and goes through, installation.
    _lock: fslock::LockFile,
}

impl Stage {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

/// The stages that are ready and not yet taken by an install.
///
/// Dropping this removes the ones nothing took, as when an earlier cask in the
/// run failed. A taken stage belongs to the install, which removes it on success.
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

impl Drop for Prestaged {
    fn drop(&mut self) {
        let stages = self.0.get_mut().unwrap_or_else(|err| err.into_inner());
        for (_, stage) in stages.drain() {
            remove_stage(&stage.path);
        }
    }
}

fn key(cask: &Cask) -> String {
    serde_json::json!([
        cask.manager.label(),
        cask.token,
        cask.version,
        cask.url,
        cask.sha256,
        cask.artifacts,
    ])
    .to_string()
}

fn remove_stage(path: &Path) {
    if let Err(err) = file::remove_all(path) {
        debug!(
            "brew-cask: failed to remove unused stage {}: {err:#}",
            path.display()
        );
    }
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
        match extract_archive_into(&cask, &archive, &path, Some(&*pr)) {
            Ok(()) => Ok(Some(Stage { path, _lock: lock })),
            Err(err) => {
                remove_stage(&path);
                Err(err)
            }
        }
    })
    .await
    .wrap_err("brew-cask extraction task failed")?
}
