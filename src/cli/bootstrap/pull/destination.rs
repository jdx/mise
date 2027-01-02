//! Where a protected copy of mise for the pull service can go, and the
//! arguments that repeat a command with it. What makes a path safe differs
//! between platforms, so the caller supplies those checks.

use std::path::{Path, PathBuf};

use jdx_err::{Result, WrapErr, bail};

/// What the choice of a destination asks of this machine.
pub(super) struct Checks<'a> {
    /// Whether others can change a path.
    pub(super) protected: &'a dyn Fn(&Path) -> Result<()>,
    /// Whether others can change a directory or what is created in it.
    pub(super) protects_new: &'a dyn Fn(&Path) -> Result<()>,
    /// The version of a mise the service can use, or why it cannot.
    pub(super) identify: &'a dyn Fn(&Path) -> Result<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Destination {
    /// A protected mise is already there.
    Ready { bin: PathBuf, version: String },
    /// Nothing is there; these directories have to be created first.
    Install { bin: PathBuf, missing: Vec<PathBuf> },
}

/// The first candidate that is free or already holds a mise the service can
/// run, and why each one before it was passed over.
pub(super) fn choose(
    candidates: &[PathBuf],
    checks: &Checks,
) -> (Option<Destination>, Vec<String>) {
    let mut skipped = vec![];
    for bin in candidates {
        match std::fs::symlink_metadata(bin) {
            Ok(_) => {
                // run it only after the check
                match (checks.protected)(bin).and_then(|()| (checks.identify)(bin)) {
                    Ok(version) => {
                        let bin = bin.clone();
                        return (Some(Destination::Ready { bin, version }), skipped);
                    }
                    Err(err) => skipped.push(format!(
                        "{} already exists, so leave it alone: {err:#}",
                        bin.display()
                    )),
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                match missing_directories(bin, checks) {
                    Ok(missing) => {
                        let bin = bin.clone();
                        return (Some(Destination::Install { bin, missing }), skipped);
                    }
                    Err(err) => skipped.push(format!("{} is not safe: {err:#}", bin.display())),
                }
            }
            Err(err) => skipped.push(format!("cannot check {}: {err}", bin.display())),
        }
    }
    (None, skipped)
}

/// The directories above `bin` that do not exist, outermost first. The ones
/// that do must be protected.
fn missing_directories(bin: &Path, checks: &Checks) -> Result<Vec<PathBuf>> {
    let mut missing = vec![];
    for dir in bin.ancestors().skip(1) {
        match std::fs::symlink_metadata(dir) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => missing.push(dir.into()),
            Err(err) => return Err(err).wrap_err_with(|| format!("checking {}", dir.display())),
            Ok(_) => {
                if missing.is_empty() {
                    (checks.protects_new)(dir)?;
                } else {
                    (checks.protected)(dir)?;
                }
                if !dir.is_dir() {
                    bail!("{} is not a directory", dir.display());
                }
                break;
            }
        }
    }
    missing.reverse();
    Ok(missing)
}

/// The version of the mise at `bin`. Call it only on a protected one. An
/// error says why the service cannot use it.
pub(super) fn version_with_pull_mode(bin: &Path) -> Result<String> {
    // any program can print a number for --version
    super::check_install_flag(bin, "--mise-bin", "pull mode options")
        .map_err(|_| jdx_err::err!("it is not a mise with pull mode"))?;
    super::version_of(bin)
}

/// The directory `--cd` or `MISE_CD` moved mise to. An elevated shell may not
/// have `MISE_CD`.
pub(in crate::cli::bootstrap) fn moved_to() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    (crate::env::original_cwd()? != cwd).then_some(cwd)
}

/// The words of `args`, run with `bin` instead. `dir` is a pull directory
/// that came from the environment, which an elevated shell may not have.
/// `cwd` is the directory mise moved to, which the arguments may already
/// name.
pub(super) fn repeat_install(
    args: &[String],
    bin: &Path,
    dir: Option<&Path>,
    cwd: Option<&Path>,
) -> Vec<String> {
    let mut words = vec![bin.to_string_lossy().into_owned()];
    let has_cd = args
        .iter()
        .any(|arg| arg == "--cd" || arg.starts_with("--cd=") || arg.starts_with("-C"));
    if let Some(cwd) = cwd.filter(|_| !has_cd) {
        words.extend(["--cd".into(), cwd.to_string_lossy().into_owned()]);
    }
    let mut args = args.iter().skip(1);
    let mut has_dir = false;
    while let Some(arg) = args.next() {
        if arg == "--mise-bin" {
            args.next();
            continue;
        }
        if arg.starts_with("--mise-bin=") {
            continue;
        }
        has_dir |= arg == "--dir" || arg.starts_with("--dir=");
        words.push(arg.clone());
    }
    // needed when a pin already names another executable
    words.extend(["--mise-bin".into(), bin.to_string_lossy().into_owned()]);
    if let Some(dir) = dir.filter(|_| !has_dir) {
        words.extend(["--dir".into(), dir.to_string_lossy().into_owned()]);
    }
    words
}
