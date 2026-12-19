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

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use eyre::Result;
use serde::{Deserialize, Serialize};

use mise_util::file;

use crate::resources::ResourceId;
use crate::services_common::ServiceNotifications;

const VERSION: u32 = 1;

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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
}

impl From<&ResourceId> for Source {
    fn from(source: &ResourceId) -> Self {
        Self {
            kind: source.kind.clone(),
            name: source.name.clone(),
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Where [`default_path`] points in this test thread.
    pub(crate) static TEST_PATH: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Where the record is kept.
#[cfg(target_os = "linux")]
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
pub(crate) fn record(path: &Path, notifications: &ServiceNotifications) {
    if notifications.sources.is_empty() {
        return;
    }
    update(path, |record| {
        for (service, sources) in &notifications.sources {
            record
                .services
                .entry(service.clone())
                .or_default()
                .extend(sources.iter().map(Source::from));
        }
    });
}

/// `notifications` and the reloads recorded at `path` that are still to do.
pub(crate) fn with_recorded(
    path: &Path,
    notifications: &ServiceNotifications,
) -> ServiceNotifications {
    let mut out = notifications.clone();
    for (service, sources) in read(path).services {
        let entry = out.sources.entry(service).or_default();
        for source in sources {
            entry.insert(ResourceId::new(source.kind, source.name));
        }
    }
    out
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
}

impl Pending {
    /// Write down `notified`, with what `notifications` says notified each.
    /// `configured` is every service this apply manages: their earlier
    /// entries were replayed into `notifications`, so the ones still needed
    /// are among `notified`, and the rest are dropped. Entries for services
    /// that this apply does not manage, from another config, are kept.
    pub(crate) fn begin<'a>(
        path: PathBuf,
        notifications: &ServiceNotifications,
        configured: impl IntoIterator<Item = &'a str>,
        notified: impl IntoIterator<Item = String>,
    ) -> Self {
        let configured = configured.into_iter().collect::<BTreeSet<_>>();
        let pending = Self { path };
        pending.update(|record| {
            record
                .services
                .retain(|service, _| !configured.contains(service.as_str()));
            for service in notified {
                let sources = notifications
                    .sources
                    .get(&service)
                    .into_iter()
                    .flatten()
                    .map(Source::from);
                record.services.entry(service).or_default().extend(sources);
            }
        });
        pending
    }

    /// Note that `service`'s change has been applied.
    pub(crate) fn applied(&self, service: &str) {
        self.update(|record| {
            record.services.remove(service);
        });
    }

    fn update(&self, change: impl FnOnce(&mut Record)) {
        update(&self.path, change);
    }
}

/// Change the record at `path` with `change`, under its lock. A failure is
/// reported, not fatal: it risks only a reload a later run cannot replay.
fn update(path: &Path, change: impl FnOnce(&mut Record)) {
    if let Err(err) = try_update(path, change) {
        warn!(
            "services: could not record pending reloads in {}: {err:#}",
            path.display()
        );
    }
}

fn try_update(path: &Path, change: impl FnOnce(&mut Record)) -> Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    file::create_dir_all(parent)?;
    let _lock = mise_util::lock_file::LockFile::at(&path.with_extension("lock")).lock()?;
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

    #[test]
    fn replays_what_was_not_applied_and_forgets_what_was() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bootstrap").join("pending.toml");
        let notifications = notified("/etc/app.conf", &["app", "worker"]);

        let pending = Pending::begin(
            path.clone(),
            &notifications,
            ["app", "worker"],
            ["app".to_string(), "worker".to_string()],
        );
        pending.applied("app");

        // a later run has no notification of its own
        let replayed = with_recorded(&path, &ServiceNotifications::default());
        assert!(!replayed.contains("app"));
        assert!(replayed.contains("worker"));
        assert_eq!(
            replayed.sources["worker"],
            [ResourceId::new("file", "/etc/app.conf")]
                .into_iter()
                .collect::<indexmap::IndexSet<_>>()
        );

        pending.applied("worker");
        assert!(!path.exists());
    }

    #[test]
    fn a_new_apply_replaces_its_own_entries_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        Pending::begin(
            path.clone(),
            &notified("/etc/a.conf", &["a", "other"]),
            ["a", "other"],
            ["a".to_string(), "other".to_string()],
        );
        // the next apply, from a config without `other`, replayed `a` and
        // found nothing to do for it
        let notifications = with_recorded(&path, &notified("/etc/b.conf", &["b"]));
        assert!(notifications.contains("a"));
        Pending::begin(path.clone(), &notifications, ["a", "b"], ["b".to_string()]);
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
        let first = Pending::begin(
            path.clone(),
            &notified("/etc/a.conf", &["a"]),
            ["a"],
            ["a".to_string()],
        );
        let second = Pending::begin(
            path.clone(),
            &notified("/etc/b.conf", &["b"]),
            ["b"],
            ["b".to_string()],
        );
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
        record(&path, &notified("/etc/app.conf", &["app"]));

        // the next run finds the file matching, so nothing notifies `app`
        let replayed = with_recorded(&path, &ServiceNotifications::default());
        assert_eq!(
            replayed.sources["app"],
            [ResourceId::new("file", "/etc/app.conf")]
                .into_iter()
                .collect::<indexmap::IndexSet<_>>()
        );

        // its services stage reloads `app`, which clears the record
        let pending = Pending::begin(path.clone(), &replayed, ["app"], ["app".to_string()]);
        pending.applied("app");
        assert!(!path.exists());
    }

    #[test]
    fn a_run_that_finishes_clears_what_its_files_stage_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        let notifications = notified("/etc/app.conf", &["app", "idle"]);
        record(&path, &notifications);
        // the services stage of the same run: `idle` had nothing to do, and
        // `app` was reloaded
        let notifications = with_recorded(&path, &notifications);
        let pending = Pending::begin(
            path.clone(),
            &notifications,
            ["app", "idle"],
            ["app".to_string()],
        );
        pending.applied("app");
        assert!(!path.exists());
    }

    #[test]
    fn recording_keeps_what_is_already_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        // an earlier run is still waiting on `a`
        let _first = Pending::begin(
            path.clone(),
            &notified("/etc/a.conf", &["a"]),
            ["a"],
            ["a".to_string()],
        );
        record(&path, &notified("/etc/b.conf", &["a", "b"]));
        let replayed = with_recorded(&path, &ServiceNotifications::default());
        assert_eq!(
            replayed.sources["a"],
            [
                ResourceId::new("file", "/etc/a.conf"),
                ResourceId::new("file", "/etc/b.conf"),
            ]
            .into_iter()
            .collect::<indexmap::IndexSet<_>>()
        );
        assert!(replayed.contains("b"));
    }

    #[test]
    fn recording_no_notifications_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bootstrap").join("pending.toml");
        record(&path, &ServiceNotifications::default());
        assert!(!path.parent().unwrap().exists());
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
