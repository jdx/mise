//! Bubblewrap runs the app in a new session. Interrupting its monitor
//! instead would kill the sandbox before the app can clean up.
use super::runtime::Lease;
use crate::cmd::RunningPidGuard;
use eyre::Result;
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

pub(super) fn run(lease: &Lease, spawn: impl FnOnce() -> Result<Child>) -> Result<ExitStatus> {
    let result = wait(lease, spawn);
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
    let status =
        RunningPidGuard::wait_supervised(&mut child, Duration::from_millis(500), |monitor| {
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
        _ => status.signal() != Some(nix::libc::SIGKILL),
    };
    if confirmed {
        running.finish()?;
    } else {
        warn!("Could not confirm sandbox exit, keeping the running marker");
    }
    Ok(status)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Process {
    pid: u32,
    parent: u32,
    group: u32,
    session: u32,
}

impl Process {
    fn read(pid: u32) -> Option<Self> {
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        // comm may contain arbitrary bytes, spaces and closing parentheses.
        let tail = &stat[stat.iter().rposition(|&c| c == b')')? + 1..];
        let mut fields = std::str::from_utf8(tail).ok()?.split_ascii_whitespace();
        fields.next()?; // state
        Some(Self {
            pid,
            parent: fields.next()?.parse().ok()?,
            group: fields.next()?.parse().ok()?,
            session: fields.next()?.parse().ok()?,
        })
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
    pending: Vec<OwnedFd>,
}

impl Delivery {
    fn new() -> Self {
        Self {
            // Once the app, init and a command are pinned, rechecking
            // /proc still needs one slot. Reserve it before the wait.
            spare: std::fs::File::open("/dev/null").ok(),
            pinned: None,
            pending: Vec::new(),
        }
    }

    fn send_pending(&mut self) -> bool {
        self.pending.retain(|fd| {
            !matches!(
                pidfd_send_signal(fd, Signal::INT),
                Ok(()) | Err(rustix::io::Errno::SRCH)
            )
        });
        self.pending.is_empty()
    }
}

// Read proc stat even on kernels built without CONFIG_PROC_CHILDREN.
// Bubblewrap's --new-session init is the only session leader directly below
// our unreaped monitor. The app and foreground commands share a private group.
fn interrupt(monitor: u32, delivery: &mut Delivery, deadline: Instant) -> bool {
    if delivery.pinned.is_some() {
        // Never interrupt the wrapper twice on a partial send.
        return delivery.send_pending();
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

    // A shell may defer its trap until a synchronous command exits.
    // If any pin fails, retry the scan before signalling anyone.
    let Some(app_fd) = app.pin() else {
        return false;
    };
    let Some(init_fd) = init.pin() else {
        return false;
    };
    let Some(commands) = processes
        .iter()
        .filter(|p| {
            p.session == init.pid && p.group == app.group && p.pid != init.pid && p.pid != app.pid
        })
        .map(|p| {
            if Instant::now() < deadline {
                p.pin()
            } else {
                None
            }
        })
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    // Revalidate the chain back to the unreaped monitor after collecting
    // commands. Signal only pinned processes, never a numeric group.
    if Process::read(app.pid).as_ref() != Some(app)
        || Process::read(init.pid).as_ref() != Some(init)
        || pidfd_send_signal(&app_fd, Signal::INT).is_err()
    {
        return false;
    }
    delivery.pinned = Some([init_fd, app_fd]);
    delivery.pending = commands;
    delivery.send_pending()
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
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        if Instant::now() >= deadline {
            return None;
        }
        if let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) {
            entries.extend(Process::read(pid));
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
        let Ok(case) = std::env::var(CASE) else {
            if let Err(e) = mise_pkg_nix_build::check_sandbox() {
                eprintln!("skipping Bubblewrap interrupts: {e}");
                return Ok(());
            }
            // Only the disposable helper may change its descriptor limit.
            let name = concat!(
                module_path!(),
                "::interrupt_with_adopted_worker_or_three_free_descriptors"
            );
            for mode in ["adopted", "limited", "wrapper", "retry"] {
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
                    if [ "$1" = wrapper ] || [ "$1" = retry ]; then
                        trap 'exit 42' INT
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
        let deadline = Instant::now() + Duration::from_secs(2);
        if case == "retry" {
            // Even with the reserve, only three slots are available.
            assert!(!interrupt(child.id(), &mut delivery, deadline));
            assert!(delivery.pinned.is_none());
            files.pop();
        }
        let delivered = interrupt(child.id(), &mut delivery, deadline);
        drop(files);
        // Do not close stdin until the app has had time to handle SIGINT.
        let end = Instant::now() + Duration::from_secs(2);
        while delivered && child.try_wait()?.is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        let completed = child.try_wait()?.is_some();
        drop(child.stdin.take());
        let status = child.wait()?;
        assert!(delivered, "{case}");
        assert!(completed, "{case}: wrapper did not finish before EOF");
        if matches!(case.as_str(), "wrapper" | "retry") {
            let mut signals = String::new();
            output.read_to_string(&mut signals)?;
            assert_eq!(signals, "C", "foreground command must trap SIGINT once");
        }
        assert_eq!(status.code(), Some(42), "{case}");
        assert!(exited(
            &delivery.pinned.unwrap(),
            Instant::now() + Duration::from_secs(1)
        ));
        Ok(())
    }
}
