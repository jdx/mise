//! The logging and output macros the package managers use, as thin wrappers over `log` and
//! `mise_util`. mise's own versions capture output in mise's tests, which these drivers never read.

macro_rules! debug {
    ($($arg:tt)*) => {{
        log::debug!($($arg)*);
    }};
}

macro_rules! info {
    ($($arg:tt)*) => {{
        log::info!($($arg)*);
    }};
}

macro_rules! warn {
    ($($arg:tt)*) => {{
        log::warn!($($arg)*);
    }};
}

/// Print a line to stdout, returning the error instead of panicking. Expands to `?`, so the
/// caller returns a `Result` whose error converts from `std::io::Error`.
macro_rules! miseprintln {
    () => {
        mise_util::stdoutln!()?;
    };
    ($($arg:tt)*) => {{
        mise_util::stdoutln!($($arg)*)?;
    }};
}
