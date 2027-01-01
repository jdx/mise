mod bounded;
pub use bounded::IsolatedCapture;
#[cfg(windows)]
pub mod ctrl_c_group;
#[cfg(unix)]
mod foreground;
#[cfg(target_os = "macos")]
pub use foreground::ForegroundWatch;
mod resource_usage;

#[cfg(unix)]
use crate::output::same_destination;
use crate::output::{eprint_line, print_line};
pub use resource_usage::{ResourceUsage, UsageRecorder};
#[cfg(unix)]
use std::collections::HashSet;
use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fmt::{Debug, Display, Formatter};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
#[cfg(panic = "abort")]
use std::sync::TryLockError;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::process::CommandExt;

use crate::redactions::Redactor;
use duct::{Expression, IntoExecutablePath};
use jdx_err::Result;
use jdx_err::{Context, bail};
#[cfg(not(target_os = "windows"))]
use signal_hook::consts::{SIGHUP, SIGQUIT, SIGTERM, SIGUSR1, SIGUSR2};
#[cfg(not(target_os = "windows"))]
use signal_hook::iterator::Signals;
use std::sync::LazyLock as Lazy;
#[cfg(unix)]
use tokio::io::AsyncRead;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::process::Command;

use crate::env;
use crate::env::PATH_KEY;
use crate::env_value::EnvValue;
use crate::errors::ProcessError::ScriptFailed;
use crate::file::display_path;
use crate::path_env::PathEnv;
use crate::progress::SingleReport;
use mise_settings::Settings;

/// Create a command with any number of of positional arguments
///
/// may be different types (anything that implements [`Into<OsString>`](https://doc.rust-lang.org/std/convert/trait.From.html)).
/// See also the [`cmd`](fn.cmd.html) function, which takes a collection of arguments.
///
/// # Example
///
/// ```ignore
///     use std::path::Path;
///     use mise_util::cmd;
///
///     let arg1 = "foo";
///     let arg2 = "bar".to_owned();
///     let arg3 = Path::new("baz");
///
///     let output = cmd!("echo", arg1, arg2, arg3).read();
///
///     assert_eq!("foo bar baz", output.unwrap());
/// ```
#[macro_export]
macro_rules! cmd {
    ( $program:expr $(, $arg:expr )* $(,)? ) => {
        {
            use std::ffi::OsString;
            let args: std::vec::Vec<OsString> = std::vec![$( Into::<OsString>::into($arg) ),*];
            $crate::cmd::cmd($program, args)
        }
    };
}

/// Create a command with any number of of positional arguments, which may be
/// different types (anything that implements
/// [`Into<OsString>`](https://doc.rust-lang.org/std/convert/trait.From.html)).
/// See also the [`cmd`](fn.cmd.html) function, which takes a collection of
/// arguments.
///
/// # Example
///
/// ```ignore
///     use std::path::Path;
///     use mise_util::cmd;
///
///     let arg1 = "foo";
///     let arg2 = "bar".to_owned();
///     let arg3 = Path::new("baz");
///
///     let output = cmd!("echo", arg1, arg2, arg3).read();
///
///     assert_eq!("foo bar baz", output.unwrap());
/// ```
pub fn cmd<T, U>(program: T, args: U) -> Expression
where
    T: IntoExecutablePath,
    U: IntoIterator,
    U::Item: Into<OsString>,
{
    let program = program.to_executable();
    let args: Vec<OsString> = args.into_iter().map(Into::<OsString>::into).collect();

    let display_command = std::iter::once(&program)
        .chain(&args)
        .map(|s| shell_escape::escape(s.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ");
    debug!("$ {display_command}");

    duct::cmd(program, args)
}

type OutputObserver<'a> = Box<dyn Fn(&str) + Send + 'a>;

/// The longest line mise reads from a command in one piece. Output with no newline is
/// passed on in pieces of about this size, so a command cannot make mise hold an unbounded
/// line.
const MAX_LINE_BYTES: usize = 1024 * 1024;

/// The longest URL scheme and authority a cut keeps whole, so the URL credential redaction
/// that task logs apply sees `scheme://user:pw@` in one piece.
const URL_AUTHORITY_BYTES: usize = 2048;

/// Like tokio's `Lines`, but a line longer than `max` bytes arrives in pieces. The redactor
/// sees one piece at a time, so where a piece ends is chosen with its match set; see
/// [`Self::cut`].
struct CappedLines<R> {
    reader: R,
    max: usize,
    /// The command's redactor joined with the global one: what every piece is redacted with.
    redactor: Redactor,
    /// How far from `max` a cut may move: the longest secret or a URL authority.
    reach: usize,
    /// Bytes read past the previous cut or newline: the start of the next piece.
    carry: Vec<u8>,
    /// Replace bytes that are not UTF-8 instead of failing the line.
    lossy: bool,
}

impl<R: tokio::io::AsyncBufRead + Unpin> CappedLines<R> {
    fn new(reader: R, redactor: Redactor) -> Self {
        Self::with_max(reader, MAX_LINE_BYTES, redactor)
    }

    fn with_max(reader: R, max: usize, redactor: Redactor) -> Self {
        let reach = redactor.longest_pattern().max(URL_AUTHORITY_BYTES);
        Self {
            reader,
            max,
            redactor,
            reach,
            carry: Vec::new(),
            lossy: false,
        }
    }

    async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        let mut buf = std::mem::take(&mut self.carry);
        // Enough past `max` to see every match a cut near it could touch, and a `\r\n`.
        let want = self.max + 3 * self.reach + 2;
        if !buf.contains(&b'\n') && buf.len() < want {
            (&mut self.reader)
                .take((want - buf.len()) as u64)
                .read_until(b'\n', &mut buf)
                .await?;
        }
        if buf.is_empty() {
            return Ok(None);
        }
        let newline = buf
            .iter()
            .position(|b| *b == b'\n')
            // A line exactly `max` long may end with `\r\n`, one byte past `max`.
            .filter(|at| *at <= self.max || (*at == self.max + 1 && buf[self.max] == b'\r'));
        if let Some(at) = newline {
            self.carry = buf.split_off(at + 1);
            buf.pop();
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
        } else if buf.len() > self.max {
            let cut = self.cut(&buf);
            self.carry = buf.split_off(cut);
            // A cut right before the line's end ends the line there.
            if self.carry.first() == Some(&b'\n') {
                self.carry.remove(0);
                if buf.last() == Some(&b'\r') {
                    buf.pop();
                }
            } else if self.carry.starts_with(b"\r\n") {
                self.carry.drain(..2);
            }
        }
        // Otherwise the output ended without a newline, and `buf` is its last line.
        if self.lossy {
            return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
        }
        String::from_utf8(buf)
            .map(Some)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
    }

    /// Where to end a piece of `buf`, which is longer than `max` and holds no newline in
    /// its first `max` bytes.
    ///
    /// Invariant: a cut never exposes a byte that redacting the whole line would hide. The
    /// matches are the redactor's own (`Redactor::match_spans`, the overlapping matches that
    /// `redact` replaces), so the two cannot drift apart. A cut is safe when every match it
    /// crosses is still covered, on each side, by matches that lie wholly on that side: then
    /// redacting each piece hides exactly the bytes redacting the line hides. (The text can
    /// differ in how many `[redacted]` markers it shows: with `aaaa` registered, a run of
    /// `a` that the line would redact as one is cut at an `aaaa` boundary and redacted per
    /// piece. Keeping such a run whole would let one line grow without bound.) A URL
    /// authority that holds credentials is never cut, so its userinfo is redacted too.
    ///
    /// The cut is the safe character boundary closest below `max`, else the closest above it,
    /// within `reach` of `max`. Matches are found once per cut, in a window of a few times
    /// `reach` around `max`, so the total is linear in the output. If no position in reach is
    /// safe, which takes a chain of distinct overlapping secrets longer than `reach` with no
    /// point where one ends as another starts, the piece ends at `max`.
    fn cut(&self, buf: &[u8]) -> usize {
        let reach = self.reach;
        let from = self.max.saturating_sub(3 * reach);
        let to = (self.max + 3 * reach).min(buf.len());
        let window = &buf[from..to];
        let mut spans: Vec<(usize, usize)> = self
            .redactor
            .match_spans(window)
            .into_iter()
            .map(|(s, e)| (from + s, from + e))
            .collect();
        spans.sort_unstable();
        let urls: Vec<(usize, usize)> = url_authorities(window)
            .map(|(s, e)| (from + s, from + e))
            .collect();
        let longest = self.redactor.longest_pattern();
        // The piece may run to the end of what was read, but not past the line's `\n`.
        let end = buf.len() - usize::from(buf.last() == Some(&b'\n'));
        let boundary = |c: usize| c > 0 && (c == end || (c < end && (buf[c] & 0xC0) != 0x80));
        let below = (self.max.saturating_sub(reach - 1)..=self.max).rev();
        let above = self.max + 1..=(self.max + reach).min(end);
        below
            .chain(above)
            .find(|&c| boundary(c) && cut_is_safe(&spans, &urls, longest, c))
            .unwrap_or_else(|| match std::str::from_utf8(&buf[..self.max]) {
                Err(err) if err.error_len().is_none() => err.valid_up_to(),
                _ => self.max,
            })
    }
}

/// Whether cutting at `c` exposes no byte of a match, given `spans` (sorted, none longer than
/// `longest`) and URL authorities `urls`. See [`CappedLines::cut`].
fn cut_is_safe(
    spans: &[(usize, usize)],
    urls: &[(usize, usize)],
    longest: usize,
    c: usize,
) -> bool {
    if urls.iter().any(|&(s, e)| s < c && c < e) {
        return false;
    }
    // Only matches starting within `2 * longest` of `c` can cross it or cover one that does.
    let lo = spans.partition_point(|&(s, _)| s + 2 * longest < c);
    let hi = spans.partition_point(|&(s, _)| s < c + longest);
    let near = &spans[lo..hi];
    let left: Vec<(usize, usize)> = near.iter().copied().filter(|&(_, e)| e <= c).collect();
    let right: Vec<(usize, usize)> = near.iter().copied().filter(|&(s, _)| s >= c).collect();
    near.iter()
        .filter(|&&(s, e)| s < c && c < e)
        .all(|&(s, e)| covers(&left, s, c) && covers(&right, c, e))
}

/// Whether `spans`, sorted by start, cover every byte of `from..to`.
fn covers(spans: &[(usize, usize)], from: usize, to: usize) -> bool {
    let mut reached = from;
    for &(s, e) in spans {
        if s > reached {
            break;
        }
        reached = reached.max(e);
    }
    reached >= to
}

/// The `scheme://authority` spans in `buf` whose authority holds credentials (an `@`), each
/// at most [`URL_AUTHORITY_BYTES`] long.
fn url_authorities(buf: &[u8]) -> impl Iterator<Item = (usize, usize)> + '_ {
    buf.windows(3)
        .enumerate()
        .filter(|(_, w)| *w == b"://")
        .filter_map(move |(at, _)| {
            let scheme = buf[..at]
                .iter()
                .rev()
                .take(32)
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
                .count();
            let start = at - scheme;
            let authority = &buf[at + 3..];
            let len = authority
                .iter()
                .take(URL_AUTHORITY_BYTES)
                .position(|b| matches!(b, b'/' | b'?' | b'#') || b.is_ascii_whitespace())
                .unwrap_or(authority.len().min(URL_AUTHORITY_BYTES));
            authority[..len]
                .contains(&b'@')
                .then_some((start, at + 3 + len))
        })
}

fn chain_observers<'a, F: Fn(&str) + Send + 'a>(
    previous: Option<OutputObserver<'a>>,
    next: F,
) -> OutputObserver<'a> {
    match previous {
        Some(previous) => Box::new(move |line| {
            previous(line);
            next(line);
        }),
        None => Box::new(next),
    }
}

/// A spawned child, split into its pipes and the future of its exit.
struct WaitableChild {
    id: u32,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    wait: Pin<Box<dyn Future<Output = std::io::Result<ExitStatus>> + Send>>,
}

impl From<tokio::process::Child> for WaitableChild {
    fn from(mut child: tokio::process::Child) -> Self {
        Self {
            id: child.id().unwrap_or_default(),
            stdin: child.stdin.take(),
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
            wait: Box::pin(async move { child.wait().await }),
        }
    }
}

#[cfg(unix)]
impl WaitableChild {
    /// Wait on a thread of its own, which also reaps the process if the
    /// future is dropped first.
    fn measured(
        mut child: std::process::Child,
        recorder: Arc<UsageRecorder>,
    ) -> std::io::Result<Self> {
        use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
        let id = child.id();
        let stdin = child.stdin.take().map(ChildStdin::from_std).transpose()?;
        let stdout = child.stdout.take().map(ChildStdout::from_std).transpose()?;
        let stderr = child.stderr.take().map(ChildStderr::from_std).transpose()?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        thread::spawn(move || {
            let result = resource_usage::wait4(&child).map(|(status, usage)| {
                recorder.record(usage);
                status
            });
            let _ = tx.send(result);
        });
        Ok(Self {
            id,
            stdin,
            stdout,
            stderr,
            wait: Box::pin(async move { rx.await.map_err(std::io::Error::other)? }),
        })
    }
}

pub struct CmdLineRunner<'a> {
    cmd: Command,
    pr: Option<&'a dyn SingleReport>,
    pr_arc: Option<Arc<Box<dyn SingleReport>>>,
    stdin: Option<String>,
    redactor: Redactor,
    raw: bool,
    /// Refuse raw mode for this one command, however it was requested.
    never_raw: bool,
    raw_stdout_to_stderr: bool,
    pass_signals: bool,
    on_stdout: Option<Box<dyn Fn(String) + Send + 'a>>,
    on_stderr: Option<Box<dyn Fn(String) + Send + 'a>>,
    stderr_as_stdout: bool,
    /// See [`Self::share_output_pipe`].
    #[cfg(unix)]
    share_output_pipe: bool,
    observe_stdout: Option<OutputObserver<'a>>,
    /// Called once, after the process started and before its output is read.
    on_spawn: Option<Box<dyn FnOnce() + Send + 'a>>,
    /// [`SWEEPS`] when the runner was made, to notice one that ran since.
    sweeps_before: usize,
    /// [`FAILURE_SWEEPS`] when the runner was made, see [`Self::register`].
    failure_sweeps_before: usize,
    /// Asked once the process is registered, see [`Self::stop_once_registered_if`].
    stop_check: Option<Box<dyn Fn() -> bool + Send + Sync + 'a>>,
    /// Asked between tries to start a busy executable, see [`Self::stop_waiting_if`].
    stop_waiting_check: Option<Box<dyn Fn() -> bool + Send + Sync + 'a>>,
    /// Set once a spawn was put off for a busy executable.
    waited: bool,
    observe_stderr: Option<OutputObserver<'a>>,
    timeout: Option<Duration>,
    sandbox: Option<crate::sandbox::SandboxConfig>,
    inherit_env: bool,
    stdio: PendingStdio,
    kill_on_drop: bool,
    /// Receives what the process used, see [`Self::record_usage`].
    #[cfg(unix)]
    usage: Option<Arc<UsageRecorder>>,
    /// Left running by [`Self::kill_unspared`], see [`Self::spare_from_failure_kill`].
    spared: bool,
    /// The arguments to show in place of the real ones, see [`Self::display_args`].
    display_args: Option<Vec<String>>,
    /// Indices of the arguments added with `raw_arg`, which a Ctrl+C group
    /// leader has to add the same way.
    #[cfg(windows)]
    raw_args: Vec<usize>,
    /// Whether the spawned process leads a Ctrl+C group (see [`ctrl_c_group`]):
    /// asked for by [`Self::interrupt_on_timeout`], kept only with a timeout.
    #[cfg(windows)]
    ctrl_c_group: bool,
}

/// Stdio for a command, applied when it is spawned. `Command` cannot hand its
/// stdio back, so it is held here for whichever command is finally spawned.
#[derive(Default)]
struct PendingStdio {
    stdin: Option<Stdio>,
    stdout: Option<Stdio>,
    stderr: Option<Stdio>,
}

impl PendingStdio {
    /// What `CmdLineRunner::new` starts with: no stdin, both outputs piped.
    fn defaults() -> Self {
        Self {
            stdin: Some(Stdio::null()),
            stdout: Some(Stdio::piped()),
            stderr: Some(Stdio::piped()),
        }
    }

    fn apply(&mut self, cmd: &mut Command) {
        if let Some(stdin) = self.stdin.take() {
            cmd.stdin(stdin);
        }
        if let Some(stdout) = self.stdout.take() {
            cmd.stdout(stdout);
        }
        if let Some(stderr) = self.stderr.take() {
            cmd.stderr(stderr);
        }
    }
}

const GUARD_RUNNING: u8 = 0;
const GUARD_CANCELLED: u8 = 1;
const GUARD_TIMED_OUT: u8 = 2;

/// How long a timed-out command gets to exit after being asked to (SIGTERM, or
/// Ctrl+C on Windows) before it is killed.
const TIMEOUT_GRACE: Duration = Duration::from_secs(5);

#[cfg(unix)]
fn in_terminal_foreground_pgrp() -> bool {
    let pgrp = nix::unistd::getpgrp();
    nix::unistd::tcgetpgrp(std::io::stdin()) == Ok(pgrp)
        || nix::unistd::tcgetpgrp(std::io::stdout()) == Ok(pgrp)
        || nix::unistd::tcgetpgrp(std::io::stderr()) == Ok(pgrp)
}

/// Whether a SIGINT came from a process (`kill`, `sigqueue`) rather than from
/// the terminal since `kill_all` last looked. Only Linux can tell: macOS gives
/// a terminal Ctrl-C the same `si_code` and a sender pid, just like `kill`.
///
/// A SIGINT that arrives before `kill_all` has handled the previous one must
/// not hide that earlier origin, so the handler only ever sets this and
/// `kill_all` takes it.
///
/// `si_code` doesn't say whom the sender targeted: `kill -INT -<pgid>` also
/// reports SI_USER, so children in that group get the SIGINT twice. Nothing
/// tells the two apart, and a second SIGINT beats none: a child that never
/// gets one keeps mise waiting on it.
#[cfg(target_os = "linux")]
static SIGINT_FROM_PROCESS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

// Unlike the dispatch flag, this survives a sweep between spawn and
// registration. Each foreground child tracks delivery in RunningPid.
#[cfg(target_os = "linux")]
static FOREGROUND_TERMINAL_INT: AtomicBool = AtomicBool::new(false);

/// Watch SIGINT from the signal handler itself: note it for
/// [`crate::cancel::is_cancelled`], and on Linux record where it came from, so
/// `kill_all` still passes on a SIGINT that was sent to mise alone. Call this
/// before handling Ctrl-C.
#[cfg(unix)]
pub fn track_sigint() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: the actions only store to atomics, which is
        // async-signal-safe.
        #[cfg(target_os = "linux")]
        let registered = unsafe {
            signal_hook_registry::register_sigaction(nix::libc::SIGINT, |info| {
                // The terminal sends SI_KERNEL. `kill` sends SI_USER (0),
                // and `sigqueue`, `tgkill` and the like send negative codes.
                FOREGROUND_TERMINAL_INT
                    .store(info.si_code == nix::libc::SI_KERNEL, Ordering::Relaxed);
                if info.si_code <= 0 {
                    SIGINT_FROM_PROCESS.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                crate::cancel::note_signal();
            })
        };
        #[cfg(not(target_os = "linux"))]
        let registered = unsafe {
            signal_hook::low_level::register(
                signal_hook::consts::SIGINT,
                crate::cancel::note_signal,
            )
        };
        if let Err(e) = registered {
            debug!("failed to track SIGINT: {e}");
        }
    });
}

/// Whether the SIGINT `kill_all` is about to pass on has already reached the
/// children that share mise's process group.
#[cfg(unix)]
fn sigint_reached_own_pgrp(consume: bool) -> bool {
    // An outer mise that owns our process group signals all of it with
    // `killpg`, so the children we share it with got that SIGINT directly,
    // however it looks to us. Without this, a nested mise would pass it on a
    // second time. The cost is a `kill -INT` sent to this nested mise alone,
    // which its children never see; the outer mise, whose Ctrl-C reaches us
    // here, is the realistic sender, and nothing in a SIGINT tells the two
    // apart.
    if std::env::var_os(TASK_PGID_MANAGED_ENV).is_some() {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        // A controlling terminal broadcasts to its foreground group even
        // when all three standard streams are redirected. The waiter may
        // also register after the global sweep consumed its signal origin.
        if !consume {
            return FOREGROUND_TERMINAL_INT.load(Ordering::Relaxed);
        }
        if SIGINT_FROM_PROCESS.swap(false, Ordering::Relaxed) {
            return false;
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = consume;
    in_terminal_foreground_pgrp()
}

/// A started command: its PID, and how many mise had started under that PID by
/// then. The system reuses PIDs, so the PID alone can name a later command.
type CommandId = (u32, u32);

/// The processes [`signal_descendants`] asked to stop, by the command they
/// descend from. [`wait_for_descendants`] drops them once they have exited.
#[cfg(unix)]
static STOPPING_DESCENDANTS: Lazy<Mutex<HashMap<CommandId, Stopping>>> =
    Lazy::new(Default::default);

static PID_GENERATIONS: Lazy<Mutex<HashMap<u32, u32>>> = Lazy::new(Default::default);

/// Name the command that has just started under `pid`.
fn claim_pid(pid: u32) -> CommandId {
    let mut generations = PID_GENERATIONS.lock().unwrap();
    let generation = generations.entry(pid).or_default();
    *generation += 1;
    (pid, *generation)
}

/// [`claim_pid`] for a command that is not listed in [`RUNNING_PIDS`]. An entry
/// still there belongs to an earlier command, which can no longer remove it.
#[cfg(unix)]
fn claim_untracked_pid(pid: u32) -> CommandId {
    let mut pids = RUNNING_PIDS.lock().unwrap();
    pids.remove(&pid);
    claim_pid(pid)
}

/// The newest command started under `pid`.
fn current_command(pid: u32) -> CommandId {
    let generations = PID_GENERATIONS.lock().unwrap();
    (pid, generations.get(&pid).copied().unwrap_or_default())
}

/// What a command being stopped had started. PIDs are kept with their start
/// times: a PID alone may name an unrelated process once its own has exited.
#[cfg(unix)]
struct Stopping {
    /// When the command itself started, or `None` once it is known to have
    /// exited: it was not there to be listed, or it has been reaped.
    command_started: Option<String>,
    /// Start time by PID.
    descendants: HashMap<u32, String>,
}

/// Signal what a command in mise's own process group has started.
///
/// A command whose stdin is a terminal stays in our group (it would be stopped
/// for reading the terminal otherwise), so `killpg` cannot name its tree and
/// signalling its PID leaves its children running. Call this before signalling
/// `pid`: once it exits, its children are no longer known to be its own. Those
/// already recorded are still sent a later SIGKILL.
///
/// Only SIGTERM and SIGKILL are passed down. A terminal's Ctrl-C already reaches
/// the whole group, and a second SIGINT makes some programs force-quit.
///
/// Returns false when the command is known to have exited, so that `pid` must
/// not be signalled: it may name another process by now.
#[cfg(unix)]
fn signal_descendants(pid: u32, signal: nix::sys::signal::Signal) -> bool {
    use nix::sys::signal::Signal::{SIGKILL, SIGTERM};
    if !matches!(signal, SIGTERM | SIGKILL) {
        return true;
    }
    remember_descendants(pid, Some(signal))
}

// A terminal interrupt already reached the whole group. Remember those
// descendants for escalation too, without delivering SIGINT twice.
#[cfg(unix)]
fn remember_descendants(pid: u32, signal: Option<nix::sys::signal::Signal>) -> bool {
    // Held from before the processes are listed until they are recorded, so that
    // a command cannot exit and be waited for in between.
    let mut stopping = STOPPING_DESCENDANTS.lock().unwrap();
    let own_pgrp = nix::unistd::getpgrp();
    let shares_group =
        nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid as i32))) == Ok(own_pgrp);
    let command = current_command(pid);
    let recorded = stopping.get(&command);
    if !shares_group && !stopping.keys().any(|&(recorded, _)| recorded == pid) {
        return true;
    }
    let own_pgrp = own_pgrp.as_raw() as u32;
    let Some(table) = process_table() else {
        // Nothing can be identified. A command with a record may have exited
        // and left its PID to another process, unless it has yet to be reaped;
        // one without is signalled as if it had started nothing.
        return recorded.is_none_or(|r| r.command_started.is_some() && is_unreaped_child(pid));
    };
    let started = table.iter().find(|p| p.pid == pid).map(|p| &p.started);
    let exited = recorded
        .is_some_and(|r| r.command_started.is_none() || started != r.command_started.as_ref());
    let mut targets = HashMap::new();
    if shares_group && !exited {
        for descendant in descendants_in_group(&table, pid, own_pgrp) {
            if let Some(process) = table.iter().find(|p| p.pid == descendant) {
                targets.insert(descendant, process.started.clone());
            }
        }
    }
    if signal == Some(nix::sys::signal::SIGKILL) {
        // Also what an earlier command under this PID left behind, which only
        // this can reach while `terminate_all` is running.
        for (_, record) in stopping.iter().filter(|((of, _), _)| *of == pid) {
            for descendant in still_running(&table, &record.descendants, own_pgrp) {
                targets.insert(descendant, record.descendants[&descendant].clone());
            }
        }
    }
    if targets.is_empty() {
        return !exited;
    }
    // Recorded even without the command's start time: it can exit while the
    // processes are being listed, after its children were read.
    let command_started = match recorded {
        Some(recorded) => recorded.command_started.clone(),
        None => started.cloned(),
    };
    stopping
        .entry(command)
        .or_insert_with(|| Stopping {
            command_started,
            descendants: HashMap::new(),
        })
        .descendants
        .extend(targets.clone());
    if let Some(signal) = signal {
        for target in targets.into_keys() {
            trace!("{signal}: {target}, started by {pid}");
            let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(target as i32), signal);
        }
    }
    !exited
}

/// Whether `pid` is a child of ours that has not been reaped, and so cannot have
/// been given to another process. Asking takes no file descriptor, unlike
/// [`process_table`].
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "freebsd"
))]
fn is_unreaped_child(pid: u32) -> bool {
    use nix::libc;
    // SAFETY: `siginfo_t` is plain data that `waitid` fills in, and `WNOWAIT`
    // leaves the child to be reaped by whoever is waiting for it.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, options) == 0
    }
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "freebsd"
    ))
))]
fn is_unreaped_child(_pid: u32) -> bool {
    false
}

/// SIGKILL what is recorded for `command` without touching its PID, which a
/// later command has taken over.
#[cfg(unix)]
fn kill_recorded_descendants(command: CommandId) {
    signal_recorded(|of| of == command, nix::sys::signal::Signal::SIGKILL);
}

/// Signal what the records of `wanted` commands list, and not the commands
/// themselves. Start times are compared, so only the processes that were
/// recorded are hit.
#[cfg(unix)]
fn signal_recorded(wanted: impl Fn(CommandId) -> bool, signal: nix::sys::signal::Signal) {
    let stopping = STOPPING_DESCENDANTS.lock().unwrap();
    let Some(table) = process_table() else {
        return;
    };
    let own_pgrp = nix::unistd::getpgrp().as_raw() as u32;
    for (_, record) in stopping.iter().filter(|(of, _)| wanted(**of)) {
        for target in still_running(&table, &record.descendants, own_pgrp) {
            let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(target as i32), signal);
        }
    }
}

/// Whether any of `recorded` may still be running: a scan that failed
/// (`table` is `None`) has not shown that they exited.
#[cfg(unix)]
fn may_be_running(table: Option<&[ProcessEntry]>, recorded: &Stopping) -> bool {
    let own_pgrp = nix::unistd::getpgrp().as_raw() as u32;
    table.is_none_or(|table| !still_running(table, &recorded.descendants, own_pgrp).is_empty())
}

/// Whether anything [`signal_descendants`] signalled for `command` is still
/// running.
#[cfg(unix)]
fn has_stopping_descendants(command: CommandId) -> bool {
    // Waits out a `signal_descendants` that is still recording.
    let stopping = STOPPING_DESCENDANTS.lock().unwrap();
    stopping
        .get(&command)
        .is_some_and(|recorded| may_be_running(process_table().as_deref(), recorded))
}

/// Drop the record of what [`signal_descendants`] signalled for `command` once
/// all of it has exited. What outlives the command's own wait stays recorded, for
/// [`CmdLineRunner::terminate_all`] to escalate against. While that is running,
/// every record stays: it holds PIDs across its grace period, and the record is
/// how it knows one now names another process.
#[cfg(unix)]
fn forget_descendants(command: CommandId) {
    // `TERMINATING` is set under this lock, so it cannot start during a removal.
    let mut stopping = STOPPING_DESCENDANTS.lock().unwrap();
    if TERMINATING.load(Ordering::SeqCst) {
        return;
    }
    if stopping
        .get(&command)
        .is_some_and(|recorded| !may_be_running(process_table().as_deref(), recorded))
    {
        stopping.remove(&command);
    }
}

/// Note in the record of `command` that it has been reaped, so that its PID is
/// not signalled again.
#[cfg(unix)]
fn mark_reaped(command: CommandId) {
    if let Some(recorded) = STOPPING_DESCENDANTS.lock().unwrap().get_mut(&command) {
        recorded.command_started = None;
    }
}

/// The PIDs that only a leftover record knows: not among those `listed` in
/// [`RUNNING_PIDS`], and with no command under them still to be reaped. A reaped
/// command is no longer running, and its PID may be another process's by now, so
/// only what its record lists is to be signalled. One not listed and not yet
/// reaped is a raw command, signalled like the listed ones.
#[cfg(unix)]
fn retained_pids(listed: &HashSet<u32>) -> HashSet<u32> {
    let stopping = STOPPING_DESCENDANTS.lock().unwrap();
    let unreaped = |pid| {
        stopping
            .get(&current_command(pid))
            .is_some_and(|recorded| recorded.command_started.is_some())
    };
    stopping
        .keys()
        .map(|command| command.0)
        .filter(|&pid| !listed.contains(&pid) && !unreaped(pid))
        .collect()
}

/// Wait for what [`signal_descendants`] signalled for `command` to exit, so that
/// mise does not report a task as stopped while it is still writing to the
/// terminal. Gives up at `deadline`, which a command with piped output shares
/// with the draining of its pipes.
#[cfg(unix)]
async fn wait_for_descendants(command: CommandId, deadline: Instant) {
    mark_reaped(command);
    while has_stopping_descendants(command) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    forget_descendants(command);
}

/// [`wait_for_descendants`], for a command run without a runtime.
#[cfg(unix)]
fn wait_for_descendants_blocking(command: CommandId, deadline: Instant) {
    mark_reaped(command);
    while has_stopping_descendants(command) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    forget_descendants(command);
}

/// Those of `recorded` still running in the process group `pgrp`. A PID whose
/// start time differs has been reused.
#[cfg(unix)]
fn still_running(table: &[ProcessEntry], recorded: &HashMap<u32, String>, pgrp: u32) -> Vec<u32> {
    table
        .iter()
        .filter(|p| p.pgrp == pgrp && recorded.get(&p.pid) == Some(&p.started))
        .map(|p| p.pid)
        .collect()
}

#[cfg(unix)]
struct ProcessEntry {
    pid: u32,
    ppid: u32,
    pgrp: u32,
    /// Only ever compared for equality: clock ticks since boot on Linux, the
    /// date `ps` prints elsewhere.
    started: String,
}

/// The processes descended from `root` that are in the process group `pgrp`.
/// One that moved to another group left on purpose, as it would escape `killpg`.
#[cfg(unix)]
fn descendants_in_group(table: &[ProcessEntry], root: u32, pgrp: u32) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<&ProcessEntry>> = HashMap::new();
    for process in table {
        children.entry(process.ppid).or_default().push(process);
    }
    let mut found = Vec::new();
    let mut parents = vec![root];
    // Each parent's children are taken once, so a table that changed while it
    // was being read cannot make this loop.
    while let Some(parent) = parents.pop() {
        for child in children.remove(&parent).unwrap_or_default() {
            parents.push(child.pid);
            if child.pgrp == pgrp {
                found.push(child.pid);
            }
        }
    }
    found
}

/// Every running process. Zombies are left out: they have stopped. `None` when
/// the list could not be read in full.
#[cfg(target_os = "linux")]
fn process_table() -> Option<Vec<ProcessEntry>> {
    let mut table = Vec::new();
    for entry in std::fs::read_dir("/proc").ok()? {
        let entry = entry.ok()?;
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        match std::fs::read(entry.path().join("stat")) {
            Ok(stat) => table.extend(parse_stat(pid, &stat)),
            Err(err) if is_gone_or_hidden(&err) => {}
            Err(_) => return None,
        }
    }
    Some(table)
}

/// Whether a failed read of a `/proc/PID/stat` says the process is gone, or is
/// hidden from us and so is not ours. Other failures, such as running out of file
/// descriptors or memory, leave it possibly there.
#[cfg(target_os = "linux")]
fn is_gone_or_hidden(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
    ) || err.raw_os_error() == Some(nix::errno::Errno::ESRCH as i32)
}

#[cfg(target_os = "linux")]
fn parse_stat(pid: u32, stat: &[u8]) -> Option<ProcessEntry> {
    // "pid (comm) state ppid pgrp ..."; comm may itself contain ") ", and need
    // not be UTF-8: the kernel cuts it off mid-character.
    let after_comm = stat.iter().rposition(|&b| b == b')')? + 1;
    let mut fields = std::str::from_utf8(&stat[after_comm..])
        .ok()?
        .split_whitespace();
    if fields.next()? == "Z" {
        return None;
    }
    Some(ProcessEntry {
        pid,
        ppid: fields.next()?.parse().ok()?,
        pgrp: fields.next()?.parse().ok()?,
        // Field 22 of the line; 17 more are skipped to reach it.
        started: fields.nth(16)?.to_string(),
    })
}

/// Every running process. Zombies are left out: they have stopped. `None` when
/// `ps` could not list them.
#[cfg(all(unix, not(target_os = "linux")))]
fn process_table() -> Option<Vec<ProcessEntry>> {
    let output = std::process::Command::new("/bin/ps")
        // One `-o` each: the BSDs read all that follows the first `=` as that
        // column's header.
        .arg("-A")
        .args(["-o", "pid=", "-o", "ppid=", "-o", "pgid="])
        .args(["-o", "state=", "-o", "lstart="])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let table = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let ppid = fields.next()?.parse().ok()?;
            let pgrp = fields.next()?.parse().ok()?;
            if fields.next()?.starts_with('Z') {
                return None;
            }
            Some(ProcessEntry {
                pid,
                ppid,
                pgrp,
                started: fields.collect::<Vec<_>>().join(" "),
            })
        })
        .collect();
    Some(table)
}

#[cfg(unix)]
fn signal_process_tree(pid: u32, signal: nix::sys::signal::Signal) {
    if !signal_descendants(pid, signal) {
        return;
    }
    let pid = nix::unistd::Pid::from_raw(pid as i32);
    if !should_use_pgroup() || nix::sys::signal::killpg(pid, signal).is_err() {
        let _ = nix::sys::signal::kill(pid, signal);
    }
}

/// Those of `pids` for which anything that [`signal_process_tree`] would reach
/// is still running.
#[cfg(unix)]
fn alive_process_trees(pids: &HashSet<u32>) -> HashSet<u32> {
    let mut alive = alive_process_leaders_and_groups(pids);
    // A command that shared mise's group is gone once it exits, though what it
    // started may not be.
    let stopping = STOPPING_DESCENDANTS.lock().unwrap();
    if stopping.keys().any(|(pid, _)| pids.contains(pid)) {
        // One scan for all of them.
        let table = process_table();
        alive.extend(
            stopping
                .iter()
                .filter(|((pid, _), recorded)| {
                    pids.contains(pid) && may_be_running(table.as_deref(), recorded)
                })
                .map(|((pid, _), _)| *pid),
        );
    }
    alive
}

/// Whether sending signal 0 found anything. Only `ESRCH` says it did not: a
/// process we may not signal, such as one run through `sudo`, gives `EPERM`.
#[cfg(unix)]
fn probe_found(probe: nix::Result<()>) -> bool {
    probe != Err(nix::errno::Errno::ESRCH)
}

#[cfg(unix)]
fn alive_process_leaders_and_groups(pids: &HashSet<u32>) -> HashSet<u32> {
    #[cfg(target_os = "linux")]
    if let Some(alive) = alive_process_trees_procfs(pids) {
        return alive;
    }
    pids.iter()
        .copied()
        .filter(|&pid| {
            let pid = nix::unistd::Pid::from_raw(pid as i32);
            (should_use_pgroup() && probe_found(nix::sys::signal::killpg(pid, None)))
                || probe_found(nix::sys::signal::kill(pid, None))
        })
        .collect()
}

/// Signal 0 also reaches zombies, which an init that never reaps keeps around,
/// so read process states instead. `None` when /proc cannot be read in full.
#[cfg(target_os = "linux")]
fn alive_process_trees_procfs(pids: &HashSet<u32>) -> Option<HashSet<u32>> {
    let use_pgroup = should_use_pgroup();
    let entries = std::fs::read_dir("/proc").ok()?;
    let mut alive = HashSet::new();
    for entry in entries {
        let entry = entry.ok()?;
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else {
            continue;
        };
        let stat = match std::fs::read(entry.path().join("stat")) {
            Ok(stat) => stat,
            Err(err) if is_gone_or_hidden(&err) => continue,
            Err(_) => return None,
        };
        // Read as bytes: a name cut off mid-character must not hide a process.
        let Some(process) = parse_stat(pid, &stat) else {
            continue;
        };
        if pids.contains(&pid) {
            alive.insert(pid);
        }
        if use_pgroup && pids.contains(&process.pgrp) {
            alive.insert(process.pgrp);
        }
    }
    Some(alive)
}

/// Commands running in a job object, by the PID of their first process.
///
/// A job holds everything the command starts, however the process tree reports
/// its parents: a Cygwin or MSYS2 `fork` can leave a descendant that `taskkill
/// /T` cannot reach through the parent chain, and that keeps the output pipe
/// open. Ending the job ends it. Closing a job does not end the processes in
/// it, so a command that finishes leaves whatever it started running.
#[cfg(windows)]
static RUNNING_JOBS: Lazy<Mutex<std::collections::HashMap<u32, crate::windows_job::Job>>> =
    Lazy::new(Default::default);

/// Start `cmd` suspended, so [`join_job`] can put it in a job before it can
/// start a process the job would miss. `leader` is whether `cmd` is a Ctrl+C
/// group leader, which already has its own creation flag.
#[cfg(windows)]
fn suspend_for_job(cmd: &mut std::process::Command, leader: bool) {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED};
    let flags = if leader { CREATE_NEW_PROCESS_GROUP } else { 0 };
    cmd.creation_flags(flags | CREATE_SUSPENDED);
}

/// Put a command started by [`suspend_for_job`] in a job, then let it run. A
/// command that cannot join one (it may already be in a job that forbids it)
/// runs outside, and is ended by `taskkill` as before.
///
/// # Safety
///
/// `process` must be the handle of the command with ID `pid`, open for the call.
#[cfg(windows)]
unsafe fn join_job(pid: u32, process: std::os::windows::io::RawHandle) -> std::io::Result<()> {
    use crate::windows_job::{Job, resume};
    // SAFETY: the caller vouches for `process`.
    match Job::tracking().and_then(|job| unsafe { job.assign(process) }.map(|()| job)) {
        Ok(job) => {
            RUNNING_JOBS.lock().unwrap().insert(pid, job);
        }
        Err(err) => debug!("not tracking {pid} in a job: {err}"),
    }
    resume(pid).map_err(|err| {
        // The caller kills the command and never registers it, so nothing else frees the job.
        forget_job(pid);
        std::io::Error::other(err)
    })
}

#[cfg(windows)]
fn forget_job(pid: u32) {
    RUNNING_JOBS.lock().unwrap().remove(&pid);
}

/// End the job a command runs in, returning whether it had one.
#[cfg(windows)]
fn kill_job(pid: u32) -> bool {
    match RUNNING_JOBS.lock().unwrap().get(&pid) {
        Some(job) => {
            job.kill();
            true
        }
        None => false,
    }
}

/// The waits between attempts to spawn a busy executable: 50ms, 100ms, 200ms,
/// 400ms and then every 500ms, for about ten seconds of waiting in all.
///
/// Linux does not run a file that is open for writing, and a child that another
/// job forked while mise was writing this one holds it open until that child's
/// `execve` gets as far as closing it. With a cold page cache the child can
/// spend over a second in there, reading its own program.
struct BusyRetry {
    attempt: u32,
    /// The command's timeout bounds the waiting too.
    deadline: Option<Instant>,
}

impl BusyRetry {
    fn new(timeout: Option<Duration>) -> Self {
        Self {
            attempt: 0,
            deadline: timeout.and_then(|timeout| Instant::now().checked_add(timeout)),
        }
    }

    /// How long to wait before spawning again after `err`, or `None` to report it.
    fn delay(&mut self, err: &std::io::Error) -> Option<Duration> {
        const RETRIES: u32 = 23;
        if !is_etxtbsy(err) || self.attempt >= RETRIES {
            return None;
        }
        let mut delay = Duration::from_millis((50 << self.attempt.min(4)).min(500));
        if let Some(deadline) = self.deadline {
            if self.timed_out() {
                return None;
            }
            delay = delay.min(deadline.saturating_duration_since(Instant::now()));
        }
        self.attempt += 1;
        trace!(
            "retrying spawn after ETXTBSY (attempt {}/{RETRIES})",
            self.attempt
        );
        Some(delay)
    }

    /// Whether the command's time is up, after which nothing is started.
    fn timed_out(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }
}

#[cfg(unix)]
fn is_etxtbsy(err: &std::io::Error) -> bool {
    err.raw_os_error() == Some(nix::errno::Errno::ETXTBSY as i32)
}

#[cfg(not(unix))]
fn is_etxtbsy(_err: &std::io::Error) -> bool {
    false
}

/// Replaces std's "batch file arguments are invalid" with the reason, when that is a line
/// break in an argument to a `.cmd`/`.bat` file. std refuses to spawn those because
/// `cmd.exe` would cut the command line off at the line break, so no quoting can pass it.
pub fn explain_spawn_error(cmd: &std::process::Command, err: std::io::Error) -> std::io::Error {
    if !cfg!(windows) || err.kind() != std::io::ErrorKind::InvalidInput {
        return err;
    }
    match batch_newline_message(Path::new(cmd.get_program()), cmd.get_args()) {
        Some(msg) => std::io::Error::new(err.kind(), msg),
        None => err,
    }
}

/// The argument is named by position only: its value may be a secret.
fn batch_newline_message<'a>(
    program: &Path,
    mut args: impl Iterator<Item = &'a OsStr>,
) -> Option<String> {
    let extension = program.extension()?;
    if !extension.eq_ignore_ascii_case("cmd") && !extension.eq_ignore_ascii_case("bat") {
        return None;
    }
    let position = args.position(|arg| {
        arg.as_encoded_bytes()
            .iter()
            .any(|byte| matches!(byte, b'\r' | b'\n'))
    })?;
    Some(format!(
        "cannot run {}: argument {} contains a line break, which cannot be passed to a batch file \
         (.cmd/.bat). Pass the value on one line, or from a file if the program can read it from one",
        program.display(),
        position + 1,
    ))
}

/// Stop the process `pid` and everything it started.
#[cfg(windows)]
pub fn kill_child_tree(pid: u32) {
    kill_process_tree(pid);
}

#[cfg(windows)]
fn kill_process_tree(pid: u32) {
    if kill_job(pid) {
        return;
    }
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn wait_for_cancel_or_deadline<'a>(
    cvar: &'a Condvar,
    mut guard: MutexGuard<'a, bool>,
    deadline: std::time::Instant,
) -> (MutexGuard<'a, bool>, bool) {
    loop {
        if *guard {
            return (guard, true);
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return (guard, false);
        }
        let (g, result) = cvar.wait_timeout(guard, remaining).unwrap();
        guard = g;
        if result.timed_out() {
            return (guard, false);
        }
    }
}

struct TimeoutGuard {
    state: Arc<AtomicU8>,
    cancel: Arc<(Mutex<bool>, Condvar)>,
    timeout: Duration,
}

impl TimeoutGuard {
    /// `interruptible` is whether `pid` can be asked to stop before it is killed:
    /// always on Unix, and on Windows when it leads a Ctrl+C group.
    fn new(timeout: Duration, pid: u32, interruptible: bool) -> Self {
        let state = Arc::new(AtomicU8::new(GUARD_RUNNING));
        let cancel = Arc::new((Mutex::new(false), Condvar::new()));
        let state_clone = state.clone();
        let cancel_clone = cancel.clone();
        #[cfg(unix)]
        let command = current_command(pid);
        thread::spawn(move || {
            let (lock, cvar) = &*cancel_clone;
            let guard = lock.lock().unwrap();
            let deadline = std::time::Instant::now() + timeout;
            let (guard, cancelled) = wait_for_cancel_or_deadline(cvar, guard, deadline);
            if cancelled {
                return;
            }
            if state_clone
                .compare_exchange(
                    GUARD_RUNNING,
                    GUARD_TIMED_OUT,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                return;
            }
            #[cfg(unix)]
            {
                debug_assert!(interruptible, "Unix can always signal a command");
                // A later command under this PID is not this timeout's to stop.
                if current_command(pid) == command {
                    signal_process_tree(pid, nix::sys::signal::Signal::SIGTERM);
                }
                drop(guard);
                let guard = lock.lock().unwrap();
                let grace_deadline = std::time::Instant::now() + TIMEOUT_GRACE;
                let (_guard, cancelled) = wait_for_cancel_or_deadline(cvar, guard, grace_deadline);
                if !cancelled {
                    if current_command(pid) == command {
                        signal_process_tree(pid, nix::sys::signal::Signal::SIGKILL);
                    } else {
                        kill_recorded_descendants(command);
                    }
                }
            }
            #[cfg(windows)]
            {
                drop(guard);
                // Without a console to raise Ctrl+C on, there is nothing to wait for.
                if interruptible && ctrl_c_group::interrupt(pid) {
                    let guard = lock.lock().unwrap();
                    let grace_deadline = std::time::Instant::now() + TIMEOUT_GRACE;
                    let (_guard, cancelled) =
                        wait_for_cancel_or_deadline(cvar, guard, grace_deadline);
                    if cancelled {
                        return;
                    }
                }
                kill_process_tree(pid);
            }
        });
        Self {
            state,
            cancel,
            timeout,
        }
    }

    fn cancel(&self) {
        self.state
            .compare_exchange(
                GUARD_RUNNING,
                GUARD_CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .ok();
        let (lock, cvar) = &*self.cancel;
        *lock.lock().unwrap() = true;
        cvar.notify_one();
    }

    /// How long the command ran before this guard stopped it, if it did. A command
    /// can exit cleanly on SIGTERM or Ctrl+C, so its exit status cannot tell.
    fn timed_out(&self) -> Option<Duration> {
        (self.state.load(Ordering::Acquire) == GUARD_TIMED_OUT).then_some(self.timeout)
    }
}

/// Whether the timeout had fired by the time the command exited. Taken at exit,
/// not after draining its pipes, which a background process can hold open past
/// the deadline.
fn timed_out_at_exit(guard: Option<&TimeoutGuard>) -> Option<Duration> {
    guard.and_then(TimeoutGuard::timed_out)
}

impl Drop for TimeoutGuard {
    fn drop(&mut self) {
        self.cancel();
    }
}

static OUTPUT_LOCK: Mutex<()> = Mutex::new(());
static RAW_LOCK: Lazy<tokio::sync::RwLock<()>> = Lazy::new(|| tokio::sync::RwLock::new(()));

// The renderer lives in mise-ui. It can lend the terminal to raw children
// without introducing a dependency from the command runner back to the UI.
#[cfg(unix)]
static PAUSE_TERMINAL: std::sync::OnceLock<fn() -> Box<dyn Send>> = std::sync::OnceLock::new();

#[cfg(unix)]
pub fn set_terminal_pause(pause: fn() -> Box<dyn Send>) {
    let _ = PAUSE_TERMINAL.set(pause);
}

// Keep the signalling policy under the same lock as the PID. In particular,
// the Ctrl-C handler and a foreground waiter can race to forward SIGINT.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RunningPid {
    Normal,
    Spared,
    #[cfg(unix)]
    Foreground,
    #[cfg(unix)]
    Supervised,
    #[cfg(unix)]
    Interrupted,
}

static RUNNING_PIDS: Lazy<Mutex<HashMap<u32, RunningPid>>> = Lazy::new(Default::default);
/// Set by [`CmdLineRunner::terminate_all`]; nothing started afterwards may keep running.
static TERMINATING: AtomicBool = AtomicBool::new(false);
/// How often the running commands have been signalled to stop, by `kill_all` or
/// `kill_unspared`.
static SWEEPS: AtomicUsize = AtomicUsize::new(0);

/// Counts the `kill_unspared` sweeps, only ever changed under the [`RUNNING_PIDS`]
/// lock: a command listed after a sweep it should have been part of can then tell
/// that the sweep missed it.
static FAILURE_SWEEPS: AtomicUsize = AtomicUsize::new(0);

/// Held while a command is started on macOS, which cannot create a pipe that is
/// already close-on-exec.
///
/// std creates a pipe there and marks it afterwards. A command that another thread
/// forks in between inherits the pipe for as long as it runs. One of these pipes
/// tells the thread starting a command that its `execve` worked, by being closed:
/// that thread would wait for the other command to end. With two tasks of one run,
/// the first is then neither tracked nor seen to finish until the second ends, and
/// the run hangs if the second is waiting for something the first leads to.
///
/// It is held until the command has been executed, as std returns no sooner.
#[cfg(target_os = "macos")]
static SPAWN_LOCK: Mutex<()> = Mutex::new(());

/// Proof that no other command is being started, see [`SPAWN_LOCK`]. Empty where
/// pipes are created close-on-exec, so that commands can start side by side.
struct SpawnGuard {
    #[cfg(target_os = "macos")]
    _lock: MutexGuard<'static, ()>,
}

/// Keep other commands from being forked while the caller creates pipes or starts
/// a command. Do not wait for anything else while holding it.
fn spawn_guard() -> SpawnGuard {
    SpawnGuard {
        #[cfg(target_os = "macos")]
        _lock: SPAWN_LOCK.lock().unwrap_or_else(|err| err.into_inner()),
    }
}

/// Track a started command for `kill_all`. One that started after
/// `terminate_all` began missed its signals, so it is killed here instead.
fn register_pid(pid: u32, policy: RunningPid) -> CommandId {
    list_pid(pid, policy).0
}

/// [`register_pid`], also returning [`FAILURE_SWEEPS`] as of when the command was
/// listed: those sweeps missed it, and any later one reaches it.
fn list_pid(pid: u32, policy: RunningPid) -> (CommandId, usize) {
    let listed = {
        // Claimed and listed together, so that `kill_unspared` never pairs the
        // new command with the flag of an earlier one.
        let mut pids = RUNNING_PIDS.lock().unwrap();
        pids.insert(pid, policy);
        (claim_pid(pid), FAILURE_SWEEPS.load(Ordering::SeqCst))
    };
    if TERMINATING.load(Ordering::SeqCst) {
        #[cfg(unix)]
        signal_process_tree(pid, nix::sys::signal::SIGKILL);
        #[cfg(windows)]
        kill_process_tree(pid);
    }
    listed
}

#[cfg(all(panic = "abort", unix))]
fn kill_pids_immediately(pids: &HashMap<u32, RunningPid>) {
    let use_pgroup = should_use_pgroup();
    for pid in pids.keys() {
        let pid = nix::unistd::Pid::from_raw(*pid as i32);
        if use_pgroup {
            if nix::sys::signal::killpg(pid, nix::sys::signal::SIGKILL).is_err() {
                let _ = nix::sys::signal::kill(pid, nix::sys::signal::SIGKILL);
            }
        } else {
            let _ = nix::sys::signal::kill(pid, nix::sys::signal::SIGKILL);
        }
    }
}

#[cfg(all(panic = "abort", windows))]
fn kill_pids_immediately(pids: &HashMap<u32, RunningPid>) {
    for pid in pids.keys() {
        // Not blocking on the registry, for the reason `kill_all_on_panic` gives.
        if let Ok(jobs) = RUNNING_JOBS.try_lock()
            && let Some(job) = jobs.get(pid)
        {
            job.kill();
            continue;
        }
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Best-effort synchronous cleanup for the panic hook.
///
/// An aborting panic does not run destructors, and there is no time for the
/// normal TERM/grace-period/KILL sequence. Avoid blocking if the panic occurred
/// while the PID registry was locked; a deadlocked panic hook would prevent the
/// process from ever reaching abort.
#[cfg(panic = "abort")]
pub fn kill_all_on_panic() {
    let pids = match RUNNING_PIDS.try_lock() {
        Ok(pids) => pids,
        Err(TryLockError::Poisoned(err)) => err.into_inner(),
        Err(TryLockError::WouldBlock) => return,
    };
    kill_pids_immediately(&pids);
}

/// Stop tracking a command that has finished.
fn unregister_running_pid(command: CommandId) {
    let pid = command.0;
    {
        let mut pids = RUNNING_PIDS.lock().unwrap();
        // The entry may be a later command's by now.
        if current_command(pid) == command {
            pids.remove(&pid);
        }
    }
    #[cfg(unix)]
    forget_descendants(command);
    #[cfg(windows)]
    forget_job(pid);
}

pub struct RunningPidGuard(Option<CommandId>);

impl RunningPidGuard {
    pub fn new(pid: Option<u32>) -> Self {
        Self(pid.map(|pid| register_pid(pid, RunningPid::Normal)))
    }
}

impl Drop for RunningPidGuard {
    fn drop(&mut self) {
        if let Some(command) = self.0 {
            unregister_running_pid(command);
        }
    }
}

/// Env var set on every spawned child when this mise process is managing
/// process groups (calling setpgid/setsid + killpg). A nested mise that sees this
/// var skips its own setpgid so descendants stay in the outer pgid — that
/// way the outer mise's killpg actually reaches the leaves.
#[cfg(unix)]
const TASK_PGID_MANAGED_ENV: &str = "MISE_TASK_PGID_MANAGED";

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChildProcessIsolation {
    Inherit,
    ProcessGroup,
    Session,
}

#[cfg(unix)]
fn child_process_isolation(
    child_stdin_is_terminal: bool,
    parent_has_terminal: bool,
    is_macos: bool,
) -> ChildProcessIsolation {
    if child_stdin_is_terminal {
        ChildProcessIsolation::Inherit
    } else if is_macos && parent_has_terminal {
        ChildProcessIsolation::Session
    } else {
        ChildProcessIsolation::ProcessGroup
    }
}

#[cfg(unix)]
fn parent_has_terminal() -> bool {
    use std::io::IsTerminal;

    std::io::stdin().is_terminal()
        || std::io::stdout().is_terminal()
        || std::io::stderr().is_terminal()
}

/// Put an ordinary non-raw command in the process tree managed by mise.
///
/// On macOS, a non-interactive zsh child in its own process group can be
/// stopped by job control when it uses process substitution under a
/// controlling terminal (for example, inside tmux). A separate session keeps
/// the child detached from that terminal while preserving the invariant that
/// its PID is also its process group ID for killpg-based cleanup.
#[cfg(unix)]
fn prepare_execute_child(cmd: &mut std::process::Command) {
    if !should_use_pgroup() {
        return;
    }

    cmd.env(TASK_PGID_MANAGED_ENV, "1");
    let parent_has_terminal = parent_has_terminal();
    unsafe {
        cmd.pre_exec(move || {
            // Use BorrowedFd::borrow_raw rather than std::io::stdin() —
            // pre_exec runs post-fork where OnceLock/malloc are not
            // async-signal-safe.
            let stdin = std::os::fd::BorrowedFd::borrow_raw(0);
            let child_stdin_is_terminal = std::io::IsTerminal::is_terminal(&stdin);
            match child_process_isolation(
                child_stdin_is_terminal,
                parent_has_terminal,
                cfg!(target_os = "macos"),
            ) {
                ChildProcessIsolation::Inherit => Ok(()),
                ChildProcessIsolation::ProcessGroup => {
                    let _ = nix::unistd::setpgid(
                        nix::unistd::Pid::from_raw(0),
                        nix::unistd::Pid::from_raw(0),
                    );
                    Ok(())
                }
                ChildProcessIsolation::Session => {
                    nix::unistd::setsid().map(|_| ()).map_err(Into::into)
                }
            }
        });
    }
}

/// True when this mise should isolate spawned children into process groups and
/// `killpg` them for cleanup.
///
/// We skip pgroup management in two cases:
///
/// 1. **Nested under another mise** (env var present). The outer mise is
///    already managing pgroups; if we set our own, the outer's `killpg`
///    can't reach our descendants and either an orchestrator or the
///    user's Ctrl+C leaves orphans behind.
/// 2. **We're the session leader** — i.e. `getsid(0) == getpid()`. This
///    is what Node's `detached: true` (Playwright's `webServer`) does:
///    it calls `setsid` so the orchestrator can `kill(-pgid, SIGKILL)`
///    the whole tree later. If we then create our own pgroups, the
///    orchestrator's tree-kill stops at us and our descendants survive,
///    holding pipes open and hanging the parent.
///
/// In both cases we share whatever pgid we landed in, so the ancestor
/// that owns it can clean us up.
///
/// Cached on first access: `execute()` decides whether to create a managed
/// process group or session at spawn time, and `kill_all()` decides whether to
/// `killpg` at signal time. They must agree — a child placed in its own pgid by
/// `execute()` must be killed via `killpg`, or only the direct PID gets the
/// signal and grandchildren leak. Computing this once removes any chance of
/// the two callers disagreeing if the env later mutates.
#[cfg(unix)]
fn should_use_pgroup() -> bool {
    static CACHED: Lazy<bool> = Lazy::new(|| {
        if std::env::var_os(TASK_PGID_MANAGED_ENV).is_some() {
            return false;
        }
        let me = nix::unistd::getpid();
        if let Ok(sid) = nix::unistd::getsid(None)
            && sid == me
        {
            return false;
        }
        true
    });
    *CACHED
}

/// Put a non-interactive child in the process tree managed by mise.
///
/// On macOS, the process group is an attribute of the command and not a `pre_exec` hook: with a
/// hook, Rust has to start the child with `fork`, which can crash in the child there while another
/// thread is inside a system library, before the command runs. Elsewhere the hook stays, since
/// `posix_spawnp` in glibc doesn't run a script without a `#!` line with `sh`, as `execvp` does.
///
/// Callers must retain a [`RunningPidGuard`] after spawning the command.
pub fn prepare_noninteractive_child(_cmd: &mut std::process::Command) {
    #[cfg(unix)]
    if should_use_pgroup() {
        use std::os::unix::process::CommandExt;
        _cmd.env(TASK_PGID_MANAGED_ENV, "1");
        #[cfg(target_os = "macos")]
        _cmd.process_group(0);
        #[cfg(not(target_os = "macos"))]
        unsafe {
            _cmd.pre_exec(|| {
                let _ = nix::unistd::setpgid(
                    nix::unistd::Pid::from_raw(0),
                    nix::unistd::Pid::from_raw(0),
                );
                Ok(())
            });
        }
    }
}

/// A command for `program` that is going to run in `cwd` with `path` as its `PATH`.
///
/// Rust starts a child with `fork` when its `PATH` is changed and `program` has to be searched
/// for there. [`prepare_noninteractive_child`] says why macOS should not do that, so on macOS this
/// does the search first. The program still sees the name it was called by.
pub(crate) fn command_on_path(program: &str, path: &OsStr, cwd: &Path) -> std::process::Command {
    #[cfg(target_os = "macos")]
    if let Some(found) = find_on_path(program, path, cwd) {
        use std::os::unix::process::CommandExt;
        let mut command = std::process::Command::new(found);
        command.arg0(program);
        return command;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (path, cwd);
    std::process::Command::new(program)
}

/// The file `execvp` runs for `program` in a child with this `path` and `cwd`, where a relative
/// or empty entry counts from `cwd`. `None` for a program that is a path already.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn find_on_path(program: &str, path: &OsStr, cwd: &Path) -> Option<PathBuf> {
    if program.contains('/') {
        return None;
    }
    std::env::split_paths(path)
        .map(|dir| cwd.join(dir).join(program))
        .find(|file| {
            file.is_file()
                && nix::unistd::access(file, nix::unistd::AccessFlags::X_OK).is_ok()
                && !lacks_interpreter(file, cwd)
        })
}

/// Whether `file` is a script whose `#!` line names a program that doesn't exist. `execvp` goes on
/// to the next directory then. A file that can't be read may still be a program that runs.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn lacks_interpreter(file: &Path, cwd: &Path) -> bool {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    let mut head = Vec::new();
    let read = std::fs::File::open(file).and_then(|file| file.take(512).read_to_end(&mut head));
    if read.is_err() {
        return false;
    }
    let Some(line) = head.strip_prefix(b"#!") else {
        return false;
    };
    line.split(|byte| *byte == b'\n')
        .next()
        .and_then(|line| {
            line.split(|byte| byte.is_ascii_whitespace())
                .find(|word| !word.is_empty())
        })
        .is_some_and(|interpreter| !cwd.join(OsStr::from_bytes(interpreter)).exists())
}

/// Put a child that runs mise tasks in the process tree managed by mise, isolated the way mise
/// isolates its own task commands: in a process group of its own unless its stdin is a terminal.
///
/// A nested mise then keeps its tasks, raw ones included, in that group, so
/// [`signal_child_tree`] reaches all of them. Callers must retain a [`RunningPidGuard`] after
/// spawning the command.
pub fn prepare_task_child(_cmd: &mut std::process::Command) {
    #[cfg(unix)]
    prepare_execute_child(_cmd);
}

/// Send `signal` to a child prepared with [`prepare_task_child`] and everything in its process
/// group, or to the child alone when it was left in mise's own group.
#[cfg(unix)]
pub fn signal_child_tree(pid: u32, signal: nix::sys::signal::Signal) {
    signal_process_tree(pid, signal);
}

/// Grace period after a child's ExitStatus arrives during which we keep
/// reading its stdout/stderr pipes. If a grandchild inherited the pipes
/// and survived (e.g. a nested mise that escaped our pgroup, or an
/// orchestrator's SIGKILL leaving orphans), the readers would otherwise
/// block forever waiting for EOF and the parent would hang. After this
/// deadline we abandon the readers — any tail output is dropped.
const PIPE_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// Extra time the hashing runner gives the readers once `PIPE_DRAIN_TIMEOUT`
/// has passed, so a starved runtime is not mistaken for a held pipe.
const PIPE_DRAIN_GRACE: Duration = Duration::from_secs(1);

/// Maximum amount of stdout retained for commands whose output is hidden
/// behind a progress indicator. The tail is replayed if the command fails.
const FAILURE_OUTPUT_TAIL_BYTES: usize = 64 * 1024;
/// How much of the child's final stderr line the failure carries. Long enough
/// for a loader or compiler diagnostic, short enough to stay on one row.
const STDERR_TAIL_MAX_CHARS: usize = 300;
const FAILURE_OUTPUT_TRUNCATED_NOTICE: &str = "[output truncated; showing last 64 KiB]";

#[derive(Default)]
struct FailureOutputTail {
    lines: VecDeque<String>,
    bytes: usize,
    truncated: bool,
}

impl FailureOutputTail {
    fn push(&mut self, mut line: String) {
        let max_line_bytes = FAILURE_OUTPUT_TAIL_BYTES.saturating_sub(1);
        if line.len() > max_line_bytes {
            let mut start = line.len() - max_line_bytes;
            while !line.is_char_boundary(start) {
                start += 1;
            }
            line = line[start..].to_string();
            self.lines.clear();
            self.bytes = 0;
            self.truncated = true;
        }

        self.bytes = self.bytes.saturating_add(line.len().saturating_add(1));
        self.lines.push_back(line);
        while self.bytes > FAILURE_OUTPUT_TAIL_BYTES {
            if let Some(line) = self.lines.pop_front() {
                self.bytes = self.bytes.saturating_sub(line.len().saturating_add(1));
                self.truncated = true;
            } else {
                break;
            }
        }
    }

    fn into_output(mut self) -> Vec<(String, OutputSource)> {
        if self.truncated {
            self.lines
                .push_front(FAILURE_OUTPUT_TRUNCATED_NOTICE.to_string());
        }
        self.lines
            .into_iter()
            .map(|line| (line, OutputSource::Stdout))
            .collect()
    }
}

enum HashedProcessOutput {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    ReadError(&'static str, std::io::Error),
}

#[cfg(unix)]
async fn read_capped<R: AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> std::io::Result<(Vec<u8>, usize)> {
    let mut kept = Vec::new();
    let mut total = 0usize;
    let mut buffer = [0; 8192];
    loop {
        let len = reader.read(&mut buffer).await?;
        if len == 0 {
            break;
        }
        total = total.saturating_add(len);
        let remaining = max_bytes.saturating_sub(kept.len());
        kept.extend_from_slice(&buffer[..len.min(remaining)]);
    }
    Ok((kept, total))
}

impl<'a> CmdLineRunner<'a> {
    fn failure_output_tail(&self) -> Option<FailureOutputTail> {
        if self.on_stdout.is_none() && (self.pr.is_some() || self.pr_arc.is_some()) {
            Some(FailureOutputTail::default())
        } else {
            None
        }
    }

    pub fn new<P: AsRef<OsStr>>(program: P) -> Self {
        Self {
            cmd: Command::new(program),
            pr: None,
            pr_arc: None,
            stdin: None,
            redactor: Default::default(),
            raw: false,
            never_raw: false,
            raw_stdout_to_stderr: false,
            pass_signals: false,
            on_stdout: None,
            on_stderr: None,
            stderr_as_stdout: false,
            #[cfg(unix)]
            share_output_pipe: false,
            observe_stdout: None,
            on_spawn: None,
            stop_check: None,
            stop_waiting_check: None,
            waited: false,
            sweeps_before: SWEEPS.load(Ordering::SeqCst),
            failure_sweeps_before: FAILURE_SWEEPS.load(Ordering::SeqCst),
            observe_stderr: None,
            timeout: None,
            sandbox: None,
            inherit_env: true,
            stdio: PendingStdio::defaults(),
            kill_on_drop: false,
            #[cfg(unix)]
            usage: None,
            spared: false,
            display_args: None,
            #[cfg(windows)]
            raw_args: Vec::new(),
            #[cfg(windows)]
            ctrl_c_group: false,
        }
    }

    /// Add `mask` to the umask the child inherits, so it creates nothing with those
    /// permissions while a stricter umask still applies. Only the child's umask
    /// changes: this process has other threads creating files.
    #[cfg(unix)]
    pub fn mask_umask(mut self, mask: u32) -> Self {
        use nix::sys::stat::{Mode, umask};
        let mask = Mode::from_bits_truncate(mask as _);
        // SAFETY: umask is async-signal-safe, and the closure does not allocate.
        unsafe {
            self.cmd.pre_exec(move || {
                let inherited = umask(mask);
                umask(inherited | mask);
                Ok(())
            });
        }
        self
    }

    pub fn with_sandbox(mut self, sandbox: crate::sandbox::SandboxConfig) -> Self {
        if sandbox.is_active() {
            self.sandbox = Some(sandbox);
        }
        self
    }

    /// Keep this command running when [`Self::kill_unspared`] stops the others:
    /// a task's `depends_post` cleanup, which a failure elsewhere in the run must
    /// not cut short. Ctrl-C and [`Self::kill_all`] still stop it.
    pub fn spare_from_failure_kill(mut self, spared: bool) -> Self {
        self.spared = spared;
        self
    }

    #[cfg(unix)]
    pub fn kill_all(signal: nix::sys::signal::Signal) {
        Self::kill_where(signal, true);
    }

    /// Like [`Self::kill_all`], but leaves the commands started with
    /// [`Self::spare_from_failure_kill`] running.
    #[cfg(unix)]
    pub fn kill_unspared(signal: nix::sys::signal::Signal) {
        Self::kill_where(signal, false);
    }

    #[cfg(unix)]
    fn kill_where(signal: nix::sys::signal::Signal, kill_spared: bool) {
        SWEEPS.fetch_add(1, Ordering::SeqCst);
        let use_pgroup = should_use_pgroup();
        let own_pgid = nix::unistd::getpgrp();
        let mut pids = RUNNING_PIDS.lock().unwrap();
        if !kill_spared {
            FAILURE_SWEEPS.fetch_add(1, Ordering::SeqCst);
        }
        let already_delivered = signal == nix::sys::signal::SIGINT && sigint_reached_own_pgrp(true);
        for (pid, policy) in pids.iter_mut() {
            if !kill_spared && *policy == RunningPid::Spared {
                continue;
            }
            // A foreground waiter escalates its own interrupt. In particular
            // exit::kill_all sends SIGTERM immediately after the first SIGINT.
            match (*policy, signal) {
                // Registration may fall between the two global dispatches.
                // The waiter forwards to the payload. Signalling its
                // monitor here would immediately tear down the sandbox.
                (RunningPid::Supervised, nix::sys::signal::SIGINT) => continue,
                (RunningPid::Foreground | RunningPid::Supervised, nix::sys::signal::SIGTERM)
                    if crate::cancel::is_cancelled() =>
                {
                    continue;
                }
                // Only the waiter knows if Darwin delivered SIGINT to
                // the group. Never wait for its observer under this lock.
                #[cfg(target_os = "macos")]
                (RunningPid::Foreground, nix::sys::signal::SIGINT)
                    if crate::cancel::is_cancelled() =>
                {
                    continue;
                }
                (RunningPid::Foreground, nix::sys::signal::SIGINT) => {
                    *policy = RunningPid::Interrupted;
                    foreground::interrupt_foreground(*pid, sigint_reached_own_pgrp(false));
                    continue;
                }
                (RunningPid::Interrupted, nix::sys::signal::SIGINT | nix::sys::signal::SIGTERM) => {
                    continue;
                }
                _ => {}
            }
            let pid = *pid as i32;
            let nix_pid = nix::unistd::Pid::from_raw(pid);
            // A terminal Ctrl-C, or an outer mise's `killpg`, already reached
            // children in our pgid. A second SIGINT makes some of them, such
            // as a nested mise or `docker compose`, force-quit instead of
            // shutting down.
            if already_delivered && nix::unistd::getpgid(Some(nix_pid)) == Ok(own_pgid) {
                trace!("{signal}: {pid} already signalled");
                continue;
            }
            if !signal_descendants(pid as u32, signal) {
                continue;
            }
            if use_pgroup {
                trace!("{signal}: pgid {pid}");
                // Each tracked PID is also the leader of its own pgid (set
                // via setpgid(0,0) in pre_exec), so killpg targets the whole
                // descendant tree. Fall back to plain kill where setpgid was
                // skipped (TTY stdin); `signal_descendants` covered the rest.
                if nix::sys::signal::killpg(nix_pid, signal).is_err()
                    && let Err(e) = nix::sys::signal::kill(nix_pid, signal)
                {
                    debug!("Failed to kill cmd {pid}: {e}");
                }
            } else {
                trace!("{signal}: {pid}");
                if let Err(e) = nix::sys::signal::kill(nix_pid, signal) {
                    debug!("Failed to kill cmd {pid}: {e}");
                }
            }
        }
    }

    #[cfg(windows)]
    pub fn kill_all() {
        Self::kill_where(true);
    }

    /// Like [`Self::kill_all`], but leaves the commands started with
    /// [`Self::spare_from_failure_kill`] running.
    #[cfg(windows)]
    pub fn kill_unspared() {
        Self::kill_where(false);
    }

    #[cfg(windows)]
    fn kill_where(kill_spared: bool) {
        SWEEPS.fetch_add(1, Ordering::SeqCst);
        let killers: Vec<_> = {
            let pids = RUNNING_PIDS.lock().unwrap();
            if !kill_spared {
                FAILURE_SWEEPS.fetch_add(1, Ordering::SeqCst);
            }
            pids.iter()
                .filter(|(_, policy)| kill_spared || **policy != RunningPid::Spared)
                .map(|(pid, _)| pid)
                .filter(|pid| !kill_job(**pid))
                .filter_map(|pid| {
                    std::process::Command::new("taskkill")
                        .arg("/F")
                        .arg("/T")
                        .arg("/PID")
                        .arg(pid.to_string())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .inspect_err(|e| warn!("Failed to kill cmd {pid}: {e}"))
                        .ok()
                })
                .collect()
        };
        // Started together and waited on afterwards: a caller that exits as soon
        // as this returns — the Ctrl-C handler does — must not leave a tree it
        // is taking down still standing, and the trees come down concurrently
        // rather than one `taskkill` at a time.
        for mut killer in killers {
            let _ = killer.wait();
        }
    }

    /// Whether [`CmdLineRunner::terminate_all`] has begun, after which a command
    /// is killed as it starts.
    pub fn is_terminating() -> bool {
        TERMINATING.load(Ordering::SeqCst)
    }

    /// Stop every running command the way a per-command timeout does: SIGTERM,
    /// then SIGKILL for whatever has not exited after the grace period. Windows
    /// has no graceful stop yet, so it force-kills the trees at once. Commands
    /// started from here on are killed as they start, for the rest of the process.
    pub async fn terminate_all() {
        {
            // See `forget_descendants`.
            #[cfg(unix)]
            let _records = STOPPING_DESCENDANTS.lock().unwrap();
            TERMINATING.store(true, Ordering::SeqCst);
        }
        #[cfg(unix)]
        {
            // Kept past the leaders' exit: a shell that dies on SIGTERM leaves
            // RUNNING_PIDS while a child ignoring it keeps the group alive.
            let mut pids: HashSet<u32> = RUNNING_PIDS.lock().unwrap().keys().copied().collect();
            let retained = retained_pids(&pids);
            // A command that has finished waiting is no longer listed, but
            // what it left behind is still recorded, and a raw command is
            // never listed.
            pids.extend(STOPPING_DESCENDANTS.lock().unwrap().keys().map(|c| c.0));
            let stop = |pid, signal| {
                if retained.contains(&pid) {
                    signal_recorded(|command| command.0 == pid, signal);
                } else {
                    signal_process_tree(pid, signal);
                }
            };
            for &pid in &pids {
                stop(pid, nix::sys::signal::SIGTERM);
            }
            let deadline = Instant::now() + TIMEOUT_GRACE;
            loop {
                // A tree once seen gone is never signalled again: its ID could
                // by now belong to an unrelated process.
                pids = alive_process_trees(&pids);
                if pids.is_empty() || Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            for &pid in &pids {
                stop(pid, nix::sys::signal::SIGKILL);
            }
        }
        #[cfg(windows)]
        Self::kill_all();
    }

    pub fn stdin<T: Into<Stdio>>(mut self, cfg: T) -> Self {
        self.stdio.stdin = Some(cfg.into());
        self
    }

    pub fn stdout<T: Into<Stdio>>(mut self, cfg: T) -> Self {
        self.stdio.stdout = Some(cfg.into());
        self
    }

    pub fn stderr<T: Into<Stdio>>(mut self, cfg: T) -> Self {
        self.stdio.stderr = Some(cfg.into());
        self
    }

    /// Show `args` instead of the real arguments wherever this command is displayed (its debug
    /// line and errors). For arguments that were escaped after their values were known, such as
    /// a cmd.exe command line: escaping can change a secret's text so the redactor no longer
    /// finds it, so the caller builds the same arguments from redacted values.
    pub fn display_args(mut self, args: Vec<String>) -> Self {
        self.display_args = Some(args);
        self
    }

    pub fn redact(mut self, redactions: impl IntoIterator<Item = String>) -> Self {
        self.redactor = self.redactor.with_additional(redactions);
        self
    }

    /// This command's redactor joined with the global one: every value a line of output may
    /// be redacted for, so [`CappedLines`] cuts a line only where redaction allows.
    fn line_redactor(&self) -> Redactor {
        let global = crate::redactions::GLOBAL_REDACTOR
            .lock()
            .unwrap()
            .patterns_arc();
        if global.is_empty() {
            return self.redactor.clone();
        }
        self.redactor.with_additional(global.iter().cloned())
    }

    pub fn with_on_stdout<F: Fn(String) + Send + 'a>(mut self, on_stdout: F) -> Self {
        self.on_stdout = Some(Box::new(on_stdout));
        self
    }

    pub fn with_on_stderr<F: Fn(String) + Send + 'a>(mut self, on_stderr: F) -> Self {
        self.on_stderr = Some(Box::new(on_stderr));
        self
    }

    /// Give the child one pipe for stdout and stderr when mise's own two
    /// streams go to the same place, so its lines come out in the order it
    /// wrote them: two pipes are read independently and nothing orders them.
    ///
    /// Every line then arrives as stdout, so this is only for callers that
    /// pipe both streams and treat their lines alike. It changes nothing when
    /// mise's streams are redirected apart, or when there is anything to redact:
    /// a secret written in two pieces has to stay on one line to be found, which
    /// a write to the other stream in between would break. A failure's error
    /// then has no "last stderr" to quote: any line it picked might have been
    /// stdout.
    #[cfg(unix)]
    pub fn share_output_pipe(mut self) -> Self {
        self.share_output_pipe = true;
        self
    }

    pub fn stderr_as_stdout(mut self) -> Self {
        self.stderr_as_stdout = true;
        self
    }

    /// Add an observer for each stdout line. Observers compose: one added
    /// later runs after the earlier ones instead of replacing them, so the
    /// task cache and log export can both watch the same stream.
    pub fn with_stdout_observer<F: Fn(&str) + Send + 'a>(mut self, observer: F) -> Self {
        self.observe_stdout = Some(chain_observers(self.observe_stdout.take(), observer));
        self
    }

    /// Add an observer for each stderr line. See [`Self::with_stdout_observer`].
    pub fn with_stderr_observer<F: Fn(&str) + Send + 'a>(mut self, observer: F) -> Self {
        self.observe_stderr = Some(chain_observers(self.observe_stderr.take(), observer));
        self
    }

    /// Stop the command with SIGTERM, as [`Self::kill_unspared`] does, when `stop` says so
    /// once the process is registered. A caller that checked `stop` before the spawn covers
    /// the gap until the process could be signalled: a sweep that ran meanwhile missed it.
    /// It also ends the waiting for a busy executable.
    pub fn stop_once_registered_if<F: Fn() -> bool + Send + Sync + 'a>(mut self, stop: F) -> Self {
        self.stop_check = Some(Box::new(stop));
        self
    }

    /// Give up waiting for a busy executable when `stop` says so. Unlike
    /// [`Self::stop_once_registered_if`], a command that started is left alone. `stop`
    /// reads what has happened so far, so it also sees a failure whose sweep ran
    /// before this runner was made.
    pub fn stop_waiting_if<F: Fn() -> bool + Send + Sync + 'a>(mut self, stop: F) -> Self {
        self.stop_waiting_check = Some(Box::new(stop));
        self
    }

    /// Track the process that has just started as `pid`, and stop it if something
    /// that stops this command happened before it was tracked.
    ///
    /// A process can run for a while before mise gets to track it: the thread that
    /// started it may not be scheduled again at once. A [`Self::kill_unspared`] in
    /// that time cannot see the process, so it is stopped here in its place.
    fn register(&self, pid: u32) -> CommandId {
        let policy = if self.spared {
            RunningPid::Spared
        } else {
            RunningPid::Normal
        };
        let (command, failure_sweeps) = list_pid(pid, policy);
        self.stop_if_missed(pid, failure_sweeps);
        command
    }

    /// Stop a command that has just started if it was to be stopped before it could
    /// be reached. Takes [`FAILURE_SWEEPS`] as of its start.
    fn stop_if_missed(&self, pid: u32, failure_sweeps: usize) {
        if self.missed_failure_kill(failure_sweeps) || self.asked_to_stop() {
            self.stop_started(pid);
        }
    }

    /// Whether a [`Self::kill_unspared`] that this command is not spared from has run
    /// since the runner was made, given the current value of [`FAILURE_SWEEPS`].
    fn missed_failure_kill(&self, failure_sweeps: usize) -> bool {
        !self.spared && failure_sweeps != self.failure_sweeps_before
    }

    /// [`Self::register`], until the returned guard is dropped.
    fn register_guard(&self, pid: Option<u32>) -> RunningPidGuard {
        RunningPidGuard(pid.map(|pid| self.register(pid)))
    }

    /// Whether the callbacks say that the process that has just started must stop,
    /// see [`Self::stop_once_registered_if`].
    ///
    /// A command that waited for its busy executable is held to the rules of that wait
    /// until here: what happened since the last check found no process to signal.
    fn asked_to_stop(&self) -> bool {
        if self.waited {
            self.ensure_not_stopped().is_err()
        } else {
            self.stop_check.as_ref().is_some_and(|stop| stop())
        }
    }

    fn stop_started(&self, pid: u32) {
        #[cfg(unix)]
        signal_process_tree(pid, nix::sys::signal::SIGTERM);
        #[cfg(windows)]
        kill_process_tree(pid);
    }

    /// Run `on_spawn` once the process has started. It does not run when the command is
    /// cancelled first or fails to start, such as a missing program or a permission error.
    pub fn with_on_spawn<F: FnOnce() + Send + 'a>(mut self, on_spawn: F) -> Self {
        self.on_spawn = Some(Box::new(on_spawn));
        self
    }

    /// Whether a stdout observer is attached. Used to decide whether stdout
    /// must stay piped in output modes that would otherwise inherit it.
    pub fn has_stdout_observer(&self) -> bool {
        self.observe_stdout.is_some()
    }

    /// Whether a stderr observer is attached. See [`Self::has_stdout_observer`].
    pub fn has_stderr_observer(&self) -> bool {
        self.observe_stderr.is_some()
    }

    pub fn current_dir<P: AsRef<Path>>(mut self, dir: P) -> Self {
        self.cmd.current_dir(dir);
        self
    }

    pub fn env_clear(mut self) -> Self {
        self.cmd.env_clear();
        self.inherit_env = false;
        self
    }

    /// Must run after environment/cwd configuration and before custom stdio or
    /// pre-exec setup. Sandboxed commands retain their shell and policy target.
    pub fn optimize_inline(mut self, body: &str, forwarded: &[String], enabled: bool) -> Self {
        if self.sandbox.is_none()
            && let Some(command) = crate::inline_command::direct_command(
                self.cmd.as_std(),
                self.inherit_env,
                body,
                forwarded,
                enabled,
            )
        {
            self.cmd = command.into();
            self.stdio = PendingStdio::defaults();
            self.inherit_env = false;
            self.display_args = None;
            #[cfg(windows)]
            self.raw_args.clear();
        }
        self
    }

    pub fn env<K, V>(mut self, key: K, val: V) -> Self
    where
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.cmd.env(key, val);
        self
    }

    pub fn env_remove<K>(mut self, key: K) -> Self
    where
        K: AsRef<OsStr>,
    {
        self.cmd.env_remove(key);
        self
    }

    pub fn envs<I, K, V>(mut self, vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.cmd.envs(vars);
        self.respect_choices()
    }

    pub fn env_values<I, K>(mut self, vars: I) -> Self
    where
        I: IntoIterator<Item = (K, EnvValue)>,
        K: AsRef<OsStr>,
    {
        for (key, value) in vars {
            match value.into_string() {
                Some(value) => self.cmd.env(key, value),
                None => self.cmd.env_remove(key),
            };
        }
        self
    }

    /// Keeps the command from inheriting the certificates or fonts that mise chose for an
    /// activated shell where the user or the project chose others: an environment that is laid
    /// over mise's own cannot say that a variable has to go.
    fn respect_choices(mut self) -> Self {
        if !cfg!(target_os = "macos") || !self.inherit_env {
            return self;
        }
        let set = self.cmd.as_std().get_envs().collect::<HashMap<_, _>>();
        let mut overruling = env::overruling(|name| match set.get(OsStr::new(name)) {
            Some(value) => value.map(OsStr::to_owned),
            None => env::var_os(name),
        });
        // Set for this command: decided with everything that the command gets.
        overruling.retain(|name| !set.contains_key(OsStr::new(name)));
        for name in overruling {
            self.cmd.env_remove(name);
        }
        self
    }

    pub fn prepend_path(mut self, paths: Vec<PathBuf>) -> jdx_err::Result<Self> {
        let existing = self
            .get_env(&PATH_KEY)
            .map(|c| c.to_owned())
            .unwrap_or_else(|| env::var_os(&*PATH_KEY).unwrap());
        let mut path_env = PathEnv::from_iter(env::split_paths(&existing));
        for p in paths {
            path_env.add(p);
        }
        self.cmd.env(&*PATH_KEY, path_env.join());
        Ok(self)
    }

    pub fn get_env(&self, key: &str) -> Option<&OsStr> {
        for (k, v) in self.cmd.as_std().get_envs() {
            if k == key {
                return v;
            }
        }
        None
    }

    pub fn opt_args<S: AsRef<OsStr>>(mut self, arg: &str, values: Option<Vec<S>>) -> Self {
        if let Some(values) = values {
            for value in values {
                self.cmd.arg(arg);
                self.cmd.arg(value);
            }
        }
        self
    }

    pub fn arg<S: AsRef<OsStr>>(mut self, arg: S) -> Self {
        self.cmd.arg(arg.as_ref());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.cmd.args(args);
        self
    }

    /// Append a shell's `flags` followed by an inline command `body`. On Windows,
    /// when this runner's program is `cmd[.exe]` and `flags` contain `/c`|`/k`,
    /// the body is handed to cmd *verbatim* (raw args, one outer quote pair via
    /// [`crate::path::cmd_verbatim_args`]) so inner double quotes survive — the
    /// same fix the inline-task path uses. Otherwise (Unix, or a non-cmd Windows
    /// shell) this is exactly `self.args(flags).arg(body)`. See #9355.
    pub fn cmd_body_args(self, flags: &[String], body: &str) -> Self {
        #[cfg(windows)]
        {
            let program = std::path::PathBuf::from(self.cmd.as_std().get_program());
            let runs_command = flags
                .iter()
                .any(|f| f.eq_ignore_ascii_case("/c") || f.eq_ignore_ascii_case("/k"));
            if crate::path::is_cmd_shell_program(&program) && runs_command {
                let cmd_args = crate::path::cmd_verbatim_args(flags, body, &[]);
                return cmd_args.into_iter().fold(self, |r, a| r.raw_arg(a));
            }
        }
        self.args(flags).arg(body)
    }

    /// Append a single argument to the command line *verbatim*, bypassing the
    /// MSVCRT-style quoting std normally applies on Windows. Required when
    /// spawning `cmd.exe /c <script>`: cmd does not understand the `\"`
    /// escaping std would otherwise emit for inner double quotes, so the script
    /// must reach cmd unquoted. See `TaskExecutor::get_cmd_program_and_args`
    /// and discussion #9355.
    #[cfg(windows)]
    pub fn raw_arg<S: AsRef<OsStr>>(mut self, arg: S) -> Self {
        // tokio's `Command` exposes `raw_arg` as an inherent method, so the
        // `std::os::windows::process::CommandExt` trait import is unnecessary.
        self.raw_args.push(self.cmd.as_std().get_args().len());
        self.cmd.raw_arg(arg);
        self
    }

    pub fn with_pr(mut self, pr: &'a dyn SingleReport) -> Self {
        self.pr = Some(pr);
        self
    }
    pub fn with_pr_arc(mut self, pr: Arc<Box<dyn SingleReport>>) -> Self {
        self.pr_arc = Some(pr);
        self
    }
    pub fn raw(mut self, raw: bool) -> Self {
        self.raw = raw;
        self
    }

    /// Never run this command in raw mode, even when the setting asks for it.
    ///
    /// Raw mode hands the child mise's own stdout and stderr, which is the
    /// point of it, and also means nothing passes through the redactor. For a
    /// command whose arguments carry a credential that is not a trade the
    /// `raw` setting can reasonably be making on the user's behalf: they asked
    /// for unfiltered output, not for a token in their scrollback.
    ///
    /// Deliberately per-command rather than "any runner with redactions".
    /// Tasks register redactions too, and silently moving an interactive task
    /// off raw mode would change what it can do.
    pub fn never_raw(mut self) -> Self {
        self.never_raw = true;
        self
    }

    /// In raw mode, give the child mise's stderr as its stdout too. For a command whose
    /// output is not what the user asked mise to print, which may be read by a program.
    pub fn raw_stdout_to_stderr(mut self, to_stderr: bool) -> Self {
        self.raw_stdout_to_stderr = to_stderr;
        self
    }

    fn raw_stdout(&self) -> Stdio {
        if self.raw_stdout_to_stderr {
            std::io::stderr().into()
        } else {
            Stdio::inherit()
        }
    }

    pub fn with_pass_signals(&mut self) -> &mut Self {
        self.pass_signals = true;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn stdin_string(mut self, input: impl Into<String>) -> Self {
        self.stdio.stdin = Some(Stdio::piped());
        self.stdin = Some(input.into());
        self
    }

    /// Report the process's CPU time and peak memory to `recorder` once it
    /// exits, successfully or not. Only the `execute_async` methods do this,
    /// and only on Unix.
    pub fn record_usage(self, recorder: Arc<UsageRecorder>) -> Self {
        #[cfg(unix)]
        return Self {
            usage: Some(recorder),
            ..self
        };
        #[cfg(not(unix))]
        {
            drop(recorder);
            self
        }
    }

    pub fn execute(mut self) -> Result<()> {
        let read_lock = raw_read_lock_blocking();
        debug!("$ {self}");
        if (Settings::get().raw || self.raw) && !self.never_raw {
            drop(read_lock);
            let _write_lock = raw_write_lock_blocking();
            #[cfg(unix)]
            let _pause = PAUSE_TERMINAL.get().map(|pause| pause());
            return self.execute_raw();
        }
        #[cfg(unix)]
        prepare_execute_child(self.cmd.as_std_mut());
        self.interrupt_on_timeout();
        let mut cp = self
            .spawn_with_etxtbsy_retry()
            .map_err(|err| self.name_missing_program(err))
            .wrap_err_with(|| format!("failed to execute command: {self}"))?;
        let id = cp.id();
        let command = self.register(id);
        trace!("Started process: {id} for {}", self.get_program());
        let (tx, rx) = channel();
        if let Some(stdout) = cp.stdout.take() {
            thread::spawn({
                let name = self.to_string();
                let tx = tx.clone();
                move || {
                    for line in BufReader::new(stdout).lines() {
                        match line {
                            Ok(line) => {
                                let _ = tx.send(ChildProcessOutput::Stdout(line));
                            }
                            Err(e) => warn!("Failed to read stdout for {name}: {e}"),
                        }
                    }
                }
            });
        }
        if let Some(stderr) = cp.stderr.take() {
            thread::spawn({
                let name = self.to_string();
                let tx = tx.clone();
                move || {
                    for line in BufReader::new(stderr).lines() {
                        match line {
                            Ok(line) => {
                                let _ = tx.send(ChildProcessOutput::Stderr(line));
                            }
                            Err(e) => warn!("Failed to read stderr for {name}: {e}"),
                        }
                    }
                }
            });
        }
        if let Some(text) = self.stdin.take() {
            let mut stdin = cp.stdin.take().unwrap();
            thread::spawn(move || {
                stdin.write_all(text.as_bytes()).unwrap();
            });
        }
        #[cfg(not(target_os = "windows"))]
        let mut sighandle = None;
        #[cfg(not(target_os = "windows"))]
        if self.pass_signals && !crate::testing::active() {
            // SIGINT is left to mise's Ctrl-C handler, whose `kill_all`
            // already signals every running command. Forwarding it here too
            // delivered each Ctrl-C twice, which a nested mise (and tools like
            // `docker compose`) take as a second Ctrl-C and force-quit.
            let mut signals = Signals::new([SIGTERM, SIGHUP, SIGQUIT, SIGUSR1, SIGUSR2])?;
            sighandle = Some(signals.handle());
            let tx = tx.clone();
            thread::spawn(move || {
                for sig in &mut signals {
                    let _ = tx.send(ChildProcessOutput::Signal(sig));
                }
            });
        }
        thread::spawn(move || {
            let status = cp.wait().unwrap();
            #[cfg(not(target_os = "windows"))]
            if let Some(sighandle) = sighandle {
                sighandle.close();
            }
            let _ = tx.send(ChildProcessOutput::ExitStatus(status));
        });

        let timeout_guard = self
            .timeout
            .map(|t| TimeoutGuard::new(t, id, self.interruptible()));

        let mut failure_output = self.failure_output_tail();
        // The child's last word, kept for the error itself. The live output is
        // long gone by the time anyone reads `exit code 127`, and under
        // `--quiet` it was never printed at all.
        let mut last_stderr: Option<String> = None;
        let mut status = None;
        let mut timed_out_by_exit = None;
        // Once ExitStatus arrives we set a deadline and switch to recv_timeout
        // so a grandchild that inherited the pipes can't hang us forever
        // waiting for EOF. See PIPE_DRAIN_TIMEOUT.
        let mut drain_deadline: Option<Instant> = None;
        loop {
            let msg = match drain_deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        debug!("pipe drain timeout for {id}, abandoning readers");
                        break;
                    }
                    match rx.recv_timeout(remaining) {
                        Ok(m) => m,
                        Err(RecvTimeoutError::Timeout) => {
                            debug!("pipe drain timeout for {id}, abandoning readers");
                            break;
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                None => match rx.recv() {
                    Ok(m) => m,
                    Err(_) => break,
                },
            };
            match msg {
                ChildProcessOutput::Stdout(line) => {
                    let line = self.redactor.redact(&line);
                    if let Some(output) = &mut failure_output {
                        self.on_stdout(line.clone());
                        output.push(line);
                    } else {
                        self.on_stdout(line);
                    }
                }
                ChildProcessOutput::Stderr(line) => {
                    let line = self.redactor.redact(&line);
                    if !line.trim().is_empty() {
                        last_stderr = Some(line.clone());
                    }
                    if self.stderr_as_stdout
                        && self.on_stderr.is_none()
                        && let Some(output) = &mut failure_output
                    {
                        self.on_stderr(line.clone());
                        output.push(line);
                    } else {
                        self.on_stderr(line);
                    }
                }
                ChildProcessOutput::ExitStatus(s) => {
                    status = Some(s);
                    timed_out_by_exit = timed_out_at_exit(timeout_guard.as_ref());
                    drain_deadline = Some(Instant::now() + PIPE_DRAIN_TIMEOUT);
                }
                #[cfg(not(windows))]
                ChildProcessOutput::Signal(sig) => {
                    let pid = nix::unistd::Pid::from_raw(id as i32);
                    let nix_sig = nix::sys::signal::Signal::try_from(sig).unwrap();
                    if should_use_pgroup() {
                        debug!("Received signal {sig}, forwarding to pgid {id}");
                        if nix::sys::signal::killpg(pid, nix_sig).is_err() {
                            let _ = nix::sys::signal::kill(pid, nix_sig);
                        }
                    } else {
                        debug!("Received signal {sig}, forwarding to {id}");
                        let _ = nix::sys::signal::kill(pid, nix_sig);
                    }
                }
            }
        }
        // Removed after rx loop drains (not inside ExitStatus arm) so kill_all
        // can still reach this PID while output is being processed.
        #[cfg(unix)]
        wait_for_descendants_blocking(
            command,
            drain_deadline.unwrap_or_else(|| Instant::now() + PIPE_DRAIN_TIMEOUT),
        );
        unregister_running_pid(command);
        if let Some(g) = &timeout_guard {
            g.cancel();
        }

        let status = status.unwrap();

        if let Some(duration) = timed_out_by_exit {
            bail!("timed out after {duration:?}");
        }
        if !status.success() {
            let mut output = failure_output.map_or_else(Vec::new, FailureOutputTail::into_output);
            if let Some(line) = last_stderr {
                output.push((line, OutputSource::Stderr));
            }
            self.on_error(output, status)?;
        }

        Ok(())
    }

    pub async fn execute_async(self) -> Result<()> {
        self.execute_async_with_cancel_check(|| false).await
    }

    /// Execute a command while preventing cancellation from being lost between
    /// the pre-spawn check and PID registration.
    pub async fn execute_async_with_cancel_check(
        mut self,
        is_cancelled: impl Fn() -> bool + Send + Sync,
    ) -> Result<()> {
        if is_cancelled() {
            return Err(crate::errors::ProcessError::TaskInterrupted.into());
        }
        let read_lock = raw_read_lock().await;
        debug!("$ {self}");
        if (Settings::get().raw || self.raw) && !self.never_raw {
            drop(read_lock);
            let _write_lock = raw_write_lock().await;
            #[cfg(unix)]
            let _pause = PAUSE_TERMINAL.get().map(|pause| pause());
            return self.execute_raw_async_with_cancel_check(is_cancelled).await;
        }
        #[cfg(unix)]
        prepare_execute_child(self.cmd.as_std_mut());
        self.interrupt_on_timeout();
        #[cfg(unix)]
        let shared_output = self.open_shared_output()?;
        // Both streams arrive on stdout then, and one bad byte must not end it.
        #[cfg(unix)]
        let lossy_stdout = shared_output.is_some();
        #[cfg(not(unix))]
        let lossy_stdout = false;
        let mut cp = match self.spawn_waitable().await {
            Ok(cp) => cp,
            // Cancelled while waiting for a busy executable: it never started.
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted && is_cancelled() => {
                return Err(crate::errors::ProcessError::TaskInterrupted.into());
            }
            Err(err) => {
                return Err(self.name_missing_program(err))
                    .wrap_err_with(|| format!("failed to execute command: {self}"));
            }
        };
        #[cfg(unix)]
        if let Some(reader) = shared_output {
            // The command still holds the write ends; the read sees no end
            // until they are closed.
            self.cmd.stdout(Stdio::null()).stderr(Stdio::null());
            cp.stdout = Some(reader);
        }
        let id = cp.id;
        let command = self.register(id);
        if is_cancelled() {
            #[cfg(unix)]
            signal_process_tree(id, nix::sys::signal::SIGINT);
            #[cfg(windows)]
            kill_process_tree(id);
        }
        trace!("Started process: {id} for {}", self.get_program());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let line_redactor = self.line_redactor();
        if let Some(stdout) = cp.stdout.take() {
            let name = self.to_string();
            let tx = tx.clone();
            let line_redactor = line_redactor.clone();
            tokio::spawn(async move {
                let mut lines = CappedLines::new(TokioBufReader::new(stdout), line_redactor);
                lines.lossy = lossy_stdout;
                loop {
                    match lines.next_line().await {
                        Ok(Some(line)) => {
                            let _ = tx.send(ChildProcessOutput::Stdout(line));
                        }
                        Ok(None) => break,
                        Err(e) => {
                            warn!("Failed to read stdout for {name}: {e}");
                            break;
                        }
                    }
                }
            });
        }
        if let Some(stderr) = cp.stderr.take() {
            let name = self.to_string();
            let tx = tx.clone();
            let line_redactor = line_redactor.clone();
            tokio::spawn(async move {
                let mut lines = CappedLines::new(TokioBufReader::new(stderr), line_redactor);
                loop {
                    match lines.next_line().await {
                        Ok(Some(line)) => {
                            let _ = tx.send(ChildProcessOutput::Stderr(line));
                        }
                        Ok(None) => break,
                        Err(e) => {
                            warn!("Failed to read stderr for {name}: {e}");
                            break;
                        }
                    }
                }
            });
        }
        if let Some(text) = self.stdin.take()
            && let Some(mut stdin) = cp.stdin.take()
        {
            tokio::spawn(async move {
                let _ = stdin.write_all(text.as_bytes()).await;
            });
        }
        // Close a pipe nothing writes to, so a command reading it sees the end.
        drop(cp.stdin.take());
        #[cfg(not(target_os = "windows"))]
        let mut sighandle = None;
        #[cfg(not(target_os = "windows"))]
        if self.pass_signals && !crate::testing::active() {
            // SIGINT is left to mise's Ctrl-C handler; see `execute`.
            let mut signals = Signals::new([SIGTERM, SIGHUP, SIGQUIT, SIGUSR1, SIGUSR2])?;
            sighandle = Some(signals.handle());
            let tx = tx.clone();
            thread::spawn(move || {
                for sig in &mut signals {
                    let _ = tx.send(ChildProcessOutput::Signal(sig));
                }
            });
        }
        drop(tx);

        let timeout_guard = self
            .timeout
            .map(|t| TimeoutGuard::new(t, id, self.interruptible()));
        let mut failure_output = self.failure_output_tail();
        // The child's last word, kept for the error itself. The live output is
        // long gone by the time anyone reads `exit code 127`, and under
        // `--quiet` it was never printed at all.
        let mut last_stderr: Option<String> = None;
        let mut status = None;
        let mut wait = cp.wait;
        loop {
            tokio::select! {
                result = &mut wait, if status.is_none() => {
                    #[cfg(not(target_os = "windows"))]
                    if let Some(sighandle) = sighandle.take() {
                        sighandle.close();
                    }
                    status = Some(result?);
                    break;
                }
                msg = rx.recv() => {
                    let Some(msg) = msg else {
                        if status.is_none() {
                            #[cfg(not(target_os = "windows"))]
                            if let Some(sighandle) = sighandle.take() {
                                sighandle.close();
                            }
                            status = Some(wait.await?);
                        }
                        break;
                    };
                    match msg {
                        ChildProcessOutput::Stdout(line) => {
                            let line = self.redactor.redact(&line);
                            if let Some(output) = &mut failure_output {
                                self.on_stdout(line.clone());
                                output.push(line);
                            } else {
                                self.on_stdout(line);
                            }
                        }
                        ChildProcessOutput::Stderr(line) => {
                            let line = self.redactor.redact(&line);
                            if !line.trim().is_empty() {
                                last_stderr = Some(line.clone());
                            }
                            if self.stderr_as_stdout
                                && self.on_stderr.is_none()
                                && let Some(output) = &mut failure_output
                            {
                                self.on_stderr(line.clone());
                                output.push(line);
                            } else {
                                self.on_stderr(line);
                            }
                        }
                        ChildProcessOutput::ExitStatus(_) => {}
                        #[cfg(not(windows))]
                        ChildProcessOutput::Signal(sig) => {
                            let pid = nix::unistd::Pid::from_raw(id as i32);
                            let nix_sig = nix::sys::signal::Signal::try_from(sig).unwrap();
                            if should_use_pgroup() {
                                debug!("Received signal {sig}, forwarding to pgid {id}");
                                if nix::sys::signal::killpg(pid, nix_sig).is_err() {
                                    let _ = nix::sys::signal::kill(pid, nix_sig);
                                }
                            } else {
                                debug!("Received signal {sig}, forwarding to {id}");
                                let _ = nix::sys::signal::kill(pid, nix_sig);
                            }
                        }
                    }
                }
            }
        }
        let timed_out_by_exit = timed_out_at_exit(timeout_guard.as_ref());
        let drain_deadline = Instant::now() + PIPE_DRAIN_TIMEOUT;
        loop {
            let remaining = drain_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                debug!("pipe drain timeout for {id}, abandoning readers");
                break;
            }
            let msg = match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(msg)) => msg,
                Ok(None) => break,
                Err(_) => {
                    debug!("pipe drain timeout for {id}, abandoning readers");
                    break;
                }
            };
            match msg {
                ChildProcessOutput::Stdout(line) => {
                    let line = self.redactor.redact(&line);
                    if let Some(output) = &mut failure_output {
                        self.on_stdout(line.clone());
                        output.push(line);
                    } else {
                        self.on_stdout(line);
                    }
                }
                ChildProcessOutput::Stderr(line) => {
                    let line = self.redactor.redact(&line);
                    if !line.trim().is_empty() {
                        last_stderr = Some(line.clone());
                    }
                    if self.stderr_as_stdout
                        && self.on_stderr.is_none()
                        && let Some(output) = &mut failure_output
                    {
                        self.on_stderr(line.clone());
                        output.push(line);
                    } else {
                        self.on_stderr(line);
                    }
                }
                ChildProcessOutput::ExitStatus(_) => {}
                #[cfg(not(windows))]
                ChildProcessOutput::Signal(_) => {}
            }
        }
        #[cfg(unix)]
        wait_for_descendants(command, drain_deadline).await;
        unregister_running_pid(command);
        if let Some(g) = &timeout_guard {
            g.cancel();
        }

        let status = status.unwrap();
        if let Some(duration) = timed_out_by_exit {
            bail!("timed out after {duration:?}");
        }
        if !status.success() {
            let mut output = failure_output.map_or_else(Vec::new, FailureOutputTail::into_output);
            if let Some(line) = last_stderr {
                output.push((line, OutputSource::Stderr));
            }
            self.on_error(output, status)?;
        }

        Ok(())
    }

    /// The read end of the one pipe [`Self::share_output_pipe`] asks for, with
    /// its write end set as both of the child's output streams. Set up before the
    /// spawn, so that a failure here leaves no child behind.
    #[cfg(unix)]
    fn open_shared_output(&mut self) -> std::io::Result<Option<tokio::process::ChildStdout>> {
        // Asked of the runner, which also knows the secrets registered for the
        // whole process, such as another task's.
        if !self.share_output_pipe
            || !self.line_redactor().patterns_arc().is_empty()
            || !same_destination()
        {
            return Ok(None);
        }
        let (reader, writer) = {
            let _guard = spawn_guard();
            std::io::pipe()?
        };
        self.stdio.stdout = Some(writer.try_clone()?.into());
        self.stdio.stderr = Some(writer.into());
        let reader = std::process::ChildStdout::from(OwnedFd::from(reader));
        tokio::process::ChildStdout::from_std(reader).map(Some)
    }

    /// Run a command while incrementally hashing its raw stdout and stderr.
    ///
    /// Unlike `read`, this never buffers the complete output in memory. The
    /// combined byte limit also prevents commands that emit indefinitely from
    /// consuming unbounded resources.
    pub async fn execute_hashes_async(self, max_output_bytes: usize) -> Result<(String, String)> {
        self.execute_hashes_async_with_drain_timeout(
            max_output_bytes,
            PIPE_DRAIN_TIMEOUT,
            PIPE_DRAIN_GRACE,
        )
        .await
    }

    async fn execute_hashes_async_with_drain_timeout(
        mut self,
        max_output_bytes: usize,
        pipe_drain_timeout: Duration,
        pipe_drain_grace: Duration,
    ) -> Result<(String, String)> {
        let _read_lock = raw_read_lock().await;
        debug!("$ {self}");
        self.kill_on_drop = true;
        // These commands are non-interactive probes: nothing reads stdin and
        // both output streams are piped. Detaching stdin from the terminal
        // means the child can never need the controlling TTY, so unlike
        // `execute()` we can always create a dedicated process group without
        // risking SIGTTIN. That guarantee matters here — cleanup on timeout,
        // an output-limit breach, or a stuck pipe relies on `killpg` reaching
        // descendants, not just the direct child.
        self.stdio.stdin = Some(Stdio::null());
        prepare_noninteractive_child(self.cmd.as_std_mut());
        self.interrupt_on_timeout();
        let mut cp = self
            .spawn_async_with_etxtbsy_retry()
            .await
            .map_err(|err| self.name_missing_program(err))
            .wrap_err_with(|| format!("failed to execute command: {self}"))?;
        let id = cp.id().unwrap_or_default();
        let _running_pid = self.register_guard(cp.id());
        trace!("Started process: {id} for {}", self.get_program());

        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        if let Some(mut stdout) = cp.stdout.take() {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0; 8192];
                loop {
                    match stdout.read(&mut buffer).await {
                        Ok(0) => break,
                        Ok(len) => {
                            if tx
                                .send(HashedProcessOutput::Stdout(buffer[..len].to_vec()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(HashedProcessOutput::ReadError("stdout", err)).await;
                            break;
                        }
                    }
                }
            });
        }
        if let Some(mut stderr) = cp.stderr.take() {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0; 8192];
                loop {
                    match stderr.read(&mut buffer).await {
                        Ok(0) => break,
                        Ok(len) => {
                            if tx
                                .send(HashedProcessOutput::Stderr(buffer[..len].to_vec()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(HashedProcessOutput::ReadError("stderr", err)).await;
                            break;
                        }
                    }
                }
            });
        }
        drop(tx);

        let timeout_guard = self
            .timeout
            .map(|timeout| TimeoutGuard::new(timeout, id, self.interruptible()));
        let mut stdout_hasher = blake3::Hasher::new();
        let mut stderr_hasher = blake3::Hasher::new();
        let mut output_bytes = 0usize;
        let mut consume = |output: HashedProcessOutput| -> Result<()> {
            match output {
                HashedProcessOutput::Stdout(bytes) => {
                    output_bytes = output_bytes.saturating_add(bytes.len());
                    if output_bytes > max_output_bytes {
                        bail!("command output exceeded {max_output_bytes} bytes");
                    }
                    stdout_hasher.update(&bytes);
                }
                HashedProcessOutput::Stderr(bytes) => {
                    output_bytes = output_bytes.saturating_add(bytes.len());
                    if output_bytes > max_output_bytes {
                        bail!("command output exceeded {max_output_bytes} bytes");
                    }
                    stderr_hasher.update(&bytes);
                }
                HashedProcessOutput::ReadError(stream, err) => {
                    bail!("failed to read command {stream}: {err}");
                }
            }
            Ok(())
        };
        let mut status = None;
        let mut wait = Box::pin(cp.wait());
        loop {
            tokio::select! {
                result = &mut wait, if status.is_none() => {
                    status = Some(result?);
                    break;
                }
                output = rx.recv() => {
                    let Some(output) = output else {
                        status = Some(wait.await?);
                        break;
                    };
                    if let Err(err) = consume(output) {
                        #[cfg(unix)]
                        signal_process_tree(id, nix::sys::signal::Signal::SIGKILL);
                        #[cfg(windows)]
                        kill_process_tree(id);
                        let _ = wait.await;
                        return Err(err);
                    }
                }
            }
        }
        let timed_out_by_exit = timed_out_at_exit(timeout_guard.as_ref());
        // The deadline measures wall-clock time, so on a starved machine it can
        // pass while this task and the reader tasks were all unscheduled, with
        // the pipes already closed. When it passes, give the readers one short
        // grace window to deliver what they already have before calling the
        // pipes held.
        let mut drain_deadline = Instant::now() + pipe_drain_timeout;
        let mut graced = false;
        loop {
            // `timeout` polls the channel before the timer, so output that is
            // already queued wins even when the deadline has passed.
            let remaining = drain_deadline.saturating_duration_since(Instant::now());
            let output = match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(output)) => output,
                Ok(None) => break,
                Err(_) if !graced => {
                    graced = true;
                    drain_deadline = Instant::now() + pipe_drain_grace;
                    continue;
                }
                Err(_) => {
                    #[cfg(unix)]
                    signal_process_tree(id, nix::sys::signal::Signal::SIGKILL);
                    #[cfg(windows)]
                    kill_process_tree(id);
                    bail!("command output pipes did not close within {pipe_drain_timeout:?}");
                }
            };
            if let Err(err) = consume(output) {
                #[cfg(unix)]
                signal_process_tree(id, nix::sys::signal::Signal::SIGKILL);
                #[cfg(windows)]
                kill_process_tree(id);
                return Err(err);
            }
        }

        // Before the timeout is cancelled: one that redirected its output can
        // outlive both pipes, and only the timeout would kill it.
        // The command's identity from when it started: it has been reaped, so
        // its PID may be another's by now.
        #[cfg(unix)]
        if let Some(command) = _running_pid.0 {
            wait_for_descendants(command, drain_deadline).await;
        }
        // Likewise for its own process group, which the shell can leave behind.
        #[cfg(unix)]
        if timed_out_by_exit.is_some() {
            let group = HashSet::from([id]);
            while !alive_process_trees(&group).is_empty() && Instant::now() < drain_deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        if let Some(guard) = &timeout_guard {
            guard.cancel();
        }
        let status = status.expect("command wait must complete");
        if let Some(timeout) = timed_out_by_exit {
            bail!("timed out after {timeout:?}");
        }
        // Signalled, so the status is kept: a run tells a command mise stopped apart
        // from one that failed by it.
        if status.code().is_none() {
            return Err(ScriptFailed(self.get_program(), Some(status), None).into());
        }
        if !status.success() {
            bail!("exited with non-zero status: {status}");
        }
        Ok((
            stdout_hasher.finalize().to_hex().to_string(),
            stderr_hasher.finalize().to_hex().to_string(),
        ))
    }

    /// Run the command and return stdout, even when raw mode is enabled.
    pub async fn read(mut self) -> Result<String> {
        let _read_lock = raw_read_lock().await;
        debug!("$ {self}");
        self.kill_on_drop = true;
        #[cfg(unix)]
        if should_use_pgroup() {
            self.cmd.env(TASK_PGID_MANAGED_ENV, "1");
            unsafe {
                self.cmd.as_std_mut().pre_exec(|| {
                    let stdin = std::os::fd::BorrowedFd::borrow_raw(0);
                    if !std::io::IsTerminal::is_terminal(&stdin) {
                        let _ = nix::unistd::setpgid(
                            nix::unistd::Pid::from_raw(0),
                            nix::unistd::Pid::from_raw(0),
                        );
                    }
                    Ok(())
                });
            }
        }
        let mut cp = self
            .spawn_async_with_etxtbsy_retry()
            .await
            .map_err(|err| self.name_missing_program(err))
            .wrap_err_with(|| format!("failed to execute command: {self}"))?;
        let id = cp.id();
        let _running_pid = self.register_guard(id);
        trace!(
            "Started process: {} for {}",
            id.unwrap_or_default(),
            self.get_program()
        );
        if let Some(text) = self.stdin.take()
            && let Some(mut stdin) = cp.stdin.take()
        {
            tokio::spawn(async move {
                let _ = stdin.write_all(text.as_bytes()).await;
            });
        }

        let wait = cp.wait_with_output();
        let output = match self.timeout {
            Some(timeout) => match tokio::time::timeout(timeout, wait).await {
                Ok(output) => output?,
                Err(_) => bail!("timed out after {timeout:?}"),
            },
            None => wait.await?,
        };

        if !output.status.success() {
            let combined_output = captured_output_lines(&self, &output);
            self.replay_captured_stderr(&combined_output);
            self.on_error(combined_output, output.status)?;
        }

        let stdout = String::from_utf8(output.stdout)
            .wrap_err_with(|| format!("{} produced invalid UTF-8 output", self.get_program()))?;
        Ok(stdout.trim_end().to_string())
    }

    #[cfg(unix)]
    pub async fn read_bounded(mut self, max_output_bytes: usize) -> Result<String> {
        let _read_lock = raw_read_lock().await;
        debug!("$ {self}");
        self.kill_on_drop = true;
        prepare_noninteractive_child(self.cmd.as_std_mut());
        let mut cp = self
            .spawn_async_with_etxtbsy_retry()
            .await
            .map_err(|err| self.name_missing_program(err))
            .wrap_err_with(|| format!("failed to execute command: {self}"))?;
        let id = cp.id().unwrap_or_default();
        let _running_pid = self.register_guard(cp.id());
        if let Some(text) = self.stdin.take()
            && let Some(mut stdin) = cp.stdin.take()
        {
            tokio::spawn(async move {
                let _ = stdin.write_all(text.as_bytes()).await;
            });
        }
        let stdout = cp.stdout.take().expect("stdout must be piped");
        let stderr = cp.stderr.take().expect("stderr must be piped");
        let stdout_task = tokio::spawn(read_capped(stdout, max_output_bytes));
        let stderr_task = tokio::spawn(read_capped(stderr, max_output_bytes));
        let status = match self.timeout {
            Some(timeout) => match tokio::time::timeout(timeout, cp.wait()).await {
                Ok(status) => status?,
                Err(_) => {
                    #[cfg(unix)]
                    signal_process_tree(id, nix::sys::signal::Signal::SIGKILL);
                    #[cfg(windows)]
                    kill_process_tree(id);
                    let _ = cp.wait().await;
                    bail!("timed out after {timeout:?}");
                }
            },
            None => cp.wait().await?,
        };
        let (stdout, stdout_len) = stdout_task.await??;
        let (stderr, stderr_len) = stderr_task.await??;
        if stdout_len.saturating_add(stderr_len) > max_output_bytes {
            bail!("command output exceeded {max_output_bytes} bytes");
        }
        if !status.success() {
            let output = std::process::Output {
                status,
                stdout: stdout.clone(),
                stderr,
            };
            let combined_output = captured_output_lines(&self, &output);
            self.replay_captured_stderr(&combined_output);
            self.on_error(combined_output, output.status)?;
        }
        let stdout = String::from_utf8(stdout)
            .wrap_err_with(|| format!("{} produced invalid UTF-8 output", self.get_program()))?;
        Ok(stdout.trim_end().to_string())
    }

    fn execute_raw(mut self) -> Result<()> {
        // In raw mode, inherit stdio so the child can interact with the terminal
        // directly. Piped stdout/stderr would deadlock if the child produces >64KB
        // of output since nobody reads the pipes.
        if self.stdin.is_none() {
            self.stdio.stdin = Some(Stdio::inherit());
        }
        self.stdio.stdout = Some(self.raw_stdout());
        self.stdio.stderr = Some(Stdio::inherit());
        self.interrupt_on_timeout();
        let mut cp = self
            .spawn_with_etxtbsy_retry()
            .map_err(|err| self.name_missing_program(err))?;
        // Tracked, so that `kill_all` reaches it when a signal or a panic ends
        // mise but did not reach the terminal's process group.
        let running = self.register_guard(Some(cp.id()));
        let timeout_guard = self
            .timeout
            .map(|t| TimeoutGuard::new(t, cp.id(), self.interruptible()));
        #[cfg(unix)]
        let command = current_command(cp.id());
        let status = cp.wait()?;
        let timed_out_by_exit = timed_out_at_exit(timeout_guard.as_ref());
        // Before it is unregistered, which forgets what it left running.
        #[cfg(unix)]
        wait_for_descendants_blocking(command, Instant::now() + PIPE_DRAIN_TIMEOUT);
        // Also forgets its Windows job.
        drop(running);
        if let Some(g) = &timeout_guard {
            g.cancel();
        }
        if let Some(duration) = timed_out_by_exit {
            bail!("timed out after {duration:?}");
        }
        if !status.success() {
            return self.on_error(vec![], status);
        }
        Ok(())
    }

    async fn execute_raw_async_with_cancel_check(
        mut self,
        is_cancelled: impl Fn() -> bool + Send + Sync,
    ) -> Result<()> {
        if self.stdin.is_none() {
            self.stdio.stdin = Some(Stdio::inherit());
        }
        self.stdio.stdout = Some(self.raw_stdout());
        self.stdio.stderr = Some(Stdio::inherit());
        self.interrupt_on_timeout();
        let mut cp = match self.spawn_waitable().await {
            Ok(cp) => cp,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted && is_cancelled() => {
                return Err(crate::errors::ProcessError::TaskInterrupted.into());
            }
            Err(err) => return Err(self.name_missing_program(err).into()),
        };
        // Nothing writes to a piped stdin here; close it as above.
        drop(cp.stdin.take());
        let id = cp.id;
        // Not tracked, but its PID may have been an earlier command's.
        #[cfg(unix)]
        let command = claim_untracked_pid(id);
        self.stop_if_missed(id, FAILURE_SWEEPS.load(Ordering::SeqCst));
        if is_cancelled() {
            #[cfg(unix)]
            signal_process_tree(id, nix::sys::signal::SIGINT);
            #[cfg(windows)]
            kill_process_tree(id);
        }
        let timeout_guard = self
            .timeout
            .map(|t| TimeoutGuard::new(t, id, self.interruptible()));
        let status = cp.wait.await?;
        #[cfg(windows)]
        forget_job(id);
        let timed_out_by_exit = timed_out_at_exit(timeout_guard.as_ref());
        #[cfg(unix)]
        wait_for_descendants(command, Instant::now() + PIPE_DRAIN_TIMEOUT).await;
        if let Some(g) = &timeout_guard {
            g.cancel();
        }
        if let Some(duration) = timed_out_by_exit {
            bail!("timed out after {duration:?}");
        }
        if !status.success() {
            return self.on_error(vec![], status);
        }
        Ok(())
    }

    /// Ask for a Ctrl+C group leader, which only the paths whose [`TimeoutGuard`]
    /// interrupts a timed-out command need.
    #[cfg(windows)]
    fn interrupt_on_timeout(&mut self) {
        self.ctrl_c_group = true;
    }

    #[cfg(unix)]
    fn interrupt_on_timeout(&mut self) {}

    /// Hand the stdio and drop behaviour held on this runner to the command about
    /// to spawn. On Windows a command with a timeout that asked to be interrupted is
    /// spawned through a Ctrl+C group leader, returned here; `self.cmd` stays as is
    /// for error messages.
    fn prepare_spawn(&mut self) -> Option<Command> {
        #[cfg(windows)]
        {
            self.ctrl_c_group &= self.timeout.is_some();
            if self.ctrl_c_group {
                let mut leader = ctrl_c_group::wrap(&self.cmd, self.inherit_env, &self.raw_args);
                self.stdio.apply(&mut leader);
                leader.kill_on_drop(self.kill_on_drop);
                return Some(leader);
            }
        }
        self.stdio.apply(&mut self.cmd);
        self.cmd.kill_on_drop(self.kill_on_drop);
        None
    }

    #[cfg(windows)]
    fn interruptible(&self) -> bool {
        self.ctrl_c_group
    }

    #[cfg(unix)]
    fn interruptible(&self) -> bool {
        true
    }

    /// Fails once a command still waiting for its busy executable must not start
    /// any more: what would have stopped it, had it been running, has happened.
    /// A sweep by [`Self::kill_unspared`] or Ctrl-C reaches only commands that
    /// have a process, and cleanup spared from them still gets to start.
    fn ensure_not_stopped(&self) -> std::io::Result<()> {
        let swept = !self.spared
            && (SWEEPS.load(Ordering::SeqCst) != self.sweeps_before
                || crate::cancel::is_cancelled());
        if swept
            || TERMINATING.load(Ordering::SeqCst)
            || self.stop_check.as_ref().is_some_and(|stop| stop())
            || self.stop_waiting_check.as_ref().is_some_and(|stop| stop())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                crate::errors::StoppedBeforeStart,
            ));
        }
        Ok(())
    }

    /// Spawns the command, then runs the [`Self::with_on_spawn`] callback once it started.
    fn spawn_with_etxtbsy_retry(&mut self) -> std::io::Result<std::process::Child> {
        let child = self.spawn_std_child_with_etxtbsy_retry()?;
        if let Some(on_spawn) = self.on_spawn.take() {
            on_spawn();
        }
        Ok(child)
    }

    /// Retry spawning a process if it fails with ETXTBSY (Text file busy).
    /// This can happen on Linux when executing a binary that was just written/extracted,
    /// as the file descriptor may not be fully closed yet.
    fn spawn_std_child_with_etxtbsy_retry(&mut self) -> std::io::Result<std::process::Child> {
        let mut leader = self.prepare_spawn();
        #[cfg(windows)]
        {
            let is_leader = leader.is_some();
            suspend_for_job(
                leader.as_mut().unwrap_or(&mut self.cmd).as_std_mut(),
                is_leader,
            );
        }
        let mut retry = BusyRetry::new(self.timeout);
        loop {
            let cmd = leader.as_mut().unwrap_or(&mut self.cmd);
            let spawned = {
                let _guard = spawn_guard();
                cmd.as_std_mut().spawn()
            };
            match spawned {
                #[cfg(windows)]
                Ok(mut child) => {
                    use std::os::windows::io::AsRawHandle;
                    // SAFETY: `child` owns the handle, and is the process with this ID.
                    if let Err(err) = unsafe { join_job(child.id(), child.as_raw_handle()) } {
                        let _ = child.kill();
                        return Err(err);
                    }
                    return Ok(child);
                }
                #[cfg(not(windows))]
                Ok(child) => return Ok(child),
                Err(err) => {
                    let Some(delay) = retry.delay(&err) else {
                        return Err(explain_spawn_error(cmd.as_std(), err));
                    };
                    std::thread::sleep(delay);
                    self.waited = true;
                    self.ensure_not_stopped()?;
                    if retry.timed_out() {
                        return Err(explain_spawn_error(
                            leader.as_ref().unwrap_or(&self.cmd).as_std(),
                            err,
                        ));
                    }
                }
            }
        }
    }

    /// Spawns the command for the `execute_async` methods. With a usage
    /// recorder on Unix, mise reaps the process itself: tokio's reaper discards
    /// what `wait4` reports.
    async fn spawn_waitable(&mut self) -> std::io::Result<WaitableChild> {
        #[cfg(unix)]
        if let Some(recorder) = self.usage.clone()
            && !self.kill_on_drop
        {
            let child = self.spawn_std_child_with_async_etxtbsy_retry().await?;
            return WaitableChild::measured(child, recorder);
        }
        let child = self.spawn_async_with_etxtbsy_retry().await?;
        Ok(WaitableChild::from(child))
    }

    /// [`Self::spawn_with_etxtbsy_retry`] for async callers: it yields to the
    /// runtime between attempts.
    #[cfg(unix)]
    async fn spawn_std_child_with_async_etxtbsy_retry(
        &mut self,
    ) -> std::io::Result<std::process::Child> {
        self.prepare_spawn();
        let mut retry = BusyRetry::new(self.timeout);
        let child = loop {
            let spawned = {
                let _guard = spawn_guard();
                self.cmd.as_std_mut().spawn()
            };
            match spawned {
                Ok(child) => break child,
                Err(err) => {
                    let Some(delay) = retry.delay(&err) else {
                        return Err(explain_spawn_error(self.cmd.as_std(), err));
                    };
                    tokio::time::sleep(delay).await;
                    self.waited = true;
                    self.ensure_not_stopped()?;
                    if retry.timed_out() {
                        return Err(explain_spawn_error(self.cmd.as_std(), err));
                    }
                }
            }
        };
        if let Some(on_spawn) = self.on_spawn.take() {
            on_spawn();
        }
        Ok(child)
    }

    /// Spawns the command, then runs the [`Self::with_on_spawn`] callback once it started.
    async fn spawn_async_with_etxtbsy_retry(&mut self) -> std::io::Result<tokio::process::Child> {
        let child = self.spawn_child_with_etxtbsy_retry().await?;
        if let Some(on_spawn) = self.on_spawn.take() {
            on_spawn();
        }
        Ok(child)
    }

    async fn spawn_child_with_etxtbsy_retry(&mut self) -> std::io::Result<tokio::process::Child> {
        let mut leader = self.prepare_spawn();
        #[cfg(windows)]
        {
            let is_leader = leader.is_some();
            suspend_for_job(
                leader.as_mut().unwrap_or(&mut self.cmd).as_std_mut(),
                is_leader,
            );
        }
        let mut retry = BusyRetry::new(self.timeout);
        loop {
            let cmd = leader.as_mut().unwrap_or(&mut self.cmd);
            let spawned = {
                let _guard = spawn_guard();
                cmd.spawn()
            };
            match spawned {
                #[cfg(windows)]
                Ok(mut child) => {
                    // SAFETY: `child` owns the handle, and is the process with this ID.
                    if let (Some(pid), Some(handle)) = (child.id(), child.raw_handle())
                        && let Err(err) = unsafe { join_job(pid, handle) }
                    {
                        let _ = child.start_kill();
                        return Err(err);
                    }
                    return Ok(child);
                }
                #[cfg(not(windows))]
                Ok(child) => return Ok(child),
                Err(err) => {
                    let Some(delay) = retry.delay(&err) else {
                        return Err(explain_spawn_error(cmd.as_std(), err));
                    };
                    tokio::time::sleep(delay).await;
                    self.waited = true;
                    self.ensure_not_stopped()?;
                    if retry.timed_out() {
                        return Err(explain_spawn_error(
                            leader.as_ref().unwrap_or(&self.cmd).as_std(),
                            err,
                        ));
                    }
                }
            }
        }
    }

    /// Prepare sandbox restrictions on the command. Must be called before execute()
    /// when sandbox is configured.
    pub async fn apply_sandbox(&mut self) -> jdx_err::Result<()> {
        let Some(sandbox) = self.sandbox.take() else {
            return Ok(());
        };
        if !sandbox.is_active() {
            return Ok(());
        }

        sandbox.validate_connect_ports()?;

        // Fail early if per-host network filtering is requested
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        sandbox.reject_allow_net()?;
        #[cfg(target_os = "macos")]
        sandbox.reject_unix_sockets()?;

        // Clear the inherited env so the child only sees the filtered vars, which carry the
        // essentials `SandboxConfig::filter_env` keeps (on Windows, `SystemRoot` and the rest
        // of its list). env_clear() also wipes envs explicitly set via .envs(), so save and
        // restore them. macOS does the same when it rebuilds the command for sandbox-exec.
        // `inherit_env` records the clear for whatever rebuilds the command later: on Windows a
        // command with a timeout is started through a Ctrl+C group leader, which would otherwise
        // inherit mise's whole environment and hand it on.
        #[cfg(not(target_os = "macos"))]
        if sandbox.effective_deny_env() {
            let saved: Vec<(std::ffi::OsString, std::ffi::OsString)> = self
                .cmd
                .as_std()
                .get_envs()
                .filter_map(|(k, v)| v.map(|v| (k.to_os_string(), v.to_os_string())))
                .collect();
            self.cmd.env_clear();
            self.inherit_env = false;
            for (k, v) in saved {
                self.cmd.env(k, v);
            }
        }

        #[cfg(target_os = "linux")]
        {
            let initial_program = std::path::PathBuf::from(self.cmd.as_std().get_program());
            // Rules naming a path that does not exist yet get dropped, and the
            // task is then denied. Say so here: pre_exec runs post-fork, where
            // the logger is not available.
            if sandbox.effective_deny_read()
                || sandbox.effective_deny_write()
                || sandbox.effective_deny_unix()
            {
                sandbox.warn_missing_allow_paths();
            }
            // Likewise a kernel that cannot enforce the rules: an error from
            // pre_exec reaches the parent as a bare errno, so refuse it here
            // where the message survives.
            crate::sandbox::landlock_check(&sandbox)?;
            // The child gets a filtered environment, but this process keeps the
            // full one; do not let the child read it back through /proc.
            if sandbox.effective_deny_env() {
                crate::sandbox::hide_environment_from_children()?;
            }
            // Use pre_exec to apply Landlock/seccomp in the child process
            // before it execs the target program. This avoids restricting the mise process.
            let sandbox = sandbox.clone();
            // Read here rather than after fork: it opens and reads the program.
            let executables =
                sandbox.launch_executables(&initial_program, self.cmd.as_std().get_current_dir());
            // the filter also refuses terminal input injection, which every
            // sandbox needs
            let filters = if sandbox.restricts_more_than_env() {
                crate::sandbox::seccomp_build(&sandbox)?
            } else {
                Vec::new()
            };
            unsafe {
                self.cmd.as_std_mut().pre_exec(move || {
                    if sandbox.needs_landlock() {
                        crate::sandbox::landlock_apply(&sandbox, &executables)
                            .map_err(|e| std::io::Error::other(e.to_string()))?;
                    }
                    crate::sandbox::seccomp_install(&filters)
                        .map_err(|e| std::io::Error::other(e.to_string()))
                });
            }
        }

        #[cfg(target_os = "macos")]
        {
            // On macOS, rewrite the command to go through sandbox-exec.
            // Build a new Command that wraps the original through sandbox-exec,
            // preserving stdio, cwd, and env from the original.
            let program = self.cmd.as_std().get_program().to_os_string();
            let args: Vec<String> = self
                .cmd
                .as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let profile =
                crate::sandbox::macos_generate_profile(&sandbox, std::path::Path::new(&program));

            let mut new_cmd = Command::new(crate::sandbox::SANDBOX_EXEC);
            new_cmd.arg("-p").arg(&profile).arg("--").arg(&program);
            for arg in &args {
                new_cmd.arg(arg);
            }
            // Match CmdLineRunner::new() defaults for stdio.
            // execute() reads from piped stdout/stderr; execute_raw() overrides to inherit.
            self.stdio = PendingStdio::defaults();
            if self.stdin.is_some() {
                self.stdio.stdin = Some(Stdio::piped());
            }
            if let Some(dir) = self.cmd.as_std().get_current_dir() {
                new_cmd.current_dir(dir);
            }
            if sandbox.effective_deny_env() {
                new_cmd.env_clear();
                self.inherit_env = false;
            }
            for (k, v) in self.cmd.as_std().get_envs() {
                match v {
                    Some(v) => new_cmd.env(k, v),
                    None => new_cmd.env_remove(k),
                };
            }
            self.cmd = new_cmd;
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        if sandbox.restricts_more_than_env() {
            warn!(
                "sandbox file, network and process restrictions are not supported on this platform, running without them"
            );
        }
        Ok(())
    }

    fn on_stdout(&self, line: String) {
        let _lock = OUTPUT_LOCK.lock().unwrap();
        if let Some(observer) = &self.observe_stdout {
            observer(&line);
        }
        if let Some(on_stdout) = &self.on_stdout {
            on_stdout(line);
            return;
        }
        if let Some(pr) = self
            .pr
            .or(self.pr_arc.as_ref().map(|arc| arc.as_ref().as_ref()))
        {
            if !line.trim().is_empty() {
                pr.set_process_output(line)
            }
        } else {
            let _ = if console::colors_enabled() {
                print_line(format_args!("{line}\x1b[0m"))
            } else {
                print_line(format_args!("{line}"))
            };
        }
    }

    fn on_stderr(&self, line: String) {
        let _lock = OUTPUT_LOCK.lock().unwrap();
        if let Some(observer) = &self.observe_stderr {
            observer(&line);
        }
        if let Some(on_stderr) = &self.on_stderr {
            on_stderr(line);
            return;
        }
        if self.stderr_as_stdout {
            if let Some(pr) = self
                .pr
                .or(self.pr_arc.as_ref().map(|arc| arc.as_ref().as_ref()))
            {
                if !line.trim().is_empty() {
                    pr.set_process_output(line);
                }
            } else {
                let _ = print_line(format_args!("{line}"));
            }
            return;
        }
        match self
            .pr
            .or(self.pr_arc.as_ref().map(|arc| arc.as_ref().as_ref()))
        {
            Some(pr) => {
                if !line.trim().is_empty() {
                    pr.println(line)
                }
            }
            None => {
                let _ = if console::colors_enabled_stderr() {
                    eprint_line(format_args!("{line}\x1b[0m"))
                } else {
                    eprint_line(format_args!("{line}"))
                };
            }
        }
    }

    fn on_error(&self, output: Vec<(String, OutputSource)>, status: ExitStatus) -> Result<()> {
        match self
            .pr
            .or(self.pr_arc.as_ref().map(|arc| arc.as_ref().as_ref()))
        {
            Some(pr) => {
                error!("{} failed", self.get_program());
                if self.on_stdout.is_none() && !pr.shows_process_output() {
                    // Stdout was hidden behind the progress indicator
                    // (pr.set_process_output) so replay it on failure. Only replay
                    // stdout — stderr was already printed during execution
                    // via pr.println. Reporters that already showed stdout as it
                    // arrived would only duplicate it here.
                    let stdout_only: String = output
                        .iter()
                        .filter(|(_, source)| matches!(source, OutputSource::Stdout))
                        .map(|(line, _)| line.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !stdout_only.trim().is_empty() {
                        pr.println(stdout_only);
                    }
                }
            }
            None => {
                // eprintln!("{}", output);
            }
        }
        Err(ScriptFailed(
            self.get_program(),
            Some(status),
            stderr_tail_for_error(&output),
        ))?
    }

    fn replay_captured_stderr(&self, output: &[(String, OutputSource)]) {
        for (line, source) in output {
            if matches!(source, OutputSource::Stderr) {
                self.on_stderr(line.clone());
            }
        }
    }

    fn get_program(&self) -> String {
        display_path(PathBuf::from(self.cmd.as_std().get_program()))
    }

    /// Spawning reports a missing program as a bare "No such file or directory
    /// (os error 2)", which reads like a missing file the command touched. Say
    /// which program was not found. The same error also means a missing working
    /// directory, or a script whose interpreter is missing, so the program is
    /// only named once a lookup on the child's PATH confirms it is absent.
    fn name_missing_program(&self, err: std::io::Error) -> std::io::Error {
        if err.kind() != std::io::ErrorKind::NotFound || !self.program_is_missing() {
            return err;
        }
        let program = self.get_program();
        std::io::Error::new(err.kind(), format!("`{program}` not found: {err}"))
    }

    fn program_is_missing(&self) -> bool {
        let cmd = self.cmd.as_std();
        let cwd = cmd.get_current_dir().map(Path::to_path_buf);
        if cwd.as_deref().is_some_and(|dir| !dir.exists()) {
            return false;
        }
        let Some(cwd) = cwd.or_else(|| std::env::current_dir().ok()) else {
            return false;
        };
        // Spawn looks the program up on the child's PATH when the command sets one.
        let path = cmd
            .get_envs()
            .find(|(key, _)| *key == &**crate::env::PATH_KEY)
            .map_or_else(
                || std::env::var_os(&*crate::env::PATH_KEY),
                |(_, v)| v.map(Into::into),
            );
        which::which_in(cmd.get_program(), path, cwd).is_err()
    }

    fn get_args(&self) -> Vec<String> {
        self.cmd
            .as_std()
            .get_args()
            .map(|s| s.to_string_lossy().to_string())
            .collect::<Vec<_>>()
    }
}

/// Number of threads spinning in [`raw_write_lock_blocking`].
///
/// These helpers poll `try_write`/`try_read` rather than awaiting, because their
/// callers are sync. `try_write` never registers as a waiting writer, so without
/// this counter a steady stream of readers starves them: `try_read` succeeds
/// whenever no writer *currently holds* the lock, which is every time the writer
/// is between polls. Readers check this first and yield to a pending writer, which
/// is what makes an exclusive acquisition finish in bounded time.
static RAW_WRITERS_WAITING: AtomicUsize = AtomicUsize::new(0);

/// Decrements [`RAW_WRITERS_WAITING`] however the writer leaves its loop.
struct RawWriterWaiting;

impl RawWriterWaiting {
    fn new() -> Self {
        RAW_WRITERS_WAITING.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for RawWriterWaiting {
    fn drop(&mut self) {
        RAW_WRITERS_WAITING.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Async counterpart of [`raw_read_lock_blocking`].
///
/// Awaiting `RAW_LOCK` directly would queue behind an *async* writer but not a sync
/// one, whose `try_write` polls tokio never sees. Consulting the counter makes both
/// kinds of writer visible to both kinds of reader.
///
/// Acquires first and re-checks, rather than checking then acquiring: a writer that
/// registers during the gap between those two steps would otherwise be bypassed by a
/// reader that had already passed the check. Releasing the guard on that path leaves
/// only the case where the reader held the lock before the writer arrived, which no
/// amount of gating can avoid — an `RwLock` writer always waits for current readers.
pub async fn raw_read_lock() -> tokio::sync::RwLockReadGuard<'static, ()> {
    loop {
        let guard = RAW_LOCK.read().await;
        if RAW_WRITERS_WAITING.load(Ordering::Acquire) == 0 {
            return guard;
        }
        drop(guard);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Async counterpart of [`raw_write_lock_blocking`]. Registers as a waiting writer so
/// sync readers yield to it, then queues on the lock as usual.
pub async fn raw_write_lock() -> tokio::sync::RwLockWriteGuard<'static, ()> {
    let _waiting = RawWriterWaiting::new();
    RAW_LOCK.write().await
}

/// Take the shared side of [`RAW_LOCK`]. Held while an ordinary command runs, so a
/// `--raw` command (or vfox's `cmd.stream`) waits for it before taking the terminal.
///
/// Yields to a writer already waiting, so exclusive acquisition cannot be starved.
pub fn raw_read_lock_blocking() -> tokio::sync::RwLockReadGuard<'static, ()> {
    loop {
        if let Ok(guard) = RAW_LOCK.try_read() {
            // Acquire-then-verify, for the reason given on `raw_read_lock`.
            if RAW_WRITERS_WAITING.load(Ordering::Acquire) == 0 {
                return guard;
            }
            drop(guard);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Take the exclusive side of [`RAW_LOCK`], blocking until no other command holds
/// it. Used by `--raw` commands and by vfox's `cmd.stream`, which needs the same
/// exclusivity so an interactive plugin child owns the terminal. (#13254)
pub fn raw_write_lock_blocking() -> tokio::sync::RwLockWriteGuard<'static, ()> {
    let _waiting = RawWriterWaiting::new();
    loop {
        if let Ok(guard) = RAW_LOCK.try_write() {
            return guard;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// A command line with registered secrets removed.
///
/// This rendering is not only for logs. `execute` debug-logs it, but it is also
/// formatted into `failed to execute command: {self}`, and that error is
/// printed by the top-level handler, outside the logger. An
/// argument can legitimately carry a credential (a gem `source` authenticates
/// as basic-auth userinfo on the URL), so redacting where the string is built
/// covers every consumer instead of asking each one to remember.
fn display_command(runner: &CmdLineRunner<'_>) -> String {
    let args = match &runner.display_args {
        Some(args) => args.join(" "),
        None => runner.get_args().join(" "),
    };
    crate::redactions::redact_global(&format!("{} {args}", runner.get_program()))
}

impl Display for CmdLineRunner<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", display_command(self))
    }
}

impl Debug for CmdLineRunner<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", display_command(self))
    }
}

/// Tracks whether an output line came from stdout or stderr,
/// so on_error can decide which lines need replaying.
enum OutputSource {
    Stdout,
    Stderr,
}

/// The last thing the child said on stderr, for the error that ends the run.
///
/// One line: an error is rendered on a single row in places like the install
/// summary, and the whole stream was already streamed to the reporter. Callers
/// that route stderr to stdout (`stderr_as_stdout`) replay their output in full
/// instead, so nothing here is the only copy.
fn stderr_tail_for_error(output: &[(String, OutputSource)]) -> Option<String> {
    let line = output
        .iter()
        .rev()
        .find(|(line, source)| matches!(source, OutputSource::Stderr) && !line.trim().is_empty())
        .map(|(line, _)| line.trim())?;
    // By character, not by byte: a diagnostic in a non-ASCII locale would
    // otherwise lose two thirds of its length to UTF-8 encoding.
    let end = line
        .char_indices()
        .nth(STDERR_TAIL_MAX_CHARS)
        .map_or(line.len(), |(index, _)| index);
    if end < line.len() {
        Some(format!("{}…", &line[..end]))
    } else {
        Some(line.to_string())
    }
}

fn captured_output_lines(
    cmd: &CmdLineRunner<'_>,
    output: &std::process::Output,
) -> Vec<(String, OutputSource)> {
    let mut combined = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        combined.push((cmd.redactor.redact(line), OutputSource::Stdout));
    }
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        combined.push((cmd.redactor.redact(line), OutputSource::Stderr));
    }
    combined
}

enum ChildProcessOutput {
    Stdout(String),
    Stderr(String),
    ExitStatus(ExitStatus),
    #[cfg(not(target_os = "windows"))]
    Signal(i32),
}

/// Run a command asynchronously with `kill_on_drop(true)` so that timeouts
/// (via `tokio::time::timeout`) actually terminate the subprocess.
///
/// This variant **clears** the environment and sets only the provided `env` —
/// use it for backends that pass a full env from `dependency_env()`.
/// `program` is `AsRef<OsStr>` rather than `&str` so callers can pass a resolved path
/// straight through — `Backend::spawn_program` returns an `OsString`, and forcing it
/// through `to_string_lossy()` here would mangle a Windows path that is not valid UTF-8.
pub async fn cmd_read_async<P, I, K, V>(program: P, args: &[&str], env: I) -> Result<String>
where
    P: AsRef<OsStr>,
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let program = program.as_ref();
    let display_program = program.to_string_lossy();
    let display_args = args.join(" ");
    debug!("$ {display_program} {display_args}");

    let output = tokio::process::Command::new(program)
        .args(args)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .wrap_err_with(|| format!("failed to execute command: {display_program} {display_args}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "{display_program} {display_args} failed: exit code {}\n{}",
            output.status.code().unwrap_or(-1),
            stderr.trim()
        );
    }

    let stdout = String::from_utf8(output.stdout)
        .wrap_err_with(|| format!("{display_program} produced invalid UTF-8 output"))?;
    Ok(stdout.trim_end().to_string())
}

/// Like [`cmd_read_async`] but **inherits** the current process environment,
/// only adding the provided extra variables on top.
///
/// Use this for core plugins that need the ambient PATH / locale / etc.
pub async fn cmd_read_async_inherited_env<I, K, V>(
    program: &str,
    args: &[&str],
    extra_env: I,
) -> Result<String>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let mut cmd = tokio::process::Command::new(program);
    cmd.envs(extra_env);
    cmd_read_async_command(cmd, program, args).await
}

/// [`cmd_read_async_inherited_env`] for a `program` command the caller has
/// already given its environment and working directory.
pub async fn cmd_read_async_command(
    mut cmd: tokio::process::Command,
    program: &str,
    args: &[&str],
) -> Result<String> {
    let display_args = args.join(" ");
    debug!("$ {program} {display_args}");

    let output = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .wrap_err_with(|| format!("failed to execute command: {program} {display_args}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "{program} {display_args} failed: exit code {}\n{}",
            output.status.code().unwrap_or(-1),
            stderr.trim()
        );
    }

    let stdout = String::from_utf8(output.stdout)
        .wrap_err_with(|| format!("{program} produced invalid UTF-8 output"))?;
    Ok(stdout.trim_end().to_string())
}

#[cfg(test)]
mod batch_args_tests {
    use super::batch_newline_message;
    use std::ffi::OsStr;
    use std::path::Path;

    fn message(program: &str, args: &[&str]) -> Option<String> {
        batch_newline_message(Path::new(program), args.iter().map(OsStr::new))
    }

    #[test]
    fn names_the_argument_without_showing_it() {
        for program in ["az.cmd", "tool.BAT"] {
            for value in ["secret\nvalue", "secret\rvalue"] {
                let msg = message(program, &["--description", value]).unwrap();
                assert!(msg.contains("argument 2 contains a line break"), "{msg}");
                assert!(msg.contains(program), "{msg}");
                assert!(!msg.contains("secret"), "{msg}");
            }
        }
    }

    #[test]
    fn leaves_other_failures_alone() {
        assert_eq!(message("az.cmd", &["one line"]), None);
        assert_eq!(message("az.exe", &["two\nlines"]), None);
        assert_eq!(message("az", &["two\nlines"]), None);
    }
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(all(test, windows))]
mod windows_tests;
