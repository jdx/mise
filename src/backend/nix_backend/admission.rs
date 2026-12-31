//! How many nixpkgs evaluations may run at once. Each one has its own heap,
//! so memory limits them as well as processors.
#[cfg(target_os = "linux")]
mod cgroup;
mod memory;

use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread::available_parallelism;

/// Memory to have free for each evaluation. A typical tool needs a fraction
/// of it, but a package with a large closure needs more.
const MEMORY: u64 = 1 << 30;

struct Gate {
    running: Mutex<usize>,
    finished: Condvar,
}

/// Bytes this process can still use without swapping, or `None` if the system doesn't say. A
/// container can hide whether it has a limit. This is what the system has then.
pub(crate) fn available_memory() -> Option<u64> {
    memory::available().or_else(memory::system)
}

/// The right to run one evaluation, until dropped.
pub(crate) struct Permit<'a>(&'a Gate);

/// Wait for a turn to evaluate nixpkgs. One evaluation can always run. Do not
/// hold a permit while waiting for another, or for work that needs one.
pub(crate) fn admit() -> Permit<'static> {
    static GATE: Gate = Gate::new();
    let processors = available_parallelism().map_or(1, usize::from);
    GATE.enter(processors, memory::available)
}

impl Gate {
    const fn new() -> Self {
        Self {
            running: Mutex::new(0),
            finished: Condvar::new(),
        }
    }

    fn running(&self) -> MutexGuard<'_, usize> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn enter(&self, processors: usize, available: impl Fn() -> Option<u64>) -> Permit<'_> {
        let mut running = self.running();
        // Evaluations that just started have not used their share yet, so
        // count every running one again. Unknown memory means one at a time.
        while *running > 0
            && (*running >= processors
                || available().is_none_or(|free| free / MEMORY <= *running as u64))
        {
            running = self
                .finished
                .wait(running)
                .unwrap_or_else(|e| e.into_inner());
        }
        *running += 1;
        Permit(self)
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        *self.0.running() -= 1;
        // More than one waiter may fit now that memory is free again.
        self.0.finished.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The most evaluations that ran at once out of eight.
    fn peak(processors: usize, available: Option<u64>) -> usize {
        let gate = Gate::new();
        let (running, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let _permit = gate.enter(processors, || available);
                    peak.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    running.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        assert_eq!(*gate.running(), 0);
        peak.into_inner()
    }

    #[test]
    fn processors_and_memory_limit_evaluations_but_one_always_runs() {
        assert_eq!(peak(1, Some(u64::MAX)), 1);
        assert!(peak(3, Some(u64::MAX)) <= 3);
        assert!(peak(8, Some(2 * MEMORY)) <= 2);
        for scarce in [None, Some(0), Some(2 * MEMORY - 1)] {
            assert_eq!(peak(8, scarce), 1);
        }
    }

    #[test]
    fn evaluations_run_together_when_there_is_room() {
        let gate = Gate::new();
        let together = Barrier::new(3);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    let _permit = gate.enter(3, || Some(3 * MEMORY));
                    together.wait();
                });
            }
        });
    }
}
