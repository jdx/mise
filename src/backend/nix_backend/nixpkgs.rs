//! One independently pinned source for tools and library packages. Never
//! take the expected hash, repository or download location from mise.lock.
use super::flake;
use crate::config::{Settings, SettingsExt};
use base64::{Engine, prelude::BASE64_STANDARD};
use eyre::{Result, WrapErr, ensure, eyre};
use mise_pkg::nix::nixpkgs::LargeSource;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

// Prepend a reviewed revision and NAR hash when updating the default.
// Retain issued pairs: a lock can select one, never authorize a new one.
const PINS: &[(&str, &str)] = &[(
    "dd3cfcafd3168dacca0c76edcb40f60247041ade",
    "sha256-T8KUB70oTLD9fjeCP0yS2gNVD4FiVTParnFUtZy42oI=",
)];

enum Origin {
    GitHub(&'static str),
    Local(PathBuf),
}

pub(crate) struct Source {
    hash: String,
    origin: Origin,
}

pub(crate) fn locked_source(hash: &str) -> Result<Source> {
    Source::configured()?.replay(hash, PINS)
}

/// Sync can replace a retired pin, but must propagate configuration and
/// safe-mode errors. Locked replay always requires an authorized source.
pub(crate) fn can_replay(hash: &str) -> Result<bool> {
    Ok(Source::configured()?.replay(hash, PINS).is_ok())
}

impl Source {
    // The local pair replaces the built-in pin for every nixpkgs evaluation:
    // explicit MISE_NIX_INDEX=nixpkgs, automatic fallback after a hosted
    // outage or miss, and lock replay. It comes from the user's environment
    // and its hash is checked against the archive, never against PINS.
    fn configured() -> Result<Self> {
        ensure!(
            !Settings::safe_mode(),
            "nixpkgs evaluation is disabled in safe mode"
        );
        Self::new(
            std::env::var_os("MISE_NIXPKGS_NAR").map(PathBuf::from),
            std::env::var_os("MISE_NIXPKGS_NAR_HASH"),
        )
    }

    fn new(path: Option<PathBuf>, hash: Option<std::ffi::OsString>) -> Result<Self> {
        match (path, hash) {
            (None, None) => Ok(Self {
                hash: PINS[0].1.into(),
                origin: Origin::GitHub(PINS[0].0),
            }),
            (Some(path), Some(hash)) => {
                ensure!(
                    path.is_absolute(),
                    "MISE_NIXPKGS_NAR must be an absolute path"
                );
                let hash = hash
                    .into_string()
                    .map_err(|_| eyre!("invalid MISE_NIXPKGS_NAR_HASH"))?;
                digest(&hash)?;
                Ok(Self {
                    hash,
                    origin: Origin::Local(path),
                })
            }
            _ => eyre::bail!("set MISE_NIXPKGS_NAR and MISE_NIXPKGS_NAR_HASH together"),
        }
    }

    fn replay(self, hash: &str, pins: &[(&'static str, &str)]) -> Result<Self> {
        if let Origin::Local(_) = self.origin {
            ensure!(
                self.hash == hash,
                "mise.lock differs from the configured nixpkgs source"
            );
            return Ok(self);
        }
        let &(rev, hash) = pins.iter().find(|(_, h)| *h == hash)
            .ok_or_else(|| eyre!("unrecognized nixpkgs pin in mise.lock. Supply the matching MISE_NIXPKGS_NAR and MISE_NIXPKGS_NAR_HASH for a local source"))?;
        Ok(Self {
            hash: hash.into(),
            origin: Origin::GitHub(rev),
        })
    }

    pub(super) fn url(&self) -> Option<String> {
        match self.origin {
            Origin::GitHub(rev) => Some(format!(
                "https://github.com/NixOS/nixpkgs/archive/{rev}.tar.gz"
            )),
            Origin::Local(_) => None,
        }
    }
}

pub(super) fn digest(hash: &str) -> Result<[u8; 32]> {
    hash.strip_prefix("sha256-")
        .filter(|s| s.len() == 44)
        .and_then(|s| BASE64_STANDARD.decode(s).ok())
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| eyre!("invalid pinned nixpkgs source: expected a sha256 SRI"))
}

pub(crate) fn source_hash() -> Result<String> {
    Ok(Source::configured()?.hash)
}

fn read_local(path: &Path) -> Result<Vec<u8>> {
    let archive = File::options()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW)
        .open(path)?;
    ensure!(
        archive.metadata()?.is_file(),
        "expected a regular nixpkgs NAR"
    );
    let mut bytes = Vec::new();
    archive
        .take(LargeSource::MAX_NAR as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

// Construct exactly one input from a reviewed revision and NAR hash.
// Neither the project nor its lock controls the repository or transport.
fn input_lock(rev: &str, hash: &str) -> String {
    serde_json::json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"nixpkgs": "nixpkgs"}},
        "nixpkgs": {
            "locked": {"type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": rev, "narHash": hash},
            "original": {"type": "github", "owner": "NixOS", "repo": "nixpkgs"}
        }
    }}).to_string()
}

/// Call on the blocking pool. Limit simultaneous nixpkgs-sized archives and
/// evaluator heaps. Return only the selected metadata, never the source tree.
pub(crate) fn with_source<T>(select: impl FnOnce(&LargeSource<'_>) -> Result<T>) -> Result<T> {
    Source::configured()?.with_source(select)
}

impl Source {
    pub(crate) fn with_source<T>(
        &self,
        select: impl FnOnce(&LargeSource<'_>) -> Result<T>,
    ) -> Result<T> {
        static EVALUATION: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = EVALUATION.lock().unwrap_or_else(|e| e.into_inner());
        let local;
        let fetched;
        let source = match &self.origin {
            Origin::Local(path) => {
                local = read_local(path)?;
                LargeSource::verify(&local, &self.hash).wrap_err("invalid pinned nixpkgs source")?
            }
            Origin::GitHub(rev) => {
                let lock = input_lock(rev, &self.hash);
                fetched = flake::fetch_pinned(&lock).wrap_err("fetching pinned nixpkgs")?;
                let source = fetched
                    .source("nixpkgs")
                    .wrap_err("indexing pinned nixpkgs")?;
                ensure!(
                    source.nar_hash() == self.hash,
                    "unexpected pinned nixpkgs source"
                );
                source
            }
        };
        select(&source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const HASH: &str = PINS[0].1;

    #[test]
    fn updating_the_default_replays_the_reviewed_revision_and_hash() -> Result<()> {
        let newer = (
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        );
        let pins = [newer, PINS[0]];
        let fresh = Source {
            hash: newer.1.into(),
            origin: Origin::GitHub(newer.0),
        };
        let locked = fresh.replay(HASH, &pins)?;
        assert_eq!(locked.hash, HASH);
        assert_eq!(locked.url(), Source::new(None, None)?.url());
        let Origin::GitHub(rev) = locked.origin else {
            panic!("expected a built-in source")
        };
        let lock: serde_json::Value = serde_json::from_str(&input_lock(rev, &locked.hash))?;
        let input = &lock["nodes"]["nixpkgs"]["locked"];
        assert_eq!(input["rev"], PINS[0].0);
        assert_eq!(input["narHash"], HASH);
        assert_eq!(input["owner"], "NixOS");
        assert_eq!(input["repo"], "nixpkgs");
        assert!(locked.replay("unreviewed", &pins).is_err());
        let local = Source::new(Some("/a".into()), Some(newer.1.into()))?;
        assert!(local.replay(HASH, &pins).is_err());
        Ok(())
    }

    #[test]
    fn only_complete_absolute_overrides_replace_the_builtin_pin() -> Result<()> {
        assert_eq!(Source::new(None, None)?.hash, HASH);
        let hash = || Some(HASH.into());
        let path = || Some(PathBuf::from("/test/source.nar"));
        assert!(Source::new(path(), hash())?.url().is_none());
        assert!(Source::new(None, hash()).is_err());
        assert!(Source::new(path(), None).is_err());
        assert!(Source::new(Some("relative".into()), hash()).is_err());
        assert!(Source::new(path(), Some("sha256-AA==".into())).is_err());
        Ok(())
    }

    #[test]
    fn local_archive_must_be_a_regular_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("source.nar");
        std::fs::write(&file, b"bad")?;
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link)?;
        assert!(read_local(dir.path()).is_err());
        assert!(read_local(&link).is_err());
        assert!(LargeSource::verify(&read_local(&file)?, HASH).is_err());
        Ok(())
    }
}
