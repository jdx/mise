//! A development shell on macOS runs from relocated copies of its inputs.
//! Keep one relocation, of the last shell's inputs, in the runtime cache, so
//! a later run of the same shell verifies it instead of relocating again.
//! The cache already holds the verbatim objects it was relocated from, and
//! root scans and cleanup skip its other entries.
use mise_pkg_nix_build::BuildError;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

// Shorter than the scratch prefix each fresh relocation uses, so any shell
// that relocates there fits here too.
const SHELL_INPUTS: &str = "runtime/shell";
const SHELL_INPUTS_LOCK: &str = "runtime/shell.lock";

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
            match run(Some(&inputs)) {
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
    if let Err(err) = reset(&inputs) {
        warn!("relocating development shell inputs for this run only: {err}");
        return run(None);
    }
    run(Some(&inputs))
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
