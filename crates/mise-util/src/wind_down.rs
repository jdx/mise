//! Work that has to end in order when a signal ends mise, such as a sandboxed build
//! whose processes must be gone before what it used can be cleaned up.
//!
//! While a [`Guard`] lives, the first Ctrl-C, SIGTERM or SIGHUP only sets
//! [`requested`]. The one who made the guard then ends its work and drops it, and mise
//! exits as it always does for that signal. It waits for no longer than [`LIMIT`], and a
//! second signal ends it at once. A Ctrl-C that only stops what a command runs, as the first
//! one in `mise run`, doesn't count for that.
//!
//! After SIGTERM or SIGHUP it waits longer for a program that the user started, see
//! [`program`]: the program gets the signal too, and only the user knows how long it needs.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicUsize, Ordering};
use std::time::Duration;

/// How long an interrupted mise waits for the guards.
pub const LIMIT: Duration = Duration::from_secs(10);

static GUARDS: AtomicUsize = AtomicUsize::new(0);
/// The guards that [`program`] made.
static PROGRAMS: AtomicUsize = AtomicUsize::new(0);
/// The guards that [`replacement`] made.
static REPLACEMENTS: AtomicUsize = AtomicUsize::new(0);
/// The guards that [`installation`] made.
static INSTALLATIONS: AtomicUsize = AtomicUsize::new(0);
static INTERRUPTED: AtomicBool = AtomicBool::new(false);
/// mise exits once the guards are gone, and [`leave`] was called for that.
static ENDING: AtomicBool = AtomicBool::new(false);
static LEFT: AtomicBool = AtomicBool::new(false);
/// The SIGTERM or SIGHUP that arrived while a guard lived, or 0.
static TERMINATION: AtomicI32 = AtomicI32::new(0);
/// When it arrived, in milliseconds of the monotonic clock.
static TERMINATED_AT: AtomicI64 = AtomicI64::new(0);

#[must_use]
pub struct Guard {
    /// Counts the guards of this kind, if it is a special one.
    kind: Option<&'static AtomicUsize>,
}

/// Work that must end in order starts now.
pub fn guard() -> Guard {
    start(None)
}

/// The replacement of something that the user has starts now, and an interrupt has to put that
/// back. mise waits for this without a limit, as exiting earlier would lose it.
pub fn replacement() -> Guard {
    start(Some(&REPLACEMENTS))
}

/// Something new is installed now, and an interrupt has to remove what there is of it.
pub fn installation() -> Guard {
    start(Some(&INSTALLATIONS))
}

/// A program of the user starts now. Whoever makes this passes SIGTERM and SIGHUP on to it.
pub fn program() -> Guard {
    start(Some(&PROGRAMS))
}

fn start(kind: Option<&'static AtomicUsize>) -> Guard {
    if let Some(kind) = kind {
        kind.fetch_add(1, Ordering::SeqCst);
    }
    GUARDS.fetch_add(1, Ordering::SeqCst);
    termination::watch();
    Guard { kind }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let interrupted = requested();
        if interrupted {
            INTERRUPTED.store(true, Ordering::SeqCst);
        }
        GUARDS.fetch_sub(1, Ordering::SeqCst);
        if let Some(kind) = self.kind {
            kind.fetch_sub(1, Ordering::SeqCst);
        }
        termination::unwatch();
        // The caller would now report that its work failed. Let `main` drop what would show
        // that first. If Ctrl-C only stops what a command runs, nothing exits, so go on soon.
        if interrupted {
            wait_for(&ENDING, Duration::from_millis(50));
            if ENDING.load(Ordering::SeqCst) {
                wait_for(&LEFT, Duration::from_secs(1));
            }
        }
    }
}

fn wait_for(flag: &AtomicBool, limit: Duration) {
    let started = std::time::Instant::now();
    while !flag.load(Ordering::SeqCst) && started.elapsed() < limit {
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// mise exits, and the command that was running is dropped. Guarded work may return.
pub fn leave() {
    LEFT.store(true, Ordering::SeqCst);
}

/// Whether some work still has to end in order.
pub fn active() -> bool {
    GUARDS.load(Ordering::SeqCst) != 0
}

/// Whether a signal asked mise to stop.
pub fn requested() -> bool {
    crate::cancel::is_cancelled() || termination_signal().is_some()
}

/// Whether mise exits once the guarded work has ended. Ctrl-C can also only stop what a
/// command runs, and then this stays false.
pub fn ending() -> bool {
    ENDING.load(Ordering::SeqCst)
}

/// Whether [`requested`] ended guarded work. What that work reports is then no failure.
pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

/// After an error of guarded work, or of other work while there is some: if a signal caused it
/// and also ends mise, this doesn't return, and mise exits meanwhile.
pub async fn wait_for_exit() {
    if !interrupted() && !(active() && requested()) {
        return;
    }
    // As when a guard is dropped: the one who waits for the signal can be a moment behind.
    let started = std::time::Instant::now();
    while !ending() && started.elapsed() < Duration::from_millis(50) {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    if ending() || termination_signal().is_some() {
        std::future::pending::<()>().await;
    }
}

/// Whether mise waits for a program that got the signal too.
fn awaits_program() -> bool {
    PROGRAMS.load(Ordering::SeqCst) != 0 && termination_signal().is_some()
}

/// Whether nothing but new installations still has to end in order.
pub fn only_installations() -> bool {
    GUARDS.load(Ordering::SeqCst) == INSTALLATIONS.load(Ordering::SeqCst)
}

/// Before mise exits, wait until no guard is left, up to [`LIMIT`]. Returns whether that is so.
pub async fn finished() -> bool {
    finished_within(LIMIT).await
}

async fn finished_within(limit: Duration) -> bool {
    ENDING.store(true, Ordering::SeqCst);
    let started = std::time::Instant::now();
    let mut told = false;
    while active() {
        let elapsed = started.elapsed();
        if awaits_program() {
            if !told && elapsed >= Duration::from_secs(1) {
                told = true;
                info!(
                    "waiting for the program to end. Send the signal again to exit without waiting for it"
                );
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        }
        let replaces = REPLACEMENTS.load(Ordering::SeqCst) != 0;
        if elapsed >= limit && !replaces {
            return false;
        }
        if !told && elapsed >= Duration::from_millis(500) {
            told = true;
            let work = if replaces {
                "putting the installed version back"
            } else if only_installations() {
                "removing the unfinished installation"
            } else {
                "stopping a build"
            };
            info!("{work}. Interrupt mise again to exit without waiting for it");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    true
}

/// The SIGTERM or SIGHUP that asked mise to stop.
pub fn termination_signal() -> Option<i32> {
    Some(TERMINATION.load(Ordering::SeqCst)).filter(|signal| *signal != 0)
}

/// End mise with the signal that [`termination_signal`] returns, if any, so that its
/// parent sees the same status as without a [`Guard`].
pub fn exit_if_terminated() {
    if let Some(signal) = termination_signal() {
        // The first process of a container can't end itself with a signal.
        if std::process::id() == 1 {
            // SAFETY: ends the process at once, as the signal does elsewhere.
            unsafe { nix::libc::_exit(128 + signal) };
        }
        let _ = signal_hook::low_level::emulate_default_handler(signal);
    }
}

mod termination {
    use super::{ENDING, Ordering, TERMINATED_AT, TERMINATION};
    use nix::libc;
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::sync::Notify;

    const SIGNALS: [i32; 2] = [libc::SIGTERM, libc::SIGHUP];

    /// A guard was made, so that a mise without one never polls.
    static STARTED: Notify = Notify::const_new();

    /// How many guards there are, and which of [`SIGNALS`] this module handles for them.
    static WATCHED: Mutex<(usize, [bool; 2])> = Mutex::new((0, [false; 2]));

    /// A closed terminal sends SIGHUP up to three times: from the kernel, from the shell and
    /// when the shell ends. A service manager can send one right after SIGTERM.
    const ONE_HANGUP: i64 = 1000;

    /// The parts of a time have 32 bits on some platforms.
    fn wide(part: impl Into<i64>) -> i64 {
        part.into()
    }

    fn now() -> i64 {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: async-signal-safe, and `now` is writable.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
        wide(now.tv_sec) * 1000 + wide(now.tv_nsec) / 1_000_000
    }

    /// Only makes calls that are safe in a signal handler.
    extern "C" fn note(signal: libc::c_int) {
        // The time first, as another thread can get the next signal meanwhile.
        let _ = TERMINATED_AT.compare_exchange(0, now(), Ordering::SeqCst, Ordering::SeqCst);
        // Before the signal is stored, as `finished` can set it for this very signal after that.
        let ending = ENDING.load(Ordering::SeqCst);
        let first = TERMINATION.compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst);
        let second = match first {
            // Ctrl-C ends mise already.
            Ok(_) => ending,
            Err(_) => {
                signal != libc::SIGHUP || now() - TERMINATED_AT.load(Ordering::SeqCst) >= ONE_HANGUP
            }
        };
        if second {
            // It is blocked until this returns, and then ends mise.
            // SAFETY: all calls are async-signal-safe.
            unsafe {
                // The signal would do nothing there, see `exit_if_terminated`.
                if libc::getpid() == 1 {
                    libc::_exit(128 + signal);
                }
                libc::signal(signal, libc::SIG_DFL);
                libc::raise(signal);
            }
        }
    }

    fn handler(signal: i32) -> Option<libc::sighandler_t> {
        // SAFETY: only reads the disposition into a zeroed struct of this frame.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            (libc::sigaction(signal, std::ptr::null(), &mut action) == 0)
                .then_some(action.sa_sigaction)
        }
    }

    /// Replace the default action, which ends mise where it stands. A signal that is
    /// ignored (`nohup`) or that something else in mise handles is left alone.
    pub(super) fn watch() {
        let mut watched = WATCHED.lock().unwrap_or_else(|err| err.into_inner());
        watched.0 += 1;
        if watched.0 > 1 {
            return;
        }
        STARTED.notify_one();
        for (signal, ours) in SIGNALS.into_iter().zip(&mut watched.1) {
            if handler(signal) != Some(libc::SIG_DFL) {
                continue;
            }
            // SAFETY: `note` is async-signal-safe.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = note as *const () as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART;
                *ours = libc::sigaction(signal, &action, std::ptr::null_mut()) == 0;
            }
        }
    }

    /// Give the signals their default action back with the last guard.
    pub(super) fn unwatch() {
        let mut watched = WATCHED.lock().unwrap_or_else(|err| err.into_inner());
        watched.0 -= 1;
        if watched.0 > 0 {
            return;
        }
        for (signal, ours) in SIGNALS.into_iter().zip(&mut watched.1) {
            if std::mem::take(ours)
                && handler(signal) == Some(note as *const () as libc::sighandler_t)
            {
                // SAFETY: no handler of anyone else is replaced.
                unsafe { libc::signal(signal, libc::SIG_DFL) };
            }
        }
    }

    pub(super) async fn received() {
        loop {
            // First, as a future that was dropped can have used up the notification of a guard
            // that still lives.
            while super::active() {
                if super::termination_signal().is_some() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if super::termination_signal().is_some() {
                return;
            }
            // Also returns at once if a guard was made since.
            STARTED.notified().await;
        }
    }
}

/// Resolves when SIGTERM or SIGHUP has arrived while a [`Guard`] lived.
pub async fn terminated() {
    termination::received().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::libc;

    fn default_action(signal: i32) -> bool {
        // SAFETY: only reads the disposition.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, std::ptr::null(), &mut action);
            action.sa_sigaction == libc::SIG_DFL
        }
    }

    /// Run this test in a process of its own, as the state is that of the process. Returns how
    /// that ended, or `None` in that process.
    fn alone(name: &str) -> Option<std::process::Output> {
        const TASK: &str = "MISE_TEST_WIND_DOWN";
        if std::env::var_os(TASK).is_some() {
            return None;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name, "--test-threads=1"])
            .env(TASK, "1")
            .output();
        Some(output.unwrap())
    }

    fn block_on<T>(future: impl Future<Output = T>) -> T {
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        runtime.enable_all().build().unwrap().block_on(future)
    }

    /// As in `mise run`, where the first Ctrl-C drops the future and the next one is made.
    #[test]
    fn a_termination_is_noticed_after_a_dropped_wait() {
        if let Some(output) = alone("a_termination_is_noticed_after_a_dropped_wait") {
            assert!(output.status.success(), "{output:?}");
            return;
        }
        let work = guard();
        block_on(async {
            let short = Duration::from_millis(20);
            assert!(tokio::time::timeout(short, terminated()).await.is_err());
            // SAFETY: the guard has installed a handler.
            unsafe { libc::raise(libc::SIGTERM) };
            let long = Duration::from_secs(10);
            tokio::time::timeout(long, terminated()).await.unwrap();
            // Also if the work has ended by then.
            drop(work);
            tokio::time::timeout(long, terminated()).await.unwrap();
        });
    }

    /// Only a Ctrl-C that ends mise is the first signal.
    #[test]
    fn a_termination_after_an_ending_interrupt_ends_mise_at_once() {
        use std::os::unix::process::ExitStatusExt;
        let name = "a_termination_after_an_ending_interrupt_ends_mise_at_once";
        if let Some(output) = alone(name) {
            assert_eq!(output.status.signal(), Some(libc::SIGTERM), "{output:?}");
            return;
        }
        let _work = guard();
        crate::cancel::mark();
        // SAFETY: the guard has installed a handler.
        unsafe { libc::raise(libc::SIGTERM) };
        assert_eq!(termination_signal(), Some(libc::SIGTERM));
        TERMINATION.store(0, Ordering::SeqCst);
        block_on(async {
            let short = Duration::from_millis(20);
            assert!(tokio::time::timeout(short, finished()).await.is_err());
        });
        // SAFETY: as above.
        unsafe { libc::raise(libc::SIGTERM) };
    }

    /// The end of the guarded work waits for mise to exit, and mise must not wait for that.
    #[test]
    fn mise_exits_while_the_guarded_work_waits() {
        if let Some(output) = alone("mise_exits_while_the_guarded_work_waits") {
            assert!(output.status.success(), "{output:?}");
            return;
        }
        let work = guard();
        let work = std::thread::spawn(move || {
            wait_for(&ENDING, LIMIT);
            crate::cancel::mark();
            drop(work);
            // Not so if it gave up waiting.
            LEFT.load(Ordering::SeqCst)
        });
        assert!(block_on(finished()));
        leave();
        assert!(work.join().unwrap());
    }

    #[test]
    fn only_a_replacement_is_waited_for_without_a_limit() {
        if let Some(output) = alone("only_a_replacement_is_waited_for_without_a_limit") {
            assert!(output.status.success(), "{output:?}");
            return;
        }
        let limit = Duration::from_millis(50);
        let build = guard();
        assert!(!block_on(finished_within(limit)));
        drop(build);
        let work = replacement();
        let started = std::time::Instant::now();
        let work = std::thread::spawn(move || {
            std::thread::sleep(limit * 4);
            drop(work);
        });
        assert!(block_on(finished_within(limit)));
        assert!(started.elapsed() >= limit * 4);
        work.join().unwrap();
        let install = installation();
        assert!(only_installations() && !block_on(finished_within(limit)));
        let build = guard();
        assert!(!only_installations());
        drop((build, install));
    }

    // One test, as the state is that of the process.
    #[test]
    fn guards_hold_a_termination_until_the_last_one_ends() {
        if !default_action(libc::SIGTERM) {
            return;
        }
        let first = guard();
        let second = guard();
        assert!(active() && !default_action(libc::SIGTERM));
        drop(first);
        assert!(active() && !default_action(libc::SIGTERM));
        assert!(termination_signal().is_none() && !interrupted());
        // SAFETY: the handler above is installed.
        unsafe { libc::raise(libc::SIGTERM) };
        assert_eq!(termination_signal(), Some(libc::SIGTERM));
        assert!(requested() && !ending());
        // One right after it isn't a second request.
        // SAFETY: as above.
        unsafe { libc::raise(libc::SIGHUP) };
        assert_eq!(termination_signal(), Some(libc::SIGTERM));
        assert!(!awaits_program());
        let started = program();
        assert!(awaits_program());
        drop(started);
        assert!(!awaits_program());
        drop(second);
        assert!(!active() && interrupted() && default_action(libc::SIGTERM));
        TERMINATION.store(0, Ordering::SeqCst);
        TERMINATED_AT.store(0, Ordering::SeqCst);
        INTERRUPTED.store(false, Ordering::SeqCst);
    }
}
