//! Service reloads that a managed file's `notify` asked for and that an apply
//! has not made yet.
//!
//! A notification comes from a file mise changed. Once the file matches, a
//! later run has nothing to notify, so a reload left undone (its
//! `restart_when` check timed out, or applying it failed, or the run stopped)
//! would never happen. Each apply writes down the services it was notified
//! for before it changes anything, drops each one once its change is
//! applied, and the next apply and plan replay whatever is left.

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

/// Where the record is kept.
#[cfg(target_os = "linux")]
pub(crate) fn default_path() -> PathBuf {
    mise_util::dirs::STATE
        .join("bootstrap")
        .join("pending-service-reloads.toml")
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
pub(crate) struct Pending {
    path: PathBuf,
    record: Record,
}

impl Pending {
    /// Write down `services`, with what `notifications` says notified each,
    /// in place of what an earlier apply recorded: those were replayed into
    /// `notifications`, so the ones still needed are among `services`.
    pub(crate) fn begin(
        path: PathBuf,
        notifications: &ServiceNotifications,
        services: impl IntoIterator<Item = String>,
    ) -> Self {
        let services = services
            .into_iter()
            .map(|service| {
                let sources = notifications
                    .sources
                    .get(&service)
                    .into_iter()
                    .flatten()
                    .map(|source| Source {
                        kind: source.kind.clone(),
                        name: source.name.clone(),
                    })
                    .collect();
                (service, sources)
            })
            .collect();
        let pending = Self {
            path,
            record: Record {
                version: VERSION,
                services,
            },
        };
        pending.save();
        pending
    }

    /// Note that `service`'s change has been applied.
    pub(crate) fn applied(&mut self, service: &str) {
        if self.record.services.remove(service).is_some() {
            self.save();
        }
    }

    /// Write the record, or remove it once nothing is left. A failure to
    /// write is reported, not fatal: it risks only a reload a later run
    /// cannot replay.
    fn save(&self) {
        if let Err(err) = self.try_save() {
            warn!(
                "services: could not record pending reloads in {}: {err:#}",
                self.path.display()
            );
        }
    }

    fn try_save(&self) -> Result<()> {
        if self.record.services.is_empty() {
            if self.path.exists() {
                file::remove_file(&self.path)?;
            }
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            file::create_dir_all(parent)?;
        }
        file::write_atomic(&self.path, toml::to_string_pretty(&self.record)?)
    }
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

        let mut pending = Pending::begin(
            path.clone(),
            &notifications,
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
    fn a_new_apply_replaces_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        Pending::begin(
            path.clone(),
            &notified("/etc/a.conf", &["a"]),
            ["a".to_string()],
        );
        // the next apply replayed `a`, and found nothing to do for it
        let notifications = with_recorded(&path, &notified("/etc/b.conf", &["b"]));
        assert!(notifications.contains("a"));
        Pending::begin(path.clone(), &notifications, ["b".to_string()]);
        let replayed = with_recorded(&path, &ServiceNotifications::default());
        assert!(!replayed.contains("a"));
        assert!(replayed.contains("b"));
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
