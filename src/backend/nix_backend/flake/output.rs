//! An authenticated output is portable between callers. A private relocation
//! and the right to execute a particular program are not.
use super::super::{gc, install::HttpStatus, roots};
use super::runtime::{Lease, Runtime, private_dir};
use eyre::{Result, ensure};
use mise_pkg::nix::{Client, Report};
use mise_pkg_nix_build::{ClosurePlan, ResolvedInstallable, SubstitutionReceipt};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

// TempDir alone may leave read-only trees behind on failure.
pub(super) struct Prefix {
    pub(super) path: PathBuf,
    pub(super) retained: bool,
    pub(super) lease: Arc<Lease>,
}

impl Prefix {
    pub(super) fn new(root: &Path, lease: &Arc<Lease>) -> Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("")
            .rand_bytes(roots::ID_LEN)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(root)?;
        Ok(Self {
            path: dir.keep(),
            retained: false,
            lease: Arc::clone(lease),
        })
    }

    pub(super) fn retain(mut self, logical: &str) -> Result<()> {
        // GC discovery only. Never read this marker to authorize a replay.
        let mut marker = fs::File::create_new(self.path.join(".mise-flake-build"))?;
        marker.write_all(logical.as_bytes())?;
        marker.sync_all()?;
        gc::sync_dir(&self.path)?;
        gc::sync_dir(self.path.parent().unwrap())?;
        self.retained = true;
        Ok(())
    }
}

impl Drop for Prefix {
    fn drop(&mut self) {
        if self.retained {
            return;
        }
        if let Err(err) = crate::file::remove_all(&self.path) {
            warn!("failed to remove flake prefix: {err}");
        }
    }
}

pub(super) fn signed_output(root: &Path, logical: &str) -> Result<Runtime> {
    Runtime::open(root, &format!("output:{logical}"))
}

// Only a definite narinfo 404 is a miss. An archive failure, a local
// NotFound or an unavailable server must never authorize fallback.
pub(super) fn cache_error(key: &str, err: io::Error) -> io::Error {
    if key.ends_with(".narinfo")
        && err
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<HttpStatus>())
            .is_some_and(|status| status.0 == reqwest::StatusCode::NOT_FOUND)
    {
        return io::ErrorKind::NotFound.into();
    }
    if err.kind() == io::ErrorKind::NotFound {
        return io::Error::other(err);
    }
    err
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Lookup {
    Online,
    SignedOffline,
    LocalOffline,
}

impl Lookup {
    pub(super) fn signed(offline: bool) -> Self {
        if offline {
            Self::SignedOffline
        } else {
            Self::Online
        }
    }
}

// An absent path is a confirmed miss online, or a request to check the
// independent local pin offline. Keep the prefix and
// its lease across the handoff to an explicitly authorized local build.
pub(super) fn stage<R: Read>(
    resolved: &ResolvedInstallable,
    name: &str,
    root: &Path,
    client: &Client,
    lookup: Lookup,
    mut fetch: impl FnMut(&str) -> io::Result<R>,
    validate: impl FnOnce(&Report, &Path) -> Result<PathBuf>,
) -> Result<(Prefix, Option<PathBuf>)> {
    let closure = &resolved.closure;
    let logical = &closure.outputs()[name];
    // Apps and builds share a receipt for a logical output,
    // never an app path, destination, or previously relocated tree.
    let cache = signed_output(root, logical)?;
    let receipt = cache.read::<SubstitutionReceipt>()?;
    let kind = if resolved.program.is_some() {
        "app"
    } else {
        "build"
    };
    ensure!(
        receipt.is_some() || lookup != Lookup::SignedOffline,
        "missing signed flake {kind} receipt for {logical} in offline mode"
    );
    let dir = Prefix::new(root, &cache.lease)?;
    let prefix = dir.path.join("r");
    private_dir(&prefix)?;
    let (report, pending) = match receipt {
        Some(receipt) => (
            receipt.replay(closure, name, client, &cache.store, &prefix, &prefix)?,
            None,
        ),
        None if lookup == Lookup::LocalOffline => return Ok((dir, None)),
        None => {
            let Some((report, receipt)) = ClosurePlan::substitute_recorded(
                closure,
                name,
                client,
                &cache.store,
                &prefix,
                &prefix,
                |key| fetch(key).map_err(|err| cache_error(key, err)),
            )?
            else {
                return Ok((dir, None));
            };
            (report, Some(receipt))
        }
    };
    let path = validate(&report, &prefix)?;
    if let Some(receipt) = pending {
        cache.publish(&receipt)?;
    }
    Ok((dir, Some(path)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_narinfo_http_not_found_is_a_miss() {
        let status = |code| io::Error::other(HttpStatus(code));
        let missing = reqwest::StatusCode::NOT_FOUND;
        let other = reqwest::StatusCode::BAD_GATEWAY;
        let key = "abc.narinfo";
        assert_eq!(
            cache_error(key, status(missing)).kind(),
            io::ErrorKind::NotFound
        );
        for error in [
            cache_error("nar/abc.nar", status(missing)),
            cache_error(key, status(other)),
            cache_error(key, io::ErrorKind::NotFound.into()),
        ] {
            assert_ne!(error.kind(), io::ErrorKind::NotFound);
        }
    }
}
