//! Only signed Linux and macOS builds publish a candidate. Never execute an app
//! from a path already handed to a caller, or delete a failed candidate.
use super::roots;
use std::path::Path;
#[cfg(nix_store)]
use {
    super::{Prefix, Runtime},
    jdx_err::{Result, ensure},
};

pub(super) const MARKER: &str = ".mise-flake-build";

// Missing is valid for app-only receipts. Reject explicit
// nulls and malformed hints rather than treating them as a cache miss.
pub(super) fn read_id<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<String>, D::Error> {
    use serde::Deserialize;
    let id = String::deserialize(d)?;
    if id.len() != roots::ID_LEN || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(serde::de::Error::custom("invalid flake build reservation"));
    }
    Ok(Some(id))
}

// On hosts where verification cannot work, keep publishing fresh copies.
// Once we have a candidate, any verification error other than an
// unsupported host is fatal.
pub(in super::super) fn supported(prefix: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{AtFlags, CWD, StatxFlags, llistxattr, statx};

        let id = StatxFlags::MNT_ID;
        statx(CWD, prefix, AtFlags::SYMLINK_NOFOLLOW, id)
            .is_ok_and(|info| info.stx_mask & id.bits() != 0)
            && llistxattr(prefix, &mut [0; 1][..]) == Ok(0)
    }
    #[cfg(target_os = "macos")]
    {
        rustix::fs::llistxattr(prefix, &mut [0; 1][..]) == Ok(0)
    }
    #[cfg(not(nix_store))]
    {
        let _ = prefix;
        false
    }
}

#[cfg(nix_store)]
pub(super) fn candidate(root: &Path, id: &str, logical: &str, cache: &Runtime) -> Result<Prefix> {
    candidate_with_lease(root, id, logical, &cache.lease)
}

#[cfg(nix_store)]
pub(in super::super) fn candidate_with_lease(
    root: &Path,
    id: &str,
    logical: &str,
    lease: &std::sync::Arc<super::Lease>,
) -> Result<Prefix> {
    use std::fs::{self, File};
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::sync::Arc;

    let path = root.join(id);
    roots::private(&path)?;
    for child in fs::read_dir(&path)? {
        let name = child?.file_name();
        ensure!(
            name == MARKER || name == "r",
            "unexpected flake build entry"
        );
    }
    // The ownership marker is a consistency check only. It never
    // substitutes for verification of the signed output and all its bytes.
    let marker = File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path.join(MARKER))?;
    let meta = marker.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.uid() == nix::unistd::geteuid().as_raw(),
        "invalid flake build marker"
    );
    let mut bytes = Vec::new();
    marker
        .take(logical.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes == logical.as_bytes(), "wrong flake build marker");
    Ok(Prefix {
        path,
        retained: true,
        lease: Arc::clone(lease),
    })
}
