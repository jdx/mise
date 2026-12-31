//! Cleanup of `runtime/store`: the packages as the binary caches sent them, from which flake
//! shells, programs and outputs are relocated.
//!
//! The receipt of each shell, program and output says which ones it needs. It goes if nothing
//! used it for [super::GRACE], unless a recorded shell or an output that is still there needs
//! it to be set up again without a network. Then the packages go that no other receipt needs.
//! The receipt always goes first, as one without its packages would be an error, while the
//! packages alone are only downloaded once more.
use super::super::super::{develop, generation, runtime};
use super::{
    Errors, Pass, REMOVING, Records, delete_until, is_missing, is_not_found, is_older,
    is_stamp_due, older, unused,
};
use crate::backend::nix_backend::{gc, roots};
use crate::daemons::prune::dir_size;
use jdx_err::{Result, WrapErr, ensure, err};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// When the automatic cleanup last looked, at most once a day.
const STAMP: &str = ".last-originals-gc";
/// Since when uses of receipts are noted. An older mise noted none.
const SINCE: &str = ".receipts-since";
/// How many packages the automatic cleanup removes at once.
const BATCH: usize = 64;
/// What the names of packages to delete have after [REMOVING].
const OURS: &str = "store-";

/// What went, or would go.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Removed {
    pub(super) packages: usize,
    pub(super) size: u64,
}

/// What keeps a receipt that nothing used lately.
struct Needed {
    /// The derivations of recorded shells.
    shells: BTreeSet<String>,
    /// For a dry run, when shells were last used that only records which keep nothing name.
    /// Otherwise their receipts say so by now.
    last_used: BTreeMap<String, SystemTime>,
    /// The store paths of outputs. `None` if it can't be told.
    outputs: Option<BTreeSet<String>>,
    /// The ids of those that a dry run has left, but that go as well.
    doomed: BTreeSet<String>,
}

impl Needed {
    fn find(root: &Path, now: SystemTime, pass: Pass) -> Result<Self> {
        let mut outputs = Some(BTreeSet::new());
        let mut doomed = BTreeSet::new();
        if let Some(records) = Records::existing(root)? {
            // [super::collect] has removed those, and has reported what can't be read.
            let mut errors = Errors::default();
            if pass.is_dry_run() {
                let unused = unused(root, &records, now, pass.grace(), &mut errors)?.0;
                doomed.extend(unused.into_iter().map(|(id, _)| id));
            }
            for entry in generation::entries(&records.dir)? {
                let path = entry?.path();
                let Some(id) = super::prefix_id(&path) else {
                    continue;
                };
                if doomed.contains(id) || is_missing(&root.join(id)) {
                    continue;
                }
                match records.read(id) {
                    Ok(Some(record)) => {
                        outputs
                            .as_mut()
                            .map(|outputs| outputs.insert(record.logical));
                    }
                    Ok(None) => {}
                    Err(_) => outputs = None,
                }
            }
        }
        let (shells, mut last_used) = develop::recorded_shells(root, !pass.is_dry_run())?;
        if !pass.is_dry_run() {
            last_used.clear();
        }
        Ok(Self {
            shells,
            last_used,
            outputs,
            doomed,
        })
    }

    fn has(&self, root: &Path, receipt: &runtime::Needs) -> bool {
        let is_shell = |drv| self.shells.contains(drv);
        let is_output = |path| {
            let outputs = self.outputs.as_ref();
            outputs.is_none_or(|outputs| outputs.contains(path))
        };
        // An output that an older mise made has no record.
        let is_built = |id: &String| !self.doomed.contains(id) && !is_missing(&root.join(id));
        receipt.drv_path.as_ref().is_some_and(is_shell)
            || receipt.root.as_ref().is_some_and(is_output)
            || receipt.build_id.as_ref().is_some_and(is_built)
    }
}

/// What can go: receipts with what each is for, and the names of packages.
#[derive(Default)]
struct Due {
    receipts: Vec<(PathBuf, String)>,
    packages: Vec<String>,
}

fn due(root: &Path, now: SystemTime, pass: Pass) -> Result<Due> {
    let cache = root.join("runtime");
    let grace = pass.grace();
    let since = match older(&cache.join(SINCE), now, grace) {
        Err(err) if is_not_found(&err) => grace.is_zero(),
        since => since?,
    };
    let needed = Needed::find(root, now, pass)?;
    let mut due = Due::default();
    let mut used = BTreeSet::new();
    for (path, receipt) in runtime::receipts(&cache)? {
        let receipt = receipt.wrap_err_with(|| {
            format!(
                "can't tell which packages {} needs, so all of them stay. If the file is damaged, \
                 delete it. What it is for is then downloaded again",
                path.display()
            )
        })?;
        // The packages of these are in the user's own /nix/store.
        if receipt.in_system_store {
            continue;
        }
        let noted = receipt.drv_path.as_ref();
        let noted = noted.and_then(|drv| needed.last_used.get(drv));
        let is_old = grace.is_zero()
            || older(&path, now, grace)? && noted.is_none_or(|used| is_older(*used, now, grace));
        if since && is_old && !needed.has(root, &receipt) {
            due.receipts.push((path, receipt.to_string()));
        } else {
            used.extend(receipt.packages);
        }
    }
    let store = cache.join("store");
    for entry in fs::read_dir(&store)? {
        let entry = entry?;
        let name = entry.file_name();
        // Locks, markers and what an interrupted download left start with a dot. Nor is
        // anything of another name a package.
        let Some(name) = name.to_str().filter(|name| {
            !name.starts_with('.') && jdix_lib::narinfo_path(&logical(name)).is_some()
        }) else {
            continue;
        };
        if used.contains(name) {
            continue;
        }
        // Those that a download which failed left are for the next try. The time of a package
        // is always the same, but not that of the last change, which is when it got its name.
        let meta = entry.path().symlink_metadata()?;
        let added = UNIX_EPOCH + Duration::from_secs(meta.ctime().max(0) as u64);
        if grace.is_zero() || now.duration_since(added).is_ok_and(|age| age >= grace) {
            due.packages.push(name.to_owned());
        }
    }
    due.packages.sort();
    Ok(due)
}

fn logical(name: &str) -> String {
    format!("/nix/store/{name}")
}

/// Whether a file in [Records] is a package that was moved there to be deleted.
pub(super) fn is_ours(name: &OsStr) -> bool {
    (name.as_encoded_bytes()).starts_with(format!("{REMOVING}{OURS}").as_bytes())
}

/// The packages that an earlier pass had no time to delete.
fn left(root: &Path) -> Result<Vec<PathBuf>> {
    let dir = root.join("runtime/builds");
    let entries = match generation::entries(&dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let entries = entries
        .flatten()
        .filter(|entry| is_ours(&entry.file_name()));
    Ok(entries.map(|entry| entry.path()).collect())
}

fn stamp(root: &Path, name: &str, now: SystemTime) -> Result<()> {
    Ok(File::create(root.join("runtime").join(name))?.set_modified(now)?)
}

/// Remove the packages that nothing needs any more. Call it after the cleanup of outputs. After
/// `until` it stops, but not before one is gone, and the next pass goes on.
pub(super) fn collect(
    (root, data): (&Path, &Path),
    now: SystemTime,
    pass: Pass,
    until: Option<Instant>,
) -> Result<Removed> {
    let store = root.join("runtime/store");
    let mut removed = Removed::default();
    if is_missing(&store)
        || (pass == Pass::Automatic && !is_stamp_due(&root.join("runtime").join(STAMP), now)?)
    {
        return Ok(removed);
    }
    // Every command that uses a package or a receipt holds the root shared.
    let Some(guard) = pass.lock(root, data)? else {
        return Ok(removed);
    };
    let mut errors = Errors::default();
    // First, so that at most one command a day takes longer, also if there is more to do or if
    // something stops the rest.
    if pass == Pass::Automatic {
        errors.note(&root.join("runtime").join(STAMP), stamp(root, STAMP, now));
    }
    // A program can outlive a mise that was killed. Then its marker is still there.
    drop(roots::lock_workloads(root)?);
    if !pass.is_dry_run()
        && is_missing(&root.join("runtime").join(SINCE))
        && let Err(err) = stamp(root, SINCE, now)
    {
        // Without a time to wait for, it isn't needed, and a full disk is why this runs.
        ensure!(pass.grace().is_zero(), err);
        debug!("could not note since when uses of downloads are noted: {err:#}");
    }
    let due = due(root, now, pass)?;
    for (_, what) in &due.receipts {
        pass.log(
            root,
            format!("the downloads of {what}, unless others need them"),
        );
    }
    let left = left(root)?;
    if !left.is_empty() {
        let count = left.len();
        pass.log(
            root,
            format!("packages that an earlier cleanup left: {count}"),
        );
    }
    if pass.is_dry_run() {
        removed.packages = due.packages.len();
        let sizes = due.packages.iter().map(|name| dir_size(&store.join(name)));
        removed.size = sizes.sum();
        return Ok(removed);
    }
    for (path, _) in &due.receipts {
        fs::remove_file(path)?;
    }
    gc::sync_dir(&root.join("runtime"))?;
    let batch = match pass {
        Pass::Automatic => BATCH.saturating_sub(left.len()).max(1),
        Pass::OnDemand { .. } => usize::MAX,
    };
    let mut doomed = left;
    let trash = Records::open(root)?.dir.clone();
    let mut sizes = BTreeMap::new();
    // Moving one waits for the disk, so half of the time is for that.
    let started = Instant::now();
    let half = until.map(|until| started + until.saturating_duration_since(started) / 2);
    for name in due.packages.iter().take(batch) {
        if removed.packages > 0 && half.is_some_and(|half| Instant::now() >= half) {
            break;
        }
        let path = store.join(name);
        let detach = || -> Result<PathBuf> {
            let meta = path.symlink_metadata()?;
            // Any version of mise deletes what has this name.
            let to = trash.join(format!("{REMOVING}{OURS}{}-{}", meta.dev(), meta.ino()));
            jdix_store::detach_object(&store, &logical(name), &to)?
                .then_some(to)
                .ok_or_else(|| err!("it is no longer there"))
        };
        if let Some(to) = errors.note(&path, detach()) {
            if pass != Pass::Automatic {
                sizes.insert(to.clone(), dir_size(&to));
            }
            removed.packages += 1;
            doomed.push(to);
        }
    }
    removed.size = sizes.values().sum();
    delete_until(&guard, doomed, (usize::MAX, until), &mut errors)?;
    errors.result(removed)
}

#[cfg(test)]
mod tests;
