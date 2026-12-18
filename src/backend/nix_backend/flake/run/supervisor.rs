//! A private subreaper, never the mise process. Only this process owns the
//! status pipe. Its first message is the app's raw wait status. A second
//! message certifies that even detached, double-forked children are gone.
use super::workers::Workers;
use nix::{libc, sys::prctl};

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::os::unix::{ffi::OsStrExt, process::ExitStatusExt};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

pub(super) const NAME: &str = "[mise-flake-supervisor]";
pub(super) const DONE: u8 = 1;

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
    let status = app.wait()?;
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
        crate::cmd::RunningPidGuard::wait_reported(
            child,
            Duration::from_millis(500),
            || {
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
