//! An authenticated output is portable between callers. A private relocation
//! and the right to execute a particular program are not.
use super::super::{install::HttpStatus, roots};
use super::runtime::{Runtime, private_dir};
use eyre::{Result, ensure, eyre};
use mise_pkg::nix::{Client, Report};
use mise_pkg_nix_build::{ClosurePlan, ResolvedInstallable, SubstitutionReceipt};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

// TempDir alone may leave read-only trees behind on failure.
pub(super) struct Prefix {
    pub(super) path: PathBuf,
}

impl Drop for Prefix {
    fn drop(&mut self) {
        if let Err(err) = crate::file::remove_all(&self.path) {
            warn!("failed to remove flake prefix: {err}");
        }
    }
}

// Only a definite narinfo 404 is a miss. An archive failure, a local
// NotFound or an unavailable server must never authorize fallback.
fn cache_error(key: &str, err: io::Error) -> io::Error {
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

pub(super) fn stage<R: Read>(
    resolved: &ResolvedInstallable,
    name: &str,
    root: &Path,
    client: &Client,
    offline: bool,
    mut fetch: impl FnMut(&str) -> io::Result<R>,
    validate: impl FnOnce(&Report, &Path) -> Result<PathBuf>,
) -> Result<(Prefix, PathBuf)> {
    let closure = &resolved.closure;
    let logical = &closure.outputs()[name];
    // Apps and builds share a receipt for a logical output,
    // never an app path, destination, or previously relocated tree.
    let cache = Runtime::open(root, &format!("output:{logical}"))?;
    let receipt = cache.read::<SubstitutionReceipt>()?;
    ensure!(
        receipt.is_some() || !offline,
        "missing signed flake app receipt for {logical} in offline mode"
    );
    let dir = tempfile::Builder::new()
        .prefix("")
        .rand_bytes(roots::ID_LEN)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(root)?;
    let dir = Prefix { path: dir.keep() };
    let prefix = dir.path.join("r");
    private_dir(&prefix)?;
    let (report, pending) = match receipt {
        Some(mut receipt) => {
            // Replay records this mise's relocation transform in the receipt.
            // Save it again when that changed, so later checks accept the prefix.
            let before = serde_json::to_vec(&receipt)?;
            let report = receipt.replay(closure, name, client, &cache.store, &prefix, &prefix)?;
            let changed = serde_json::to_vec(&receipt)? != before;
            (report, changed.then_some(receipt))
        }
        None => {
            let (report, receipt) = ClosurePlan::substitute_recorded(
                closure, name, client, &cache.store, &prefix, &prefix,
                |key| fetch(key).map_err(|err| cache_error(key, err)),
            )?
            .ok_or_else(|| eyre!("{logical} is missing from the signed Nix cache. Local flake builders are not supported"))?;
            (report, Some(receipt))
        }
    };
    let path = validate(&report, &prefix)?;
    if let Some(receipt) = pending {
        cache.publish(&receipt)?;
    }
    Ok((dir, path))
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
