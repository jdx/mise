//! Printing whole lines to stdout and stderr.

use std::fmt;
use std::io::{Result, Write};

/// Write a line and its newline to `out` with one write.
///
/// `writeln!` writes each piece of its format string by itself to a stream that
/// is not buffered, which stderr is not. When stdout and stderr go to the same
/// place, a line another thread prints to stdout meanwhile lands between the
/// pieces, and both lines come out broken. A lock on stderr does not help, as
/// stdout has its own. Stdout is buffered, but it too writes a line that does
/// not fit its buffer in pieces.
pub fn write_line(out: &mut impl Write, line: fmt::Arguments<'_>) -> Result<()> {
    out.write_all(format!("{line}\n").as_bytes())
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
