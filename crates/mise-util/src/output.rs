//! Printing whole lines to stdout and stderr.

use std::fmt;
use std::io::{Result, Write};
#[cfg(unix)]
use std::os::fd::AsFd;

/// Print a line to stdout, so that no line of [`eprint_line`] lands inside it.
pub fn print_line(line: fmt::Arguments<'_>) -> Result<()> {
    write_line(&mut std::io::stdout(), line)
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
    write_line(&mut std::io::stderr(), format_args!("{line}"))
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

/// Not known here, so assume that they do.
#[cfg(not(unix))]
fn same_destination() -> bool {
    true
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

    /// Stdout is a `LineWriter`.
    #[test]
    fn write_line_writes_a_line_longer_than_the_buffer_at_once() {
        let long = "x".repeat(10_000);
        let mut out = LineWriter::new(Writes::default());
        write_line(&mut out, format_args!("{} {long}", "[a]")).unwrap();
        assert_eq!(out.get_ref().0, [format!("[a] {long}\n")]);
    }
}
