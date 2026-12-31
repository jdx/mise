//! How many flakes the user's mise commands evaluate at once. One evaluation can use much
//! memory, and tasks or terminals can start any number of commands.
use super::super::{admission::available_memory, roots::slots::open_lock};
use crate::dirs;
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

/// What to have free for each evaluation. The largest one of about 90 real dev shells used 1.9 GB.
const MEMORY: u64 = 2 << 30;
/// The most at once. Each one is a file that every evaluation looks at.
const MOST: usize = 32;
/// Then evaluate anyway. The others can be stopped, or wait for a server that never answers.
const LIMIT: Duration = Duration::from_secs(60);

/// The right to evaluate one flake, until dropped. The system takes it back from a command that
/// was killed.
pub(super) struct Turn {
    _lock: Option<File>,
    /// Whether another evaluation finished first, which can have been the same one.
    pub(super) waited: bool,
}

/// Wait for a turn to evaluate a flake, but not for longer than [LIMIT]. One can always run.
pub(super) fn take() -> Turn {
    let dir = dirs::STATE.join("nix-turns");
    take_in(&dir, limit(), available_memory).unwrap_or_else(|err| {
        // Such as a file system without locks. The flake is still wanted.
        debug!(
            "not limiting flake evaluations with {}: {err}",
            dir.display()
        );
        Turn {
            _lock: None,
            waited: false,
        }
    })
}

/// [LIMIT]. Debug builds only: an end-to-end test can shorten it.
fn limit() -> Duration {
    #[cfg(debug_assertions)]
    if let Ok(seconds) = std::env::var("MISE_NIX_TEST_TURN_LIMIT") {
        return Duration::from_secs(seconds.parse().expect("a number of seconds"));
    }
    LIMIT
}

fn take_in(dir: &Path, limit: Duration, available: impl Fn() -> Option<u64>) -> io::Result<Turn> {
    fs::create_dir_all(dir)?;
    let started = Instant::now();
    let (mut waited, mut said) = (false, false);
    loop {
        let lock = try_take(dir, &available)?;
        if lock.is_some() || started.elapsed() >= limit {
            return Ok(Turn {
                _lock: lock,
                waited,
            });
        }
        waited = true;
        if !said && started.elapsed() > Duration::from_secs(2) {
            info!("waiting up to a minute for other mise commands that evaluate a flake");
            said = true;
        }
        sleep(Duration::from_millis(200));
    }
}

fn try_take(dir: &Path, available: impl Fn() -> Option<u64>) -> io::Result<Option<File>> {
    let lock = |name: &str| {
        let file = open_lock(&dir.join(name))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => Err(err),
        }
    };
    // So that nobody counts a turn that another command only tries.
    let Some(_gate) = lock("gate")? else {
        return Ok(None);
    };
    let (mut free, mut running) = (None, 0);
    for n in 0..MOST {
        match lock(&n.to_string())? {
            Some(turn) => free = free.or(Some(turn)),
            None => running += 1,
        }
    }
    // Those that just started have not used their share yet, so count every one again.
    let fits = |running: u64| available().is_some_and(|free| free / MEMORY > running);
    Ok(free.filter(|_| running == 0 || fits(running)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_limits_turns_but_one_can_always_run() {
        let tmp = tempfile::tempdir().unwrap();
        let count = |free| {
            let turns = std::iter::from_fn(|| try_take(tmp.path(), || free).unwrap());
            turns.collect::<Vec<_>>().len()
        };
        assert_eq!(count(None), 1);
        assert_eq!(count(Some(0)), 1);
        assert_eq!(count(Some(2 * MEMORY - 1)), 1);
        assert_eq!(count(Some(3 * MEMORY)), 3);
        assert_eq!(count(Some(u64::MAX)), MOST);
    }

    #[test]
    fn a_turn_comes_when_another_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let first = take_in(tmp.path(), LIMIT, || None).unwrap();
        assert!(!first.waited);
        // Asked only while another turn is taken.
        let (saw_first, seen) = std::sync::mpsc::channel();
        let available = move || {
            let _ = saw_first.send(());
            None
        };
        std::thread::scope(|scope| {
            let second = scope.spawn(|| take_in(tmp.path(), LIMIT, available).unwrap());
            seen.recv().unwrap();
            drop(first);
            assert!(second.join().unwrap().waited);
        });
    }

    #[test]
    fn nothing_waits_for_longer_than_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        // One that evaluates, or one that was stopped while it looked for a turn.
        for name in ["0", "gate"] {
            let held = open_lock(&tmp.path().join(name)).unwrap();
            held.lock().unwrap();
            let started = Instant::now();
            let turn = take_in(tmp.path(), Duration::from_millis(100), || None).unwrap();
            assert!(turn.waited && turn._lock.is_none(), "{name}");
            assert!(started.elapsed() >= Duration::from_millis(100), "{name}");
        }
    }
}
