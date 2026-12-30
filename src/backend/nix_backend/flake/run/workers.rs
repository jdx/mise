//! Linux keeps the writer private to the supervisor. macOS uses an
//! inherited descriptor as a conservative reason to retain a live prefix.
use nix::libc;

use std::io::{self, PipeReader};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::Instant;

pub(super) struct Workers {
    pub(super) reader: PipeReader,
    #[cfg(test)]
    fd: std::os::fd::RawFd,
}

// A caller may leave any combination of standard streams closed. Neither
// endpoint may fill a stdio slot or be overwritten by a child redirection.
fn above_stdio<T: AsFd + From<OwnedFd>>(fd: T) -> io::Result<T> {
    if fd.as_fd().as_raw_fd() > libc::STDERR_FILENO {
        return Ok(fd);
    }
    Ok(rustix::io::fcntl_dupfd_cloexec(fd, libc::STDERR_FILENO + 1)?.into())
}

/// Configure environment, working directory and streams on this command
/// before track(). Linux forwards them through a fresh, private monitor.
pub(super) fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[cfg(target_os = "linux")]
    {
        let mut cmd = Command::new("/proc/self/exe");
        cmd.arg0(super::supervisor::NAME).arg(program);
        cmd
    }
    #[cfg(target_os = "macos")]
    Command::new(program)
}

impl Workers {
    pub(super) fn track(command: &mut Command) -> io::Result<Self> {
        let (reader, writer) = io::pipe()?;
        let reader = above_stdio(reader)?;
        let writer = above_stdio(writer)?;
        #[cfg(test)]
        let fd = writer.as_raw_fd();
        #[cfg(target_os = "linux")]
        {
            if command.get_program() != "/proc/self/exe" {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            command.arg(writer.as_raw_fd().to_string());
        }
        // SAFETY: only use fcntl and a raw Linux syscall in the child.
        // Subreaper status survives exec but is never inherited on fork.
        // The closure owns the writer until the command is dropped.
        unsafe {
            command.pre_exec(move || {
                #[cfg(target_os = "linux")]
                if libc::syscall(libc::SYS_prctl, libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                #[cfg(target_os = "linux")]
                super::supervisor::block_signals()?;
                if libc::fcntl(writer.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(Self {
            reader,
            #[cfg(test)]
            fd,
        })
    }

    pub(super) fn finish(&self, deadline: Option<Instant>) -> io::Result<()> {
        // Never restart the grace period after waiting for the leader.
        // Round up to poll's millisecond resolution before escalation.
        // Linux already waited while registered for foreground signals.
        let normal = if cfg!(target_os = "linux") { 0 } else { 100 };
        let timeout = deadline.map_or(normal, |end| {
            let nanos = end.saturating_duration_since(Instant::now()).as_nanos();
            i32::try_from(nanos.div_ceil(1_000_000)).unwrap_or(i32::MAX)
        });
        if !self.closed(timeout)? {
            return Err(io::ErrorKind::TimedOut.into());
        }
        #[cfg(target_os = "linux")]
        confirmed(&self.reader)?;
        Ok(())
    }

    fn closed(&self, timeout: i32) -> io::Result<bool> {
        closed(self.reader.as_raw_fd(), timeout)
    }
}

pub(super) fn closed(reader: std::os::fd::RawFd, timeout: i32) -> io::Result<bool> {
    let mut fd = libc::pollfd {
        fd: reader,
        // Darwin only reports a pipe hangup with read interest.
        // Readability alone never proves the last writer has exited.
        events: if cfg!(target_os = "macos") {
            libc::POLLIN
        } else {
            0
        },
        revents: 0,
    };
    // SAFETY: fd is a writable pollfd and the caller holds the reader for this call.
    if unsafe { libc::poll(&mut fd, 1, timeout) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd.revents & libc::POLLHUP != 0)
}

#[cfg(target_os = "linux")]
pub(super) fn confirmed(mut reader: impl io::Read) -> io::Result<()> {
    let mut ack = [0];
    reader.read_exact(&mut ack)?;
    if ack[0] != super::supervisor::DONE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_does_not_claim_closed_stdio() -> io::Result<()> {
        const CHILD: &str = "__MISE_TEST_WORKER_CLOSED_STDIO";
        if std::env::var_os(CHILD).is_none() {
            // Closing standard descriptors is process-wide. Use a disposable
            // copy of this test, after Rust's startup has filled closed slots.
            let name = concat!(module_path!(), "::pipe_does_not_claim_closed_stdio");
            let status = Command::new(std::env::current_exe()?)
                .args(["--exact", name.split_once("::").unwrap().1])
                .env(CHILD, "1")
                .status()?;
            assert!(status.success());
            return Ok(());
        }
        for fd in 0..=2 {
            nix::unistd::close(fd)?;
        }
        let mut command = command("/bin/sh");
        #[cfg(target_os = "linux")]
        command.args(["-c", "test ! -p /proc/self/fd/1"]);
        #[cfg(target_os = "macos")]
        command.args(["-c", "exit 0"]);
        let workers = Workers::track(&mut command)?;
        assert!(workers.reader.as_raw_fd() > 2 && workers.fd > 2);
        let mut child = command.spawn()?;
        drop(command);
        #[cfg(target_os = "linux")]
        {
            assert!(workers.wait(&mut child)?.0.success());
            workers.finish(None)?;
        }
        assert!(child.wait()?.success());
        assert!(workers.closed(100)?);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn monitor_death_cannot_confirm_exit() -> io::Result<()> {
        let mut command = command("/bin/sh");
        command
            .args(["-c", "read -r line"])
            .stdin(std::process::Stdio::piped());
        let workers = Workers::track(&mut command)?;
        let mut monitor = command.spawn()?;
        drop(command);
        // Keep the app alive until we know the supervisor is gone.
        let input = monitor.stdin.take();
        monitor.kill()?;
        drop(input);
        monitor.wait()?;
        assert!(workers.finish(None).is_err());
        Ok(())
    }
}
