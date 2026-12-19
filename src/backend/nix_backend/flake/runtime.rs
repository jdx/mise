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

/// The host that only reviewed public Go module approvals may reach.
pub(super) const GO_PROXY_HOST: &str = "proxy.golang.org";

/// Whether `url` names the public Go module proxy, however its host is
/// spelled (case, default port, trailing dot).
pub(super) fn is_go_proxy(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(|host| {
        host.trim_end_matches('.')
            .eq_ignore_ascii_case(GO_PROXY_HOST)
    })
}

/// Whether a generic download may follow a redirect to `url` after `hops`
/// earlier ones. A redirect never reaches the Go proxy, whose requests
/// disclose module names and need an approval.
pub(super) fn redirect(url: &reqwest::Url, hops: usize) -> Result<(), &'static str> {
    if hops >= 5 {
        Err("too many redirects")
    } else if is_go_proxy(url) {
        Err("redirect to the Go module proxy needs a reviewed public Go module approval")
    } else {
        Ok(())
    }
}

/// HTTPS downloads for uncached fixed outputs, such as source tarballs.
/// mise-pkg checks every body against the derivation's pinned hash before a
/// builder can use it. No credentials are sent. Refused offline, and never
/// sent to the Go module proxy or a private network address, directly or by
/// redirect.
pub(super) fn download(url: &str) -> io::Result<Box<dyn Read>> {
    use crate::config::{Settings, SettingsExt};
    let parsed = reqwest::Url::parse(url).map_err(io::Error::other)?;
    if is_go_proxy(&parsed) {
        return Err(io::Error::other(format!(
            "{url} needs a reviewed public Go module approval"
        )));
    }
    if Settings::get().offline() {
        return Err(io::Error::other(format!(
            "downloading {url} for a local Nix build is disabled in offline mode"
        )));
    }
    super::fetches::check_destination(&parsed).map_err(io::Error::other)?;
    super::super::install::send(super::fetches::guarded_client()?.get(parsed))
}

/// Say what a local plan downloads and builds before anything runs, so a
/// long build is no surprise.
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

/// Whether to use the user's own /nix/store: `nix.system_store` is on and
/// the store is set up for this user. On but unusable is an error, never a
/// silent fallback to the private store.
pub(crate) fn system_store() -> Result<bool> {
    use mise_pkg_store::system::{self, Status};
    if !crate::config::Settings::get().nix.system_store {
        return Ok(false);
    }
    match system::status() {
        Status::Healthy => Ok(true),
        status => eyre::bail!(
            "nix.system_store is on, but {status}. Run `mise nix store setup`, or `mise settings unset nix.system_store`"
        ),
    }
}

impl Runtime {
    /// Whether this runtime's store is the user's own /nix/store.
    pub(super) fn in_system_store(&self) -> bool {
        mise_pkg_store::system::is_system_store(&self.store)
    }
}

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
        // The private store always exists, so cleanup finds the layout it
        // expects whichever store is in use.
        let private = cache.join("store");
        private_dir(&private)?;
        // With nix.system_store, shared objects live verbatim at their
        // original paths in the user's own /nix/store instead. Receipts are
        // kept per store: one recorded for the other store would replay
        // objects this one lacks.
        let (store, key) = if system_store()? {
            let key = format!("system-store:{identity}");
            (PathBuf::from(mise_pkg_store::system::STORE), key)
        } else {
            (private, identity.to_owned())
        };
        let key = hex::encode(Sha256::digest(key));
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

#[cfg(test)]
mod tests {
    use super::{is_go_proxy, redirect};

    #[test]
    fn the_go_proxy_is_matched_by_host() {
        for url in [
            "https://proxy.golang.org/x/@v/list",
            "https://PROXY.golang.org/x/@v/list",
            "https://proxy.golang.org:443/x/@v/list",
            "https://proxy.golang.org./x/@v/list",
            "http://proxy.golang.org/x",
        ] {
            let url = reqwest::Url::parse(url).unwrap();
            assert!(is_go_proxy(&url), "{url}");
            assert!(redirect(&url, 0).is_err(), "{url}");
        }
        for url in [
            "https://proxy.golang.org.example.com/x",
            "https://example.com/proxy.golang.org/x",
        ] {
            let url = reqwest::Url::parse(url).unwrap();
            assert!(!is_go_proxy(&url), "{url}");
            assert!(redirect(&url, 4).is_ok(), "{url}");
            assert!(redirect(&url, 5).is_err(), "{url}");
        }
    }
}
