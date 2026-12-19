//! Verified apps and development environments share immutable store objects.
//! Execution stays separate from cache publication and holds no writer lock.
use super::super::{gc, install::NixCache, roots};
use eyre::{Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod lease;
pub(super) use lease::Lease;
#[cfg(target_os = "linux")]
pub(super) use lease::Running;

pub(super) fn transport() -> impl FnMut(&str) -> io::Result<Box<dyn Read>> {
    let mut cache = None;
    move |key| {
        let client = match cache.as_ref() {
            Some(client) => client,
            None => cache.insert(NixCache::new().map_err(io::Error::other)?),
        };
        client.fetch(key)
    }
}

/// HTTPS downloads for uncached fixed outputs, such as source tarballs.
/// mise-pkg checks every body against the derivation's pinned hash before a
/// builder can use it. No credentials are sent. Refused offline.
#[cfg(target_os = "linux")]
pub(super) fn download(url: &str) -> io::Result<Box<dyn Read>> {
    use crate::config::{Settings, SettingsExt};
    if Settings::get().offline() {
        return Err(io::Error::other(format!(
            "downloading {url} for a local Nix build is disabled in offline mode"
        )));
    }
    let client = mise_tls::build_client(|| {
        super::super::install::client_builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::limited(5))
    })
    .map_err(io::Error::other)?;
    super::super::install::send(client.get(url))
}

/// Say what a local plan downloads and builds before anything runs, so a
/// long build is no surprise.
#[cfg(target_os = "linux")]
pub(super) fn announce(plan: &mise_pkg_nix_build::ClosurePlan) {
    let (fetches, builds) = (plan.fetches(), plan.builds());
    if fetches.is_empty() && builds.is_empty() {
        return;
    }
    let mut work = Vec::new();
    if !fetches.is_empty() {
        work.push(format!("downloading {} by pinned hash", fetches.len()));
    }
    if !builds.is_empty() {
        work.push(format!("building {} in the sandbox", builds.len()));
    }
    info!("not in the signed Nix cache: {}", work.join(" and "));
    for drv in fetches {
        info!("  download {drv}");
    }
    for drv in builds {
        info!("  build {drv}");
    }
}

pub(super) fn private_dir(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
        Err(err) => return Err(err.into()),
    }
    roots::private(path)
}

const MAX_RECEIPT_BYTES: u64 = 32 << 20;

pub(super) struct Runtime {
    _guard: File,
    pub(super) lease: Arc<Lease>,
    pub(super) store: PathBuf,
    metadata: PathBuf,
}

impl Runtime {
    pub(super) fn open(root: &Path, identity: &str) -> Result<Self> {
        let cache = root.join("runtime");
        private_dir(&cache)?;
        let guard = File::options()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
            .open(&cache)?;
        guard.lock()?;
        let store = cache.join("store");
        private_dir(&store)?;
        let key = hex::encode(Sha256::digest(identity));
        Ok(Self {
            _guard: guard,
            lease: Arc::new(Lease::acquire(&store)?),
            store,
            metadata: cache.join(format!("{key}.json")),
        })
    }

    /// Release the writer lock and keep only the shared store lease.
    pub(super) fn into_lease(self) -> Arc<Lease> {
        self.lease
    }

    pub(super) fn read<T: DeserializeOwned>(&self) -> Result<Option<T>> {
        let file = match File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&self.metadata)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= MAX_RECEIPT_BYTES,
            "invalid Nix runtime receipt"
        );
        Ok(Some(serde_json::from_reader(file.take(MAX_RECEIPT_BYTES))?))
    }

    pub(super) fn publish(&self, receipt: &impl Serialize) -> Result<()> {
        let temp = tempfile::NamedTempFile::new_in(self.metadata.parent().unwrap())?;
        serde_json::to_writer(&temp, receipt)?;
        ensure!(
            temp.as_file().metadata()?.len() <= MAX_RECEIPT_BYTES,
            "Nix runtime receipt is too large"
        );
        temp.as_file().sync_all()?;
        temp.persist(&self.metadata)?;
        gc::sync_dir(self.metadata.parent().unwrap())
    }
}
