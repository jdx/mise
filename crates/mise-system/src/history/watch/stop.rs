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

use std::path::{Path, PathBuf};

use crate::history::{scope, store};

fn notice_in(state_dir: &Path) -> PathBuf {
    store::store_dir_in(state_dir).join("watch.stop")
}

/// The notice, for as long as this process may be stopping the watcher.
#[must_use = "the notice is withdrawn when this is dropped"]
pub(crate) struct Stopping(Option<PathBuf>);

impl Drop for Stopping {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Tells a watcher of this store not to wait for the operation this process
/// is inside. Without an operation there is nothing a watcher would wait for,
/// and nothing is written.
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
    let path = notice_in(state_dir);
    // an operation that records nothing has no store, and must not create one
    if !store::store_dir_in(state_dir).is_dir() {
        return Stopping(None);
    }
    match std::fs::write(&path, operation) {
        Ok(()) => Stopping(Some(path)),
        Err(err) => {
            debug!("history: could not tell the watcher it is being stopped: {err}");
            Stopping(None)
        }
    }
}

/// Whether the operation that holds the operation lock announced that it is
/// stopping the watcher. Only meaningful while that lock is held: the marker
/// read here is the holder's. A notice left behind by an operation that died
/// names another operation than the one running, so it is ignored.
pub(crate) fn announced_by_running_operation(state_dir: &Path) -> bool {
    let Ok(notice) = std::fs::read_to_string(notice_in(state_dir)) else {
        return false;
    };
    matches!(
        store::read_marker_in(state_dir),
        Ok(Some(marker)) if marker.uuid == notice.trim()
    )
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

        // the running operation is not the one that announced
        write_marker(dir.path(), "running");
        assert!(!announced_by_running_operation(dir.path()));
        let other = announce_in(dir.path(), Some("other"));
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
