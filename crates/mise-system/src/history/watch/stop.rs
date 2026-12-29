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
//!
//! The operation itself can be killed too, while a process it started still
//! announces. The next one to take the operation lock recovers it before
//! replacing its marker, and until then the marker and the notice both name
//! the dead operation. The watcher therefore does not go by the marker: the
//! notice has to name the operation whose process is running
//! ([`store::running_operation_in`]).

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
    match publish(state_dir, operation) {
        Ok(announced) => Stopping(Some(announced)),
        Err(err) => {
            debug!("history: could not tell the watcher it is being stopped: {err:#}");
            Stopping(None)
        }
    }
}

fn publish(state_dir: &Path, operation: &str) -> jdx_err::Result<Announced> {
    let announcers = open_announcers(state_dir)?;
    announcers.lock_shared()?;
    let notice = notice_in(state_dir);
    // Renamed into place whole: another process may be announcing the same
    // stop, and a watcher must never read its notice half replaced, or lose
    // it to a replacement that failed.
    mise_util::file::write_atomic_unsynced(&notice, operation)?;
    Ok(Announced { notice, announcers })
}

fn names_running_operation(state_dir: &Path, operation: &str) -> bool {
    matches!(
        store::read_marker_in(state_dir),
        Ok(Some(marker)) if marker.uuid == operation
    )
}

/// Whether the operation that holds the operation lock announced that it is
/// stopping the watcher, and a process that announced it is still running.
/// An operation holds the operation lock for as long as its process runs, so
/// the one that is running is the holder.
pub(crate) fn announced_by_running_operation(state_dir: &Path) -> bool {
    let Ok(notice) = std::fs::read_to_string(notice_in(state_dir)) else {
        return false;
    };
    if store::running_operation_in(state_dir).as_deref() != Some(notice.trim()) {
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

    /// A running operation: its marker, and the proof that it runs.
    pub(crate) fn run_operation(state_dir: &Path, uuid: &str) -> store::OperationOwner {
        write_marker(state_dir, uuid);
        store::own_operation_in(state_dir, uuid).unwrap()
    }

    /// Whether `check` comes to hold. A lock dropped here can stay held for
    /// an instant longer: a process another test is starting on another
    /// thread has a copy of every open file until it runs its program.
    fn settles(check: impl Fn() -> bool) -> bool {
        for _ in 0..400 {
            if check() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        false
    }

    /// The marker of an operation, written without the sync a real one gets:
    /// the tests only read it back.
    fn write_marker(state_dir: &Path, uuid: &str) {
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
        let operation = run_operation(dir.path(), "running");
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
        // and so does the operation
        let stopping = announce_in(dir.path(), Some("running"));
        assert!(announced_by_running_operation(dir.path()));
        drop(operation);
        assert!(settles(|| !announced_by_running_operation(dir.path())));
        drop(stopping);
    }

    #[test]
    fn the_notice_lasts_until_the_last_process_that_announced_is_done() {
        let dir = tempfile::tempdir().unwrap();
        let _operation = run_operation(dir.path(), "running");
        let outer = announce_in(dir.path(), Some("running"));
        // a command the operation runs stops a service of its own
        let nested = announce_in(dir.path(), Some("running"));
        drop(nested);
        assert!(notice_in(dir.path()).exists());
        assert!(announced_by_running_operation(dir.path()));
        drop(outer);
        assert!(settles(|| !announced_by_running_operation(dir.path())));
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
        let _operation = run_operation(dir.path(), "running");
        let stopping = announce_in(dir.path(), Some("running"));
        assert!(announced_by_running_operation(dir.path()));
        drop(stopping);
    }

    #[test]
    fn a_process_that_outlives_its_operation_does_not_speak_for_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        let killed = run_operation(dir.path(), "killed");
        // a command the operation started announces a stop, and is still
        // running when the operation is killed
        let _survivor = announce_in(dir.path(), Some("killed"));
        assert!(announced_by_running_operation(dir.path()));
        drop(killed);
        // The next operation holds the operation lock and recovers the dead
        // one before it replaces the marker: the marker and the notice still
        // name the dead operation, and somebody still announces.
        assert!(notice_in(dir.path()).exists());
        assert!(settles(|| !announced_by_running_operation(dir.path())));
        // nor once the next one has started, whichever of the two the marker
        // still names
        let _next = store::own_operation_in(dir.path(), "next").unwrap();
        assert!(!announced_by_running_operation(dir.path()));
        write_marker(dir.path(), "next");
        assert!(!announced_by_running_operation(dir.path()));
    }

    #[test]
    fn nothing_is_announced_outside_an_operation_or_without_a_store() {
        let dir = tempfile::tempdir().unwrap();
        // no store: none is created for the notice
        drop(announce_in(dir.path(), Some("running")));
        assert!(!store::store_dir_in(dir.path()).exists());

        let _operation = run_operation(dir.path(), "running");
        let none = announce_in(dir.path(), None);
        assert!(!notice_in(dir.path()).exists());
        assert!(!announced_by_running_operation(dir.path()));
        drop(none);
    }
}
