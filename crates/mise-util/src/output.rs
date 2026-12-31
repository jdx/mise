//! Writing to mise's own stdout and stderr.
//!
//! A reader that goes away, as in `mise ls | head`, ends mise quietly. Anything
//! else that breaks a pipe, such as a server or a command mise talks to, is a
//! failure, and the kind of the error is the same. So a write to stdout or
//! stderr whose error is passed on must go through [`stdout`], [`stderr`] or the
//! macros here, which mark that error for [`is_output_closed`].

use std::fmt;
use std::io::{Error, ErrorKind, Result, StderrLock, StdoutLock, Write};
#[cfg(unix)]
use std::os::fd::AsFd;
#[cfg(windows)]
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle};
use std::sync::atomic::{AtomicBool, Ordering};

/// Like `print!`, but returns an error instead of panicking.
#[macro_export]
macro_rules! stdout {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        ::std::write!($crate::output::stdout(), $($arg)*)
    }};
}

/// Like `println!`, but returns an error instead of panicking.
#[macro_export]
macro_rules! stdoutln {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        ::std::writeln!($crate::output::stdout(), $($arg)*)
    }};
}

/// Like `eprint!`, but returns an error instead of panicking.
#[macro_export]
macro_rules! stderr {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        ::std::write!($crate::output::stderr(), $($arg)*)
    }};
}

/// Like `eprintln!`, but returns an error instead of panicking.
#[macro_export]
macro_rules! stderrln {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        ::std::writeln!($crate::output::stderr(), $($arg)*)
    }};
}

/// Nothing reads mise's stdout or stderr anymore.
#[derive(Debug)]
struct OutputClosed(Error);

impl fmt::Display for OutputClosed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for OutputClosed {}

/// Mark an error of a write to mise's own stdout or stderr, if it says that the
/// reader is gone. Its kind and message stay the same.
pub fn mark_closed(err: Error) -> Error {
    if err.kind() == ErrorKind::BrokenPipe {
        Error::new(ErrorKind::BrokenPipe, OutputClosed(err))
    } else {
        err
    }
}

/// Whether `err` comes from a write to mise's own stdout or stderr after its
/// reader went away.
pub fn is_output_closed(err: &jdx_err::Report) -> bool {
    let marked = |err: &Error| {
        err.get_ref()
            .is_some_and(|inner| inner.is::<OutputClosed>())
    };
    err.downcast_ref::<Error>().is_some_and(marked)
        || err
            .chain()
            .any(|cause| cause.downcast_ref::<Error>().is_some_and(marked))
}

static IGNORE_CLOSED: AtomicBool = AtomicBool::new(false);

/// From now on, writes to mise's own stdout and stderr succeed after their
/// reader went away. For a command whose exit code is an answer: ending
/// quietly on the way to it would say that all is well.
pub fn ignore_closed() {
    IGNORE_CLOSED.store(true, Ordering::Relaxed);
}

/// [`ignore_closed`] if an option such as `--missing` makes the exit code the answer.
pub fn ignore_closed_if(answers: bool) {
    if answers {
        ignore_closed();
    }
}

/// The result of a write to stdout or stderr, where `done` says that it wrote all.
fn written<T>(result: Result<T>, done: T, ignore_closed: bool) -> Result<T> {
    match result {
        Err(err) if ignore_closed && err.kind() == ErrorKind::BrokenPipe => Ok(done),
        result => result.map_err(mark_closed),
    }
}

/// Stdout or stderr, marking the errors with [`mark_closed`].
pub struct Output<W>(W);

/// Mise's stdout, locked.
pub fn stdout() -> Output<StdoutLock<'static>> {
    Output(std::io::stdout().lock())
}

/// Mise's stderr, locked.
pub fn stderr() -> Output<StderrLock<'static>> {
    Output(std::io::stderr().lock())
}

impl<W: Write> Write for Output<W> {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        let ignore = IGNORE_CLOSED.load(Ordering::Relaxed);
        written(self.0.write(buf), buf.len(), ignore)
    }

    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        let ignore = IGNORE_CLOSED.load(Ordering::Relaxed);
        written(self.0.write_all(buf), (), ignore)
    }

    fn flush(&mut self) -> Result<()> {
        let ignore = IGNORE_CLOSED.load(Ordering::Relaxed);
        written(self.0.flush(), (), ignore)
    }
}

/// Print a line to stdout, so that no line of [`eprint_line`] lands inside it.
pub fn print_line(line: fmt::Arguments<'_>) -> Result<()> {
    write_line(&mut stdout(), line)
}

/// Print a line to stderr, so that it does not land inside a line of stdout
/// when both go to the same place.
///
/// One write is not enough for that: a pipe takes a write of more than 4 KiB in
/// parts. Everything that writes to stdout holds its lock, so this holds it too.
/// It is taken before the lock on stderr; nothing may take them the other way
/// around. The lock is reentrant, so a thread that holds it can still log.
pub fn eprint_line(line: fmt::Arguments<'_>) -> Result<()> {
    // Formatted first: `line` may itself print.
    let line = line.to_string();
    let stdout = std::io::stdout();
    // Apart, a stalled reader of stdout must not hold up stderr.
    let _stdout = same_destination().then(|| stdout.lock());
    write_line(&mut stderr(), format_args!("{line}"))
}

/// Write a line and its newline to `out` with one write.
///
/// `writeln!` writes each piece of its format string by itself to a stream that
/// is not buffered, which stderr is not. Stdout is buffered, but it too writes a
/// line that does not fit its buffer in pieces.
fn write_line(out: &mut impl Write, line: fmt::Arguments<'_>) -> Result<()> {
    out.write_all(format!("{line}\n").as_bytes())
}

/// Whether stdout and stderr lead to the same terminal, pipe or file, and write
/// to it alike: with `>log 2>>log` only one of them appends.
#[cfg(unix)]
pub(crate) fn same_destination() -> bool {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    use nix::sys::stat::fstat;
    let (stdout, stderr) = (std::io::stdout(), std::io::stderr());
    let appends = |fd: std::os::fd::BorrowedFd<'_>| {
        fcntl(fd, FcntlArg::F_GETFL).map(|f| OFlag::from_bits_retain(f).contains(OFlag::O_APPEND))
    };
    if appends(stdout.as_fd()) != appends(stderr.as_fd()) {
        return false;
    }
    match (fstat(stdout), fstat(stderr)) {
        (Ok(a), Ok(b)) => (a.st_dev, a.st_ino) == (b.st_dev, b.st_ino),
        _ => false,
    }
}

/// Whether stdout and stderr lead to the same terminal, pipe or file.
///
/// This only compares the handles. Asking about the stream behind one, as
/// `is_terminal` does, waits for a blocked write to it, so stderr would stall
/// with stdout.
#[cfg(windows)]
fn same_destination() -> bool {
    same_object(std::io::stdout().as_handle(), std::io::stderr().as_handle())
}

/// Whether one handle duplicates the other, as `2>&1` and a console make them.
#[cfg(windows)]
fn same_object(a: BorrowedHandle<'_>, b: BorrowedHandle<'_>) -> bool {
    use windows_sys::Win32::Foundation::CompareObjectHandles;
    // SAFETY: both handles are borrowed, so they stay open during the call.
    unsafe { CompareObjectHandles(a.as_raw_handle(), b.as_raw_handle()) != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::LineWriter;

    /// Keeps what each write to it held.
    #[derive(Default)]
    struct Writes(Vec<String>);

    impl Write for Writes {
        fn write(&mut self, buf: &[u8]) -> Result<usize> {
            self.0.push(String::from_utf8_lossy(buf).into_owned());
            Ok(buf.len())
        }

        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_line_writes_the_line_at_once() {
        let mut out = Writes::default();
        write_line(&mut out, format_args!("{} {}", "[b]", "$ true")).unwrap();
        assert_eq!(out.0, ["[b] $ true\n"]);
    }

    struct Closed(ErrorKind);

    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> Result<usize> {
            Err(self.0.into())
        }

        fn flush(&mut self) -> Result<()> {
            Err(self.0.into())
        }
    }

    #[test]
    fn only_a_closed_output_is_an_output_closed() {
        use jdx_err::Report;

        let write = |kind| write_line(&mut Output(Closed(kind)), format_args!("x")).unwrap_err();
        let err = write(ErrorKind::BrokenPipe);
        assert_eq!(err.kind(), ErrorKind::BrokenPipe);
        assert_eq!(
            err.to_string(),
            Error::from(ErrorKind::BrokenPipe).to_string()
        );
        assert!(is_output_closed(&Report::from(err)));
        let err = Report::from(write(ErrorKind::BrokenPipe)).wrap_err("listing tools");
        assert!(is_output_closed(&err));
        let err = Output(Closed(ErrorKind::BrokenPipe)).flush().unwrap_err();
        assert!(is_output_closed(&Report::from(err)));

        // A full disk behind `mise ls > file`.
        let err = write(ErrorKind::StorageFull);
        assert!(!is_output_closed(&Report::from(err)));

        // A connection, or the stdin of a command.
        let other = || Error::from(ErrorKind::BrokenPipe);
        assert!(!is_output_closed(&Report::from(other())));
        assert!(!is_output_closed(
            &Report::from(other()).wrap_err("downloading")
        ));
        let nested = Error::other(other());
        assert!(!is_output_closed(&Report::from(nested)));
    }

    #[test]
    fn only_a_closed_output_can_be_ignored() {
        let failed = |kind: ErrorKind| Err(Error::from(kind));
        assert_eq!(written(failed(ErrorKind::BrokenPipe), 3, true).unwrap(), 3);
        assert!(written(failed(ErrorKind::BrokenPipe), 3, false).is_err());
        assert!(written(failed(ErrorKind::StorageFull), 3, true).is_err());
    }

    /// Stdout is a `LineWriter`.
    #[test]
    fn write_line_writes_a_line_longer_than_the_buffer_at_once() {
        let long = "x".repeat(10_000);
        let mut out = LineWriter::new(Writes::default());
        write_line(&mut out, format_args!("{} {long}", "[a]")).unwrap();
        assert_eq!(out.get_ref().0, [format!("[a] {long}\n")]);
    }

    /// Two pipes must not count as one: a parent that reads only stderr would
    /// hang mise once stdout is full.
    #[cfg(windows)]
    #[test]
    fn same_object_tells_a_duplicate_from_another_pipe() {
        let (_reader, writer) = std::io::pipe().unwrap();
        let duplicate = writer.try_clone().unwrap();
        let (_other_reader, other) = std::io::pipe().unwrap();
        assert!(same_object(writer.as_handle(), duplicate.as_handle()));
        assert!(!same_object(writer.as_handle(), other.as_handle()));
    }
}
