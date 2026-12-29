//! Automatic cleanup of what local builds keep in `runtime/local`: the sources, tools and
//! outputs of each one, often hundreds of megabytes. Every edit of a project makes another.
//!
//! A finished build goes once the same package or shell was built from other sources, and
//! nothing used this one for [GRACE] since. So the last one always stays, for offline use
//! and to relocate its output again. One without a record, from a mise that made none,
//! stays too, and so does one with a time in the future, from a clock that was wrong.
use super::super::super::generation::{self, Origin};
use super::{GRACE, REMOVING, Records, TRANSFORM, older, open_dir, points_into};
use crate::backend::nix_backend::{gc, roots};
use eyre::{Result, ensure};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Trees deleted per pass. A pass can run after each new build, so it keeps up.
const BATCH: usize = 8;

/// A directory in `runtime/local`, for one version of the sources.
struct Selection {
    dir: PathBuf,
    pin: PathBuf,
    /// The build that the pin names.
    pinned: Option<String>,
    /// What it was built from, and when it was last used.
    used: Option<(Origin, SystemTime)>,
}

impl Selection {
    /// `None` if it can't be told what is in it. It stays then.
    fn read(dir: PathBuf, pins: &Path, now: SystemTime) -> Option<Self> {
        let key = dir.file_name()?.to_str()?;
        if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        roots::private(&dir).ok()?;
        let pin = pins.join(key);
        let pinned = generation::pinned_generation(&pin).ok()?;
        let used = Origin::read(&dir).map(|(origin, used)| {
            // mise 2026.12.21 and older don't record a use, but every version reads the
            // receipt. Many file systems note that about once a day, some never do.
            let read = (pinned.as_ref())
                .and_then(|id| dir.join(id).join("receipt").metadata().ok())
                .and_then(|meta| meta.accessed().ok())
                .filter(|read| *read <= now);
            (origin, read.map_or(used, |read| read.max(used)))
        });
        Some(Self {
            dir,
            pin,
            pinned,
            used,
        })
    }

    fn is_finished(&self) -> bool {
        let id = self.pinned.as_ref();
        id.is_some_and(|id| self.dir.join(id).join("receipt").is_file())
    }

    /// Whether an `--out-link` still leads to the output of this build, or that isn't known.
    fn is_linked(&self, root: &Path, records: &Records) -> bool {
        let path = self.pin.with_extension("build");
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) => return err.kind() != std::io::ErrorKind::NotFound,
        };
        let id = bytes.get(..roots::ID_LEN);
        let Some(id) = id.and_then(|id| std::str::from_utf8(id).ok()) else {
            return true;
        };
        if !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return true;
        }
        let prefix = root.join(id);
        if prefix
            .symlink_metadata()
            .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
        {
            return false;
        }
        match records.read(id) {
            Ok(Some(record)) => {
                (record.links.iter()).any(|link| points_into(Path::new(link), &prefix))
            }
            _ => true,
        }
    }

    /// Remove what refers to this build. The next one of these sources starts anew.
    fn forget(&self) -> Result<()> {
        let build = self.pin.with_extension("build");
        // This one first: without it, nothing uses the others or the build.
        for path in [&self.pin, &build, &build.with_extension(TRANSFORM)] {
            match fs::remove_file(path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
                _ => {}
            }
        }
        match self.pin.parent() {
            Some(pins) if pins.is_dir() => gc::sync_dir(pins),
            _ => Ok(()),
        }
    }

    /// Builds in here that nothing refers to and that were not touched lately, as a mise
    /// leaves that was killed.
    fn leftovers(&self, now: SystemTime) -> Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let is_build = name.to_str().is_some_and(generation::is_id);
            if is_build
                && self.pinned.as_deref() != name.to_str()
                && entry.file_type()?.is_dir()
                && older(&entry.path(), now, GRACE)?
            {
                found.push(entry.path());
            }
        }
        Ok(found)
    }
}

/// Remove local builds in `root` that others replaced. Returns how many trees that were.
/// Without exclusive access it does nothing.
pub(super) fn collect(root: &Path, data: &Path, now: SystemTime) -> Result<usize> {
    let local = root.join("runtime/local");
    if !local.is_dir() {
        return Ok(0);
    }
    // Whoever builds, or uses a build here, holds the root shared until done.
    let guard = open_dir(root)?;
    if guard.try_lock().is_err() {
        return Ok(0);
    }
    roots::check_locked_directory(&guard, root)?;
    ensure!(roots::owned_by_mise(root, data), "unowned Nix root");
    // A command can outlive a mise that was killed. Then its marker is still there.
    let workloads = roots::lock_workloads(root)?;
    let records = Records::open(root)?;

    let mut doomed = Vec::new();
    for entry in fs::read_dir(&records.dir)? {
        let entry = entry?;
        if (entry.file_name().as_encoded_bytes()).starts_with(REMOVING.as_bytes()) {
            doomed.push(entry.path());
        }
    }
    doomed.truncate(BATCH);

    let pins = data.join("nix-local-pins");
    let mut selections = Vec::new();
    for entry in fs::read_dir(&local)? {
        selections.extend(Selection::read(entry?.path(), &pins, now));
    }
    // Of each package or shell, the finished build that was used last.
    let mut last: BTreeMap<&str, &(Origin, SystemTime)> = BTreeMap::new();
    for used in (selections.iter())
        .filter(|selection| selection.is_finished())
        .filter_map(|selection| selection.used.as_ref())
        // With a time in the future it can't be told which one was last.
        .filter(|used| used.1 <= now)
    {
        let newest = last.entry(&used.0.selection).or_insert(used);
        if used.1 > newest.1 {
            *newest = used;
        }
    }
    let is_replaced = |(origin, used): &(Origin, SystemTime)| {
        let newest = last.get(origin.selection.as_str());
        newest.is_some_and(|(newer, later)| newer.source != origin.source && later > used)
    };
    let mut removed = 0;
    for selection in &selections {
        if doomed.len() >= BATCH {
            break;
        }
        let replaced = selection.is_finished()
            && selection.used.as_ref().is_some_and(|used| {
                now.duration_since(used.1).is_ok_and(|age| age >= GRACE) && is_replaced(used)
            })
            && !selection.is_linked(root, &records);
        let trees = if replaced {
            selection.forget()?;
            vec![selection.dir.clone()]
        } else {
            selection.leftovers(now)?
        };
        for tree in trees.into_iter().take(BATCH - doomed.len()) {
            // Any version of mise deletes what has this name.
            let meta = tree.symlink_metadata()?;
            let name = format!("{REMOVING}local-{}-{}", meta.dev(), meta.ino());
            let removing = records.dir.join(name);
            fs::rename(&tree, &removing)?;
            doomed.push(removing);
            removed += 1;
        }
    }
    gc::sync_dir(&local)?;
    // As for outputs: no build can reach them any more, so builds can run meanwhile.
    drop((records, workloads));
    guard.unlock()?;
    if guard.try_lock_shared().is_ok() {
        for path in doomed {
            crate::file::remove_all(&path)?;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests;
