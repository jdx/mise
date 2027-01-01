//! Service reloads that a managed file's `notify` asked for and that an apply
//! has not made yet.
//!
//! A notification comes from a file mise changed. Once the file matches, a
//! later run has nothing to notify, so a reload left undone (its
//! `restart_when` check timed out, or applying it failed, or the run stopped)
//! would never happen. The files stage writes down the services a change
//! notifies before it writes the file, so a run that stops between the two
//! stages loses nothing. The services stage then writes down the services it
//! was notified for before it changes anything, drops each one once its
//! change is applied, and the next apply and plan replay whatever is left.
//!
//! Each write is stamped with an id of its own, so that the services stage
//! drops only the entries it read: a file recorded again by another run in
//! the meantime is a new entry, kept for a later run.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use jdx_err::Result;
use serde::{Deserialize, Serialize};

use mise_util::file;

use crate::resources::ResourceId;
use crate::services_common::ServiceNotifications;

const VERSION: u32 = 1;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Record {
    version: u32,
    /// each service still to reload, with what notified it
    services: BTreeMap<String, BTreeSet<Source>>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Source {
    kind: String,
    name: String,
    /// the write that recorded it; empty in a record from an older mise
    #[serde(default, skip_serializing_if = "String::is_empty")]
    id: String,
}

impl Source {
    fn stamped(source: &ResourceId, id: &str) -> Self {
        Self {
            kind: source.kind.clone(),
            name: source.name.clone(),
            id: id.to_string(),
        }
    }

    fn is(&self, source: &ResourceId) -> bool {
        self.kind == source.kind && self.name == source.name
    }
}

fn new_id() -> String {
    mise_util::rand::random_string(12)
}

#[cfg(test)]
thread_local! {
    /// Where [`default_path`] points in this test thread.
    pub(crate) static TEST_PATH: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Where the record is kept.
#[cfg(any(target_os = "linux", windows))]
pub(crate) fn default_path() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = TEST_PATH.with_borrow(Clone::clone) {
        return path;
    }
    mise_util::dirs::STATE
        .join("bootstrap")
        .join("pending-service-reloads.toml")
}

/// Write down the services `notifications` asks to reload, before the files
/// that notify them change. Once such a file matches, a later run has
/// nothing to notify, so a run that stops after writing it, before its
/// services stage, would otherwise lose the reload. Entries already recorded
/// are kept; the services stage drops each one once its change is applied.
///
/// Hold the returned guard until the files are written: it keeps the record
/// locked, so a services apply running at the same time waits for the new
/// files instead of reloading with the old ones and clearing the entry.
///
/// Like every change to the record, this is best effort: a record that
/// cannot be locked or written is reported and the files are still applied,
/// so a state directory mise cannot write costs only the reloads a stopped
/// run would leave, not the apply.
pub(crate) fn record(path: &Path, notifications: &ServiceNotifications) -> RecordGuard {
    if notifications.sources.is_empty() {
        return RecordGuard { _lock: None };
    }
    let lock = match lock(path) {
        Ok(lock) => lock,
        Err(err) => {
            warn!(
                "services: could not record pending reloads in {}: {err:#}",
                path.display()
            );
            return RecordGuard { _lock: None };
        }
    };
    let id = new_id();
    if let Err(err) = change_locked(path, |record| {
        for (service, sources) in &notifications.sources {
            record
                .services
                .entry(service.clone())
                .or_default()
                .extend(sources.iter().map(|source| Source::stamped(source, &id)));
        }
    }) {
        warn!(
            "services: could not record pending reloads in {}: {err:#}",
            path.display()
        );
    }
    RecordGuard { _lock: Some(lock) }
}

/// Keeps the record locked while the files [`record`] was called for are
/// written.
#[must_use = "the record is unlocked as soon as the guard is dropped"]
pub(crate) struct RecordGuard {
    _lock: Option<fslock::LockFile>,
}

/// The reloads recorded when an apply read the record.
#[derive(Debug, Default)]
pub(crate) struct Recorded(Record);

impl Recorded {
    /// Read the record as it is, without waiting for anything. For a plan or
    /// a dry run, which change nothing.
    pub(crate) fn read(path: &Path) -> Self {
        Self(read(path))
    }

    /// Read the record under its lock: a files apply that has recorded its
    /// notifications and is still writing its files is waited for, so its
    /// reloads are made with the new files.
    pub(crate) fn read_after_writes(path: &Path) -> Self {
        match lock(path) {
            Ok(_lock) => Self(read(path)),
            Err(err) => {
                warn!(
                    "services: could not lock {}: {err:#}",
                    path.with_extension("lock").display()
                );
                Self(read(path))
            }
        }
    }

    /// `notifications` and the reloads recorded that are still to do.
    pub(crate) fn with(&self, notifications: &ServiceNotifications) -> ServiceNotifications {
        let mut out = notifications.clone();
        for (service, sources) in &self.0.services {
            let entry = out.sources.entry(service.clone()).or_default();
            for source in sources {
                entry.insert(ResourceId::new(source.kind.clone(), source.name.clone()));
            }
        }
        out
    }
}

/// The services the record at `path` holds a reload for.
pub(crate) fn recorded_services(path: &Path) -> BTreeSet<String> {
    read(path).services.into_keys().collect()
}

/// `notifications` and the reloads recorded at `path` that are still to do.
pub(crate) fn with_recorded(
    path: &Path,
    notifications: &ServiceNotifications,
) -> ServiceNotifications {
    Recorded::read(path).with(notifications)
}

/// The record, or none when there is no record or it cannot be read. An
/// unreadable record costs the reloads it held, not the apply.
fn read(path: &Path) -> Record {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).unwrap_or_else(|err| {
            warn!(
                "services: ignoring {}, which could not be read: {err}",
                path.display()
            );
            Record::default()
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Record::default(),
        Err(err) => {
            warn!("services: could not read {}: {err}", path.display());
            Record::default()
        }
    }
}

/// The notified services of one apply, kept on disk until each is applied.
/// Every change to the record is made under a lock, on the record as it is on
/// disk, so another run's entries are never lost.
pub(crate) struct Pending {
    path: PathBuf,
    /// the entries this apply wrote down for each notified service, which it
    /// drops once that service's change is applied
    entries: BTreeMap<String, BTreeSet<Source>>,
}

impl Pending {
    /// Write down `notified`, with what notified each: the entries `recorded`
    /// held for it and the sources of this apply's own `notifications`.
    /// `configured` is every service this apply manages: their entries in
    /// `recorded` were replayed, so the ones still needed are among
    /// `notified`, and the rest are dropped. Entries for services this apply
    /// does not manage, from another config, are kept, and so are entries
    /// recorded after `recorded` was read.
    pub(crate) fn begin<'a>(
        path: PathBuf,
        recorded: &Recorded,
        notifications: &ServiceNotifications,
        configured: impl IntoIterator<Item = &'a str>,
        notified: impl IntoIterator<Item = String>,
    ) -> Self {
        let configured = configured.into_iter().collect::<BTreeSet<_>>();
        let replayed = recorded
            .0
            .services
            .iter()
            .filter(|(service, _)| configured.contains(service.as_str()))
            .collect::<Vec<_>>();
        let id = new_id();
        let mut entries = BTreeMap::new();
        for service in notified {
            let mut sources = recorded
                .0
                .services
                .get(&service)
                .cloned()
                .unwrap_or_default();
            for source in notifications.sources.get(&service).into_iter().flatten() {
                if !sources.iter().any(|recorded| recorded.is(source)) {
                    sources.insert(Source::stamped(source, &id));
                }
            }
            entries.insert(service, sources);
        }
        // Every entry read for a notified service is written back, even one
        // another apply has dropped since: that apply may have dropped it
        // because its own config had nothing to do for the service, or the
        // record may have failed to read. A reload made twice costs less than
        // one never made.
        update(&path, |record| {
            for (service, sources) in &replayed {
                forget(record, service, sources);
            }
            for (service, sources) in &entries {
                record
                    .services
                    .entry(service.clone())
                    .or_default()
                    .extend(sources.iter().cloned());
            }
        });
        Self { path, entries }
    }

    /// Note that `service`'s change has been applied.
    pub(crate) fn applied(&self, service: &str) {
        let Some(sources) = self.entries.get(service) else {
            return;
        };
        update(&self.path, |record| forget(record, service, sources));
    }
}

/// Drop `sources` from `service`'s entry, and the entry once it has none.
fn forget(record: &mut Record, service: &str, sources: &BTreeSet<Source>) {
    if let Some(entry) = record.services.get_mut(service) {
        entry.retain(|source| !sources.contains(source));
        if entry.is_empty() {
            record.services.remove(service);
        }
    }
}

fn lock(path: &Path) -> Result<fslock::LockFile> {
    let parent = path.parent().unwrap_or(Path::new("."));
    file::create_dir_all(parent)?;
    mise_util::lock_file::LockFile::at(&path.with_extension("lock")).lock()
}

/// Change the record at `path` with `change`, under its lock. A failure is
/// reported, not fatal: it risks only a reload a later run cannot replay.
fn update(path: &Path, change: impl FnOnce(&mut Record)) {
    if let Err(err) = lock(path).and_then(|_lock| change_locked(path, change)) {
        warn!(
            "services: could not record pending reloads in {}: {err:#}",
            path.display()
        );
    }
}

/// Change the record at `path`, whose lock the caller holds.
fn change_locked(path: &Path, change: impl FnOnce(&mut Record)) -> Result<()> {
    let mut record = read(path);
    change(&mut record);
    record.version = VERSION;
    if record.services.is_empty() {
        if path.exists() {
            file::remove_file(path)?;
        }
        return Ok(());
    }
    file::write_atomic(path, toml::to_string_pretty(&record)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notified(path: &str, services: &[&str]) -> ServiceNotifications {
        let mut notifications = ServiceNotifications::default();
        notifications.notify_file(
            Path::new(path),
            &services.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        );
        notifications
    }

    fn files(paths: &[&str]) -> indexmap::IndexSet<ResourceId> {
        paths
            .iter()
            .map(|path| ResourceId::new("file", *path))
            .collect()
    }

    /// A services apply as `apply_with_notifications` makes it: read the
    /// record, then write down what it was notified for.
    fn services_apply<'a>(
        path: &Path,
        notifications: &ServiceNotifications,
        configured: impl IntoIterator<Item = &'a str>,
        notified: &[&str],
    ) -> Pending {
        Pending::begin(
            path.to_path_buf(),
            &Recorded::read(path),
            notifications,
            configured,
            notified.iter().map(|service| service.to_string()),
        )
    }

    #[test]
    fn replays_what_was_not_applied_and_forgets_what_was() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bootstrap").join("pending.toml");
        let notifications = notified("/etc/app.conf", &["app", "worker"]);

        let pending = services_apply(&path, &notifications, ["app", "worker"], &["app", "worker"]);
        pending.applied("app");

        // a later run has no notification of its own
        let replayed = with_recorded(&path, &ServiceNotifications::default());
        assert!(!replayed.contains("app"));
        assert!(replayed.contains("worker"));
        assert_eq!(replayed.sources["worker"], files(&["/etc/app.conf"]));

        pending.applied("worker");
        assert!(!path.exists());
    }

    #[test]
    fn a_new_apply_replaces_its_own_entries_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        services_apply(
            &path,
            &notified("/etc/a.conf", &["a", "other"]),
            ["a", "other"],
            &["a", "other"],
        );
        // the next apply, from a config without `other`, replayed `a` and
        // found nothing to do for it
        let notifications = notified("/etc/b.conf", &["b"]);
        assert!(with_recorded(&path, &notifications).contains("a"));
        services_apply(&path, &notifications, ["a", "b"], &["b"]);
        let replayed = with_recorded(&path, &ServiceNotifications::default());
        assert!(!replayed.contains("a"));
        assert!(replayed.contains("b"));
        // another config's entry is kept
        assert!(replayed.contains("other"));
    }

    #[test]
    fn runs_at_the_same_time_keep_each_others_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        // run A is still waiting on `a` when run B records and applies `b`
        let first = services_apply(&path, &notified("/etc/a.conf", &["a"]), ["a"], &["a"]);
        let second = services_apply(&path, &notified("/etc/b.conf", &["b"]), ["b"], &["b"]);
        second.applied("b");
        let replayed = with_recorded(&path, &ServiceNotifications::default());
        assert!(replayed.contains("a"));
        assert!(!replayed.contains("b"));
        first.applied("a");
        assert!(!path.exists());
    }

    #[test]
    fn a_change_recorded_by_the_files_stage_is_replayed_after_a_stop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bootstrap").join("pending.toml");
        // the files stage records `app` and writes /etc/app.conf, then the
        // run stops before its services stage
        drop(record(&path, &notified("/etc/app.conf", &["app"])));

        // the next run finds the file matching, so nothing notifies `app`
        let replayed = with_recorded(&path, &ServiceNotifications::default());
        assert_eq!(replayed.sources["app"], files(&["/etc/app.conf"]));

        // its services stage reloads `app`, which clears the record
        let pending = services_apply(&path, &ServiceNotifications::default(), ["app"], &["app"]);
        pending.applied("app");
        assert!(!path.exists());
    }

    #[test]
    fn a_run_that_finishes_clears_what_its_files_stage_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        let notifications = notified("/etc/app.conf", &["app", "idle"]);
        drop(record(&path, &notifications));
        // the services stage of the same run: `idle` had nothing to do, and
        // `app` was reloaded
        let pending = services_apply(&path, &notifications, ["app", "idle"], &["app"]);
        pending.applied("app");
        assert!(!path.exists());
    }

    #[test]
    fn recording_keeps_what_is_already_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        // an earlier run is still waiting on `a`
        let _first = services_apply(&path, &notified("/etc/a.conf", &["a"]), ["a"], &["a"]);
        drop(record(&path, &notified("/etc/b.conf", &["a", "b"])));
        let replayed = with_recorded(&path, &ServiceNotifications::default());
        assert_eq!(
            replayed.sources["a"],
            files(&["/etc/a.conf", "/etc/b.conf"])
        );
        assert!(replayed.contains("b"));
    }

    #[test]
    fn recording_no_notifications_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bootstrap").join("pending.toml");
        drop(record(&path, &ServiceNotifications::default()));
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn a_change_recorded_after_the_services_read_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        drop(record(&path, &notified("/etc/old.conf", &["app"])));
        // a services apply reads the record...
        let recorded = Recorded::read(&path);
        // ...then a files apply running at the same time records a new change
        drop(record(&path, &notified("/etc/new.conf", &["app", "idle"])));
        let pending = Pending::begin(
            path.clone(),
            &recorded,
            &ServiceNotifications::default(),
            ["app", "idle"],
            ["app".to_string()],
        );
        pending.applied("app");
        // the reload the services apply made may have read the old file, so
        // the newer change is still to do
        let replayed = with_recorded(&path, &ServiceNotifications::default());
        assert_eq!(replayed.sources["app"], files(&["/etc/new.conf"]));
        assert!(replayed.contains("idle"));
    }

    #[test]
    fn the_same_file_recorded_again_after_the_services_read_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        drop(record(&path, &notified("/etc/app.conf", &["app"])));
        let recorded = Recorded::read(&path);
        // another files apply changes the same file again
        drop(record(&path, &notified("/etc/app.conf", &["app"])));
        let pending = Pending::begin(
            path.clone(),
            &recorded,
            &ServiceNotifications::default(),
            ["app"],
            ["app".to_string()],
        );
        pending.applied("app");
        let replayed = with_recorded(&path, &ServiceNotifications::default());
        assert_eq!(replayed.sources["app"], files(&["/etc/app.conf"]));
    }

    #[test]
    fn an_entry_another_apply_dropped_since_the_read_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        drop(record(&path, &notified("/etc/app.conf", &["app"])));
        // services apply A reads the record...
        let recorded = Recorded::read(&path);
        // ...and services apply B, whose config has nothing to do for `app`,
        // drops its entry
        services_apply(&path, &ServiceNotifications::default(), ["app"], &[]);
        assert!(!path.exists());
        // A still writes down the reload it is about to make
        Pending::begin(
            path.clone(),
            &recorded,
            &ServiceNotifications::default(),
            ["app"],
            ["app".to_string()],
        );
        let replayed = with_recorded(&path, &ServiceNotifications::default());
        assert_eq!(replayed.sources["app"], files(&["/etc/app.conf"]));
    }

    #[test]
    fn a_services_read_waits_for_the_files_being_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        // a files apply has recorded `app` and is still writing its file
        let writing = record(&path, &notified("/etc/app.conf", &["app"]));
        let (done, finished) = std::sync::mpsc::channel();
        let reader = {
            let path = path.clone();
            std::thread::spawn(move || {
                let recorded = Recorded::read_after_writes(&path);
                done.send(()).unwrap();
                recorded.with(&ServiceNotifications::default())
            })
        };
        assert!(
            finished
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_err()
        );
        drop(writing);
        assert!(reader.join().unwrap().contains("app"));
    }

    #[test]
    fn a_plain_read_neither_waits_nor_creates_anything() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bootstrap").join("pending.toml");
        assert!(
            Recorded::read(&path)
                .with(&ServiceNotifications::default())
                .sources
                .is_empty()
        );
        assert!(!path.parent().unwrap().exists());

        let writing = record(&path, &notified("/etc/app.conf", &["app"]));
        assert!(
            Recorded::read(&path)
                .with(&ServiceNotifications::default())
                .contains("app")
        );
        drop(writing);
    }

    #[test]
    fn a_record_from_an_older_mise_is_replayed_and_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        std::fs::write(
            &path,
            "version = 1\n\n[[services.app]]\nkind = \"file\"\nname = \"/etc/app.conf\"\n",
        )
        .unwrap();
        let replayed = with_recorded(&path, &ServiceNotifications::default());
        assert_eq!(replayed.sources["app"], files(&["/etc/app.conf"]));
        let pending = services_apply(&path, &ServiceNotifications::default(), ["app"], &["app"]);
        pending.applied("app");
        assert!(!path.exists());
    }

    #[test]
    fn recorded_services_names_each_service_with_a_reload_left() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        assert!(recorded_services(&path).is_empty());
        drop(record(
            &path,
            &notified("/etc/app.conf", &["app", "worker"]),
        ));
        assert_eq!(
            recorded_services(&path),
            ["app".to_string(), "worker".to_string()].into()
        );
        services_apply(&path, &ServiceNotifications::default(), ["app"], &[]);
        assert_eq!(recorded_services(&path), ["worker".to_string()].into());
    }

    #[test]
    fn an_unreadable_record_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        std::fs::write(&path, "not = [toml").unwrap();
        let notifications = with_recorded(&path, &notified("/etc/a.conf", &["a"]));
        assert!(notifications.contains("a"));
        assert_eq!(notifications.sources.len(), 1);
    }
}
