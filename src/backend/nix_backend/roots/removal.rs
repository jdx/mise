use super::{check_locked_directory, open_directory, owned_by_mise, short_root, validate_root};
use crate::dirs;
use eyre::{Result, ensure};
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Keep the observed directory open across the interactive removal prompt.
pub struct NixStoreRemoval {
    path: PathBuf,
    directory: File,
}

// A bind mount is an ordinary directory to remove_all, even if its contents
// belong to another mise installation. Check the mount point itself as well
// as descendants, before either store retirement or generic data removal.
#[cfg(target_os = "linux")]
fn check_mounts(store: &Path, table: &[u8]) -> Result<()> {
    for mount in crate::linux_mounts::visible(table) {
        ensure!(
            !mount.mount_point.starts_with(store),
            "Unmount {} before removing the Nix store at {}",
            mount.mount_point.display(),
            store.display()
        );
    }
    Ok(())
}

impl NixStoreRemoval {
    /// Compare directory identities, including when a bind mount gives
    /// the same directory a second path. The store may not exist yet.
    pub(super) fn contains(directory: &Path, store: &Path) -> std::io::Result<bool> {
        let store = crate::file::desymlink_path(store);
        let directory = crate::file::desymlink_path(directory);
        if store.starts_with(&directory) {
            return Ok(true);
        }
        #[cfg(target_os = "linux")]
        {
            crate::linux_mounts::contains(&directory, &store)
        }
        #[cfg(target_os = "macos")]
        {
            Ok(false)
        }
    }

    /// Protect the configured location even before another installation
    /// creates its first cache object. Recheck after interactive prompts.
    pub fn protect_custom(directory: &Path) -> Result<()> {
        if let Some(root) = std::env::var_os("MISE_NIX_ROOT") {
            let root = Path::new(&root);
            ensure!(
                !root.is_absolute() || !Self::contains(directory, root)?,
                "Move the custom Nix store at {} outside the directories being removed before running mise implode",
                root.display()
            );
        }
        Ok(())
    }

    /// A second installation may keep its data or short store below a tree
    /// selected for recursive deletion. Only the dedicated retirement path
    /// can authorize removal of a marked store. Never follow directory links.
    pub fn protect_managed(directory: &Path) -> Result<()> {
        Self::check_managed(directory, None)
    }

    fn check_managed(directory: &Path, authorized: Option<&Path>) -> Result<()> {
        for entry in walkdir::WalkDir::new(directory).follow_root_links(false) {
            let entry = entry?;
            if entry.file_name() == ".mise-data"
                && entry.file_type().is_file()
                && let Some(store) = entry.path().parent()
                && (store.ends_with("nix") || store.ends_with(".mpkg"))
                && Some(store) != authorized
            {
                eyre::bail!(
                    "Move the managed Nix store at {} outside the directory being removed before running mise implode",
                    store.display()
                );
            }
        }
        Ok(())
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

    pub fn remove(self, data_lock: Option<&File>) -> Result<()> {
        self.remove_owned(&dirs::DATA, data_lock)
    }

    /// Lock before discovering the short store and keep the lock through
    /// data removal. A replacement must not lose its new install record.
    pub fn lock_data(data: &Path) -> Result<File> {
        let parent = open_directory(data)?;
        parent.lock()?;
        check_locked_directory(&parent, data)?;
        Ok(parent)
    }

    pub fn retire_in_data(data: &Path, parent: &File) -> Result<()> {
        check_locked_directory(parent, data)?;
        let directory = data.canonicalize()?;
        let path = directory.join("nix");
        // A link to the short store is never authority to delete it.
        match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() => (),
            Ok(_) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        }
        #[cfg(target_os = "linux")]
        check_mounts(&path, &fs::read("/proc/self/mountinfo")?)?;
        // A different installation may use this location as its custom
        // root without setting MISE_NIX_ROOT in the current process.
        ensure!(
            owned_by_mise(&path, &directory),
            "Move the unowned Nix directory at {} before running mise implode",
            path.display()
        );
        let store = Self {
            directory: open_directory(&path)?,
            path,
        };
        store.remove_owned(&directory, Some(parent))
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
        self.directory.lock()?;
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
        #[cfg(target_os = "linux")]
        check_mounts(&self.path, &fs::read("/proc/self/mountinfo")?)?;
        Self::check_managed(&self.path, Some(&self.path))?;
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
            .ok_or_else(|| eyre::eyre!("invalid Nix root"))?;
        let retired = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        fs::rename(self.path, retired.path().join("store"))?;
        retired.close()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
