use crate::hash;
use jdx_err::{Result, ensure};
use sha2::{Digest, Sha256};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Instant;

#[derive(Clone, Copy)]
pub(super) enum Verification {
    Contents,
    Metadata,
}

// Both digests include the original absolute paths because package text may
// have been relocated to them. Only the content digest opens package files.
pub(super) fn scan(prefix: &Path, verification: Verification) -> Result<(String, (i64, i64))> {
    scan_until(prefix, verification, None)
}

// A deadline stops before opening another file. It bounds opportunistic
// maintenance, never an install or an explicit check.
fn scan_until(
    prefix: &Path,
    verification: Verification,
    deadline: Option<Instant>,
) -> Result<(String, (i64, i64))> {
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
            "unexpected file type in native package prefix"
        );
        let bytes = path.as_os_str().as_encoded_bytes();
        digest.update(bytes.len().to_le_bytes());
        digest.update(bytes);
        digest.update(meta.mode().to_le_bytes());
        match verification {
            Verification::Contents if meta.is_file() => {
                ensure!(
                    deadline.is_none_or(|limit| Instant::now() < limit),
                    "native package verification exceeded its time budget"
                );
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

pub(super) fn digest(prefix: &Path, verification: Verification) -> Result<String> {
    Ok(scan(prefix, verification)?.0)
}

#[cfg_attr(not(nix_store), allow(dead_code))]
pub(super) fn digest_until(prefix: &Path, deadline: Option<Instant>) -> Result<String> {
    Ok(scan_until(prefix, Verification::Contents, deadline)?.0)
}
