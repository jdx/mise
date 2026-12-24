//! An authenticated output is portable between callers. A private relocation
//! and the right to execute a particular program are not.
use super::super::{gc, install::HttpStatus, roots};
use super::runtime::{self, Lease, Runtime, private_dir};
use eyre::{Result, ensure};
use jdix_lib::nix::{Client, Report};
use jdix_nix_build::{
    AppProgram, ClosurePlan, FlakeClosure, ResolvedInstallable, SubstitutionReceipt,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) mod builds;
pub(super) mod retained;

// App launches share the signed inputs. Only builds may reuse a relocation.
#[derive(Serialize, Deserialize)]
pub(super) struct SignedOutput {
    #[serde(flatten)]
    pub(super) receipt: SubstitutionReceipt,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "retained::read_id"
    )]
    build_id: Option<String>,
}

impl From<SubstitutionReceipt> for SignedOutput {
    fn from(receipt: SubstitutionReceipt) -> Self {
        Self {
            receipt,
            build_id: None,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Purpose<'a> {
    Build(&'a str),
    Run(&'a AppProgram<'a>),
}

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

    pub(super) fn retain(&mut self, logical: &str) -> Result<()> {
        // GC discovery only. Never read this marker to authorize a replay.
        let mut marker = fs::File::create_new(self.path.join(retained::MARKER))?;
        marker.write_all(logical.as_bytes())?;
        marker.sync_all()?;
        gc::sync_dir(&self.path)?;
        gc::sync_dir(self.path.parent().unwrap())?;
        self.retained = true;
        // Untracked, the output is merely never cleaned up.
        if let Err(err) = builds::enroll(&self.path, logical) {
            debug!("not tracking flake build for cleanup: {err:#}");
        }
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
    if is_miss(key, &err) {
        return io::ErrorKind::NotFound.into();
    }
    if err.kind() == io::ErrorKind::NotFound {
        return io::Error::other(err);
    }
    err
}

/// A definite narinfo 404 from the signed cache.
pub(super) fn is_miss(key: &str, err: &io::Error) -> bool {
    key.ends_with(".narinfo")
        && err
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<HttpStatus>())
            .is_some_and(|status| status.0 == reqwest::StatusCode::NOT_FOUND)
}

/// Name the store path behind a narinfo key, and what produces it, so a
/// cache miss says which input is missing instead of a bare hash.
pub(super) fn describe_miss(closure: &FlakeClosure, key: &str) -> Option<String> {
    let matches = |path: &str| jdix_lib::narinfo_path(path).as_deref() == Some(key);
    for (drv, input) in &closure.derivations {
        if let Some(path) = input.outputs.values().find(|path| matches(path)) {
            let fixed = input.json["outputs"]
                .as_object()
                .is_some_and(|outputs| outputs.values().any(|o| o.get("hash").is_some()));
            let kind = if fixed { "download" } else { "build" };
            return Some(format!("{path} ({kind} {drv})"));
        }
    }
    closure
        .sources
        .iter()
        .chain(closure.generated_sources.keys())
        .find(|path| matches(path))
        .map(|path| format!("{path} (source)"))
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
    purpose: Purpose<'_>,
    root: &Path,
    client: &Client,
    lookup: Lookup,
    fetch: impl Fn(&str) -> io::Result<R> + Sync,
) -> Result<(Prefix, Option<PathBuf>)> {
    let closure = &resolved.closure;
    let (name, kind) = match purpose {
        Purpose::Build(name) => (name, "build"),
        Purpose::Run(app) => (app.output(), "app"),
    };
    let logical = &closure.outputs()[name];
    let selection = format!("output:{logical}");
    let cache = signed_output(root, logical)?;
    let saved = cache
        .read::<SignedOutput>()
        .map_err(|err| runtime::replay_error(err, &selection))?;
    ensure!(
        saved.is_some() || lookup != Lookup::SignedOffline,
        "missing signed flake {kind} receipt for {logical} in offline mode"
    );

    #[cfg(nix_store)]
    if let Purpose::Build(_) = purpose
        && let Some(SignedOutput {
            receipt,
            build_id: Some(id),
        }) = &saved
    {
        let dir = retained::candidate(root, id, logical, &cache)
            .map_err(|err| runtime::replay_error(err, &selection))?;
        match receipt.verify_relocated(closure, name, client, &cache.store, &dir.path.join("r")) {
            Ok(report) => return Ok((dir, Some(selected(&report, logical)?))),
            // The host can no longer authenticate the candidate, for example
            // after macOS gave a file a provenance attribute. Leave it as it
            // is and replay into a fresh prefix, as unsupported hosts do.
            Err(jdix_nix_build::BuildError::Io(err))
                if err.kind() == io::ErrorKind::Unsupported =>
            {
                debug!("replaying flake build {logical}: {err}");
            }
            Err(err) => return Err(runtime::replay_error(err, &selection)),
        }
    }

    let mut dir = Prefix::new(root, &cache.lease)?;
    let prefix = dir.path.join("r");
    private_dir(&prefix)?;
    let mut publish = saved.is_none();
    let (report, mut saved) = match saved {
        Some(mut saved) => {
            // Replay records this mise's relocation transform in the receipt.
            // Save it again when that changed, so later checks accept the prefix.
            let before = serde_json::to_vec(&saved.receipt)?;
            let report = saved
                .receipt
                .replay(closure, name, client, &cache.store, &prefix, &prefix)
                .map_err(|err| runtime::replay_error(err, &selection))?;
            publish |= serde_json::to_vec(&saved.receipt)? != before;
            (report, saved)
        }
        None if lookup == Lookup::LocalOffline => return Ok((dir, None)),
        None => {
            let Some((report, receipt)) = ClosurePlan::substitute_recorded_concurrent(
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
            (report, SignedOutput::from(receipt))
        }
    };
    let path = match purpose {
        Purpose::Run(app) => app.path(&report, &prefix)?,
        Purpose::Build(_) => {
            let path = selected(&report, logical)?;
            // Sync the marker before its ID can become visible to readers.
            // A publication error must never delete a possibly live prefix.
            dir.retain(logical)?;
            if retained::supported(&prefix) {
                publish = true;
                saved.build_id = Some(dir.path.file_name().unwrap().to_string_lossy().into_owned());
            }
            path
        }
    };
    if publish {
        cache.publish(&saved)?;
    }
    Ok((dir, Some(path)))
}

pub(super) fn selected(report: &Report, logical: &str) -> Result<PathBuf> {
    let selected = report
        .objects
        .first()
        .filter(|object| object.source.store_path == logical)
        .ok_or_else(|| eyre::eyre!("unexpected Nix package output"))?;
    Ok(selected.path.clone())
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
