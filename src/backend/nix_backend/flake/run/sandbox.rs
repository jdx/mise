//! Bubblewrap runs the app in a new session. Interrupting its monitor
//! instead would kill the sandbox before the app can clean up.
use super::runtime::Lease;
use crate::cmd::RunningPidGuard;
use jdx_err::Result;
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use std::collections::HashSet;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

pub(super) fn run(lease: &Lease, spawn: impl FnOnce() -> Result<Child>) -> Result<ExitStatus> {
    // SIGTERM and SIGHUP go to the app. Ctrl-C does too, but `wait` sees to that.
    let program = super::runtime::interrupt::program(false)?;
    let result = wait(lease, spawn);
    drop(program);
    if mise_util::cancel::is_cancelled() {
        return Err(crate::request_exit(130));
    }
    result
}

fn wait(lease: &Lease, spawn: impl FnOnce() -> Result<Child>) -> Result<ExitStatus> {
    let running = lease.before_launch()?;
    if mise_util::cancel::is_cancelled() {
        running.finish()?;
        return Err(crate::request_exit(130));
    }
    let mut child = match spawn() {
        Ok(child) => child,
        Err(err) => {
            running.finish()?;
            return Err(err);
        }
    };
    // Keep the collection blocker on an uncertain wait, as for host apps.
    let mut delivery = Delivery::new();
    let mut shutdown = None;
    // Even at the end of the 500 ms startup window allow 200 ms to clean
    // up, then 150 ms to reap within the CLI's one second.
    let windows = (Duration::from_millis(500), Duration::from_millis(200));
    let status = RunningPidGuard::wait_supervised(&mut child, windows, |monitor| {
        // Include interrupt delivery, escalation and reaping in the CLI's
        // one second budget. Retries must not extend it.
        let start = shutdown.get_or_insert_with(Instant::now);
        interrupt(monitor, &mut delivery, *start + Duration::from_millis(450))
    })?;
    // Killing the monitor initiates namespace teardown but does not wait
    // for it. Keep the blocker on uncertainty without changing exit status.
    let pinned = delivery.pinned.take();
    drop(delivery);
    let confirmed = match (shutdown, pinned) {
        (Some(start), Some(pair)) => exited(&pair, start + Duration::from_millis(900)),
        _ if mise_util::wind_down::termination_signal().is_some() => {
            !super::runtime::program_left(status)
        }
        _ => status.signal() != Some(nix::libc::SIGKILL),
    };
    if confirmed {
        running.finish()?;
    } else {
        warn!("Could not confirm sandbox exit, keeping the running marker");
    }
    Ok(status)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Process {
    pid: u32,
    parent: u32,
    group: u32,
    session: u32,
    /// Clock ticks after boot. Distinguishes a reused PID.
    start: u64,
}

impl Process {
    fn read(pid: u32) -> Option<Self> {
        Self::try_read(pid).ok().flatten()
    }

    // An exited process reads as None. Any other failure, such as running
    // out of descriptors, must not look like an empty process table.
    fn try_read(pid: u32) -> std::io::Result<Option<Self>> {
        let stat = match std::fs::read(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(nix::libc::ESRCH) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        Ok(Self::parse(pid, &stat))
    }

    fn parse(pid: u32, stat: &[u8]) -> Option<Self> {
        // comm may contain arbitrary bytes, spaces and closing parentheses.
        let tail = &stat[stat.iter().rposition(|&c| c == b')')? + 1..];
        let mut fields = std::str::from_utf8(tail).ok()?.split_ascii_whitespace();
        fields.next()?; // state
        let parent = fields.next()?.parse().ok()?;
        let group = fields.next()?.parse().ok()?;
        let session = fields.next()?.parse().ok()?;
        // Skip tty_nr through itrealvalue to reach starttime.
        Some(Self {
            pid,
            parent,
            group,
            session,
            start: fields.nth(15)?.parse().ok()?,
        })
    }

    fn key(self) -> (u32, u64) {
        (self.pid, self.start)
    }

    // NSpid lists IDs from the procfs mount's namespace down to the
    // process's own. A worker can create a nested PID namespace with
    // another PID 2, so retain the depth as well as the innermost ID.
    fn namespace_pid(self) -> Option<(usize, u32)> {
        let status = std::fs::read(format!("/proc/{}/status", self.pid)).ok()?;
        let ids = status
            .split(|&b| b == b'\n')
            .find_map(|line| line.strip_prefix(b"NSpid:"))?;
        let (depth, pid) = std::str::from_utf8(ids)
            .ok()?
            .split_ascii_whitespace()
            .enumerate()
            .last()?;
        Some((depth, pid.parse().ok()?))
    }

    fn pin(self) -> Option<OwnedFd> {
        let fd = pidfd_open(Pid::from_raw(self.pid as i32)?, PidfdFlags::empty()).ok()?;
        (Self::read(self.pid)? == self).then_some(fd)
    }
}

struct Delivery {
    spare: Option<std::fs::File>,
    pinned: Option<[OwnedFd; 2]>,
    sent: Option<Sent>,
}

// The wrapper has its SIGINT. Its foreground commands may still need theirs.
struct Sent {
    init: Process,
    app: Process,
    /// Clock ticks after boot, read just before interrupting the wrapper.
    tick: u64,
    /// Members seen before the wrapper's interrupt, even within that tick.
    earlier: HashSet<(u32, u64)>,
    delivered: HashSet<(u32, u64)>,
}

impl Sent {
    fn member(&self, p: &Process) -> bool {
        p.session == self.init.pid
            && p.group == self.app.group
            && p.pid != self.init.pid
            && p.pid != self.app.pid
    }

    // A command running when the wrapper got SIGINT must get its own, as
    // from a terminal. Commands a trap starts afterwards keep running.
    fn due(&self, p: &Process) -> bool {
        self.member(p)
            && !self.delivered.contains(&p.key())
            && (p.start < self.tick || self.earlier.contains(&p.key()))
    }
}

impl Delivery {
    fn new() -> Self {
        Self {
            // With the app and init pinned, delivery holds one command
            // descriptor and rereads /proc. Reserve a slot before the wait.
            spare: std::fs::File::open("/dev/null").ok(),
            pinned: None,
            sent: None,
        }
    }

    // Rescan after the wrapper's interrupt, so a command it started after
    // the first scan is not missed. Pin one command at a time to stay within
    // a fixed descriptor limit. Retries only reach commands still due.
    fn reconcile(&mut self, deadline: Instant) -> bool {
        let Some(sent) = &mut self.sent else {
            return false;
        };
        let Some(table) = processes(deadline) else {
            return false;
        };
        let mut complete = true;
        for p in table {
            if Instant::now() >= deadline {
                return false;
            }
            if !sent.due(&p) {
                continue;
            }
            let delivered = p.pin().map(|fd| pidfd_send_signal(&fd, Signal::INT));
            match delivered {
                Some(Ok(()) | Err(rustix::io::Errno::SRCH)) => {
                    sent.delivered.insert(p.key());
                }
                // Gone or replaced since the scan: nothing left to signal.
                None if matches!(Process::try_read(p.pid), Ok(current) if current != Some(p)) => {}
                _ => complete = false,
            }
        }
        complete
    }
}

// Ticks since boot on the same clock as starttime in /proc/<pid>/stat.
fn boot_tick() -> Option<u64> {
    use nix::libc;
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: now is a valid, writable timespec.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) } != 0 {
        return None;
    }
    // SAFETY: sysconf has no memory-safety preconditions.
    let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
    let secs = u64::try_from(now.tv_sec).ok()?;
    let nanos = u64::try_from(now.tv_nsec).ok()?;
    Some(secs * hz + nanos * hz / 1_000_000_000)
}

// Read proc stat even on kernels built without CONFIG_PROC_CHILDREN.
// Bubblewrap's --new-session init is the only session leader directly below
// our unreaped monitor. The app and foreground commands share a private group.
fn interrupt(monitor: u32, delivery: &mut Delivery, deadline: Instant) -> bool {
    if delivery.sent.is_some() {
        // Never interrupt the wrapper twice on a partial send.
        return delivery.reconcile(deadline);
    }
    drop(delivery.spare.take());
    let Some(processes) = processes(deadline) else {
        return false;
    };
    let Some(init) = processes
        .iter()
        .find(|p| p.parent == monitor && p.session == p.pid)
    else {
        return false;
    };
    // The launcher starts the app as PID 2 under Bubblewrap's PID 1.
    // This identity survives a helper exiting and leaving another direct
    // child of init, even before we first observe the sandbox.
    let Some((depth, 1)) = init.namespace_pid() else {
        return false;
    };
    let Some(app) = processes
        .iter()
        .take_while(|_| Instant::now() < deadline)
        .find(|p| {
            p.parent == init.pid && p.session == init.pid && p.namespace_pid() == Some((depth, 2))
        })
    else {
        return false;
    };

    let Some(tick) = boot_tick() else {
        return false;
    };
    // Rescan after reading `tick` and before pinning `app`/`init` (which
    // consumes two of the three reserved descriptors) so commands started in
    // the same tick after the initial scan are in `earlier`, while commands
    // spawned by a cleanup trap afterwards remain excluded.
    let Some(snapshot) = self::processes(deadline) else {
        return false;
    };
    // Keep both pins to confirm exit. A shell may defer its trap until a
    // synchronous command exits, so its commands are signalled next.
    let Some(app_fd) = app.pin() else {
        return false;
    };
    let Some(init_fd) = init.pin() else {
        return false;
    };
    let mut sent = Sent {
        init: *init,
        app: *app,
        tick,
        earlier: HashSet::new(),
        delivered: HashSet::new(),
    };
    sent.earlier = snapshot
        .iter()
        .filter(|p| sent.member(p))
        .map(|p| p.key())
        .collect();
    // Revalidate the chain back to the unreaped monitor. Signal only
    // pinned processes, never a numeric group.
    if Process::read(app.pid).as_ref() != Some(app)
        || Process::read(init.pid).as_ref() != Some(init)
        || pidfd_send_signal(&app_fd, Signal::INT).is_err()
    {
        return false;
    }
    delivery.pinned = Some([init_fd, app_fd]);
    delivery.sent = Some(sent);
    delivery.reconcile(deadline)
}

// For an unsandboxed app the dedicated subreaper remains unreaped.
// Pin and revalidate only its direct children in our foreground group.
// Detached jobs are left alone even if they still need the prefix.
pub(super) fn kill_foreground_children(monitor: u32, deadline: Instant) {
    let group = nix::unistd::getpgrp().as_raw() as u32;
    let Some(table) = processes(deadline) else {
        return;
    };
    for process in table.into_iter().take_while(|_| Instant::now() < deadline) {
        if process.parent == monitor
            && process.group == group
            && let Some(fd) = process.pin()
        {
            let _ = pidfd_send_signal(fd, Signal::KILL);
        }
    }
}

fn processes(deadline: Instant) -> Option<Vec<Process>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir("/proc").ok()? {
        if Instant::now() >= deadline {
            return None;
        }
        if let Some(pid) = entry
            .ok()?
            .file_name()
            .to_str()
            .and_then(|s| s.parse().ok())
        {
            entries.extend(Process::try_read(pid).ok()?);
        }
    }
    Some(entries)
}

// Pidfds stay readable after exit. Stop polling completed descriptors to
// avoid spinning while the other process is still shutting down.
fn exited(pair: &[OwnedFd; 2], deadline: Instant) -> bool {
    use nix::libc;
    let mut fds = pair.each_ref().map(|fd| libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as i32;
        // SAFETY: both descriptors remain open and fds is a writable array.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        if ready < 0
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            && Instant::now() < deadline
        {
            continue;
        }
        if ready <= 0 {
            return false;
        }
        for fd in &mut fds {
            if fd.revents & libc::POLLIN != 0 {
                fd.fd = -1;
            } else if fd.revents != 0 {
                return false;
            }
        }
        if fds.iter().all(|fd| fd.fd < 0) {
            return true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn killed_monitor_without_pinned_payload_keeps_blocker() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cache = super::super::runtime::Runtime::open(root.path(), "test")?;
        let status = run(&cache.lease, || {
            Ok(std::process::Command::new("/bin/sh")
                .args(["-c", "kill -KILL $$"])
                .spawn()?)
        })?;
        assert_eq!(status.signal(), Some(nix::libc::SIGKILL));
        assert!(std::fs::read_dir(&cache.store)?.any(|entry| {
            entry
                .unwrap()
                .file_name()
                .as_encoded_bytes()
                .starts_with(b".mise-running-")
        }));
        Ok(())
    }

    #[test]
    fn only_commands_present_at_the_interrupt_are_due() {
        let me = Process::read(std::process::id()).unwrap();
        assert!(me.start > 0 && me.start <= boot_tick().unwrap());
        assert_eq!(Process::read(std::process::id()), Some(me));
        let member = |pid, start| Process {
            pid,
            parent: 1,
            group: 20,
            session: 10,
            start,
        };
        let mut sent = Sent {
            init: member(10, 1),
            app: member(20, 1),
            tick: 100,
            earlier: HashSet::from([(31, 100)]),
            delivered: HashSet::new(),
        };
        // Started before the wrapper's interrupt, even if the first scan missed it.
        assert!(sent.due(&member(30, 99)));
        // A trap's cleanup command, started in or after that tick.
        assert!(!sent.due(&member(32, 100)));
        // Seen by the first scan, within the same tick.
        assert!(sent.due(&member(31, 100)));
        // Other groups, the wrapper itself and init are never due.
        assert!(!sent.due(&Process {
            group: 21,
            ..member(33, 1)
        }));
        assert!(!sent.due(&member(20, 1)) && !sent.due(&member(10, 1)));
        // A retry never signals a command twice, but a reused PID is new.
        sent.delivered.insert((30, 99));
        assert!(!sent.due(&member(30, 99)));
        assert!(sent.due(&member(30, 98)));
    }

    #[test]
    fn stale_process_group_cannot_authorize_delivery() {
        let mut process = Process::read(std::process::id()).unwrap();
        assert!(process.pin().is_some());
        process.group = 0;
        assert!(process.pin().is_none());
    }

    #[test]
    fn wait_for_both_exits_with_one_deadline() -> Result<()> {
        use std::process::{Command, Stdio};
        let spawn = || {
            Command::new("/bin/sh")
                .args(["-c", "read -r line"])
                .stdin(Stdio::piped())
                .spawn()
        };
        let mut init = spawn()?;
        let mut app = spawn()?;
        let pin = |child: &Child| {
            pidfd_open(
                Pid::from_raw(child.id() as i32).unwrap(),
                PidfdFlags::empty(),
            )
        };
        let pair = [pin(&init)?, pin(&app)?];
        init.kill()?;
        init.wait()?;
        assert!(!exited(&pair, Instant::now()));
        let release = app.stdin.take().unwrap();
        let delayed = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(75));
            drop(release);
        });
        let done = exited(&pair, Instant::now() + Duration::from_millis(800));
        delayed.join().unwrap();
        app.wait()?;
        assert!(done);
        assert!(exited(&pair, Instant::now()));
        Ok(())
    }

    #[test]
    fn interrupt_with_adopted_worker_or_three_free_descriptors() -> Result<()> {
        use nix::sys::resource::{Resource::RLIMIT_NOFILE, getrlimit, setrlimit};
        use std::io::Read;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        const CASE: &str = "__MISE_TEST_BWRAP_INTERRUPTS";
        // Only ends a hang. This checks what is delivered, not how fast: each
        // scan of /proc can take seconds on a busy host with many processes.
        const LIMIT: Duration = Duration::from_secs(20);
        let Ok(case) = std::env::var(CASE) else {
            if let Err(e) = jdix_nix_build::check_sandbox() {
                eprintln!("skipping Bubblewrap interrupts: {e}");
                return Ok(());
            }
            // Only the disposable helper may change its descriptor limit.
            let name = concat!(
                module_path!(),
                "::interrupt_with_adopted_worker_or_three_free_descriptors"
            );
            for mode in ["adopted", "limited", "wrapper", "retry", "crowded"] {
                let status = Command::new(std::env::current_exe()?)
                    .args(["--exact", name.split_once("::").unwrap().1, "--nocapture"])
                    .env(CASE, mode)
                    .status()?;
                assert!(status.success(), "{mode}: {status}");
            }
            return Ok(());
        };

        // Both workers block on the same pipe. In the adopted case the
        // intermediate shell exits before the app announces readiness.
        let mut child = Command::new("/usr/bin/bwrap")
            .env_clear()
            .process_group(0)
            .args([
                "--die-with-parent",
                "--new-session",
                "--unshare-all",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--ro-bind",
                "/bin/sh",
                "/bin/sh",
                "--ro-bind-try",
                "/lib",
                "/lib",
                "--ro-bind-try",
                "/lib64",
                "/lib64",
                "--remount-ro",
                "/",
                "--",
                "/bin/sh",
                "-c",
                r#"
                    if [ "$1" = wrapper ] || [ "$1" = retry ] || [ "$1" = crowded ]; then
                        trap 'exit 42' INT
                        if [ "$1" = crowded ]; then
                            exec 3<&0
                            read -r line <&3 &
                        fi
                        /bin/sh -c 'trap "printf C; exit 0" INT; printf R; read -r line'
                        exit 43
                    fi
                    exec 3<&0
                    if [ "$1" = adopted ]; then
                        (read -r line <&3 &)
                    else
                        read -r line <&3 &
                    fi
                    trap 'exit 42' INT
                    printf R
                    read -r line
                "#,
                "sh",
                &case,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut ready = [0];
        let mut output = child.stdout.take().unwrap();
        output.read_exact(&mut ready)?;
        assert_eq!(ready, [b'R']);

        let mut delivery = Delivery::new();
        let mut files = Vec::new();
        if case != "adopted" {
            let (soft, hard) = getrlimit(RLIMIT_NOFILE)?;
            setrlimit(RLIMIT_NOFILE, soft.min(128), hard)?;
            while let Ok(file) = std::fs::File::open("/dev/null") {
                files.push(file);
            }
            let free = if case == "retry" { 2 } else { 3 };
            files.truncate(files.len() - free);
        }
        let deadline = Instant::now() + LIMIT;
        if case == "retry" {
            // Even with the reserve, only three slots are available: the
            // wrapper is signalled, but rescanning for its command fails.
            assert!(!interrupt(child.id(), &mut delivery, deadline));
            assert!(delivery.pinned.is_some());
            files.pop();
        }
        let delivered = interrupt(child.id(), &mut delivery, deadline);
        drop(files);
        // Do not close stdin until the app has had time to handle SIGINT.
        let end = Instant::now() + LIMIT;
        while delivered && child.try_wait()?.is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        let completed = child.try_wait()?.is_some();
        drop(child.stdin.take());
        let status = child.wait()?;
        assert!(delivered, "{case}");
        assert!(completed, "{case}: wrapper did not finish before EOF");
        if matches!(case.as_str(), "wrapper" | "retry" | "crowded") {
            let mut signals = String::new();
            output.read_to_string(&mut signals)?;
            assert_eq!(signals, "C", "foreground command must trap SIGINT once");
        }
        assert_eq!(status.code(), Some(42), "{case}");
        assert!(exited(&delivery.pinned.unwrap(), Instant::now() + LIMIT));
        Ok(())
    }
}
