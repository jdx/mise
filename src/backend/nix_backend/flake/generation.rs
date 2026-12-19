//! Receipts and original build objects are untrusted cache data. Only an
//! independent pin published by this installation authorizes local replay.
use super::super::{gc, roots};
use super::runtime;
use eyre::{Result, ensure};
use mise_pkg_nix_build::LocalBuildReceipt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const ID: usize = 16;
pub(super) const OFFLINE_MISS: &str =
    "missing signed flake build receipt and no independent local build pin in offline mode";

// Open the host pin without following links or blocking on special files.
// It names one immutable generation and authenticates the entire receipt.
fn read_pin(path: &Path) -> Result<Option<(String, [u8; 32])>> {
    let mut file = match File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.uid() == nix::unistd::geteuid().as_raw()
            && meta.mode() & 0o077 == 0
            && meta.len() == (ID + 32) as u64,
        "invalid local Nix build pin"
    );
    let mut generation = [0; ID];
    let mut pin = [0; 32];
    file.read_exact(&mut generation)?;
    file.read_exact(&mut pin)?;
    ensure!(
        generation.iter().all(u8::is_ascii_alphanumeric),
        "invalid local Nix generation"
    );
    Ok(Some((String::from_utf8(generation.to_vec())?, pin)))
}

pub(super) struct Entry {
    _lock: File,
    generations: PathBuf,
    pin: PathBuf,
}

impl Entry {
    pub(super) fn lock(
        data: &Path,
        project: &Path,
        root: &Path,
        digest: [u8; 32],
        offline_miss: Option<&str>,
    ) -> Result<Self> {
        let data = data.canonicalize()?;
        let pins = data.join("nix-local-pins");
        if let Some(message) = offline_miss
            && pins
                .symlink_metadata()
                .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
        {
            eyre::bail!("{message}");
        }
        let meta = data.metadata()?;
        ensure!(
            meta.uid() == nix::unistd::geteuid().as_raw() && meta.mode() & 0o022 == 0,
            "insecure mise data directory for local build pins"
        );
        ensure!(
            !pins.starts_with(root)
                && !root.starts_with(&pins)
                && !pins.starts_with(project)
                && !project.starts_with(&pins),
            "local build pins must be outside the project and Nix root"
        );
        runtime::private_dir(&pins)?;
        // Retry these syncs even when a previous writer left visible directories.
        // Establish both independent parent chains before publishing a pin.
        gc::sync_dir(&data)?;
        let key = hex::encode(digest);
        let local = root.join("runtime/local");
        runtime::private_dir(&local)?;
        let generations = local.join(&key);
        runtime::private_dir(&generations)?;
        gc::sync_dir(&local)?;
        gc::sync_dir(&root.join("runtime"))?;
        gc::sync_dir(root)?;
        // The shared runtime lease covers the complete operation. Serialize
        // this selection only, without holding the signed cache writer lock.
        let lock = File::options()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
            .open(&generations)?;
        lock.lock()?;
        Ok(Entry {
            _lock: lock,
            generations,
            pin: pins.join(key),
        })
    }

    /// Whether this installation pinned a local build for `digest`. A
    /// cheap check, without the lock: [Entry::existing] verifies the pin.
    pub(super) fn pinned(data: &Path, digest: [u8; 32]) -> Result<bool> {
        let data = match data.canonicalize() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            other => other?,
        };
        let pin = data.join("nix-local-pins").join(hex::encode(digest));
        Ok(read_pin(&pin)?.is_some())
    }

    pub(super) fn existing(&self) -> Result<Option<(LocalBuildReceipt, PathBuf, PathBuf)>> {
        let Some((id, pin)) = read_pin(&self.pin)? else {
            return Ok(None);
        };
        // A previous commit may have made the pin visible before its sync failed.
        gc::sync_dir(self.pin.parent().unwrap())?;
        let work = self.generations.join(id);
        roots::private(&work)?;
        let store = work.join("store");
        let builds = work.join("builds");
        roots::private(&store)?;
        roots::private(&builds)?;
        let receipt = LocalBuildReceipt::open(&work.join("receipt"), pin)?;

        Ok(Some((receipt, store, builds)))
    }

    pub(super) fn stage(&self) -> Result<(tempfile::TempDir, PathBuf, PathBuf)> {
        let work = tempfile::Builder::new()
            .prefix("")
            .rand_bytes(ID)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.generations)?;
        let store = work.path().join("store");
        let builds = work.path().join("builds");
        runtime::private_dir(&store)?;
        runtime::private_dir(&builds)?;

        Ok((work, store, builds))
    }

    pub(super) fn publish(&self, work: &Path, receipt: &LocalBuildReceipt) -> Result<()> {
        let pin = receipt.publish(&work.join("receipt"))?;
        gc::sync_dir(&self.generations)?;
        let parent = self.pin.parent().unwrap();
        let mut pending = tempfile::NamedTempFile::new_in(parent)?;
        pending.write_all(work.file_name().unwrap().as_encoded_bytes())?;
        pending.write_all(&pin)?;
        pending.as_file().sync_all()?;
        pending.persist_noclobber(&self.pin)?;
        gc::sync_dir(parent)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn pin_must_be_a_private_regular_file_and_name_one_generation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pin = dir.path().join("pin");
        assert!(read_pin(&pin)?.is_none());
        let mut bytes = [b'a'; ID + 32];
        fs::write(&pin, bytes)?;
        fs::set_permissions(&pin, fs::Permissions::from_mode(0o600))?;
        assert_eq!(read_pin(&pin)?, Some(("a".repeat(ID), [b'a'; 32])));
        let alias = dir.path().join("alias");
        symlink(&pin, &alias)?;
        assert!(read_pin(&alias).is_err());
        fs::remove_file(&alias)?;
        fs::hard_link(&pin, &alias)?;
        assert!(read_pin(&pin).is_err());
        fs::remove_file(&alias)?;
        bytes[0] = b'/';
        fs::write(&pin, bytes)?;
        assert!(read_pin(&pin).is_err());
        fs::write(&pin, "short")?;
        assert!(read_pin(&pin).is_err());
        Ok(())
    }

    #[test]
    fn pinned_names_only_a_published_pin_without_creating_anything() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let data = dir.path().join("data");
        let digest = [7; 32];
        assert!(!Entry::pinned(&data, digest)?);
        fs::create_dir(&data)?;
        assert!(!Entry::pinned(&data, digest)?);
        assert!(!data.join("nix-local-pins").exists());
        let pins = data.join("nix-local-pins");
        fs::create_dir(&pins)?;
        let pin = pins.join(hex::encode(digest));
        fs::write(&pin, [b'a'; ID + 32])?;
        fs::set_permissions(&pin, fs::Permissions::from_mode(0o600))?;
        assert!(Entry::pinned(&data, digest)?);
        assert!(!Entry::pinned(&data, [8; 32])?);
        Ok(())
    }
}
