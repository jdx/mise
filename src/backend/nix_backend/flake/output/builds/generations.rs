//! Automatic cleanup of what local builds keep in `runtime/local`: the sources, tools and
//! outputs of each one, often hundreds of megabytes. Every edit of a project makes another.
//!
//! A finished build goes if nothing used it for [super::GRACE], and
//!
//! - a build of the same package or shell from other sources was used later, or
//! - the folder of the project is gone, or
//! - it was for a `nix:` tool, and no installed one links to it.
//!
//! So of a flake the last one stays as long as its project, for offline use and to relocate its output
//! again. One without a record, from a mise that made none, stays too, and so does one with
//! a time in the future, from a clock that was wrong.
use super::super::super::generation::{self, Origin};
use super::{
    Errors, MARKER, Pass, REMOVING, Records, TRANSFORM, delete, is_missing, is_not_found, older,
    prefix_id, unused,
};
use crate::backend::nix_backend::{gc, roots};
use jdx_err::{Result, WrapErr};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A directory in `runtime/local`, for one version of the sources.
struct Selection {
    dir: PathBuf,
    pin: PathBuf,
    /// The build that the pin names.
    pinned: Option<String>,
    /// What it was built from, and when it was last used.
    used: Option<(Origin, SystemTime)>,
    /// Whether the build that the pin names is there.
    is_finished: bool,
    /// See [generation::is_only_result].
    is_only_result: bool,
}

impl Selection {
    /// `None` if `dir` is not one, or has gone since. An error if anything that decides what can
    /// go can't be read. Then this one has to stay, and it can't be told what it replaced.
    fn read(dir: PathBuf, pins: &Path, now: SystemTime) -> Result<Option<Self>> {
        let key = dir.file_name().and_then(|name| name.to_str());
        let is_key = |key: &&str| key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit());
        let Some(key) = key.filter(is_key) else {
            return Ok(None);
        };
        if is_missing(&dir) {
            return Ok(None);
        }
        roots::private(&dir)?;
        let pin = pins.join(key);
        let pinned = generation::pinned_generation(&pin)?;
        let is_finished = match &pinned {
            Some(id) => {
                let receipt = dir.join(id).join("receipt");
                match receipt.metadata() {
                    Ok(meta) => meta.is_file(),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                    Err(err) => {
                        return Err(err).wrap_err_with(|| format!("reading {}", receipt.display()));
                    }
                }
            }
            None => false,
        };
        let is_only_result = generation::is_only_result(&dir)?;
        let used = Origin::read(&dir)?.map(|(origin, used)| {
            // mise 2026.12.21 and older don't record a use, but every version reads the
            // receipt. Many file systems note that about once a day, some never do.
            let read = (pinned.as_ref())
                .and_then(|id| dir.join(id).join("receipt").metadata().ok())
                .and_then(|meta| meta.accessed().ok())
                .filter(|read| *read <= now);
            (origin, read.map_or(used, |read| read.max(used)))
        });
        Ok(Some(Self {
            dir,
            pin,
            pinned,
            used,
            is_finished,
            is_only_result,
        }))
    }

    /// Whether only the record of what it was built from is left, as of a removal that was
    /// interrupted.
    fn is_bare(&self) -> bool {
        let is_missing = is_missing(&self.pin.with_extension("build"));
        is_missing
            && self.pinned.is_none()
            && fs::read_dir(&self.dir).is_ok_and(|mut entries| {
                entries.all(|entry| entry.is_ok_and(|entry| entry.file_name() == Origin::FILE))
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
            (Reason::Missing, Some((origin, _))) => format!(
                "a build of {origin}, as that folder is missing and nothing used it for 30 days"
            ),
            (Reason::Tool, Some((origin, _))) => {
                let output = origin.output.as_deref().unwrap_or("a tool");
                format!("the build of {output}, as no installed tool uses it")
            }
            _ => format!("what an interrupted cleanup left in {}", self.dir.display()),
        }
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

    /// Whether this goes together with one of `outputs`, as it is all that is left of it.
    fn goes_with(&self, outputs: &BTreeSet<String>) -> bool {
        self.is_only_result
            && fs::read(self.pin.with_extension("build")).is_ok_and(|bytes| {
                let mut ids = outputs.iter();
                ids.any(|id| bytes.starts_with(id.as_bytes()))
            })
    }

    /// Remove what refers to this build. The next one of these sources starts anew.
    fn forget(&self) -> Result<()> {
        let build = self.pin.with_extension("build");
        // This one first: without it, nothing uses the others or the build.
        let maker = self.pin.with_extension(generation::MAKER);
        for path in [&self.pin, &build, &build.with_extension(TRANSFORM), &maker] {
            match fs::remove_file(path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
                _ => {}
            }
        }
        // If this is interrupted later, the next build here must not count as one without inputs.
        generation::forget_emptied(&self.pin, &self.dir)?;
        match self.pin.parent() {
            Some(pins) if pins.is_dir() => gc::sync_dir(pins),
            _ => Ok(()),
        }
    }

    /// Finished builds in here that nothing refers to and that were not touched lately, as a
    /// removal leaves that was killed. [generation::remove_unfinished] removes the others.
    fn leftovers(&self, now: SystemTime, grace: Duration) -> Result<Vec<PathBuf>> {
        // Before the lock, another cleanup can take any of them away meanwhile.
        let is_left = |entry: &fs::DirEntry| -> Result<bool> {
            Ok(entry.file_type()?.is_dir()
                && entry.path().join("receipt").is_file()
                && older(&entry.path(), now, grace)?)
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

/// How long the build of a project stays that is missing, but maybe not deleted. It is the same
/// for flake shells.
const KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);

enum Reason {
    Replaced,
    Gone,
    /// The project's folder may only be out of reach, but nothing used the build for [KEEP].
    Missing,
    /// The caller has to check that nothing links to it.
    Tool,
    Unpinned,
}

/// Why `selection` can go, and what of it.
type Due<'a> = (&'a Selection, Reason, Vec<PathBuf>);

struct Selections {
    list: Vec<Selection>,
    /// Whether all of them could be listed and read. Another one could be the one that was used
    /// last, so without it nothing counts as replaced.
    complete: bool,
}

/// One that can't be listed or read adds to `errors`.
fn selections(
    root: &Path,
    data: &Path,
    now: SystemTime,
    errors: &mut Errors,
) -> Result<Selections> {
    let pins = data.join("nix-local-pins");
    let mut selections = Selections {
        list: Vec::new(),
        complete: true,
    };
    let local = root.join("runtime/local");
    if !local.is_dir() {
        return Ok(selections);
    }
    // Not through a link, which could lead to files of the user.
    roots::private(&local)?;
    for entry in generation::entries(&local)? {
        let selection = errors
            .note(&local, entry.map_err(Into::into))
            .and_then(|entry| {
                let dir = entry.path();
                errors.note(&dir, Selection::read(dir.clone(), &pins, now))
            });
        match selection {
            Some(selection) => selections.list.extend(selection),
            None => selections.complete = false,
        }
    }
    Ok(selections)
}

/// What can go, as far as the files show that belong to the builds. One that can't be read
/// stays, and adds to `errors`.
fn due<'a>(
    selections: &'a Selections,
    data: &Path,
    (now, grace): (SystemTime, Duration),
    using: Option<&str>,
    errors: &mut Errors,
) -> Vec<Due<'a>> {
    // Of each package or shell, the finished build that was used last.
    let mut last: BTreeMap<&str, &(Origin, SystemTime)> = BTreeMap::new();
    for used in (selections.list.iter())
        .filter(|selection| selection.is_finished)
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
        let is_replaced =
            newest.is_some_and(|(newer, later)| newer.source != origin.source && later > used);
        if selections.complete && is_replaced {
            return Some(Reason::Replaced);
        }
        if origin.is_tool(data) {
            return Some(Reason::Tool);
        }
        if origin.is_gone() {
            return Some(Reason::Gone);
        }
        let is_old = now.duration_since(*used).is_ok_and(|age| age >= KEEP);
        (is_old && origin.is_missing()).then_some(Reason::Missing)
    };
    let mut due = Vec::new();
    for selection in &selections.list {
        let used = selection.used.as_ref();
        if let Some(reason) = used.filter(|_| selection.is_finished).and_then(reason) {
            due.push((selection, reason, vec![selection.dir.clone()]));
            continue;
        }
        // A build that is just starting holds the root.
        if used.is_some_and(|(_, used)| now.duration_since(*used).is_ok_and(|age| age >= grace))
            && selection.is_bare()
        {
            due.push((selection, Reason::Unpinned, vec![selection.dir.clone()]));
            continue;
        }
        let trees = errors.note(&selection.dir, selection.leftovers(now, grace));
        if let Some(trees) = trees.filter(|trees| !trees.is_empty()) {
            due.push((selection, Reason::Unpinned, trees));
        }
    }
    due
}

/// The outputs that an `--out-link` still leads to, by the store path they were copied from.
/// There can be several copies of one, as another version of mise relocates it again. One whose
/// record can't be read may have a link, and adds to `errors`. `None` if it can't be told what
/// that one was copied from.
fn linked(root: &Path, records: &Records, errors: &mut Errors) -> Result<Option<BTreeSet<String>>> {
    let (mut linked, mut known) = (BTreeSet::new(), true);
    for entry in generation::entries(&records.dir)? {
        let Some(entry) = errors.note(&records.dir, entry.map_err(Into::into)) else {
            known = false;
            continue;
        };
        let path = entry.path();
        let Some(id) = prefix_id(&path) else {
            continue;
        };
        let prefix = root.join(id);
        if is_missing(&prefix) {
            continue;
        }
        match errors.note(&path, records.read(id)) {
            Some(Some(record)) if record.is_linked(&prefix) => {
                linked.insert(record.logical);
            }
            Some(_) => {}
            // The output itself says what it is.
            None => {
                let logical = fs::read_to_string(prefix.join(MARKER)).wrap_err_with(|| {
                    format!(
                        "can't tell which build this output is from, so all finished builds \
                         stay. Make it and {} readable again. If that isn't possible, delete \
                         both once nothing uses the output. What links to it then has to be \
                         built again",
                        path.display()
                    )
                });
                match errors.note(&prefix, logical) {
                    Some(logical) => drop(linked.insert(logical)),
                    None => known = false,
                }
            }
        }
    }
    Ok(known.then_some(linked))
}

/// The builds that the outputs of an `--out-link` can be relocated from again. Of several with
/// the same output, as after a change that it doesn't depend on, the last is enough. One that
/// still has its inputs comes before a tool's, which has only its result.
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
            && selection.is_finished
        {
            // The folder decides between two of the same time.
            let complete = !selection.is_only_result;
            let build = (complete, *used, &*selection.dir);
            let last = last.entry(output).or_insert(build);
            *last = build.max(*last);
        }
    }
    last.into_values().map(|(.., dir)| dir).collect()
}

/// What can go: that is [due], and no link needs it.
fn unneeded<'a>(
    (root, data): (&Path, &Path),
    records: Option<&Records>,
    selections: &'a Selections,
    (now, grace): (SystemTime, Duration),
    using: Option<&str>,
    errors: &mut Errors,
) -> Result<Vec<Due<'a>>> {
    let mut due = due(selections, data, (now, grace), using, errors);
    if due.is_empty() {
        return Ok(due);
    }
    let linked = match records {
        Some(records) => linked(root, records, errors)?,
        None => Some(BTreeSet::new()),
    };
    // Without it, every finished build may be needed.
    let needed = linked.map(|linked| needed(&linked, &selections.list, now));
    due.retain(|(selection, reason, _)| {
        matches!(reason, Reason::Unpinned)
            || needed.as_ref().is_some_and(|needed| {
                !selection.may_be_linked(root, records) && !needed.contains(&*selection.dir)
            })
    });
    Ok(due)
}

/// What an interrupted removal left in the folder `records`, but not [super::originals::left].
pub(super) fn interrupted(records: &Path) -> Result<Vec<PathBuf>> {
    let entries = match generation::entries(records) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    };
    let mut found = Vec::new();
    // [unused] lists this too, and reports what can't be listed.
    for entry in entries.flatten() {
        let name = entry.file_name();
        if (name.as_encoded_bytes()).starts_with(REMOVING.as_bytes())
            && !super::originals::is_ours(&name)
        {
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
    let dry_run = pass.is_dry_run();
    let time = (now, pass.grace());
    // Without the root, as there is nothing to do nearly every time.
    if interrupted(&root.join("runtime/builds"))?.is_empty() {
        let records = Records::existing(root)?;
        let mut errors = Errors::default();
        let selections = selections(root, data, now, &mut errors)?;
        let place = (root, data);
        if unneeded(
            place,
            records.as_ref(),
            &selections,
            time,
            using,
            &mut errors,
        )?
        .is_empty()
        {
            return errors.result(0);
        }
    }
    let Some(guard) = pass.lock(root, data)? else {
        return Ok(0);
    };
    // A command can outlive a mise that was killed. Then its marker is still there.
    let workloads = roots::lock_workloads(root)?;
    let records = match dry_run {
        true => Records::existing(root)?,
        false => Some(Records::open(root)?),
    };

    let mut doomed = interrupted(&root.join("runtime/builds"))?;
    // Those could be ones that can't be deleted, so they don't count.
    let batch = doomed.len().saturating_add(pass.batch());
    // A dry run left the outputs that a real one has removed by now.
    let outputs = match &records {
        // [super::collect] has reported those that can't be read.
        Some(records) if dry_run => {
            unused(root, records, now, pass.grace(), &mut Errors::default())?.0
        }
        _ => Vec::new(),
    };
    let outputs = outputs.into_iter().map(|(id, _)| id).collect();
    let mut removed = 0;
    let mut errors = Errors::default();
    let selections = selections(root, data, now, &mut errors)?;
    let place = (root, data);
    for (selection, reason, trees) in unneeded(
        place,
        records.as_ref(),
        &selections,
        time,
        using,
        &mut errors,
    )? {
        if doomed.len() >= batch {
            break;
        }
        let finished = !matches!(reason, Reason::Unpinned);
        if dry_run && finished && selection.goes_with(&outputs) {
            continue;
        }
        pass.log(root, selection.describe(&reason));
        if dry_run {
            removed += 1;
            continue;
        }
        let remove = || -> Result<()> {
            if finished {
                selection.forget()?;
            }
            for tree in trees {
                // The rest of several unfinished ones is for a later pass.
                if doomed.len() >= batch {
                    break;
                }
                // Any version of mise deletes what has this name.
                let meta = tree.symlink_metadata()?;
                let name = format!("{REMOVING}local-{}-{}", meta.dev(), meta.ino());
                let removing = root.join("runtime/builds").join(name);
                fs::rename(&tree, &removing)?;
                doomed.push(removing);
            }
            Ok(())
        };
        removed += usize::from(errors.note(&selection.dir, remove()).is_some());
    }
    if dry_run {
        return errors.result(removed);
    }
    gc::sync_dir(&root.join("runtime/local"))?;
    // As for outputs: no build can reach them any more, so builds can run meanwhile.
    drop((records, workloads));
    delete(&guard, doomed, pass.batch(), &mut errors)?;
    errors.result(removed)
}

#[cfg(test)]
mod tests;
