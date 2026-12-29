//! Automatic cleanup of what local builds keep in `runtime/local`: the sources, tools and
//! outputs of each one, often hundreds of megabytes. Every edit of a project makes another.
//!
//! A finished build goes if nothing used it for [GRACE], and
//!
//! - a build of the same package or shell from other sources was used later, or
//! - the folder of the project is gone.
//!
//! So the last one stays as long as its project, for offline use and to relocate its output
//! again. One without a record, from a mise that made none, stays too, and so does one with
//! a time in the future, from a clock that was wrong.
use super::super::super::generation::{self, Origin};
use super::{
    GRACE, REMOVING, Records, TRANSFORM, is_not_found, older, open_dir, points_into, prefix_id,
};
use crate::backend::nix_backend::{gc, roots};
use eyre::{Result, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Builds removed per automatic pass. One can run after each new build, so it keeps up.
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

    fn describe(&self, reason: &Reason) -> String {
        match (reason, &self.used) {
            (Reason::Replaced, Some((origin, _))) => {
                format!("a build of {origin}, as one from other sources was used since")
            }
            (Reason::Gone, Some((origin, _))) => {
                format!("a build of {origin}, as that folder is gone")
            }
            _ => format!("unfinished builds in {}", self.dir.display()),
        }
    }

    fn is_finished(&self) -> bool {
        let id = self.pinned.as_ref();
        id.is_some_and(|id| self.dir.join(id).join("receipt").is_file())
    }

    /// Whether the output of this build is one that a mise made which recorded no links.
    fn may_be_linked(&self, root: &Path, records: Option<&Records>) -> bool {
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
        if is_missing(&prefix) {
            return false;
        }
        !records.is_some_and(|records| matches!(records.read(id), Ok(Some(_))))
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
    fn leftovers(&self, now: SystemTime, grace: Duration) -> Result<Vec<PathBuf>> {
        // Before the lock, another cleanup can take any of them away meanwhile.
        let is_left = |entry: &fs::DirEntry| -> Result<bool> {
            Ok(entry.file_type()?.is_dir() && older(&entry.path(), now, grace)?)
        };
        let entries = match fs::read_dir(&self.dir) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let mut found = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let is_build = name.to_str().is_some_and(generation::is_id);
            if is_build && self.pinned.as_deref() != name.to_str() {
                match is_left(&entry) {
                    Ok(true) => found.push(entry.path()),
                    Err(err) if !is_not_found(&err) => return Err(err),
                    _ => (),
                }
            }
        }
        Ok(found)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Pass {
    /// Does a little, says nothing, and nothing at all while something uses the root.
    Automatic,
    /// Does everything and lists it, with `now` without waiting for [GRACE]. The locks and
    /// markers tell what is in use.
    OnDemand { dry_run: bool, now: bool },
}

impl Pass {
    fn grace(self) -> Duration {
        match self {
            Self::OnDemand { now: true, .. } => Duration::ZERO,
            _ => GRACE,
        }
    }
}

enum Reason {
    Replaced,
    Gone,
    Unfinished,
}

/// Why `selection` can go, and what of it.
type Due<'a> = (&'a Selection, Reason, Vec<PathBuf>);

fn selections(root: &Path, data: &Path, now: SystemTime) -> Result<Vec<Selection>> {
    let pins = data.join("nix-local-pins");
    let mut selections = Vec::new();
    let local = root.join("runtime/local");
    if !local.is_dir() {
        return Ok(selections);
    }
    // Not through a link, which could lead to files of the user.
    roots::private(&local)?;
    for entry in fs::read_dir(local)? {
        selections.extend(Selection::read(entry?.path(), &pins, now));
    }
    Ok(selections)
}

/// What can go, as far as the files show that belong to the builds.
fn due<'a>(
    selections: &'a [Selection],
    now: SystemTime,
    using: Option<&str>,
    grace: Duration,
) -> Result<Vec<Due<'a>>> {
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
    let reason = |(origin, used): &(Origin, SystemTime)| {
        if using == Some(origin.source.as_str())
            || !now.duration_since(*used).is_ok_and(|age| age >= grace)
        {
            return None;
        }
        let newest = last.get(origin.selection.as_str());
        if newest.is_some_and(|(newer, later)| newer.source != origin.source && later > used) {
            return Some(Reason::Replaced);
        }
        origin.is_gone().then_some(Reason::Gone)
    };
    let mut due = Vec::new();
    for selection in selections {
        let used = selection.used.as_ref();
        if let Some(reason) = used.filter(|_| selection.is_finished()).and_then(reason) {
            due.push((selection, reason, vec![selection.dir.clone()]));
            continue;
        }
        let trees = selection.leftovers(now, grace)?;
        if !trees.is_empty() {
            due.push((selection, Reason::Unfinished, trees));
        }
    }
    Ok(due)
}

fn is_missing(path: &Path) -> bool {
    (path.symlink_metadata()).is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
}

/// The outputs that an `--out-link` still leads to, by the store path they were copied from.
/// There can be several copies of one, as another version of mise relocates it again.
fn linked(root: &Path, records: &Records) -> Result<BTreeSet<String>> {
    let mut linked = BTreeSet::new();
    for entry in fs::read_dir(&records.dir)? {
        let path = entry?.path();
        if let Some(id) = prefix_id(&path)
            && let Some(record) = records.read(id)?
            && !is_missing(&root.join(id))
            && (record.links.iter()).any(|link| points_into(Path::new(link), &root.join(id)))
        {
            linked.insert(record.logical);
        }
    }
    Ok(linked)
}

/// The builds that the outputs of an `--out-link` can be relocated from again. Of several with
/// the same output, as after a change that it doesn't depend on, the last is enough.
fn needed<'a>(
    linked: &BTreeSet<String>,
    selections: &'a [Selection],
    now: SystemTime,
) -> BTreeSet<&'a Path> {
    let mut last = BTreeMap::new();
    for selection in selections {
        if let Some((origin, used)) = &selection.used
            && let Some(output) = &origin.output
            && linked.contains(output)
            && *used <= now
            && selection.is_finished()
        {
            // The folder decides between two of the same time.
            let build = (*used, &*selection.dir);
            let last = last.entry(output).or_insert(build);
            *last = build.max(*last);
        }
    }
    last.into_values().map(|(_, dir)| dir).collect()
}

/// What an interrupted removal left in the folder `records`.
fn interrupted(records: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(records) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        if (entry.file_name().as_encoded_bytes()).starts_with(REMOVING.as_bytes()) {
            found.push(entry.path());
        }
    }
    Ok(found)
}

/// Remove the local builds in `root` that nobody needs any more, but none of the sources
/// `using`. Returns how many.
pub(super) fn collect(
    (root, data): (&Path, &Path),
    now: SystemTime,
    using: Option<&str>,
    pass: Pass,
) -> Result<usize> {
    let dry_run = matches!(pass, Pass::OnDemand { dry_run: true, .. });
    // Without a lock, as there is nothing to do nearly every time.
    if interrupted(&root.join("runtime/builds"))?.is_empty()
        && due(&selections(root, data, now)?, now, using, pass.grace())?.is_empty()
    {
        return Ok(0);
    }
    // Whoever builds, or uses a build here, holds the root shared until done.
    let guard = open_dir(root)?;
    if guard.try_lock().is_err() {
        ensure!(
            pass == Pass::Automatic,
            "another mise command uses them. Try again when it is done"
        );
        return Ok(0);
    }
    roots::check_locked_directory(&guard, root)?;
    ensure!(roots::owned_by_mise(root, data), "unowned Nix root");
    if pass != Pass::Automatic {
        // For its error, which is about cleanup.
        drop(roots::lock_runtime(root)?);
    }
    // A command can outlive a mise that was killed. Then its marker is still there.
    let workloads = roots::lock_workloads(root)?;
    let records = match dry_run {
        true => Records::existing(root)?,
        false => Some(Records::open(root)?),
    };
    let linked = match &records {
        Some(records) => linked(root, records)?,
        None => BTreeSet::new(),
    };

    let mut doomed = interrupted(&root.join("runtime/builds"))?;
    if pass == Pass::Automatic {
        doomed.truncate(BATCH);
    }
    let mut removed = 0;
    let selections = selections(root, data, now)?;
    let needed = needed(&linked, &selections, now);
    for (selection, reason, trees) in due(&selections, now, using, pass.grace())? {
        if pass == Pass::Automatic && doomed.len() >= BATCH {
            break;
        }
        let finished = !matches!(reason, Reason::Unfinished);
        if finished
            && (selection.may_be_linked(root, records.as_ref()) || needed.contains(&*selection.dir))
        {
            continue;
        }
        removed += 1;
        if pass != Pass::Automatic {
            let done = if dry_run { "[dryrun]" } else { "removing" };
            info!("{} {done} {}", root.display(), selection.describe(&reason));
            if dry_run {
                continue;
            }
        }
        if finished {
            selection.forget()?;
        }
        for tree in trees {
            // The rest of several unfinished ones is for a later pass.
            if pass == Pass::Automatic && doomed.len() >= BATCH {
                break;
            }
            // Any version of mise deletes what has this name.
            let meta = tree.symlink_metadata()?;
            let name = format!("{REMOVING}local-{}-{}", meta.dev(), meta.ino());
            let removing = root.join("runtime/builds").join(name);
            fs::rename(&tree, &removing)?;
            doomed.push(removing);
        }
    }
    if dry_run {
        return Ok(removed);
    }
    gc::sync_dir(&root.join("runtime/local"))?;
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
