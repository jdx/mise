//! What each tracked config needed when mise last read it.
//!
//! `mise prune` and `mise upgrade` remove versions that no tracked config needs, and a
//! config that cannot be read says nothing about what it needs. So the versions a config
//! turned out to need are remembered, and stay protected while it is untrusted, invalid or
//! not accessible, or has a field mise does not know, such as `[tool]` for `[tools]`.
//!
//! Only a scan of all tracked configs that reads a config completely replaces its record.
//! Every other read adds to it, so a version stays protected when in doubt.
//!
//! A record holds installation names only, and is only written from a config that was
//! trusted and loaded anyway. It lasts as long as the config's tracking entry, whose file
//! name it shares, and an older mise ignores it.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jdx_err::Result;
use serde::{Deserialize, Serialize};

use crate::dirs::{TRACKED_CONFIGS, TRACKED_NEEDS};
use crate::file;
use crate::hash::hash_to_str;

use super::tracking::Tracker;

/// See [`crate::toolset::needed_key`].
type Key = (String, String);

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct Record {
    /// What the config declared when it was last read.
    needs: BTreeSet<Key>,
    /// What it declared before, while it cannot be told whether it still means to: the
    /// key, and the time in epoch seconds at which it was first missing.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    earlier: BTreeSet<(String, String, u64)>,
}

impl Record {
    /// The record after a read found `needs`. Unless the read was `complete`, nothing the
    /// record already had is lost before `max_age` has passed.
    fn after_read(
        &self,
        needs: BTreeSet<Key>,
        complete: bool,
        now: u64,
        max_age: Option<Duration>,
    ) -> Self {
        let mut earlier = BTreeSet::new();
        if !complete {
            earlier.extend(
                self.unexpired(now, max_age)
                    .filter(|(tool, dir, _)| !needs.contains(&(tool.clone(), dir.clone())))
                    .cloned(),
            );
            let newly = self.needs.difference(&needs);
            earlier.extend(newly.map(|(tool, dir)| (tool.clone(), dir.clone(), now)));
        }
        Self { needs, earlier }
    }

    fn unexpired(
        &self,
        now: u64,
        max_age: Option<Duration>,
    ) -> impl Iterator<Item = &(String, String, u64)> {
        self.earlier.iter().filter(move |(_, _, since)| {
            max_age.is_none_or(|max_age| now.saturating_sub(*since) <= max_age.as_secs())
        })
    }

    fn earlier_keys(&self, now: u64, max_age: Option<Duration>) -> BTreeSet<Key> {
        self.unexpired(now, max_age)
            .map(|(tool, dir, _)| (tool.clone(), dir.clone()))
            .collect()
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn read(dir: &Path, config: &Path) -> Option<Record> {
    let path = dir.join(hash_to_str(&config));
    let body = fs::read_to_string(&path).ok()?;
    serde_json::from_str(&body)
        .inspect_err(|err| debug!("ignoring {}: {err}", path.display()))
        .ok()
}

/// Locks all records. The lock file is beside them, not in the cache directory, which
/// processes sharing the records need not share.
fn lock(dir: &Path) -> Result<fslock::LockFile> {
    crate::lock_file::LockFile::at(&dir.with_extension("lock")).lock()
}

/// Replaces the record of `config` with what `change` makes of it, and returns that. The
/// record is read under the lock, so that nothing another mise wrote meanwhile is lost.
fn update(dir: &Path, config: &Path, change: impl Fn(&Record) -> Record) -> Result<Record> {
    let _lock = lock(dir)?;
    let old = read(dir, config);
    let new = change(&old.clone().unwrap_or_default());
    if old.as_ref() != Some(&new) {
        file::create_dir_all(dir)?;
        let path = dir.join(hash_to_str(&config));
        file::write_atomic_unsynced(path, serde_json::to_string(&new)?)?;
    }
    Ok(new)
}

static PREVIEWS: AtomicUsize = AtomicUsize::new(0);

/// While held, scans of the tracked configs leave the records as they are, for a command
/// that only shows what another one would do.
pub struct Preview;

pub fn preview() -> Preview {
    PREVIEWS.fetch_add(1, Ordering::SeqCst);
    Preview
}

impl Drop for Preview {
    fn drop(&mut self) {
        PREVIEWS.fetch_sub(1, Ordering::SeqCst);
    }
}

fn is_preview() -> bool {
    PREVIEWS.load(Ordering::SeqCst) > 0
}

/// Notes that `config` was read and needs `needs`. Returns what it needed before and may
/// still need, which is nothing when the read was `complete`. Without `save` the record on
/// disk stays as it is.
pub(crate) fn note_read(
    config: &Path,
    needs: BTreeSet<Key>,
    complete: bool,
    save: bool,
) -> BTreeSet<Key> {
    note_read_in(
        &TRACKED_NEEDS,
        config,
        needs,
        complete,
        save && !is_preview(),
    )
}

fn note_read_in(
    dir: &Path,
    config: &Path,
    needs: BTreeSet<Key>,
    complete: bool,
    save: bool,
) -> BTreeSet<Key> {
    let (now, max_age) = (now(), Tracker::max_age());
    let change = |old: &Record| old.after_read(needs.clone(), complete, now, max_age);
    let saved = save.then(|| update(dir, config, change));
    let record = match saved {
        Some(Ok(record)) => record,
        // Only protects versions while the config cannot be read, so it is no reason to fail.
        Some(Err(err)) => {
            debug!(
                "failed to remember what {} needs: {err:#}",
                config.display()
            );
            change(&read(dir, config).unwrap_or_default())
        }
        None => change(&read(dir, config).unwrap_or_default()),
    };
    record.earlier_keys(now, max_age)
}

/// Adds `needs` to the record of `config`, and drops nothing from it.
pub(crate) fn add(config: &Path, needs: BTreeSet<Key>) {
    if let Err(err) = add_in(&TRACKED_NEEDS, config, needs) {
        debug!(
            "failed to remember what {} needs: {err:#}",
            config.display()
        );
    }
}

fn add_in(dir: &Path, config: &Path, needs: BTreeSet<Key>) -> Result<()> {
    // Usually there is nothing new, and then the lock is not needed either.
    if read(dir, config).is_some_and(|record| record.needs.is_superset(&needs)) {
        return Ok(());
    }
    update(dir, config, |old| {
        let mut new = old.clone();
        new.needs.extend(needs.iter().cloned());
        new.earlier
            .retain(|(tool, dir, _)| !needs.contains(&(tool.clone(), dir.clone())));
        new
    })?;
    Ok(())
}

/// What `config`, which cannot be read now, needed when it last could. `None` when that is
/// not known.
pub(crate) fn of_unread(config: &Path) -> Option<BTreeSet<Key>> {
    // An entry whose file cannot be looked up is kept for good, but protects nothing for
    // longer than any other.
    if Tracker::is_unused(config) {
        return None;
    }
    let record = read(&TRACKED_NEEDS, config)?;
    let mut keys = record.earlier_keys(now(), Tracker::max_age());
    keys.extend(record.needs);
    Some(keys)
}

/// Removes the records of configs that are no longer tracked.
pub(crate) fn clean() {
    if !is_preview() {
        clean_in(&TRACKED_NEEDS, &TRACKED_CONFIGS);
    }
}

fn clean_in(dir: &Path, tracked: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let is_untracked = |name: &OsStr| {
        fs::symlink_metadata(tracked.join(name))
            .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
    };
    let untracked = entries
        .flatten()
        .map(|entry| entry.file_name())
        // Anything else is another mise's unfinished write.
        .filter(|name| {
            name.to_str()
                .is_some_and(|name| name.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .filter(|name| is_untracked(name))
        .collect::<Vec<_>>();
    if untracked.is_empty() {
        return;
    }
    let removed = lock(dir).and_then(|_lock| {
        // Another mise tracks a config before it writes the record.
        for name in untracked.iter().filter(|name| is_untracked(name)) {
            fs::remove_file(dir.join(name))?;
        }
        Ok(())
    });
    if let Err(err) = removed {
        debug!("failed to remove records in {}: {err:#}", dir.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 60 * 60;
    const MAX_AGE: Option<Duration> = Some(Duration::from_secs(90 * DAY));

    fn keys(names: &[&str]) -> BTreeSet<Key> {
        names
            .iter()
            .map(|name| (name.to_string(), "1".to_string()))
            .collect()
    }

    #[test]
    fn a_complete_read_replaces_the_record() {
        let old = Record::default().after_read(keys(&["a", "b"]), true, 0, MAX_AGE);
        let new = old.after_read(keys(&["b"]), true, DAY, MAX_AGE);
        assert_eq!(new.needs, keys(&["b"]));
        assert!(new.earlier.is_empty());
    }

    #[test]
    fn an_incomplete_read_keeps_what_is_missing_until_it_expires() {
        let old = Record::default().after_read(keys(&["a", "b"]), true, 0, MAX_AGE);
        let new = old.after_read(keys(&["b", "c"]), false, DAY, MAX_AGE);
        assert_eq!(new.needs, keys(&["b", "c"]));
        assert_eq!(new.earlier_keys(DAY, MAX_AGE), keys(&["a"]));

        // Reading it again changes nothing, so nothing is written and the age counts on.
        let again = new.after_read(keys(&["b", "c"]), false, 50 * DAY, MAX_AGE);
        assert_eq!(again, new);
        assert_eq!(again.earlier_keys(91 * DAY, MAX_AGE), keys(&["a"]));
        assert_eq!(again.earlier_keys(92 * DAY, MAX_AGE), keys(&[]));
        assert_eq!(again.earlier_keys(900 * DAY, None), keys(&["a"]));
        let expired = again.after_read(keys(&["b", "c"]), false, 92 * DAY, MAX_AGE);
        assert!(expired.earlier.is_empty());

        // Declared again, it is an ordinary need.
        let back = new.after_read(keys(&["a"]), false, 2 * DAY, MAX_AGE);
        assert_eq!(back.earlier_keys(2 * DAY, MAX_AGE), keys(&["b", "c"]));
        let fixed = back.after_read(keys(&["a"]), true, 3 * DAY, MAX_AGE);
        assert!(fixed.earlier.is_empty());
    }

    #[test]
    fn writes_only_changes_and_only_when_asked() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("mise.toml");
        let dir = tmp.path().join("needs");
        let record = dir.join(hash_to_str(&config.as_path()));

        note_read_in(&dir, &config, keys(&["a"]), true, false);
        assert!(!record.exists());

        note_read_in(&dir, &config, keys(&["a"]), true, true);
        let long_ago = SystemTime::now() - Duration::from_secs(DAY);
        let set = fs::File::options().write(true).open(&record).unwrap();
        set.set_modified(long_ago).unwrap();
        drop(set);
        let written = fs::metadata(&record).unwrap().modified().unwrap();
        note_read_in(&dir, &config, keys(&["a"]), true, true);
        assert_eq!(fs::metadata(&record).unwrap().modified().unwrap(), written);

        // A damaged record is replaced rather than failed on.
        fs::write(&record, "{").unwrap();
        assert!(note_read_in(&dir, &config, keys(&["b"]), false, true).is_empty());
        assert_eq!(read(&dir, &config).unwrap().needs, keys(&["b"]));
    }

    #[test]
    fn adding_drops_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("mise.toml");
        let dir = tmp.path().join("needs");

        add_in(&dir, &config, keys(&["a", "b"])).unwrap();
        add_in(&dir, &config, keys(&["c"])).unwrap();
        assert_eq!(read(&dir, &config).unwrap().needs, keys(&["a", "b", "c"]));

        // Only a complete read drops something. Until then it is kept as an earlier need.
        assert_eq!(
            note_read_in(&dir, &config, keys(&["c"]), false, true),
            keys(&["a", "b"])
        );
        add_in(&dir, &config, keys(&["a"])).unwrap();
        let record = read(&dir, &config).unwrap();
        assert_eq!(record.needs, keys(&["a", "c"]));
        assert_eq!(record.earlier_keys(now(), MAX_AGE), keys(&["b"]));
        assert!(note_read_in(&dir, &config, keys(&["c"]), true, true).is_empty());
        assert_eq!(read(&dir, &config).unwrap().needs, keys(&["c"]));
    }

    #[test]
    fn concurrent_incomplete_reads_lose_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("mise.toml");
        let dir = tmp.path().join("needs");
        let names = ["a", "b", "c", "d", "e", "f"];
        let protected = std::thread::scope(|scope| {
            names
                .map(|name| {
                    let (dir, config) = (&dir, &config);
                    scope.spawn(move || note_read_in(dir, config, keys(&[name]), false, true))
                })
                .map(|scan| scan.join().unwrap())
        });
        let record = read(&dir, &config).unwrap();
        let mut known = record.earlier_keys(now(), MAX_AGE);
        known.extend(record.needs);
        assert_eq!(known, keys(&names));
        // The scan that wrote last protects what the others added after it started.
        assert!(protected.iter().any(|keys| keys.len() == names.len() - 1));
    }

    #[test]
    fn clean_removes_only_records_without_a_tracking_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, tracked) = (tmp.path().join("needs"), tmp.path().join("tracked"));
        for dir in [&dir, &tracked] {
            fs::create_dir(dir).unwrap();
        }
        for name in ["aa", "bb", ".tmpX"] {
            fs::write(dir.join(name), "{}").unwrap();
        }
        fs::write(tracked.join("aa"), "").unwrap();
        clean_in(&dir, &tracked);
        let left = ["aa", "bb", ".tmpX"].map(|name| dir.join(name).exists());
        assert_eq!(left, [true, false, true]);
    }
}
