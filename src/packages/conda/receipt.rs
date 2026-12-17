//! The materializer embeds the final absolute prefix. Publish a receipt, never
//! rename that prefix. Keep everything outside the package-writable tree.
use crate::hash;
use eyre::{Result, ensure, eyre};
use rattler_conda_types::RepoDataRecord;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

fn private(dir: &Path) -> Result<()> {
    let meta = dir.symlink_metadata()?;
    ensure!(
        meta.is_dir()
            && meta.uid() == nix::unistd::geteuid().as_raw()
            && meta.mode() & 0o577 == 0o500,
        "expected a private Conda package directory at {}",
        dir.display()
    );
    Ok(())
}

fn read<T: serde::de::DeserializeOwned>(dir: &Path, name: &str) -> Result<Option<T>> {
    let path = dir.join(name);
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    private(dir)?;
    ensure!(meta.is_file(), "invalid local Conda metadata");
    let file = File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "invalid local Conda metadata");
    Ok(Some(serde_json::from_reader(io::BufReader::new(file))?))
}

fn write(dir: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&serde_json::to_vec(value)?)?;
    file.persist(dir.join(name))?;
    Ok(())
}

pub(super) fn records(dir: &Path) -> Result<Option<Vec<RepoDataRecord>>> {
    read(dir, "records.json")
}

/// Install can fetch absent or malformed records again. Keep I/O and
/// directory validation errors fatal in both planning and dry runs.
pub(super) fn cached_records(dir: &Path) -> Result<Option<Vec<RepoDataRecord>>> {
    match records(dir) {
        Err(err)
            if err
                .downcast_ref::<serde_json::Error>()
                .is_some_and(|json| !json.is_io()) =>
        {
            Ok(None)
        }
        result => result,
    }
}

pub(super) fn save_records(dir: &Path, records: &[RepoDataRecord]) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    private(dir)?;
    write(dir, "records.json", &records)
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    attempt: String,
    prefix: String,
    digest: String,
}

#[derive(Serialize, Deserialize)]
struct Fingerprint {
    contents: String,
    metadata: String,
    stable: bool,
}

const FINGERPRINT_FILE: &str = "fingerprint.json";

#[derive(Clone, Copy)]
pub(super) enum Verification {
    Contents,
    Metadata,
}

fn child(parent: &Path, name: &str, tag: &str) -> Result<PathBuf> {
    ensure!(
        name.strip_prefix(tag)
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())),
        "invalid Conda installation receipt"
    );
    Ok(parent.join(name))
}

// Both digests include the original absolute paths because package text may
// have been relocated to them. Only the content digest opens package files.
fn scan(prefix: &Path, verification: Verification) -> Result<(String, (i64, i64))> {
    let mut newest = (i64::MIN, 0);
    let mut digest = Sha256::new();
    if matches!(verification, Verification::Metadata) {
        digest.update(b"conda-prefix-metadata-v1");
    }
    for item in walkdir::WalkDir::new(prefix)
        .follow_root_links(false)
        .sort_by_file_name()
    {
        let entry = item?;
        let path = entry.path();
        let meta = path.symlink_metadata()?;
        ensure!(
            meta.is_file() || meta.is_symlink() || meta.is_dir(),
            "unexpected file type in Conda prefix"
        );
        let bytes = path.as_os_str().as_encoded_bytes();
        digest.update(bytes.len().to_le_bytes());
        digest.update(bytes);
        digest.update(meta.mode().to_le_bytes());
        match verification {
            Verification::Contents if meta.is_file() => {
                digest.update(hash::file_hash_prog::<Sha256>(path, None)?);
            }
            Verification::Contents if meta.is_symlink() => {
                let target = path.read_link()?;
                let bytes = target.as_os_str().as_encoded_bytes();
                digest.update(bytes.len().to_le_bytes());
                digest.update(bytes);
            }
            Verification::Contents => {}
            Verification::Metadata => {
                newest = newest
                    .max((meta.ctime(), meta.ctime_nsec()))
                    .max((meta.mtime(), meta.mtime_nsec()));
                for field in [meta.dev(), meta.ino(), meta.size()] {
                    digest.update(field.to_le_bytes());
                }
                for field in [
                    meta.mtime(),
                    meta.mtime_nsec(),
                    meta.ctime(),
                    meta.ctime_nsec(),
                ] {
                    digest.update(field.to_le_bytes());
                }
            }
        }
    }
    Ok((hex::encode(digest.finalize()), newest))
}

fn digest(prefix: &Path, verification: Verification) -> Result<String> {
    Ok(scan(prefix, verification)?.0)
}

fn fingerprint(dir: &Path, prefix: &Path, metadata: String) -> Result<Fingerprint> {
    // Use the store's filesystem clock before reading any contents. A write
    // within the same timestamp tick may not change even the inode's ctime.
    // In that case (or on a read-only store), rehash on the next activation.
    let tick = tempfile::tempfile_in(dir)
        .and_then(|file| file.metadata())
        .map(|meta| (meta.ctime(), meta.ctime_nsec()));

    let contents = digest(prefix, Verification::Contents)?;
    let (after, newest) = scan(prefix, Verification::Metadata)?;
    ensure!(
        metadata == after,
        "Conda prefix changed during verification"
    );
    Ok(Fingerprint {
        contents,
        metadata,
        stable: tick.is_ok_and(|now| newest < now),
    })
}

fn verify(expected: &str, actual: &str) -> Result<()> {
    ensure!(
        expected == actual,
        "installed Conda prefix does not match its receipt"
    );
    Ok(())
}

pub(super) fn prefix(dir: &Path, verification: Verification) -> Result<Option<PathBuf>> {
    verified_prefix(dir, verification, false)
}

/// A writer may replace missing or changed contents, never malformed metadata.
pub(super) fn reusable(dir: &Path) -> Result<Option<PathBuf>> {
    verified_prefix(dir, Verification::Contents, true)
}

fn verified_prefix(
    dir: &Path,
    verification: Verification,
    repair: bool,
) -> Result<Option<PathBuf>> {
    let Some(receipt) = read::<Receipt>(dir, "receipt.json")? else {
        return Ok(None);
    };
    let parent = child(&dir.canonicalize()?, &receipt.attempt, "attempt-")?;
    let prefix = child(&parent, &receipt.prefix, "conda-")?;
    for path in [&parent, &prefix] {
        if repair
            && path
                .symlink_metadata()
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        {
            return Ok(None);
        }
        if repair {
            let meta = path.symlink_metadata()?;
            if meta.is_dir()
                && meta.uid() == nix::unistd::geteuid().as_raw()
                && meta.mode() & 0o577 != 0o500
            {
                return Ok(None);
            }
        }
        private(path)?;
    }
    match verification {
        Verification::Contents => {
            // The receipt and both private directories have been validated.
            // Writers can replace an unreadable tree in a new attempt.
            let actual = match digest(&prefix, Verification::Contents) {
                Err(_) if repair => return Ok(None),
                result => result?,
            };
            if repair && actual != receipt.digest {
                return Ok(None);
            }
            verify(&receipt.digest, &actual)?;
        }
        Verification::Metadata => {
            let metadata = digest(&prefix, Verification::Metadata)?;
            let cached = read::<Fingerprint>(dir, FINGERPRINT_FILE).ok().flatten();
            if !cached.is_some_and(|cached| {
                cached.stable && cached.contents == receipt.digest && cached.metadata == metadata
            }) {
                let fingerprint = fingerprint(dir, &prefix, metadata)?;
                verify(&receipt.digest, &fingerprint.contents)?;
                // The receipt is authoritative. A failed or concurrent cache refresh
                // can only cause another full verification.
                let _ = write(dir, FINGERPRINT_FILE, &fingerprint);
            }
        }
    }
    Ok(Some(prefix))
}

fn basename(path: &Path) -> Result<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .ok_or_else(|| eyre!("invalid temporary Conda prefix"))
}

pub(super) fn publish(
    dir: &Path,
    install: impl FnOnce(&Path) -> Result<PathBuf>,
) -> Result<PathBuf> {
    private(dir)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(dir.join("install.lock"))?;
    lock.lock()?;
    if let Some(path) = reusable(dir)? {
        return Ok(path);
    }
    // Only reclaim a previous writer's recorded, unpublished attempt. Do
    // not infer ownership from the names of other directories in the store.
    if let Some(pending) = read::<String>(dir, "pending.json")? {
        let path = child(dir, &pending, "attempt-")?;
        // Publication may have completed before the writer removed pending.json.
        let live = read::<Receipt>(dir, "receipt.json")?;
        if live.is_none_or(|r| r.attempt != pending) && path.try_exists()? {
            private(&path)?;
            if let Err(err) = fs::remove_dir_all(&path) {
                warn!(
                    "could not remove interrupted Conda install {}: {err}",
                    path.display()
                );
            }
        }
    }
    let attempt = tempfile::Builder::new()
        .prefix("attempt-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(dir)?;
    let name = basename(attempt.path())?;
    write(dir, "pending.json", &name)?;
    let path = install(attempt.path())?;
    let fingerprint = fingerprint(dir, &path, digest(&path, Verification::Metadata)?)?;
    let receipt = Receipt {
        attempt: name,
        prefix: basename(&path)?,
        digest: fingerprint.contents.clone(),
    };
    let _ = attempt.keep();
    let _ = write(dir, FINGERPRINT_FILE, &fingerprint);
    write(dir, "receipt.json", &receipt)?;
    let _ = fs::remove_file(dir.join("pending.json"));
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn install(parent: &Path) -> Result<PathBuf> {
        let prefix = parent.canonicalize()?.join("conda-example");
        fs::DirBuilder::new().mode(0o700).create(&prefix)?;
        fs::write(prefix.join("library.h"), "original")?;
        symlink("library.h", prefix.join("alias.h"))?;
        Ok(prefix)
    }

    #[test]
    fn only_a_matching_tree_can_be_reused() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("group");
        save_records(&dir, &[])?;
        assert!(prefix(&dir, Verification::Metadata)?.is_none());
        let root = publish(&dir, install)?;
        assert_eq!(prefix(&dir, Verification::Metadata)?, Some(root.clone()));
        assert_eq!(publish(&dir, |_| panic!("already installed"))?, root);
        let library = root.join("library.h");
        let modified = library.metadata()?.modified()?;
        // Do not wait for the filesystem clock to advance.
        fs::write(&library, "modified")?;
        File::open(&library)?.set_modified(modified)?;
        assert!(prefix(&dir, Verification::Metadata).is_err());
        assert!(prefix(&dir, Verification::Contents).is_err());
        fs::write(&library, "original")?;
        let added = root.join("extra.h");
        fs::write(&added, "")?;
        assert!(prefix(&dir, Verification::Metadata).is_err());
        fs::remove_file(added)?;
        fs::remove_file(root.join("alias.h"))?;
        symlink("../outside", root.join("alias.h"))?;
        assert!(prefix(&dir, Verification::Metadata).is_err());
        Ok(())
    }

    #[test]
    fn repair_publishes_a_new_attempt_without_removing_the_old_one() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("group");
        save_records(&dir, &[])?;
        let old = publish(&dir, install)?;
        let receipt = read::<Receipt>(&dir, "receipt.json")?.unwrap();
        write(&dir, "pending.json", &receipt.attempt)?;
        fs::write(old.join("library.h"), "damaged")?;
        assert!(reusable(&dir)?.is_none());
        assert!(prefix(&dir, Verification::Metadata).is_err());
        let replacement = publish(&dir, install)?;
        assert_ne!(old, replacement);
        assert_eq!(fs::read(old.join("library.h"))?, b"damaged");
        assert_eq!(
            prefix(&dir, Verification::Metadata)?,
            Some(replacement.clone())
        );
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o755))?;
        assert!(prefix(&dir, Verification::Metadata).is_err());
        assert!(reusable(&dir)?.is_none());
        let replacement = publish(&dir, install)?;
        nix::unistd::mkfifo(&replacement.join("broken"), nix::sys::stat::Mode::S_IRUSR)?;
        assert!(prefix(&dir, Verification::Contents).is_err());
        assert!(reusable(&dir)?.is_none());
        fs::remove_dir_all(&replacement)?;
        assert!(prefix(&dir, Verification::Metadata).is_err());
        assert_ne!(publish(&dir, install)?, replacement);
        Ok(())
    }

    #[test]
    fn inaccessible_owned_attempt_can_be_replaced() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("group");
        save_records(&dir, &[])?;
        for mode in [0o600, 0o755] {
            let old = publish(&dir, install)?;
            let attempt = old.parent().unwrap();
            fs::set_permissions(attempt, fs::Permissions::from_mode(mode))?;
            assert!(prefix(&dir, Verification::Metadata).is_err());
            assert!(reusable(&dir)?.is_none());
            let new = publish(&dir, install)?;
            fs::set_permissions(attempt, fs::Permissions::from_mode(0o700))?;
            assert_ne!(old, new);
            assert!(old.is_dir());
        }
        Ok(())
    }

    #[test]
    fn activation_refreshes_the_cache_after_content_verification() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("group");
        save_records(&dir, &[])?;
        let root = publish(&dir, install)?;
        fs::remove_file(dir.join(FINGERPRINT_FILE))?;
        assert_eq!(prefix(&dir, Verification::Metadata)?, Some(root.clone()));

        let replaced = root.join("copy.h");
        fs::copy(root.join("library.h"), &replaced)?;
        fs::rename(replaced, root.join("library.h"))?;
        assert_eq!(prefix(&dir, Verification::Metadata)?, Some(root.clone()));
        let cached = read::<Fingerprint>(&dir, FINGERPRINT_FILE)?.expect("refreshed fingerprint");
        assert_eq!(cached.metadata, digest(&root, Verification::Metadata)?);

        // Model a same-tick rewrite by supplying matching metadata and an
        // uncacheable prior content check. Activation must still read bytes.
        let changed = root.join("library.h");
        fs::write(&changed, "modified")?;
        let stale = Fingerprint {
            metadata: digest(&root, Verification::Metadata)?,
            stable: false,
            ..cached
        };
        write(&dir, FINGERPRINT_FILE, &stale)?;
        assert!(prefix(&dir, Verification::Metadata).is_err());

        let moved = root.with_file_name("moved");
        fs::rename(&root, &moved)?;
        symlink(moved, &root)?;
        assert!(prefix(&dir, Verification::Metadata).is_err());
        Ok(())
    }

    #[test]
    fn incomplete_cleanup_does_not_block_a_new_attempt() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("group");
        save_records(&dir, &[])?;
        let attempt = dir.join("attempt-stale");
        fs::DirBuilder::new().mode(0o700).create(&attempt)?;
        let nested = install(&attempt)?;
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o500))?;
        write(&dir, "pending.json", &"attempt-stale")?;
        let live = publish(&dir, install)?;
        if nested.try_exists()? {
            fs::set_permissions(&nested, fs::Permissions::from_mode(0o700))?;
        }
        assert!(!live.starts_with(&attempt));
        assert_eq!(reusable(&dir)?, Some(live));
        Ok(())
    }

    #[test]
    fn interrupted_attempts_are_not_live_and_recovery_is_scoped() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("group");
        save_records(&dir, &[])?;
        assert!(publish(&dir, |_| eyre::bail!("interrupted")).is_err());
        assert!(prefix(&dir, Verification::Metadata)?.is_none());
        let outside = temp.path().join("outside");
        fs::create_dir(&outside)?;
        write(&dir, "pending.json", &"attempt-../../outside")?;
        assert!(publish(&dir, install).is_err());
        assert!(outside.is_dir());
        let stale = dir.join("attempt-stale");
        fs::DirBuilder::new().mode(0o700).create(&stale)?;
        write(&dir, "pending.json", &"attempt-stale")?;
        publish(&dir, install)?;
        assert!(!stale.exists());
        assert!(outside.is_dir());
        Ok(())
    }
}
