//! The certificate authorities that nixpkgs ships, for its programs on macOS.
//!
//! [SYSTEM] is what a Mac has without them, and Apple last changed that file years ago. So an
//! install also gets the list from the signed cache, like any package, and keeps it at
//! one path outside the store. Cleanup of the store does not see it, and a shell that has the
//! path in its environment gets the next list too.
//!
//! The list is chosen here and never by `mise.lock`, as the file of macOS never was. Without
//! it mise uses [SYSTEM]. It is only downloaded by `mise install`, by `mise nix run`, and by
//! a command that installs a `nix:` tool or fetches a flake shell.
use super::gc;
use super::roots::private;
use crate::config::{Settings, SettingsExt};
use crate::toolset::certificates;
use jdix_lib::nix::{Client, gc::Registry};
use jdx_err::{Result, WrapErr, ensure, err};
use mise_util::env::{MACOS_CERTIFICATES as SYSTEM, NIX_CERTIFICATES};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Once;

/// The `cacert` package of one nixpkgs revision.
struct Pin {
    /// Only for the test that compares it with mise's pinned nixpkgs.
    #[cfg_attr(not(test), allow(dead_code))]
    nixpkgs: &'static str,
    store_path: &'static str,
    /// Of [BUNDLE], in hex.
    sha256: &'static str,
}

/// Update this with the first of `nixpkgs::PINS`. The path is `cacert.outPath` for
/// `aarch64-darwin`. The file in it is the same for every system.
const PIN: Pin = Pin {
    nixpkgs: "dd3cfcafd3168dacca0c76edcb40f60247041ade",
    store_path: "/nix/store/haym25zv63gjjygc8hc9ji5992d5vxgf-nss-cacert-3.131.1",
    sha256: "81ffe9877138a9e9bee56e067479a5abd59c65cdbb310d830b13108e1afe4e33",
};

const BUNDLE: &str = "etc/ssl/certs/ca-bundle.crt";
const MAX_BUNDLE: u64 = 8 << 20;

/// Gets the list if it is missing, damaged or from another nixpkgs than this mise uses, once
/// per process. The programs work without it, so a failure is only a warning.
pub fn update() {
    static ONCE: Once = Once::new();
    if !certificates::only_system_file() {
        return;
    }
    // Around the wait too: other installs that wait must not keep the threads of the download.
    crate::file::run_blocking(|| {
        ONCE.call_once(|| {
            let updated = update_at(
                &NIX_CERTIFICATES,
                &PIN,
                &Client::default(),
                Settings::get().offline(),
                super::install::optional_transport(),
            );
            if let Err(error) = updated {
                let instead = if NIX_CERTIFICATES.is_file() {
                    "the ones it got earlier".into()
                } else {
                    format!("those of macOS in {SYSTEM}, which are older")
                };
                warn!(
                    "cannot get the certificate authorities of nixpkgs, so programs from nixpkgs use \
                     {instead}. `mise install` tries again: {error:#}"
                );
            }
        });
    });
}

fn update_at<R: Read>(
    file: &Path,
    pin: &Pin,
    client: &Client,
    offline: bool,
    fetch: impl Fn(&str) -> io::Result<R> + Sync,
) -> Result<()> {
    if fs::read(file).is_ok_and(|bytes| is_pinned(&bytes, pin)) {
        return Ok(());
    }
    if offline {
        debug!("not getting the certificate authorities of nixpkgs in offline mode");
        return Ok(());
    }
    let parent = file
        .parent()
        .ok_or_else(|| err!("no folder for {}", file.display()))?;
    let bytes = download(&parent.canonicalize()?, pin, client, fetch)?;
    // Programs read the file at any time, so it is always a complete one.
    let mut pending = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o644))
        .tempfile_in(parent)?;
    pending.write_all(&bytes)?;
    pending.as_file().sync_all()?;
    pending
        .persist(file)
        .wrap_err_with(|| format!("cannot write {}", file.display()))?;
    Ok(())
}

fn is_pinned(bytes: &[u8], pin: &Pin) -> bool {
    hex::encode(Sha256::digest(bytes)) == pin.sha256
}

/// The file from the signed package, by way of a store that only exists for this.
fn download<R: Read>(
    parent: &Path,
    pin: &Pin,
    client: &Client,
    fetch: impl Fn(&str) -> io::Result<R> + Sync,
) -> Result<Vec<u8>> {
    let mut dir = tempfile::Builder::new()
        .prefix(".nix-certificates-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    private(dir.path())?;
    let read = || -> Result<_> {
        let store = dir.path().join("store");
        let registry = Registry::initialize(&store)?;
        let install = gc::install(
            &registry,
            client,
            pin.store_path,
            None,
            &mut Default::default(),
            fetch,
        )?;
        let package = install
            .objects()
            .first()
            .ok_or_else(|| err!("empty Nix closure"))?;
        let mut bytes = Vec::new();
        fs::File::open(package.path.join(BUNDLE))?
            .take(MAX_BUNDLE)
            .read_to_end(&mut bytes)?;
        ensure!(
            is_pinned(&bytes, pin),
            "{} has another {BUNDLE} than expected",
            pin.store_path
        );
        Ok(bytes)
    };
    let bytes = read();
    // The packages in a store are read-only, which TempDir cannot remove.
    dir.disable_cleanup(true);
    crate::file::remove_all(dir.path())?;
    bytes
}

#[cfg(test)]
mod tests {
    use super::super::install::tests::signed_nar;
    use super::super::nixpkgs;
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const PATH: &str = "/nix/store/00000000000000000000000000000000-nss-cacert-1";

    /// A cache with one signed package that has `bundle`.
    struct Cache {
        client: Client,
        info: String,
        nar: Vec<u8>,
        requests: AtomicUsize,
    }

    impl Cache {
        fn new(bundle: &str) -> Result<Self> {
            let files = [(BUNDLE, bundle.as_bytes(), false)];
            let nar = jdix_store::source::nar_from_files(files)?;
            let (client, info) = signed_nar(PATH, &[], &nar)?;
            Ok(Self {
                client,
                info,
                nar,
                requests: AtomicUsize::new(0),
            })
        }

        fn update(&self, file: &Path, pin: &Pin, offline: bool) -> Result<()> {
            update_at(file, pin, &self.client, offline, |key| {
                self.requests.fetch_add(1, Ordering::Relaxed);
                Ok(if key.ends_with(".narinfo") {
                    self.info.as_bytes()
                } else {
                    self.nar.as_slice()
                })
            })
        }

        fn requests(&self) -> usize {
            self.requests.swap(0, Ordering::Relaxed)
        }
    }

    fn pin(bundle: &str) -> Pin {
        Pin {
            nixpkgs: "",
            store_path: PATH,
            sha256: hex::encode(Sha256::digest(bundle)).leak(),
        }
    }

    #[test]
    fn the_list_is_from_the_pinned_nixpkgs() {
        let url = nixpkgs::locked_source(&nixpkgs::source_hash().unwrap())
            .unwrap()
            .url()
            .unwrap();
        assert!(url.contains(PIN.nixpkgs), "update PIN together with {url}");
        assert!(jdix_lib::narinfo_path(PIN.store_path).is_some());
    }

    #[test]
    fn the_list_is_fetched_once_and_replaced_with_the_pin() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("list.pem");
        let (old, new) = (Cache::new("old")?, Cache::new("new")?);
        // Offline there is none, and that is no error.
        old.update(&file, &pin("old"), true)?;
        assert!(!file.exists());
        old.update(&file, &pin("old"), false)?;
        assert_eq!(fs::read_to_string(&file)?, "old");
        assert_eq!(old.requests(), 2);
        for offline in [false, true] {
            old.update(&file, &pin("old"), offline)?;
        }
        assert_eq!(old.requests(), 0);
        // A new pin. Offline the old list stays.
        new.update(&file, &pin("new"), true)?;
        assert_eq!(fs::read_to_string(&file)?, "old");
        new.update(&file, &pin("new"), false)?;
        assert_eq!(fs::read_to_string(&file)?, "new");
        // Also a damaged one.
        fs::write(&file, "ne")?;
        new.update(&file, &pin("new"), false)?;
        assert_eq!(fs::read_to_string(&file)?, "new");
        // Nothing else stays in the folder.
        assert_eq!(dir.path().read_dir()?.count(), 1);
        Ok(())
    }

    #[test]
    fn a_list_that_fails_verification_is_not_used() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("list.pem");
        fs::write(&file, "old")?;
        let good = Cache::new("new")?;
        let refused = |cache: Cache, pin: Pin| -> Result<()> {
            assert!(cache.update(&file, &pin, false).is_err());
            assert_eq!(fs::read_to_string(&file)?, "old");
            assert_eq!(dir.path().read_dir()?.count(), 1);
            Ok(())
        };
        // Not signed by the cache.
        let client = Client::default();
        refused(
            Cache {
                client,
                ..Cache::new("new")?
            },
            pin("new"),
        )?;
        // Not what was signed.
        let nar = Cache::new("bad")?.nar;
        refused(
            Cache {
                nar,
                ..Cache::new("new")?
            },
            pin("new"),
        )?;
        // Signed, but not what this mise expects.
        refused(good, pin("other"))?;
        // No answer.
        let offline = update_at(&file, &pin("new"), &Client::default(), false, |_| {
            Err::<&[u8], _>(io::Error::other("no network"))
        });
        assert!(offline.is_err());
        assert_eq!(fs::read_to_string(&file)?, "old");
        Ok(())
    }
}
