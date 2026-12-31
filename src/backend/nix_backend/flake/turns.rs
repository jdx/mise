//! How many flakes the user's mise commands evaluate at once. One evaluation can use much
//! memory, and tasks or terminals can start any number of commands.
use super::super::{admission::available_memory, roots::slots::open_lock};
use crate::dirs;
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::Path;
use std::thread::{available_parallelism, sleep};
use std::time::{Duration, Instant};

/// What to have free for each evaluation. Expressions made to use much memory reached 5.8 GiB
/// before they were over the limits of [jdix_nix_build::ClosureProfile::Nixpkgs].
const MEMORY: u64 = 6 << 30;
/// Each one is a file that every evaluation looks at.
const MOST: usize = 32;

/// The right to evaluate one flake, until dropped. The system takes it back from a command that
/// was killed.
pub(super) struct Turn {
    _lock: Option<File>,
    /// Whether another evaluation finished first, which can have been the same one.
    pub(super) waited: bool,
}

/// Wait for a turn to evaluate a flake. One can always run. Don't hold it while waiting for
/// something that needs one, such as another mise.
pub(super) fn take() -> Turn {
    let dir = dirs::STATE.join("nix-turns");
    let most = available_parallelism().map_or(1, usize::from).min(MOST);
    take_in(&dir, most, available_memory).unwrap_or_else(|err| {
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

fn take_in(dir: &Path, most: usize, available: impl Fn() -> Option<u64>) -> io::Result<Turn> {
    fs::create_dir_all(dir)?;
    let started = Instant::now();
    let (mut waited, mut said) = (false, false);
    loop {
        if let Some(lock) = try_take(dir, most, &available)? {
            return Ok(Turn {
                _lock: Some(lock),
                waited,
            });
        }
        waited = true;
        if !said && started.elapsed() > Duration::from_secs(2) {
            info!("waiting for other mise commands that evaluate a flake");
            said = true;
        }
        sleep(Duration::from_millis(200));
    }
}

fn try_take(
    dir: &Path,
    most: usize,
    available: impl Fn() -> Option<u64>,
) -> io::Result<Option<File>> {
    // So that nobody counts a turn that another command only tries.
    let gate = open_lock(&dir.join("gate"))?;
    gate.lock()?;
    let (mut free, mut running) = (None, 0);
    for n in 0..most {
        let turn = open_lock(&dir.join(n.to_string()))?;
        match turn.try_lock() {
            Ok(()) if free.is_none() => free = Some(turn),
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => running += 1,
            Err(TryLockError::Error(err)) => return Err(err),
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
    fn memory_and_processors_limit_turns_but_one_can_always_run() {
        let tmp = tempfile::tempdir().unwrap();
        let count = |most, free| {
            let turns = std::iter::from_fn(|| try_take(tmp.path(), most, || free).unwrap());
            turns.collect::<Vec<_>>().len()
        };
        assert_eq!(count(8, None), 1);
        assert_eq!(count(8, Some(0)), 1);
        assert_eq!(count(8, Some(2 * MEMORY - 1)), 1);
        assert_eq!(count(8, Some(3 * MEMORY)), 3);
        assert_eq!(count(2, Some(u64::MAX)), 2);
    }

    #[test]
    fn a_turn_comes_when_another_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let take = || take_in(tmp.path(), 8, || None).unwrap();
        let first = take();
        assert!(!first.waited);
        std::thread::scope(|scope| {
            let second = scope.spawn(take);
            sleep(Duration::from_millis(50));
            assert!(!second.is_finished());
            drop(first);
            assert!(second.join().unwrap().waited);
        });
    }
}
