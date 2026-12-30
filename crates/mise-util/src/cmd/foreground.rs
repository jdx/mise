//! Wait for a foreground command or a sandbox supervisor without losing
//! the first interrupt to a concurrent process sweep.
use super::{
    RUNNING_PIDS, RunningPid, RunningPidGuard, has_stopping_descendants, kill_recorded_descendants,
    register_pid, remember_descendants, sigint_reached_own_pgrp, signal_process_tree,
    wait_for_descendants_blocking,
};
use std::process::ExitStatus;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
mod darwin;
#[cfg(target_os = "macos")]
pub use darwin::ForegroundWatch;

// Called under RUNNING_PIDS by whichever path claims the foreground
// interrupt first. Keep the terminal group intact, even with piped stdin.
pub(super) fn interrupt_foreground(pid: u32, already_delivered: bool) {
    use nix::sys::signal::{SIGINT, kill};
    use nix::unistd::{Pid, getpgid, getpgrp};

    let child = Pid::from_raw(pid as i32);
    if getpgid(Some(child)) != Ok(getpgrp()) {
        signal_process_tree(pid, SIGINT);
        return;
    }
    let forward = !already_delivered;
    if remember_descendants(pid, forward.then_some(SIGINT)) && forward {
        let _ = kill(child, SIGINT);
    }
}

#[cfg(target_os = "linux")]
struct Reporter<'a> {
    poll: &'a mut dyn FnMut() -> std::io::Result<Option<ExitStatus>>,
    escalate: fn(u32, Instant),
}

impl RunningPidGuard {
    /// Wait for a foreground child that inherits our terminal and process group.
    /// Return the original interrupt deadline so orphaned workers share
    /// the grace period even if the leader exited before the first scan.
    pub fn wait_foreground(
        child: &mut std::process::Child,
        grace: Duration,
    ) -> std::io::Result<(ExitStatus, Option<Instant>)> {
        Self::wait_registered(
            child,
            grace,
            #[cfg(target_os = "linux")]
            None,
            None,
            #[cfg(target_os = "macos")]
            None,
        )
    }

    /// Wait for a supervisor whose payload lives in a different session.
    /// Retry delivery during startup until the callback confirms delivery.
    /// Killing the supervisor after the grace period must stop its payload.
    /// A delivery late in `grace` still leaves the payload `cleanup` to exit.
    pub fn wait_supervised(
        child: &mut std::process::Child,
        (grace, cleanup): (Duration, Duration),
        mut interrupt: impl FnMut(u32) -> bool,
    ) -> std::io::Result<ExitStatus> {
        Self::wait_registered(
            child,
            grace,
            #[cfg(target_os = "linux")]
            None,
            Some((cleanup, &mut interrupt)),
            #[cfg(target_os = "macos")]
            None,
        )
        .map(|(status, _)| status)
    }

    /// The direct child is a dedicated subreaper. Return the status of
    /// its foreground program while it continues waiting for orphans.
    /// Keep polling through the normal cleanup window. On cancellation
    /// poll until the monitor confirms exit, escalating only its workers.
    #[cfg(target_os = "linux")]
    pub fn wait_reported(
        child: &mut std::process::Child,
        grace: Duration,
        mut poll: impl FnMut() -> std::io::Result<Option<ExitStatus>>,
        escalate: fn(u32, Instant),
    ) -> std::io::Result<(ExitStatus, Option<Instant>)> {
        Self::wait_registered(
            child,
            grace,
            Some(Reporter {
                poll: &mut poll,
                escalate,
            }),
            None,
        )
    }

    fn wait_registered(
        child: &mut std::process::Child,
        grace: Duration,
        #[cfg(target_os = "linux")] mut report: Option<Reporter<'_>>,
        mut interrupt: Option<(Duration, &mut dyn FnMut(u32) -> bool)>,
        #[cfg(target_os = "macos")] mut watch: Option<ForegroundWatch>,
    ) -> std::io::Result<(ExitStatus, Option<Instant>)> {
        use nix::sys::signal::SIGKILL;

        let pid = child.id();
        let policy = if interrupt.is_some() {
            RunningPid::Supervised
        } else {
            RunningPid::Foreground
        };
        let command = register_pid(pid, policy);
        let _guard = Self(Some(command));
        let mut interrupt_deadline = None;
        let mut deadline = None;
        let mut killed = false;
        #[cfg(target_os = "macos")]
        let mut terminated = false;
        let mut delay = Duration::from_millis(1);
        loop {
            // The child is not reaped, so the number is still its own.
            #[cfg(target_os = "macos")]
            if !terminated
                && let Some(watch) = watch.as_mut()
                && let Some(signal) = crate::wind_down::termination_signal()
                    .and_then(|signal| nix::sys::signal::Signal::try_from(signal).ok())
            {
                terminated = true;
                if !watch.group_got(signal) {
                    let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), signal);
                }
            }
            // Dispatch before reaping so the registry can still identify
            // descendants when a terminal interrupt races with leader exit.
            let status = {
                let mut pids = RUNNING_PIDS.lock().unwrap();
                if deadline.is_none() && crate::cancel::is_cancelled() {
                    let end = Instant::now() + grace;
                    if let Some(state @ RunningPid::Foreground) = pids.get_mut(&pid) {
                        *state = RunningPid::Interrupted;
                        #[cfg(target_os = "macos")]
                        let delivered = {
                            // Claim before unlocking. The app remains unreaped
                            // and the global sweep skips Interrupted entries.
                            drop(pids);
                            let observed = watch.as_mut().and_then(|w| w.group_interrupted(end));
                            pids = RUNNING_PIDS.lock().unwrap();
                            observed.unwrap_or_else(|| sigint_reached_own_pgrp(false))
                        };
                        #[cfg(not(target_os = "macos"))]
                        let delivered = sigint_reached_own_pgrp(false);
                        interrupt_foreground(pid, delivered);
                    }
                    interrupt_deadline = Some(end);
                    deadline = Some(end);
                }
                #[cfg(target_os = "linux")]
                let status = match &mut report {
                    Some(reporter) => (reporter.poll)()?,
                    None => child.try_wait()?,
                };
                #[cfg(not(target_os = "linux"))]
                let status = child.try_wait()?;
                if status.is_some() {
                    pids.remove(&pid);
                }
                status
            };
            if let Some(status) = status {
                // A reporting child confirms its entire subtree itself.
                #[cfg(target_os = "linux")]
                if report.is_some() {
                    return Ok((status, interrupt_deadline));
                }
                if policy == RunningPid::Foreground
                    && let Some(end) = deadline
                {
                    wait_for_descendants_blocking(command, end);
                    if !killed && has_stopping_descendants(command) {
                        kill_recorded_descendants(command);
                        wait_for_descendants_blocking(
                            command,
                            Instant::now() + Duration::from_millis(150),
                        );
                    }
                    if has_stopping_descendants(command) {
                        return Err(std::io::ErrorKind::TimedOut.into());
                    }
                }
                return Ok((status, interrupt_deadline));
            }
            if let Some(end) = deadline {
                if Instant::now() >= end {
                    if killed {
                        return Err(std::io::ErrorKind::TimedOut.into());
                    }
                    // The reporting monitor must survive escalation to
                    // reap descendants and confirm their exit.
                    #[cfg(target_os = "linux")]
                    if report.is_none() {
                        signal_process_tree(pid, SIGKILL);
                    }
                    #[cfg(not(target_os = "linux"))]
                    signal_process_tree(pid, SIGKILL);
                    killed = true;
                    deadline = Some(Instant::now() + Duration::from_millis(150));
                } else if !killed
                    && let Some((cleanup, send)) = interrupt.as_mut()
                    && send(pid)
                {
                    // Keep the original grace for prompt delivery, but even
                    // at its end allow the payload `cleanup` to exit.
                    deadline = Some(end.max(Instant::now() + *cleanup));
                    interrupt = None;
                }
            }
            // Each killed parent can leave more direct children with the
            // subreaper. Recheck outside the registry lock within one bound.
            #[cfg(target_os = "linux")]
            if killed && let (Some(reporter), Some(end)) = (&report, deadline) {
                (reporter.escalate)(pid, end);
            }
            thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_millis(10));
        }
    }
}
