//! A history operation that stops the watcher's service says so.
//!
//! A watcher asked to stop saves once more first, and gives a running history
//! operation a moment to release the operation lock. When that operation is
//! the one stopping it (`mise bootstrap services remove`, or an apply that
//! restarts the service), the lock is not released until the watcher has
//! exited: the service manager waits for the watcher, the operation waits for
//! the service manager, and the watcher would wait for the operation. The
//! operation leaves a notice naming itself, and a watcher that finds the lock
//! held by the operation named there stops without waiting.
//!
//! Several processes can be inside one operation (a hook or a `restart_when`
//! check that runs mise), and any of them can be killed. So each one that
//! announces holds a shared lock next to the notice for as long as it may be
//! stopping the watcher: the notice goes with the last of them, and one whose
//! lock nobody holds was left behind and is ignored.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use crate::history::{scope, store};

/// Names the operation that is stopping the watcher.
fn notice_in(state_dir: &Path) -> PathBuf {
    store::store_dir_in(state_dir).join("watch.stop")
}

/// Locked shared by every process that announces; never removed, so that a
/// lock on it is a lock on the one file all of them open.
fn announcers_in(state_dir: &Path) -> PathBuf {
    store::store_dir_in(state_dir).join("watch.stop.lock")
}

fn open_announcers(state_dir: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(announcers_in(state_dir))
}

/// The notice, for as long as this process may be stopping the watcher.
#[must_use = "the notice is withdrawn when this is dropped"]
pub(crate) struct Stopping(Option<Announced>);

struct Announced {
    notice: PathBuf,
    announcers: File,
}

impl Drop for Stopping {
    fn drop(&mut self) {
        let Some(announced) = self.0.take() else {
            return;
        };
        // The notice stays while another process inside the operation still
        // announces. One that starts to announce now waits for the lock
        // taken here and writes the notice again, after it is removed.
        if announced.announcers.unlock().is_ok() && announced.announcers.try_lock().is_ok() {
            let _ = std::fs::remove_file(&announced.notice);
        }
    }
}

/// Tells a watcher of this store not to wait for the operation this process
/// is inside. Outside an operation, or inside one that does not hold the
/// operation lock, there is nothing a watcher would wait for, and nothing is
/// written.
///
/// The operation is named as it is now. A bootstrap that records no file
/// history opens its journal, under a new id, at its first journaled write;
/// the service managers write their definitions unjournaled, so none happens
/// between this call and the stop.
pub(crate) fn announce() -> Stopping {
    let operation = std::env::var(scope::ENV_VAR).ok();
    announce_in(&store::state_dir(), operation.as_deref())
}

pub(super) fn announce_in(state_dir: &Path, operation: Option<&str>) -> Stopping {
    let Some(operation) = operation else {
        return Stopping(None);
    };
    // The operation that holds the lock wrote the marker. This also keeps an
    // operation that records nothing from creating a store for the notice.
    if !names_running_operation(state_dir, operation) {
        return Stopping(None);
    }
    let announced = open_announcers(state_dir).and_then(|announcers| {
        announcers.lock_shared()?;
        let notice = notice_in(state_dir);
        std::fs::write(&notice, operation)?;
        Ok(Announced { notice, announcers })
    });
    match announced {
        Ok(announced) => Stopping(Some(announced)),
        Err(err) => {
            debug!("history: could not tell the watcher it is being stopped: {err}");
            Stopping(None)
        }
    }
}

fn names_running_operation(state_dir: &Path, operation: &str) -> bool {
    matches!(
        store::read_marker_in(state_dir),
        Ok(Some(marker)) if marker.uuid == operation
    )
}

/// Whether the operation that holds the operation lock announced that it is
/// stopping the watcher, and a process that announced it is still running.
/// Only meaningful while the operation lock is held: the marker read here is
/// the holder's, or that of an operation that died, which the holder is about
/// to replace. Whoever announced for a dead operation is normally dead too.
pub(crate) fn announced_by_running_operation(state_dir: &Path) -> bool {
    let Ok(notice) = std::fs::read_to_string(notice_in(state_dir)) else {
        return false;
    };
    if !names_running_operation(state_dir, notice.trim()) {
        return false;
    }
    let Ok(announcers) = open_announcers(state_dir) else {
        return false;
    };
    match announcers.try_lock() {
        // nobody announces any more: the notice was left behind
        Ok(()) => {
            let _ = announcers.unlock();
            false
        }
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(_)) => false,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::history::store::{OperationKind, OperationMarker};

    /// The marker of a running operation, written without the sync a real
    /// one gets: the tests only read it back.
    pub(crate) fn write_marker(state_dir: &Path, uuid: &str) {
        let marker = OperationMarker {
            uuid: uuid.into(),
            kind: OperationKind::Bootstrap,
            started_at: store::now_rfc3339(),
            command: "bootstrap services remove mise-history".into(),
        };
        std::fs::create_dir_all(store::store_dir_in(state_dir)).unwrap();
        std::fs::write(
            store::operation_marker_in(state_dir),
            serde_json::to_string(&marker).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn a_watcher_gives_way_only_to_the_operation_that_announced_the_stop() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(store::store_dir_in(dir.path())).unwrap();
        assert!(!announced_by_running_operation(dir.path()));

        // an operation that does not hold the lock announces nothing
        write_marker(dir.path(), "running");
        assert!(!announced_by_running_operation(dir.path()));
        let other = announce_in(dir.path(), Some("other"));
        assert!(!notice_in(dir.path()).exists());
        assert!(!announced_by_running_operation(dir.path()));
        drop(other);

        let stopping = announce_in(dir.path(), Some("running"));
        assert!(announced_by_running_operation(dir.path()));
        // the notice lasts as long as the stop
        drop(stopping);
        assert!(!announced_by_running_operation(dir.path()));
        assert!(!notice_in(dir.path()).exists());
    }

    #[test]
    fn the_notice_lasts_until_the_last_process_that_announced_is_done() {
        let dir = tempfile::tempdir().unwrap();
        write_marker(dir.path(), "running");
        let outer = announce_in(dir.path(), Some("running"));
        // a command the operation runs stops a service of its own
        let nested = announce_in(dir.path(), Some("running"));
        drop(nested);
        assert!(notice_in(dir.path()).exists());
        assert!(announced_by_running_operation(dir.path()));
        drop(outer);
        assert!(!notice_in(dir.path()).exists());
        assert!(!announced_by_running_operation(dir.path()));
    }

    #[test]
    fn a_notice_left_by_a_process_that_died_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        // the operation was killed while stopping the watcher: its notice and
        // its marker are still there when the next operation takes the lock
        write_marker(dir.path(), "killed");
        std::fs::write(notice_in(dir.path()), "killed").unwrap();
        assert!(!announced_by_running_operation(dir.path()));
        // and the next one to announce replaces it
        write_marker(dir.path(), "running");
        let stopping = announce_in(dir.path(), Some("running"));
        assert!(announced_by_running_operation(dir.path()));
        drop(stopping);
    }

    #[test]
    fn nothing_is_announced_outside_an_operation_or_without_a_store() {
        let dir = tempfile::tempdir().unwrap();
        // no store: none is created for the notice
        drop(announce_in(dir.path(), Some("running")));
        assert!(!store::store_dir_in(dir.path()).exists());

        write_marker(dir.path(), "running");
        let none = announce_in(dir.path(), None);
        assert!(!notice_in(dir.path()).exists());
        assert!(!announced_by_running_operation(dir.path()));
        drop(none);
    }
}
