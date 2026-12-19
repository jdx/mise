//! Flake substitution and development use the *verbatim* store, including
//! local source trees. The regular store registry cannot verify this layout.
//! Keep a shared lock on the same directory as the mise-pkg installer. Any
//! future collector must take it exclusively and reject unfinished workloads.
use super::super::super::gc;
use eyre::{Result, ensure};
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Held from before receipt lookup through publication or command completion.
/// Each reader has its own descriptor. The runtime writer lock stays separate.
pub(in super::super) struct Lease {
    store: PathBuf,
    directory: File,
}

impl Lease {
    pub(in super::super) fn acquire(store: &Path) -> Result<Self> {
        let directory = File::options()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
            .open(store)?;
        directory.lock_shared()?;
        let current = store.symlink_metadata()?;
        let held = directory.metadata()?;
        ensure!(
            current.is_dir() && current.dev() == held.dev() && current.ino() == held.ino(),
            "Nix runtime store changed during lease acquisition"
        );
        Ok(Self {
            store: store.to_owned(),
            directory,
        })
    }

    // A supervisor can die while its child still has live mounts. Publish a
    // blocker before spawn. Never clear it on Drop, PID reuse or elapsed time.
    // This is deliberately outside the installer's stage namespace.
    pub(in super::super) fn before_launch(&self) -> Result<Running<'_>> {
        let pending = tempfile::Builder::new()
            .prefix(".mise-running-")
            .rand_bytes(16)
            .tempfile_in(&self.store)?;
        pending.as_file().sync_all()?;
        gc::sync_dir(&self.store)?;
        let (file, path) = pending.keep()?;
        Ok(Running {
            lease: self,
            file,
            path,
        })
    }
}

#[must_use]
pub(in super::super) struct Running<'a> {
    lease: &'a Lease,
    file: File,
    path: PathBuf,
}

impl Running<'_> {
    #[cfg(target_os = "linux")]
    pub(in super::super) fn handoff(&self) -> std::io::Result<(&Path, File)> {
        Ok((&self.path, self.file.try_clone()?))
    }

    #[cfg(target_os = "linux")]
    pub(in super::super) fn resume(
        lease: &Lease,
        file: File,
        path: PathBuf,
    ) -> Result<Running<'_>> {
        let running = Running { lease, file, path };
        running.check()?;
        Ok(running)
    }

    // Only after confirmed exit or a definite spawn failure. Refuse to
    // remove a different invocation's marker after a path substitution.
    pub(in super::super) fn finish(self) -> Result<()> {
        self.check()?;
        fs::remove_file(self.path)?;
        self.lease.directory.sync_all()?;
        Ok(())
    }

    fn check(&self) -> Result<()> {
        let held = self.file.metadata()?;
        let current = self.path.symlink_metadata()?;
        ensure!(
            current.is_file()
                && current.nlink() == 1
                && current.dev() == held.dev()
                && current.ino() == held.ino(),
            "Nix runtime lease marker changed"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::nix_backend::flake::runtime::Runtime;
    use std::fs::TryLockError;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn running_workloads_release_the_writer_but_exclude_collection() -> Result<()> {
        let root = tempfile::tempdir()?;
        let runtime = Runtime::open(root.path(), "shell:test")?;
        let store = File::open(&runtime.store)?;
        assert!(matches!(store.try_lock(), Err(TryLockError::WouldBlock)));
        let cache = File::open(root.path().join("runtime"))?;
        let lease = runtime.lease.clone();
        drop(runtime);
        cache.try_lock()?;
        drop(cache);
        let first = lease.before_launch()?;
        let second = lease.before_launch()?;
        assert_ne!(first.path, second.path);
        first.finish()?;
        assert!(second.path.exists());
        assert!(matches!(store.try_lock(), Err(TryLockError::WouldBlock)));
        let other = Runtime::open(root.path(), "output:test")?;
        second.finish()?;
        drop(lease);
        assert!(matches!(store.try_lock(), Err(TryLockError::WouldBlock)));
        drop(other);
        store.try_lock()?;
        Ok(())
    }

    #[test]
    fn uncertain_exit_and_swapped_markers_keep_their_protection() -> Result<()> {
        let root = tempfile::tempdir()?;
        let runtime = Runtime::open(root.path(), "shell:test")?;
        let first = runtime.lease.before_launch()?;
        let abandoned = first.path.clone();
        drop(first);
        drop(runtime);
        let next = Runtime::open(root.path(), "shell:test")?;
        let second = next.lease.before_launch()?;
        let moved = second.path.clone();
        fs::rename(&abandoned, &moved)?;
        assert!(second.finish().is_err());
        assert!(moved.exists());
        assert_eq!(moved.metadata()?.permissions().mode() & 0o077, 0);
        Ok(())
    }
}
