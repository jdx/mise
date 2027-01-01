//! Keeps children that mise starts with `fork` from being killed by macOS.
//!
//! libnotify sets itself up on first use, which a DNS lookup or `getpwuid` causes. Its fork
//! handler needs that setup too, so a child that is forked while another thread is in the middle
//! of it waits for a thread that it doesn't have, and macOS kills it before it can become the
//! command (<https://github.com/jdx/mise/issues/18074>). Of the libraries in libSystem, only this
//! one doesn't finish its setup in the parent before the fork.
//!
//! Rust starts a command with `fork` when it has a `pre_exec` hook, or when its `PATH` is changed
//! and its program is a bare name.

unsafe extern "C" {
    /// From `notify.h`.
    fn notify_is_valid_token(token: std::ffi::c_int) -> bool;
}

/// Sets libnotify up. Call it while the process has one thread.
///
/// This takes less than a microsecond, since asking about a token doesn't contact `notifyd`.
pub fn set_up_libnotify() {
    // SAFETY: any number may be passed, and the answer doesn't matter.
    unsafe { notify_is_valid_token(0) };
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    /// Set to the delay in microseconds in the processes that the test starts.
    const DELAY: &str = "__MISE_TEST_FORK_DELAY";

    /// Forks while another thread uses libnotify for the first time. That can happen once per
    /// process, so each try is a process of its own: this test again, with [DELAY] set. Without
    /// the call to `set_up_libnotify`, most tries fail.
    #[test]
    fn a_child_survives_the_first_use_of_libnotify() {
        if let Some(delay) = std::env::var(DELAY).ok().and_then(|us| us.parse().ok()) {
            return fork_during_first_use(Duration::from_micros(delay));
        }
        let this_test = std::env::current_exe().unwrap();
        for delay in (0..50).step_by(2) {
            let output = Command::new(&this_test)
                .args(["--exact", "--nocapture"])
                .arg("macos_fork::tests::a_child_survives_the_first_use_of_libnotify")
                .env(DELAY, delay.to_string())
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(stdout.contains("1 passed"), "{delay} µs: {output:?}");
        }
    }

    fn fork_during_first_use(delay: Duration) {
        static READY: AtomicBool = AtomicBool::new(false);
        static GO: AtomicBool = AtomicBool::new(false);
        super::set_up_libnotify();
        let user = std::thread::spawn(move || {
            READY.store(true, Ordering::SeqCst);
            while !GO.load(Ordering::SeqCst) {
                std::hint::spin_loop();
            }
            let start = Instant::now();
            while start.elapsed() < delay {
                std::hint::spin_loop();
            }
            super::set_up_libnotify();
        });
        while !READY.load(Ordering::SeqCst) {
            std::hint::spin_loop();
        }
        let mut command = Command::new("/usr/bin/true");
        // SAFETY: the hook does nothing. Having one makes Rust use `fork`.
        unsafe { command.pre_exec(|| Ok(())) };
        GO.store(true, Ordering::SeqCst);
        let status = command.status().unwrap();
        user.join().unwrap();
        assert_eq!(status.signal(), None, "the child was killed");
        assert!(status.success());
    }
}
