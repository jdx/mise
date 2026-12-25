//! Tells a signal sent to mise's whole process group from one sent to mise
//! alone, which the kernel does not report. A command that shares the group
//! already has the first kind, so passing it on would deliver it twice.
//!
//! The witness is an idle process in the group. A signal it received too went
//! to the group. It is mise itself, run under a name of its own, so that
//! `pkill mise` or `killall mise` does not reach it and look like a signal to
//! the group.
use super::FORWARDED;
use nix::libc;
use nix::sys::signal::{SigHandler, SigSet, SigmaskHow, Signal, pthread_sigmask, signal};
use rustix::process::{Pid, WaitId, WaitIdOptions, kill_process, waitid};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

/// Both the name the process list shows and how `main` recognizes it. Without
/// "mise", and within the 15 bytes Linux keeps.
const NAME: &str = "flake-signals";

/// How long after the witness mise may notice the same signal.
const EARLY: Duration = Duration::from_millis(500);

/// How often each signal of [FORWARDED] was received.
type Counts = [u8; FORWARDED.len()];

/// What the witness process has received since it was last asked.
static SEEN: [AtomicU8; FORWARDED.len()] = [const { AtomicU8::new(0) }; FORWARDED.len()];

fn index(signal: libc::c_int) -> Option<usize> {
    FORWARDED.iter().position(|known| *known == signal)
}

pub(super) fn forwarded_set() -> SigSet {
    FORWARDED
        .iter()
        .filter_map(|signal| Signal::try_from(*signal).ok())
        .collect()
}

extern "C" fn note(signal: libc::c_int) {
    if let Some(seen) = index(signal).and_then(|i| SEEN.get(i)) {
        seen.fetch_add(1, Ordering::SeqCst);
    }
}

/// The witness process: answers each byte with the signals received since the
/// last one, until mise is gone. `None` in any other process.
pub(crate) fn run_if_witness() -> Option<u8> {
    if std::env::args_os().next()? != NAME {
        return None;
    }
    Some(u8::from(answer().is_err()))
}

fn answer() -> io::Result<()> {
    let signals = forwarded_set();
    for signal_ in signals.iter() {
        // SAFETY: the handler only writes an atomic.
        unsafe { signal(signal_, SigHandler::Handler(note)) }?;
    }
    // They were blocked from the start, so none was missed.
    pthread_sigmask(SigmaskHow::SIG_UNBLOCK, Some(&signals), None)?;
    let mut requests = io::stdin().lock();
    let mut replies = io::stdout().lock();
    loop {
        match requests.read_exact(&mut [0]) {
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            result => result?,
        }
        let seen: Counts = std::array::from_fn(|i| SEEN[i].swap(0, Ordering::SeqCst));
        replies.write_all(&seen)?;
        replies.flush()?;
    }
}

/// mise's side of the witness process.
pub(super) struct Witness {
    child: Child,
    requests: ChildStdin,
    replies: ChildStdout,
    /// Signals the witness has and mise did not yet, and since when.
    early: Counts,
    early_at: Instant,
    /// How often mise itself continued the witness since it last answered.
    resumed: u8,
}

impl Witness {
    /// Start the witness in mise's own group. The caller has blocked the
    /// signals, which the witness inherits.
    pub(super) fn start() -> io::Result<Self> {
        let dir = tempfile::tempdir()?;
        // The process is named after the link, not after its target.
        let link = dir.path().join(NAME);
        std::os::unix::fs::symlink(std::env::current_exe()?, &link)?;
        let mut child = Command::new(link)
            .arg0(NAME)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let (Some(requests), Some(replies)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(io::ErrorKind::BrokenPipe.into());
        };
        Ok(Self {
            child,
            requests,
            replies,
            early: Counts::default(),
            early_at: Instant::now(),
            resumed: 0,
        })
    }

    /// Have `command` begin with no signal pending and none witnessed, so
    /// that mise passes on whatever arrived before. The caller has blocked
    /// the signals, which the command inherits.
    pub(super) fn reset_before(&self, command: &mut Command) {
        let (requests, replies) = (self.requests.as_raw_fd(), self.replies.as_raw_fd());
        // SAFETY: only async-signal-safe calls. The pipes stay open until the
        // command has started, and mise asks nothing before.
        unsafe {
            command.pre_exec(move || {
                for signal in FORWARDED {
                    // Ignoring a signal also discards a pending one.
                    libc::signal(signal, libc::SIG_IGN);
                    libc::signal(signal, libc::SIG_DFL);
                }
                forget(requests, replies);
                Ok(())
            });
        }
    }

    /// Keep the signals in `received` that went to mise alone, in order.
    /// `more` takes what mise has received since, without waiting.
    pub(super) fn sent_to_mise_alone(
        &mut self,
        mut received: Vec<libc::c_int>,
        mut more: impl FnMut() -> Vec<libc::c_int>,
    ) -> Vec<libc::c_int> {
        if self.early == Counts::default() || self.early_at.elapsed() >= EARLY {
            self.early = Counts::default();
            self.early_at = Instant::now();
        }
        let mut seen = self.early;
        // Signals keep arriving while mise asks. Go on until neither side has
        // a new one, so that both have the same ones; bounded, so that a
        // steady stream is passed on too.
        for _ in 0..8 {
            let (new, rest) = (self.take(), more());
            if new == Counts::default() && rest.is_empty() {
                break;
            }
            for (seen, new) in seen.iter_mut().zip(new) {
                *seen = seen.saturating_add(new);
            }
            received.extend(rest);
        }
        received.retain(|signal| {
            let Some(seen) = index(*signal).and_then(|i| seen.get_mut(i)) else {
                return true;
            };
            let alone = *seen == 0;
            *seen = seen.saturating_sub(1);
            alone
        });
        self.early = seen;
        received
    }

    /// The signals the witness has received since the last call. None once it
    /// is gone: a signal is then rather passed on twice than not at all.
    fn take(&mut self) -> Counts {
        self.ask().unwrap_or_default()
    }

    fn ask(&mut self) -> io::Result<Counts> {
        self.requests.write_all(&[0])?;
        loop {
            // Otherwise it could not answer, when only mise was continued.
            if is_stopped(self.pid()) {
                kill_process(self.pid(), rustix::process::Signal::CONT)?;
                self.resumed = self.resumed.saturating_add(1);
            }
            if self.answered()? {
                break;
            }
        }
        let mut seen = Counts::default();
        self.replies.read_exact(&mut seen)?;
        // Leave out the ones that came from mise.
        if let Some(seen) = index(libc::SIGCONT).and_then(|i| seen.get_mut(i)) {
            *seen = seen.saturating_sub(std::mem::take(&mut self.resumed));
        }
        Ok(seen)
    }

    pub(super) fn pid(&self) -> Pid {
        Pid::from_child(&self.child)
    }

    /// Wait up to 100 ms for the answer, or for the witness's end.
    fn answered(&self) -> io::Result<bool> {
        let mut fd = libc::pollfd {
            fd: self.replies.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            // SAFETY: one valid pollfd, borrowed for the call.
            match unsafe { libc::poll(&mut fd, 1, 100) } {
                -1 => {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::Interrupted {
                        return Err(err);
                    }
                }
                ready => return Ok(ready > 0),
            }
        }
    }
}

/// Whether the witness is stopped, which only a stop of the whole group does.
pub(super) fn is_stopped(witness: Pid) -> bool {
    waitid(
        WaitId::Pid(witness),
        WaitIdOptions::STOPPED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
    )
    .is_ok_and(|status| status.is_some())
}

impl Drop for Witness {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Have the witness start over. Runs between fork and exec, so it uses only
/// async-signal-safe calls. A witness that is gone has nothing to forget.
fn forget(requests: RawFd, replies: RawFd) {
    let mut answer = Counts::default();
    let mut len = 0;
    // SAFETY: the caller keeps both pipes open, and the reads stay in bounds.
    unsafe {
        if libc::write(requests, [0u8].as_ptr().cast(), 1) != 1 {
            return;
        }
        while len < answer.len() {
            match libc::read(
                replies,
                answer[len..].as_mut_ptr().cast(),
                answer.len() - len,
            ) {
                n if n > 0 => len += n.unsigned_abs(),
                _ => return,
            }
        }
    }
}
