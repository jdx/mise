use super::{
    check_locked_directory, leftover_hint, open_directory, owned_by_mise, short_root, validate_root,
};
use crate::dirs;
use jdx_err::{Result, WrapErr, ensure};
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub(super) fn try_lock_exclusive(directory: &File, path: &Path) -> Result<()> {
    match directory.try_lock() {
        Ok(()) => Ok(()),
        Err(fs::TryLockError::WouldBlock) => jdx_err::bail!(
            "another command is using {}. Let it finish or stop it, then retry",
            path.display()
        ),
        Err(fs::TryLockError::Error(err)) => {
            Err(err).wrap_err_with(|| format!("locking {}", path.display()))
        }
    }
}

/// Keep the observed directory open across the interactive removal prompt.
pub struct NixStoreRemoval {
    path: PathBuf,
    directory: File,
}

// A configured cache or data directory can be a volume. Empty that
// volume in place, but never cross a nested mount or retire a mounted
// Nix store (retirement requires renaming the store directory).
#[cfg(target_os = "linux")]
fn check_mounts(directory: &Path, table: &[u8], retiring_store: bool) -> Result<bool> {
    let mut mounted = false;
    for mount in crate::linux_mounts::visible(table) {
        if !retiring_store && mount.mount_point == directory {
            mounted = true;
        } else {
            ensure!(
                !mount.mount_point.starts_with(directory),
                "Unmount {} before removing {}",
                mount.mount_point.display(),
                directory.display()
            );
        }
    }
    Ok(mounted)
}

impl NixStoreRemoval {
    /// Compare directory identities, including when a bind mount gives
    /// the same directory a second path. The store may not exist yet.
    pub(super) fn contains(directory: &Path, store: &Path) -> std::io::Result<bool> {
        let store = crate::file::desymlink_path(store);
        let directory = crate::file::desymlink_path(directory);
        let inside = store.starts_with(&directory);
        #[cfg(target_os = "linux")]
        if !inside {
            return crate::linux_mounts::contains(&directory, &store);
        }
        Ok(inside)
    }

    /// Protect the configured location even before another installation
    /// creates its first cache object. Recheck after interactive prompts.
    pub fn protect_custom(directory: &Path) -> Result<()> {
        if let Some(root) = std::env::var_os("MISE_NIX_ROOT") {
            let root = Path::new(&root);
            ensure!(
                !root.is_absolute() || !Self::contains(directory, root)?,
                "Move the custom Nix store at {} outside the directories being removed",
                root.display()
            );
        }
        Ok(())
    }

    // Only a marked, owned DATA/nix can be retired by a recursive
    // removal. An enclosing target (e.g. STATE) needs the same checks.
    // Keep the target locked through deletion to exclude first publication.
    pub fn prepare_tree(
        directory: &Path,
        data_lock: Option<&File>,
        dry_run: bool,
    ) -> Result<(Option<File>, bool)> {
        Self::protect_custom(directory)?;
        if directory.is_symlink() {
            return Ok((None, false));
        }
        let target = directory.canonicalize()?;
        let data = dirs::DATA
            .try_exists()?
            .then(|| dirs::DATA.canonicalize())
            .transpose()?;
        let lock = if !dry_run && data.as_ref() != Some(&target) {
            Some(Self::lock_tree(&target)?)
        } else {
            None
        };
        let mounted = if let Some(data) = data.filter(|data| data.starts_with(&target)) {
            if !dry_run && data_lock.is_none() {
                jdx_err::bail!("mise data directory appeared during removal, retry mise implode");
            }
            Self::retire_in_data(&target, &data, data_lock.filter(|_| !dry_run))?
        } else {
            Self::check_managed(&target, None, !dry_run)?
        };
        Ok((lock, mounted))
    }

    fn lock_tree(directory: &Path) -> Result<File> {
        let guard = open_directory(directory)?;
        try_lock_exclusive(&guard, directory)?;
        check_locked_directory(&guard, directory)?;
        Ok(guard)
    }

    pub fn protect_cache(directory: &Path) -> Result<(Option<File>, bool)> {
        if !directory.is_dir() || directory.is_symlink() {
            return Ok((None, false));
        }
        Self::protect_custom(directory)?;
        let directory = directory.canonicalize()?;
        let lock = Self::lock_tree(&directory)?;
        let mounted = Self::check_managed(&directory, None, true)?;
        Ok((Some(lock), mounted))
    }

    pub fn clear_contents(directory: &Path) -> Result<()> {
        for entry in directory.read_dir()? {
            crate::file::remove_all_with_retry(entry?.path())?;
        }
        Ok(())
    }

    fn check_managed(
        directory: &Path,
        authorized: Option<&Path>,
        restore_permissions: bool,
    ) -> Result<bool> {
        #[cfg(target_os = "linux")]
        let mounted = check_mounts(
            directory,
            &fs::read("/proc/self/mountinfo")?,
            authorized == Some(directory),
        )?;
        #[cfg(not(target_os = "linux"))]
        let mounted = false;
        let mut restored = std::collections::HashSet::new();
        loop {
            let mut retry = false;
            for entry in walkdir::WalkDir::new(directory).follow_root_links(false) {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(err)
                        if restore_permissions
                            && err.io_error().is_some_and(|e| {
                                e.kind() == std::io::ErrorKind::PermissionDenied
                            }) =>
                    {
                        let target = err.path().unwrap_or(directory);
                        let candidate = if target != directory
                            && target
                                .parent()
                                .is_some_and(|p| p.starts_with(directory) && !restored.contains(p))
                        {
                            // A directory without owner +x fails stat on its children, so
                            // try restoring the target first and fall back to its parent.
                            if !restored.contains(target)
                                && crate::file::restore_owner_access(target).is_ok()
                            {
                                Some(target.to_path_buf())
                            } else {
                                let parent = target.parent().unwrap();
                                crate::file::restore_owner_access(parent)
                                    .is_ok()
                                    .then(|| parent.to_path_buf())
                            }
                        } else if !restored.contains(target)
                            && crate::file::restore_owner_access(target).is_ok()
                        {
                            Some(target.to_path_buf())
                        } else {
                            None
                        };
                        if let Some(path) = candidate {
                            restored.insert(path);
                            retry = true;
                            break;
                        }
                        return Err(err.into());
                    }
                    Err(err) => return Err(err.into()),
                };
                if entry.file_name() == ".mise-data"
                    && entry.file_type().is_file()
                    && let Some(store) = entry.path().parent()
                    && (store.ends_with("nix")
                        || store.ends_with(".mpkg")
                        || (mounted && store == directory))
                    && Some(store) != authorized
                {
                    jdx_err::bail!(
                        "Move the managed Nix store at {} outside the directory being removed",
                        store.display()
                    );
                }
            }
            if !retry {
                break;
            }
        }
        Ok(mounted)
    }

    pub fn discover() -> Option<Self> {
        let path = short_root().ok()?;
        if std::env::var_os("MISE_NIX_ROOT")
            .is_some_and(|root| crate::file::desymlink_path(Path::new(&root)) == path)
        {
            return None;
        }
        Self::inspect(path, &dirs::DATA)
    }

    fn inspect(path: PathBuf, data: &Path) -> Option<Self> {
        validate_root(&path).ok()?;
        let directory = open_directory(&path).ok()?;
        owned_by_mise(&path, data).then_some(Self { path, directory })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn preview(&self) -> Result<()> {
        Self::check_managed(&self.path, Some(&self.path), false)?;
        Ok(())
    }

    pub fn remove(self, data_lock: Option<&File>) -> Result<()> {
        self.remove_owned(&dirs::DATA, data_lock)
    }

    /// Lock before discovering the short store and keep the lock through
    /// data removal. A replacement must not lose its new install record.
    pub fn lock_data(data: &Path) -> Result<File> {
        let parent = open_directory(data)?;
        try_lock_exclusive(&parent, data)?;
        check_locked_directory(&parent, data)?;
        Ok(parent)
    }

    fn retire_in_data(target: &Path, data: &Path, parent: Option<&File>) -> Result<bool> {
        if let Some(parent) = parent {
            check_locked_directory(parent, data)?;
        }
        let restore_permissions = parent.is_some();
        let path = data.join("nix");
        // A link to the short store is never authority to delete it.
        match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() => (),
            Ok(_) => return Self::check_managed(target, None, restore_permissions),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Self::check_managed(target, None, restore_permissions);
            }
            Err(err) => return Err(err.into()),
        }
        ensure!(
            owned_by_mise(&path, data),
            "Move the unowned Nix directory at {} before running mise implode{}",
            path.display(),
            leftover_hint(&path, data).map_or(String::new(), |hint| format!(". {hint}"))
        );
        let mounted = Self::check_managed(target, Some(&path), restore_permissions)?;
        if let Some(parent) = parent {
            let store = Self {
                directory: open_directory(&path)?,
                path,
            };
            store.remove_owned(data, Some(parent))?;
        }
        Ok(mounted)
    }

    fn remove_owned(self, data: &Path, data_lock: Option<&File>) -> Result<()> {
        if let Some(parent) = data_lock {
            let held = parent.metadata()?;
            let store = self.directory.metadata()?;
            ensure!(
                (held.dev(), held.ino()) != (store.dev(), store.ino()),
                "the Nix store must be separate from the mise data directory"
            );
        }
        try_lock_exclusive(&self.directory, &self.path)?;
        // When data was already absent there was nothing to lock. Recheck
        // under the store lock so a new install cannot lose its payload.
        if let Some(parent) = data_lock {
            check_locked_directory(parent, &data.canonicalize()?)?;
        } else {
            ensure!(
                !data.try_exists()?,
                "mise data directory appeared during removal, retry mise implode"
            );
        }
        Self::protect_custom(&self.path)?;
        validate_root(&self.path)?;
        check_locked_directory(&self.directory, &self.path)?;
        ensure!(
            owned_by_mise(&self.path, data),
            "the Nix store changed during confirmation, leaving {} untouched",
            self.path.display()
        );
        Self::check_managed(&self.path, Some(&self.path), true)?;
        // A command started with a flake shell keeps its inputs, here, in
        // place for as long as it runs, even after mise has exited.
        let _slots = super::slots::lock_all(&self.path)?;
        // A flake app or local build whose launcher was killed can leave a
        // running workload marker after its lease lock is released.
        let _workloads = Self::check_no_running_workloads(&self.path)?;
        // Keep the proof of ownership until all payloads have been removed.
        for entry in self.path.read_dir()? {
            let entry = entry?;
            if entry.file_name() != ".mise-data" {
                crate::file::remove_all(entry.path())?;
            }
        }
        // Retire the directory with its marker in one rename. Interruption
        // must never leave an unmarked directory blocking a fresh install.
        let parent = self
            .path
            .parent()
            .ok_or_else(|| jdx_err::err!("invalid Nix root"))?;
        let retired = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        fs::rename(self.path, retired.path().join("store"))?;
        retired.close()?;
        Ok(())
    }

    pub(super) fn check_no_running_workloads(root: &Path) -> Result<Option<File>> {
        #[cfg(nix_store)]
        let system = matches!(
            jdix_store::system::status(),
            jdix_store::system::Status::Healthy
        )
        .then(|| PathBuf::from(jdix_store::system::STORE));
        // Even a build without the `nix` feature may implode a root that a
        // `nix`-enabled mise populated while running a workload with
        // `nix.system_store`, whose marker lives in `/nix/store`. Only scan
        // `/nix/store` when it is actually this user's mise-pkg system store.
        #[cfg(not(nix_store))]
        let system = Self::owned_system_store_in(Path::new("/"), nix::unistd::geteuid().as_raw());
        Self::check_no_running_workloads_in(root, system.as_deref())
    }

    /// Identifies this user's mise-pkg `/nix/store` without requiring
    /// `jdix_store` in non-`nix_store` builds. Mode checks are intentionally
    /// omitted so drifted permissions on `/nix`, `.mise-pkg-store`, or
    /// `/nix/store` do not skip `.mise-running-*` marker detection.
    #[cfg(any(not(nix_store), test))]
    fn owned_system_store_in(fs_root: &Path, user: u32) -> Option<PathBuf> {
        let nix = fs_root.join("nix");
        let nix_meta = nix.symlink_metadata().ok()?;
        if nix_meta.file_type().is_symlink()
            || !nix_meta.is_dir()
            || (nix_meta.uid() != 0 && nix_meta.uid() != user)
        {
            return None;
        }
        let marker = nix.join(".mise-pkg-store");
        let marker_meta = marker.symlink_metadata().ok()?;
        if !marker_meta.is_file()
            || (marker_meta.uid() != 0 && marker_meta.uid() != user)
            || marker_meta.len() > 64
        {
            return None;
        }
        let text = fs::read_to_string(&marker).ok()?;
        let owner = text
            .strip_prefix("mise-pkg-store v1\nuid ")
            .and_then(|rest| rest.strip_suffix('\n'))
            .and_then(|uid| uid.parse::<u32>().ok())?;
        if owner != user {
            return None;
        }
        let store = nix.join("store");
        let store_meta = store.symlink_metadata().ok()?;
        if store_meta.file_type().is_symlink() || !store_meta.is_dir() || store_meta.uid() != user {
            return None;
        }
        Some(store)
    }

    fn check_no_running_workloads_in(
        root: &Path,
        system_store: Option<&Path>,
    ) -> Result<Option<File>> {
        let runtime = root.join("runtime");
        match runtime.symlink_metadata() {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        }
        let store = runtime.join("store");
        let guard = match store.symlink_metadata() {
            Ok(_) => {
                let guard = open_directory(&store)?;
                try_lock_exclusive(&guard, &store)?;
                Self::check_no_running_markers(root, &store, Some(&guard))?;
                Some(guard)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        // With `nix.system_store`, a flake launcher writes its marker in
        // `/nix/store` while the app's prefix still lives under `root/runtime`.
        // Scan it without locking `/nix/store`.
        if let Some(system) = system_store {
            match system.symlink_metadata() {
                Ok(meta) if meta.is_dir() => Self::check_no_running_markers(root, system, None)?,
                Ok(_) => {}
                Err(err)
                    if err.kind() == std::io::ErrorKind::NotFound
                        || matches!(
                            err.raw_os_error(),
                            Some(nix::libc::ENOTDIR | nix::libc::ELOOP)
                        ) => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(guard)
    }

    #[cfg(nix_store)]
    fn check_no_running_markers(root: &Path, store: &Path, lock: Option<&File>) -> Result<()> {
        super::super::flake::check_no_markers(
            store,
            lock,
            &format!("{} can't be removed", root.display()),
        )
    }

    /// Without the `nix` feature, a marker from before a restart counts too.
    #[cfg(not(nix_store))]
    fn check_no_running_markers(root: &Path, store: &Path, _lock: Option<&File>) -> Result<()> {
        for entry in fs::read_dir(store)? {
            let entry = entry?;
            ensure!(
                !(entry.file_name().as_encoded_bytes()).starts_with(b".mise-running-"),
                "{} can't be removed: mise was stopped while a Nix build, program or shell ran, \
                 and parts of it may still be running. Close every program that mise started \
                 from the Nix store, and let other mise commands finish. Then delete {} and try \
                 again",
                root.display(),
                entry.path().display()
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
