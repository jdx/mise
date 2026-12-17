//! An authenticated output is portable between callers. A private relocation
//! and the right to execute a particular program are not.
use super::super::{install::HttpStatus, roots};
use super::runtime::{Runtime, private_dir};
use eyre::{Result, ensure};
use mise_pkg::nix::{Client, Report};
use mise_pkg_nix_build::{ClosurePlan, ResolvedInstallable, SubstitutionReceipt};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

// TempDir alone may leave read-only trees behind on failure.
pub(super) struct Prefix {
    pub(super) path: PathBuf,
    retained: bool,
}

impl Prefix {
    pub(super) fn new(root: &Path) -> Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("")
            .rand_bytes(roots::ID_LEN)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(root)?;
        Ok(Self {
            path: dir.keep(),
            retained: false,
        })
    }

    pub(super) fn retain(mut self, logical: &str) -> Result<()> {
        // GC discovery only. Never read this marker to authorize a replay.
        fs::File::create_new(self.path.join(".mise-flake-build"))?.write_all(logical.as_bytes())?;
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

/// Only a confirmed cache miss for the selected root returns None.
pub(super) fn stage<R: Read>(
    resolved: &ResolvedInstallable,
    name: &str,
    root: &Path,
    client: &Client,
    offline: bool,
    mut fetch: impl FnMut(&str) -> io::Result<R>,
    validate: impl FnOnce(&Report, &Path) -> Result<PathBuf>,
) -> Result<Option<(Prefix, PathBuf)>> {
    let closure = &resolved.closure;
    let logical = &closure.outputs()[name];
    // Apps and builds share a receipt for a logical output,
    // never an app path, destination, or previously relocated tree.
    let cache = Runtime::open(root, &format!("output:{logical}"))?;
    let receipt = cache.read::<SubstitutionReceipt>()?;
    let kind = if resolved.program.is_some() {
        "app"
    } else {
        "build"
    };
    ensure!(
        receipt.is_some() || !offline,
        "missing signed flake {kind} receipt for {logical} in offline mode"
    );
    let dir = Prefix::new(root)?;
    let prefix = dir.path.join("r");
    private_dir(&prefix)?;
    let (report, pending) = match receipt {
        Some(receipt) => (
            receipt.replay(closure, name, client, &cache.store, &prefix, &prefix)?,
            None,
        ),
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
                return Ok(None);
            };
            (report, Some(receipt))
        }
    };
    let path = validate(&report, &prefix)?;
    if let Some(receipt) = pending {
        cache.publish(&receipt)?;
    }
    Ok(Some((dir, path)))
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
