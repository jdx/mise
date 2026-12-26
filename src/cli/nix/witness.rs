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
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

/// The name the process list shows. Without "mise", and within the 15 bytes
/// Linux keeps.
const NAME: &str = "flake-signals";

/// Set for the witness process only: a tool's shim can have any name.
const MARKER: &str = "__MISE_FLAKE_SIGNALS";

/// How long mise may take to handle a signal after the witness did.
const LATE: Duration = Duration::from_millis(500);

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
    if std::env::args_os().next()? != NAME || std::env::var_os(MARKER).is_none() {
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
    /// Signals the witness got and mise did not handle yet, and since when.
    expected: [Option<Instant>; FORWARDED.len()],
    /// How often mise itself continued the witness since it last answered.
    resumed: u8,
    /// Since when mise has yet to see the SIGCONT that it already continued
    /// the command for.
    continued: Option<Instant>,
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
            .env(MARKER, "1")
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
            expected: Default::default(),
            resumed: 0,
            continued: None,
        })
    }

    /// Have `command` begin with no signal pending and none witnessed, so
    /// that mise passes on whatever arrived before. The caller has blocked
    /// the signals, which the command inherits.
    pub(super) fn reset_before(&self, command: &mut Command) {
        let (requests, replies) = (self.requests.as_raw_fd(), self.replies.as_raw_fd());
        let witness = self.pid();
        // SAFETY: only async-signal-safe calls. The pipes stay open until the
        // command has started, and mise asks nothing before.
        unsafe {
            command.pre_exec(move || {
                for signal in FORWARDED {
                    // Ignoring a signal also discards a pending one.
                    libc::signal(signal, libc::SIG_IGN);
                    libc::signal(signal, libc::SIG_DFL);
                }
                forget(requests, replies, witness);
                Ok(())
            });
        }
    }

    /// Keep the signals in `received` that `command` did not get itself, in
    /// order. `more` takes all that mise was sent since, without waiting.
    /// `stops` is held to continue the command (see [Self::resume_with]).
    pub(super) fn sent_to_mise_alone(
        &mut self,
        mut received: Vec<libc::c_int>,
        command: Pid,
        stops: &Mutex<()>,
        mut more: impl FnMut() -> Vec<libc::c_int>,
    ) -> Vec<libc::c_int> {
        let outside =
            || rustix::process::getpgid(Some(command)).ok() != Some(rustix::process::getpgrp());
        let was_outside = outside();
        let mut seen = Counts::default();
        let mut checked = 0;
        self.continued = self.continued.filter(|at| at.elapsed() < LATE);
        // Signals keep arriving while mise asks. Go on until neither side has
        // a new one; bounded, so that a steady stream is passed on too. Asking
        // comes last: the witness gets a group's signal before mise does, so
        // then it has accounted for all that mise has. POSIX leaves the order
        // open, but Linux (`attach_pid`, `__kill_pgrp_info`) and macOS
        // (`pgrp_add_member`, `pgrp_iterate`) both add a new member at the
        // head of the group's list and signal from there, and the witness is
        // newer than mise.
        for _ in 0..8 {
            let rest = more();
            let quiet = rest.is_empty();
            received.extend(rest);
            let mut new = received.iter().skip(checked);
            if let Some(at) = new.position(|signal| *signal == libc::SIGCONT) {
                let continued = self.continued.take().is_some();
                if self.resume_with(command, stops) || continued {
                    received.remove(checked + at);
                }
            }
            checked = received.len();
            // None once the witness is gone: a signal is then rather passed
            // on twice than not at all.
            let new = self.ask(command, stops).unwrap_or_default();
            for (seen, new) in seen.iter_mut().zip(new) {
                *seen = seen.saturating_add(new);
            }
            if quiet && new == Counts::default() && self.continued.is_none() {
                break;
            }
        }
        // A command that left mise's group got none of them. If it left or
        // came back meanwhile, passing on one too many beats losing one. One
        // that was back before the first look cannot be told from one that
        // never left, and misses the signal. The witness was asked all the
        // same, so that nothing is left for later.
        if was_outside || outside() {
            self.expected = Default::default();
            return received;
        }
        for (i, signal) in FORWARDED.into_iter().enumerate() {
            let new = seen[i] > 0;
            let expected = self.expected[i].take().filter(|at| at.elapsed() < LATE);
            seen[i] = seen[i].saturating_add(expected.is_some().into());
            // mise gets every signal the witness does. If it has none of this
            // kind yet, one of its threads is about to handle it. If it has
            // one, the others merged with it, and expecting more could cost a
            // later signal that is for mise alone.
            if seen[i] > 0 && !received.contains(&signal) {
                self.expected[i] = if new { Some(Instant::now()) } else { expected };
            }
        }
        received.retain(|signal| {
            let Some(seen) = index(*signal).and_then(|i| seen.get_mut(i)) else {
                return true;
            };
            let alone = *seen == 0;
            *seen = seen.saturating_sub(1);
            alone
        });
        received
    }

    /// The signals the witness has received since the last call.
    fn ask(&mut self, command: Pid, stops: &Mutex<()>) -> io::Result<Counts> {
        self.requests.write_all(&[0])?;
        while !poll(self.replies.as_raw_fd())? {
            // It cannot answer while it is stopped. mise runs again, so it was
            // sent a SIGCONT, but may not have seen it yet.
            if self.resume_with(command, stops) {
                self.continued = Some(Instant::now());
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

    /// When the whole group was stopped and then only mise continued,
    /// continue the command and the witness. Returns whether that was so.
    /// mise looks at the command's stops under the same lock, so it sees
    /// either both stopped or the command running.
    fn resume_with(&mut self, command: Pid, stops: &Mutex<()>) -> bool {
        let _stops = stops.lock().unwrap();
        if !is_stopped(self.pid()) {
            return false;
        }
        let _ = kill_process(command, rustix::process::Signal::CONT);
        if kill_process(self.pid(), rustix::process::Signal::CONT).is_ok() {
            self.resumed = self.resumed.saturating_add(1);
        }
        true
    }

    pub(super) fn pid(&self) -> Pid {
        Pid::from_child(&self.child)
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

/// Have the kernel hand mise the signals it was already sent but no thread
/// has taken yet: unblocking a pending signal delivers it before returning.
pub(super) fn deliver_pending() {
    let mut mask = SigSet::empty();
    if pthread_sigmask(
        SigmaskHow::SIG_BLOCK,
        Some(&forwarded_set()),
        Some(&mut mask),
    )
    .is_ok()
    {
        let _ = pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&mask), None);
    }
}

/// Whether there is an answer within 100 ms. Async-signal-safe.
fn poll(replies: RawFd) -> io::Result<bool> {
    let deadline = Instant::now() + Duration::from_millis(100);
    let mut fd = libc::pollfd {
        fd: replies,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        // SAFETY: one valid pollfd, borrowed for the call.
        match unsafe { libc::poll(&mut fd, 1, left.as_millis() as libc::c_int) } {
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

/// Have the witness start over. Runs between fork and exec, so it uses only
/// async-signal-safe calls. A witness that is gone has nothing to forget.
fn forget(requests: RawFd, replies: RawFd, witness: Pid) {
    // SAFETY: only changes this process's disposition, and puts it back.
    unsafe {
        // Writing to a witness that is gone must not end the command.
        let pipe = libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        while exchange(requests, replies, witness) == Ok(true) {}
        libc::signal(libc::SIGPIPE, pipe);
    }
}

/// Ask the witness and drop the answer. Returns whether it had to be
/// continued to answer, and so has a signal more to forget.
fn exchange(requests: RawFd, replies: RawFd, witness: Pid) -> Result<bool, ()> {
    let mut answer = Counts::default();
    let mut len = 0;
    let mut continued = false;
    let interrupted = || io::Error::last_os_error().kind() == io::ErrorKind::Interrupted;
    // SAFETY: the caller keeps both pipes open, and the reads stay in bounds.
    unsafe {
        while libc::write(requests, [0u8].as_ptr().cast(), 1) != 1 {
            if !interrupted() {
                return Err(());
            }
        }
        while len < answer.len() {
            // The witness may have been stopped with the group and only mise
            // continued, and nothing else can continue it yet.
            while !poll(replies).map_err(|_| ())? {
                let _ = kill_process(witness, rustix::process::Signal::CONT);
                continued = true;
            }
            match libc::read(
                replies,
                answer[len..].as_mut_ptr().cast(),
                answer.len() - len,
            ) {
                n if n > 0 => len += n.unsigned_abs(),
                -1 if interrupted() => {}
                _ => return Err(()),
            }
        }
    }
    Ok(continued)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Start a witness, send it `signal`, then start a command after it.
    fn command_starts_after(signal: rustix::process::Signal) {
        let witness = Witness::start().unwrap();
        kill_process(witness.pid(), signal).unwrap();
        // Until it is stopped or gone.
        while waitid(
            WaitId::Pid(witness.pid()),
            WaitIdOptions::STOPPED | WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        )
        .is_err()
        {}
        let mut command = Command::new("true");
        witness.reset_before(&mut command);
        assert!(command.status().unwrap().success());
    }

    #[test]
    fn a_stopped_witness_does_not_block_the_command() {
        command_starts_after(rustix::process::Signal::STOP);
    }

    #[test]
    fn a_dead_witness_does_not_end_the_command() {
        command_starts_after(rustix::process::Signal::KILL);
    }

    /// The group is stopped while mise waits for an answer, and then only
    /// mise continued. It continues the command before it has seen its own
    /// SIGCONT, which must not reach the command as well.
    #[test]
    fn continuing_the_command_uses_up_the_signal_mise_got() {
        let mut witness = Witness::start().unwrap();
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let (command, stops) = (Pid::from_child(&child), Mutex::new(()));
        let pid = witness.pid();
        let mut calls = 0;
        let mut received = vec![libc::SIGUSR1];
        let mut sent = vec![];
        while calls < 2 {
            sent.extend(witness.sent_to_mise_alone(
                std::mem::take(&mut received),
                command,
                &stops,
                || {
                    calls += 1;
                    match calls {
                        1 => {
                            for pid in [command, pid] {
                                kill_process(pid, rustix::process::Signal::STOP).unwrap();
                            }
                            while !is_stopped(pid) {}
                            vec![]
                        }
                        2 => vec![libc::SIGCONT],
                        _ => vec![],
                    }
                },
            ));
        }
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(sent, [libc::SIGUSR1]);
    }
}
