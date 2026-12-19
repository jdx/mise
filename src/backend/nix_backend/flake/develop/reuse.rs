//! A development shell on macOS runs from relocated copies of its inputs.
//! Keep one relocation, of the last shell's inputs, in the runtime cache, so
//! a later run of the same shell verifies it instead of relocating again.
//! The cache already holds the verbatim objects it was relocated from, and
//! root scans and cleanup skip its other entries.
use mise_pkg_nix_build::BuildError;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

// Each byte counts against every embedded store path. A fresh relocation
// goes to <root>/.dXXXX/dYYYYYY/s (the scratch below the root, then
// mise-pkg's own), so any shell that relocates there fits here too.
const SHELL_INPUTS: &str = "runtime/shell";
const _: () = assert!("/runtime/shell".len() <= "/.dXXXX/dYYYYYY/s".len());
const SHELL_INPUTS_LOCK: &str = "runtime/shell.lock";
// One marker per run that may have a command using the kept inputs. The
// lock goes when mise exits, but a killed launcher can leave its command
// running, so a marker it never removed keeps the inputs from replacement.
const SHELL_RUNS: &str = "runtime/shell.runs";

/// Run with the kept inputs when they are free to use, else with `None`,
/// which relocates fresh inputs for this run only. Never waits: a run that
/// fills the inputs holds them exclusively for as long as its command runs.
/// Runs that verify them share them.
pub(super) fn reusing<T>(
    root: &Path,
    mut run: impl FnMut(Option<&Path>) -> Result<T, BuildError>,
) -> Result<T, BuildError> {
    let inputs = root.join(SHELL_INPUTS);
    let lock = match lock_file(root) {
        Ok(lock) => lock,
        Err(err) => {
            debug!("development shell inputs are not kept: {err}");
            return run(None);
        }
    };
    if lock.try_lock_shared().is_ok() {
        if populated(&inputs) {
            let Some(marker) = mark(root) else {
                return run(None);
            };
            let result = run(Some(&inputs));
            unmark(&marker);
            match result {
                // Verification fails before the command starts. The inputs
                // belong to another shell, or an earlier run was interrupted.
                Err(BuildError::Io(err)) if err.kind() != io::ErrorKind::Unsupported => {
                    debug!("relocating development shell inputs again: {err}");
                }
                // This host cannot authenticate a kept relocation.
                Err(BuildError::Io(err)) => {
                    debug!("development shell inputs are not kept: {err}");
                    return run(None);
                }
                result => return result,
            }
        }
        lock.unlock()?;
    }
    if lock.try_lock().is_err() {
        return run(None);
    }
    // No other run holds the lock, so a marker is from a run that stopped
    // before removing it. Its command may still be running. A scan that
    // cannot tell counts as one.
    if let Some(unfinished) = unfinished(root) {
        warn!(
            "kept development shell inputs may still be in use by an interrupted run \
             ({}). Relocating for this run only. If no `mise flake develop` command \
             is still running, remove that file",
            unfinished.display()
        );
        return run(None);
    }
    let Some(marker) = mark(root) else {
        return run(None);
    };
    if let Err(err) = reset(&inputs) {
        unmark(&marker);
        warn!("relocating development shell inputs for this run only: {err}");
        return run(None);
    }
    let result = run(Some(&inputs));
    unmark(&marker);
    result
}

/// Record that this run may use the kept inputs, or `None` to relocate
/// fresh inputs instead. Only called with the lock held.
fn mark(root: &Path) -> Option<PathBuf> {
    let marked = (|| {
        let runs = root.join(SHELL_RUNS);
        match fs::DirBuilder::new().mode(0o700).create(&runs) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        let meta = runs.symlink_metadata()?;
        if !(meta.is_dir()
            && meta.mode() & 0o077 == 0
            && meta.uid() == nix::unistd::geteuid().as_raw())
        {
            return Err(io::Error::other(format!(
                "{} is not a private directory",
                runs.display()
            )));
        }
        let (_, path) = tempfile::Builder::new()
            .prefix("run-")
            .tempfile_in(&runs)?
            .keep()
            .map_err(|err| err.error)?;
        Ok(path)
    })();
    marked
        .inspect_err(|err| debug!("development shell inputs are not kept: {err}"))
        .ok()
}

/// Only after the run returned: its command has exited or never started.
fn unmark(marker: &Path) {
    if let Err(err) = fs::remove_file(marker) {
        warn!(
            "cannot remove {}, so the kept development shell inputs will not be \
             replaced until it is removed: {err}",
            marker.display()
        );
    }
}

/// A marker an earlier run left, or the marker directory itself when it
/// cannot be read. Only a missing or empty directory allows replacement.
fn unfinished(root: &Path) -> Option<PathBuf> {
    let runs = root.join(SHELL_RUNS);
    let mut entries = match runs.read_dir() {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => return Some(runs),
    };
    entries
        .next()
        .map(|entry| entry.map_or_else(|_| runs.clone(), |entry| entry.path()))
}

fn populated(inputs: &Path) -> bool {
    inputs
        .read_dir()
        .is_ok_and(|mut entries| entries.next().is_some())
}

// Replace whatever is there with an empty private directory. Only called
// with the lock held exclusively.
fn reset(inputs: &Path) -> io::Result<()> {
    match inputs.symlink_metadata() {
        Ok(meta) if meta.is_dir() && meta.uid() == nix::unistd::geteuid().as_raw() => {
            crate::file::remove_all(inputs).map_err(io::Error::other)?;
        }
        Ok(_) => {
            return Err(io::Error::other(format!(
                "{} is not a private directory",
                inputs.display()
            )));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    fs::DirBuilder::new().mode(0o700).create(inputs)
}

fn lock_file(root: &Path) -> io::Result<File> {
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(root.join(SHELL_INPUTS_LOCK))?;
    let meta = lock.metadata()?;
    if !(meta.is_file()
        && meta.nlink() == 1
        && meta.mode() & 0o077 == 0
        && meta.uid() == nix::unistd::geteuid().as_raw())
    {
        return Err(io::Error::other("invalid development shell inputs lock"));
    }
    Ok(lock)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn root() -> tempfile::TempDir {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.path().join("runtime"))
            .unwrap();
        root
    }

    // Stand in for mise-pkg: fill empty inputs, verify filled ones against
    // `closure`, and report which inputs each run used.
    fn shell<'a>(
        closure: &'static str,
        runs: &'a mut Vec<Option<PathBuf>>,
    ) -> impl FnMut(Option<&Path>) -> Result<(), BuildError> + 'a {
        move |inputs| {
            runs.push(inputs.map(Path::to_owned));
            let Some(inputs) = inputs else {
                return Ok(());
            };
            let marker = inputs.join("closure");
            if populated(inputs) {
                if fs::read_to_string(&marker)? != closure {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "mismatch").into());
                }
            } else {
                fs::write(marker, closure)?;
            }
            Ok(())
        }
    }

    #[test]
    fn later_runs_verify_the_kept_inputs_and_another_shell_replaces_them() {
        let root = root();
        let inputs = root.path().join(SHELL_INPUTS);
        let mut runs = Vec::new();
        reusing(root.path(), shell("a", &mut runs)).unwrap();
        reusing(root.path(), shell("a", &mut runs)).unwrap();
        assert_eq!(fs::read_to_string(inputs.join("closure")).unwrap(), "a");
        // Another shell fails verification before its command, then
        // replaces the inputs and runs once with its own.
        reusing(root.path(), shell("b", &mut runs)).unwrap();
        assert_eq!(fs::read_to_string(inputs.join("closure")).unwrap(), "b");
        assert_eq!(runs, vec![Some(inputs.clone()); 4]);
        let mode = inputs.metadata().unwrap().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn busy_inputs_are_not_waited_for() {
        let root = root();
        let mut runs = Vec::new();
        reusing(root.path(), shell("a", &mut runs)).unwrap();
        // A run that fills the inputs holds them while its command runs.
        let holder = lock_file(root.path()).unwrap();
        holder.lock().unwrap();
        reusing(root.path(), shell("a", &mut runs)).unwrap();
        // Another shell's inputs, shared by a running command, stay as they are.
        holder.unlock().unwrap();
        holder.lock_shared().unwrap();
        reusing(root.path(), shell("b", &mut runs)).unwrap();
        let inputs = root.path().join(SHELL_INPUTS);
        assert_eq!(fs::read_to_string(inputs.join("closure")).unwrap(), "a");
        assert_eq!(runs, vec![Some(inputs.clone()), None, Some(inputs), None]);
    }

    #[test]
    fn inputs_an_interrupted_run_may_still_use_are_not_replaced() {
        let root = root();
        let inputs = root.path().join(SHELL_INPUTS);
        let mut runs = Vec::new();
        reusing(root.path(), shell("a", &mut runs)).unwrap();
        // Finished runs leave no marker.
        assert!(unfinished(root.path()).is_none());
        // A launcher killed while its command ran leaves its marker, and
        // releases the lock.
        let marker = mark(root.path()).unwrap();
        // The same shell still verifies and shares the inputs.
        reusing(root.path(), shell("a", &mut runs)).unwrap();
        // Another shell relocates for itself instead of replacing them.
        reusing(root.path(), shell("b", &mut runs)).unwrap();
        assert_eq!(fs::read_to_string(inputs.join("closure")).unwrap(), "a");
        assert_eq!(unfinished(root.path()), Some(marker.clone()));
        // Once the marker is removed, the inputs can be replaced.
        fs::remove_file(&marker).unwrap();
        reusing(root.path(), shell("b", &mut runs)).unwrap();
        assert_eq!(fs::read_to_string(inputs.join("closure")).unwrap(), "b");
        let some = Some(inputs.clone());
        assert_eq!(
            runs,
            vec![
                some.clone(),
                some.clone(),
                some.clone(),
                None,
                some.clone(),
                some
            ]
        );
        assert!(unfinished(root.path()).is_none());
    }

    #[test]
    fn an_unreadable_marker_directory_keeps_the_inputs() {
        let root = root();
        let inputs = root.path().join(SHELL_INPUTS);
        let mut runs = Vec::new();
        reusing(root.path(), shell("a", &mut runs)).unwrap();
        // Not a directory, so it cannot be listed (or hold a new marker).
        let markers = root.path().join(SHELL_RUNS);
        fs::remove_dir(&markers).unwrap();
        fs::write(&markers, "").unwrap();
        assert_eq!(unfinished(root.path()), Some(markers));
        reusing(root.path(), shell("b", &mut runs)).unwrap();
        assert_eq!(fs::read_to_string(inputs.join("closure")).unwrap(), "a");
        assert_eq!(runs, vec![Some(inputs), None]);
    }

    #[test]
    fn hosts_that_cannot_verify_relocate_each_run() {
        let root = root();
        let inputs = root.path().join(SHELL_INPUTS);
        fs::DirBuilder::new().mode(0o700).create(&inputs).unwrap();
        fs::write(inputs.join("closure"), "a").unwrap();
        let mut runs = Vec::new();
        reusing(root.path(), |kept| {
            runs.push(kept.map(Path::to_owned));
            match kept {
                Some(_) => Err(io::Error::new(io::ErrorKind::Unsupported, "xattr").into()),
                None => Ok(()),
            }
        })
        .unwrap();
        assert_eq!(runs, vec![Some(inputs.clone()), None]);
        assert!(populated(&inputs));
    }
}
