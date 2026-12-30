//! Darwin reports the same siginfo for a terminal Ctrl-C, killpg and kill.
//! Observe delivery to a second process that shares the foreground group.
//! Watching the app itself via NOTE_SIGNAL cannot identify the signal.

use super::RunningPidGuard;
use nix::sys::signal::{SIGINT, SigSet, Signal};
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// Start before spawning the app, so even a signal before registration is
/// observable. Only foreground flake apps pay for this extra process.
pub struct ForegroundWatch(Option<Child>);

impl ForegroundWatch {
    pub fn arm() -> Self {
        // exec resets mise's caught SIGINT to its default disposition, but
        // inherits the thread's mask. Fall back if delivery is unreliable.
        if !SigSet::thread_get_mask().is_ok_and(|mask| !mask.contains(SIGINT)) {
            return Self(None);
        }
        Self(
            Command::new("/bin/cat")
                .env_clear()
                .current_dir("/")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok(),
        )
    }

    /// Keep the observer alive until the foreground waiter has decided
    /// whether to forward the first interrupt.
    pub fn wait(
        self,
        child: &mut Child,
        grace: Duration,
    ) -> io::Result<(ExitStatus, Option<Instant>)> {
        RunningPidGuard::wait_registered(child, grace, None, Some(self))
    }

    /// Whether `signal`, which ends the observer, reached the whole group and so the app.
    pub(super) fn group_got(&mut self, signal: Signal) -> bool {
        let Some(child) = self.0.as_mut() else {
            // Better twice than never.
            return false;
        };
        let end = Instant::now() + Duration::from_millis(30);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.signal() == Some(signal as i32),
                Ok(None) if Instant::now() < end => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                _ => return false,
            }
        }
    }

    pub(super) fn group_interrupted(&mut self, deadline: Instant) -> Option<bool> {
        let child = self.0.as_mut()?;
        // A group interrupt may wake mise first. Charge this short wait
        // to the existing grace period, never the PID registry lock.
        let end = deadline.min(Instant::now() + Duration::from_millis(30));
        loop {
            if let Some(status) = child.try_wait().ok()? {
                return (status.signal() == Some(SIGINT as i32)).then_some(true);
            }
            if Instant::now() >= end {
                return Some(false);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Drop for ForegroundWatch {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            // EOF also handles abrupt parent exit. A stopped observer
            // cannot read EOF, so never block on that alone.
            drop(child.stdin.take());
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests;
