//! A private subreaper, never the mise process. Only this process owns the
//! status pipe. Its first message is the app's raw wait status. A second
//! message certifies that even detached, double-forked children are gone.
//!
//! It is in the process group of mise and the app. So it sees whether SIGTERM or SIGHUP
//! reached the whole group, and passes on only what reached mise alone, see [Passed].
use super::workers::Workers;
use nix::{libc, sys::prctl};

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::os::unix::{ffi::OsStrExt, process::ExitStatusExt};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

pub(super) const NAME: &str = "[mise-flake-supervisor]";
pub(super) const DONE: u8 = 1;

/// The signals that mise passes on to the app.
const PASSED: [libc::c_int; 2] = [libc::SIGTERM, libc::SIGHUP];

/// The signal with which mise asks for `signal`, one of [PASSED]. The kernel merges two that
/// wait only if they are the same, so this one doesn't get lost beside one of the group. It
/// comes after that one.
fn request(signal: libc::c_int) -> libc::c_int {
    libc::SIGRTMIN() + libc::c_int::from(signal == libc::SIGHUP)
}

/// As in a set of [pending_of].
fn bit(signal: libc::c_int) -> u64 {
    1 << (signal - 1)
}

fn blocked() -> libc::sigset_t {
    // SAFETY: async-signal-safe calls on a set that sigemptyset initializes.
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGCHLD);
        for signal in PASSED {
            libc::sigaddset(&mut set, signal);
            libc::sigaddset(&mut set, request(signal));
        }
        set
    }
}

/// Before the supervisor is executed: keep these signals for it, so that they neither end it
/// nor get lost while it starts. Safe between fork and exec.
pub(super) fn block_signals() -> io::Result<()> {
    mask_signals(libc::SIG_BLOCK)
}

fn mask_signals(how: libc::c_int) -> io::Result<()> {
    // SAFETY: async-signal-safe, with an initialized set.
    match unsafe { libc::pthread_sigmask(how, &blocked(), std::ptr::null_mut()) } {
        0 => Ok(()),
        code => Err(io::Error::from_raw_os_error(code)),
    }
}

/// Ask the supervisor to pass `signal` on to the app, unless the app got it already.
/// `child` must not have been reaped.
pub(super) fn pass(child: u32, signal: libc::c_int) {
    let value = libc::sigval {
        sival_ptr: std::ptr::null_mut(),
    };
    // SAFETY: no memory is involved.
    if unsafe { libc::sigqueue(child as libc::pid_t, request(signal), value) } != 0 {
        warn!(
            "could not pass a signal on to the program: {}",
            io::Error::last_os_error()
        );
    }
}

/// Which signals the app has got.
struct Passed {
    mise: libc::pid_t,
    seen: Vec<libc::c_int>,
}

impl Passed {
    /// The signal that mise asks for with `info`, if that is a [request].
    fn asked(&self, info: &libc::siginfo_t) -> Option<libc::c_int> {
        // SAFETY: the kernel fills in the sender for this code.
        let by_mise = info.si_code == libc::SI_QUEUE && unsafe { info.si_pid() } == self.mise;
        let mut signals = PASSED.into_iter();
        signals.find(|signal| by_mise && request(*signal) == info.si_signo)
    }

    /// The signal that the app still needs after `info`. If mise didn't ask, the signal went to
    /// the whole group, and so to an app that is `in_group`.
    fn take(&mut self, info: &libc::siginfo_t, in_group: bool) -> Option<libc::c_int> {
        if let Some(signal) = self.asked(info) {
            let new = !self.seen.contains(&signal);
            self.seen.push(signal);
            return new.then_some(signal);
        }
        if in_group {
            self.seen.push(info.si_signo);
        }
        None
    }
}

/// The signals that wait for the process whose `/proc/…/status` this is, as a set of bits.
/// Safe between fork and exec, so it doesn't allocate.
fn pending_of(status: &std::ffi::CStr) -> io::Result<u64> {
    let mut text = [0; 4096];
    let mut len = 0;
    // SAFETY: async-signal-safe calls, on a descriptor and a buffer of this function.
    unsafe {
        let file = libc::open(status.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        if file < 0 {
            return Err(io::Error::last_os_error());
        }
        let pending = loop {
            // The line with the groups of the user, which comes before these, can be long.
            if len == text.len() {
                text.copy_within(len - KEPT.., 0);
                len = KEPT;
            }
            let read = libc::read(file, text[len..].as_mut_ptr().cast(), text.len() - len);
            if read <= 0 {
                break None;
            }
            len += read as usize;
            if let Some(pending) = parse_pending(&text[..len]) {
                break Some(pending);
            }
        };
        libc::close(file);
        pending.ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))
    }
}

/// More than both lines that [parse_pending] needs.
const KEPT: usize = 256;

/// Those for the only thread and those for the process.
fn parse_pending(status: &[u8]) -> Option<u64> {
    let set = |name: &[u8]| {
        // Only whole lines.
        let mut lines = status.split_inclusive(|byte| *byte == b'\n');
        let set = lines.find_map(|line| line.strip_prefix(name)?.strip_suffix(b"\n"))?;
        u64::from_str_radix(std::str::from_utf8(set.trim_ascii()).ok()?, 16).ok()
    };
    Some(set(b"SigPnd:")? | set(b"ShdPnd:")?)
}

/// The next of the [blocked] signals. With `wait`, there always is one.
fn next_signal(wait: bool) -> Option<libc::siginfo_t> {
    let now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let timeout = if wait {
        std::ptr::null()
    } else {
        &raw const now
    };
    loop {
        // SAFETY: both structures are valid for the call, and the timeout may be null.
        let mut info = unsafe { std::mem::zeroed() };
        if unsafe { libc::sigtimedwait(&blocked(), &mut info, timeout) } > 0 {
            return Some(info);
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return None;
        }
    }
}

extern "C" fn interrupt(_: libc::c_int) {
    mise_util::cancel::note_signal();
}

pub(super) fn supervise(mut args: std::env::ArgsOs) -> io::Result<()> {
    let bad = || io::Error::from(io::ErrorKind::InvalidInput);
    let fd = args
        .next_back()
        .and_then(|x| x.to_str()?.parse::<RawFd>().ok())
        .filter(|x| *x > 2)
        .ok_or_else(bad)?;
    let program = args.next().ok_or_else(bad)?;
    if !prctl::get_child_subreaper()?
        || fs::read_link(format!("/proc/{}/exe", nix::unistd::getppid()))?
            != fs::read_link("/proc/self/exe")?
        || !fs::read_link(format!("/proc/self/fd/{fd}"))?
            .as_os_str()
            .as_bytes()
            .starts_with(b"pipe:[")
    {
        return Err(bad());
    }
    // SAFETY: the descriptor is open in this single-threaded helper.
    // The handler only writes a signal-safe atomic. exec resets it.
    let mut report = unsafe {
        if libc::fcntl(fd, libc::F_GETFL) & libc::O_ACCMODE != libc::O_WRONLY {
            return Err(bad());
        }
        if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == -1
            || libc::signal(libc::SIGINT, interrupt as *const () as libc::sighandler_t)
                == libc::SIG_ERR
        {
            return Err(io::Error::last_os_error());
        }
        File::from(BorrowedFd::borrow_raw(fd).try_clone_to_owned()?)
    };
    let mut command = Command::new(program);
    command.args(args);
    super::guard_foreground_exec(&mut command);
    // The app would inherit the blocked signals. One that came before there is an app counts
    // as if it had ended the app.
    block_signals()?;
    // One can also come right before the fork, and then only this process has it. So the new
    // process takes it over. What comes after the fork reaches that process itself.
    let own = std::ffi::CString::new(format!("/proc/{}/status", std::process::id()))?;
    // SAFETY: only async-signal-safe calls.
    unsafe {
        command.pre_exec(move || {
            let missed = pending_of(&own)?;
            mask_signals(libc::SIG_UNBLOCK)?;
            for signal in PASSED {
                if missed & (bit(signal) | bit(request(signal))) != 0 {
                    libc::raise(signal);
                }
            }
            Ok(())
        })
    };
    let mut passed = Passed {
        mise: nix::unistd::getppid().as_raw(),
        seen: Vec::new(),
    };
    while let Some(info) = next_signal(false) {
        let group = PASSED.into_iter().find(|signal| *signal == info.si_signo);
        if let Some(signal) = group.or_else(|| passed.asked(&info)) {
            report.write_all(&signal.to_ne_bytes())?;
            return report.write_all(&[DONE]);
        }
    }
    let mut app = match command.spawn() {
        Ok(app) => app,
        Err(e) => {
            report.write_all(&(-e.raw_os_error().unwrap_or(libc::EIO)).to_ne_bytes())?;
            return report.write_all(&[DONE]);
        }
    };
    drop(command);
    // The monitor must not hold a pipeline open for a daemon's lifetime.
    let null = File::options().read(true).write(true).open("/dev/null")?;
    nix::unistd::dup2_stdin(&null)?;
    nix::unistd::dup2_stdout(&null)?;
    nix::unistd::dup2_stderr(&null)?;
    std::env::set_current_dir("/")?;
    let status = loop {
        if let Some(status) = app.try_wait()? {
            break status;
        }
        let info = next_signal(true).ok_or_else(io::Error::last_os_error)?;
        // The app was not reaped, so the number is still its own.
        let pid = app.id() as libc::pid_t;
        // SAFETY: no memory is involved.
        let in_group = unsafe { libc::getpgid(pid) == libc::getpgrp() };
        if let Some(signal) = passed.take(&info, in_group) {
            // SAFETY: no memory is involved.
            unsafe { libc::kill(pid, signal) };
        }
    };
    report.write_all(&status.into_raw().to_ne_bytes())?;
    loop {
        // SAFETY: no status pointer. __WALL includes clone children with
        // non-SIGCHLD exit signals. No other jobs belong to this helper.
        if unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::__WALL) } == -1 {
            match io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::ECHILD) => return report.write_all(&[DONE]),
                _ => return Err(io::Error::last_os_error()),
            }
        }
    }
}

impl Workers {
    pub(super) fn ready(&self) -> io::Result<bool> {
        let mut p = libc::pollfd {
            fd: self.reader.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: this call owns the pollfd and borrows the reader.
        if unsafe { libc::poll(&mut p, 1, 0) } < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(err);
        }
        Ok(p.revents != 0)
    }

    pub(super) fn wait(&self, child: &mut Child) -> io::Result<(ExitStatus, Option<Instant>)> {
        // The launcher may have exited before a parent-only interrupt.
        // Keep the monitor registered during the normal 100 ms wait so
        // the existing foreground dispatcher can reach adopted children.
        let mut reported = None;
        let mut passed = false;
        let supervisor = child.id();
        crate::cmd::RunningPidGuard::wait_reported(
            child,
            super::interrupt_grace(),
            || {
                if !passed && let Some(signal) = mise_util::wind_down::termination_signal() {
                    passed = true;
                    pass(supervisor, signal);
                }
                if reported.is_none() && self.ready()? {
                    let mut raw = [0; 4];
                    (&self.reader).read_exact(&mut raw)?;
                    let status = ExitStatus::from_raw(i32::from_ne_bytes(raw));
                    reported = Some((status, Instant::now() + Duration::from_millis(100)));
                    handshake::reported();
                }
                let Some((status, until)) = reported else {
                    return Ok(None);
                };
                let complete = super::workers::closed(self.reader.as_raw_fd(), 0)?;
                let elapsed = Instant::now() >= until && !handshake::held();
                Ok((complete || (elapsed && !mise_util::cancel::is_cancelled())).then_some(status))
            },
            super::sandbox::kill_foreground_children,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_which_signals_are_pending() {
        let status =
            b"Name:\ta\nSigQ:\t1/2\nSigPnd:\t0000000000000001\nShdPnd:\t0000000000004000\n";
        assert_eq!(parse_pending(status), Some(1 | 1 << (libc::SIGTERM - 1)));
        assert_eq!(parse_pending(&status[..status.len() - 1]), None);
        // With many groups.
        let file = tempfile::NamedTempFile::new().unwrap();
        for groups in [0, 4000, 4090, 70_000] {
            let status = [b"Groups:\t", &*vec![b'1'; groups], b"\n", status].concat();
            fs::write(file.path(), status).unwrap();
            let path = std::ffi::CString::new(file.path().as_os_str().as_bytes()).unwrap();
            assert_eq!(pending_of(&path).unwrap(), 1 | 1 << (libc::SIGTERM - 1));
        }
        assert_eq!(
            pending_of(c"/proc/self/status").unwrap() & (1 << (libc::SIGKILL - 1)),
            0
        );
        assert!(pending_of(c"/proc/self/missing").is_err());
    }
}

/// Test handshake for an interrupt inside the normal 100 ms wait. Each
/// interrupt case runs in its own disposable process.
#[cfg(test)]
pub(super) mod handshake {
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Set by a test to keep the waiter from completing normally.
    pub(in super::super) static HOLD: AtomicBool = AtomicBool::new(false);
    /// Set once the waiter has read the launcher's status.
    pub(in super::super) static REPORTED: AtomicBool = AtomicBool::new(false);

    pub(super) fn held() -> bool {
        HOLD.load(Ordering::SeqCst)
    }

    pub(super) fn reported() {
        REPORTED.store(true, Ordering::SeqCst);
    }
}

#[cfg(not(test))]
mod handshake {
    pub(super) fn held() -> bool {
        false
    }

    pub(super) fn reported() {}
}
