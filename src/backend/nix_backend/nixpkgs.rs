//! One independently pinned source for tools and library packages. Never
//! take the expected hash, repository or download location from mise.lock.
use super::{flake, status};
use crate::config::{Settings, SettingsExt};
use crate::dirs;
use crate::file::display_path;
use crate::ui::resolve_progress;
use base64::{Engine, prelude::BASE64_STANDARD};
use jdix_lib::nix::nixpkgs::LargeSource;
use jdix_nix_build::FetchedSources;
use jdix_store::source::{PinnedArchive, TarballLimits};
use jdx_err::{Result, WrapErr, ensure, err};
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

// Prepend a reviewed revision and NAR hash when updating the default.
// Retain issued pairs: a lock can select one, never authorize a new one.
const PINS: &[(&str, &str)] = &[(
    "dd3cfcafd3168dacca0c76edcb40f60247041ade",
    "sha256-T8KUB70oTLD9fjeCP0yS2gNVD4FiVTParnFUtZy42oI=",
)];

#[derive(Debug, thiserror::Error)]
#[error("nixpkgs evaluation is disabled in safe mode")]
pub(super) struct SafeMode;

/// The disk is full. The folder says more than the temporary file that was being written.
#[derive(Debug, thiserror::Error)]
#[error("no space left in {0}. {hint}", hint = free_space())]
pub(super) struct NoSpace(String);

/// The Nix store often has something to delete then, such as what a failed install downloaded.
fn free_space() -> &'static str {
    // The cleanup leaves such a store alone.
    if std::env::var_os("MISE_NIX_ROOT").is_some() {
        return "Free some space and try again";
    }
    "Free some space and try again. `mise nix store gc --now` deletes what no tool, project or \
     flake shell needs from mise's Nix store"
}

/// The disk is full, which can be another one than that of the Nix store.
fn is_full(error: &jdx_err::Report) -> bool {
    let full = |cause: &std::io::Error| {
        matches!(
            cause.kind(),
            ErrorKind::StorageFull | ErrorKind::QuotaExceeded
        )
    };
    (error.chain()).any(|cause| cause.downcast_ref().is_some_and(full))
}

/// `error`, or only that there is no space left in `folder`.
pub(super) fn explain_full_disk(error: jdx_err::Report, folder: &Path) -> jdx_err::Report {
    if !is_full(&error) {
        return error;
    }
    debug!("{error:#}");
    NoSpace(display_path(folder)).into()
}

/// `error` from a flake command, which can write to several folders. If the disk is full, say
/// what to do about it. The error itself has the file.
pub(super) fn suggest_free_space(error: jdx_err::Report) -> jdx_err::Report {
    if !is_full(&error) || error.is::<NoSpace>() {
        return error;
    }
    error.wrap_err(format!("no space left on the disk. {}", free_space()))
}

#[derive(Clone, PartialEq, Eq)]
enum Origin {
    GitHub(&'static str),
    Local(PathBuf),
}

#[derive(Clone, PartialEq, Eq)]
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
        if Settings::safe_mode() {
            return Err(SafeMode.into());
        }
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
                    .map_err(|_| err!("invalid MISE_NIXPKGS_NAR_HASH"))?;
                digest(&hash)?;
                Ok(Self {
                    hash,
                    origin: Origin::Local(path),
                })
            }
            _ => jdx_err::bail!("set MISE_NIXPKGS_NAR and MISE_NIXPKGS_NAR_HASH together"),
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
            .ok_or_else(|| err!("unrecognized nixpkgs pin in mise.lock. Supply the matching MISE_NIXPKGS_NAR and MISE_NIXPKGS_NAR_HASH for a local source"))?;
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
        .ok_or_else(|| err!("invalid pinned nixpkgs source: expected a sha256 SRI"))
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

/// What a flake needs to lock this source as its input `nixpkgs`.
pub(super) struct FlakeInput {
    /// A whole `flake.lock`.
    pub(super) lock: String,
    /// The hash and the archive of a source that nothing can download.
    pub(super) archive: Option<(String, Vec<u8>)>,
}

/// Names a local source in a lock. It is never downloaded.
const LOCAL_REV: &str = "0000000000000000000000000000000000000000";

impl Source {
    /// Lock this source as an input that is no flake, so that nothing but the package in
    /// it is evaluated.
    pub(super) fn flake_input(&self) -> Result<FlakeInput> {
        let (rev, archive) = match &self.origin {
            Origin::GitHub(rev) => (*rev, None),
            Origin::Local(path) => (LOCAL_REV, Some((self.hash.clone(), read_local(path)?))),
        };
        let mut lock: serde_json::Value = serde_json::from_str(&input_lock(rev, &self.hash))?;
        lock["nodes"]["nixpkgs"]["flake"] = false.into();
        Ok(FlakeInput {
            lock: lock.to_string(),
            archive,
        })
    }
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

/// One verified copy of a nixpkgs source, with its index.
enum Archive {
    Local(PinnedArchive),
    GitHub(FetchedSources),
}

impl Archive {
    fn index(&self) -> Result<LargeSource<'_>> {
        match self {
            Self::Local(archive) => archive.index().wrap_err("invalid pinned nixpkgs source"),
            Self::GitHub(fetched) => fetched
                .source("nixpkgs")
                .wrap_err("indexing pinned nixpkgs"),
        }
    }
}

/// Call on the blocking pool. Calls that overlap share one verified archive.
/// Hold a permit from [super::admission::admit] while evaluating. Return only
/// the selected metadata, never the source tree.
pub(crate) fn with_source<T>(select: impl FnOnce(&LargeSource<'_>) -> Result<T>) -> Result<T> {
    Source::configured()?.with_source(select)
}

impl Source {
    pub(crate) fn with_source<T>(
        &self,
        select: impl FnOnce(&LargeSource<'_>) -> Result<T>,
    ) -> Result<T> {
        let archive = self.archive()?;
        let source = archive.index()?;
        ensure!(
            source.nar_hash() == self.hash,
            "unexpected pinned nixpkgs source"
        );
        select(&source)
    }

    /// The archive another call is using, or a newly verified one. Nothing
    /// keeps it after the last call, because it holds hundreds of megabytes.
    fn archive(&self) -> Result<Arc<Archive>> {
        static SHARED: Mutex<Option<(Source, Weak<Archive>)>> = Mutex::new(None);
        // Hold the lock while loading, so that waiting calls share the result.
        let _loading = status::loading_nixpkgs();
        resolve_progress::status("loading nixpkgs");
        let mut shared = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((source, archive)) = &*shared
            && source == self
            && let Some(archive) = archive.upgrade()
        {
            return Ok(archive);
        }
        let archive = Arc::new(self.load()?);
        *shared = Some((self.clone(), Arc::downgrade(&archive)));
        Ok(archive)
    }

    fn load(&self) -> Result<Archive> {
        match &self.origin {
            Origin::Local(path) => TarballLimits::default()
                .verify_nar(read_local(path)?, &self.hash)
                .map(Archive::Local)
                .wrap_err("invalid pinned nixpkgs source"),
            Origin::GitHub(rev) => flake::fetch_pinned(&input_lock(rev, &self.hash))
                .map(Archive::GitHub)
                .wrap_err("fetching pinned nixpkgs")
                .map_err(|error| explain_full_disk(error, &dirs::CACHE)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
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
    fn a_full_disk_names_the_folder() {
        let full = || std::io::Error::from(ErrorKind::StorageFull);
        let error = jdx_err::Report::new(jdix_nix_build::BuildError::from(full())).wrap_err("step");
        let error = explain_full_disk(error, Path::new("/cache"));
        let message = format!("no space left in /cache. {}", free_space());
        assert_eq!(format!("{error:#}"), message);
        let error = super::super::catalog::fallback_error(error);
        assert_eq!(format!("{error:#}"), message);
        let other = || jdx_err::Report::new(std::io::Error::from(ErrorKind::PermissionDenied));
        assert!(!explain_full_disk(other(), Path::new("/cache")).is::<NoSpace>());

        let flake = suggest_free_space(jdx_err::Report::new(full()).wrap_err("/nix/file"));
        let flake = format!("{flake:#}");
        let start = format!("no space left on the disk. {}: /nix/file: ", free_space());
        assert!(flake.starts_with(&start), "{flake}");
        let same = suggest_free_space(other());
        assert_eq!(format!("{same:#}"), format!("{:#}", other()));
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
    fn overlapping_calls_share_one_verified_archive() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("source.nar");
        let nar = jdix_store::source::nar_from_files([("default.nix", b"{ }".as_slice(), false)])?;
        std::fs::write(&file, &nar)?;
        let hash = jdix_store::source::nar_hash(&nar);
        let source = Source::new(Some(file.clone()), Some(hash.clone().into()))?;
        let (loaded, changed) = (Barrier::new(2), Barrier::new(2));
        std::thread::scope(|scope| {
            // The file is only read once, and both calls run at the same time.
            let first = scope.spawn(|| {
                source.with_source(|source| {
                    loaded.wait();
                    changed.wait();
                    Ok(source.nar_hash().to_owned())
                })
            });
            loaded.wait();
            std::fs::write(&file, b"bad")?;
            let second = source.with_source(|source| {
                changed.wait();
                Ok(source.nar_hash().to_owned())
            });
            assert_eq!(second?, hash);
            assert_eq!(first.join().unwrap()?, hash);
            Ok::<_, jdx_err::Report>(())
        })?;
        // A later call has to verify the file again.
        assert!(source.with_source(|_| Ok(())).is_err());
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
