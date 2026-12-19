use super::catalog::Pin;
use super::roots::{self, ID_LEN, private, validate_root};
use super::{CACHE, Output, gc};
use crate::config::{Settings, SettingsExt};
use eyre::{Result, ensure, eyre};
use futures_util::TryStreamExt;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use tokio_util::io::{StreamReader, SyncIoBridge};

type Reader = Box<dyn Read>;

#[derive(Debug, thiserror::Error)]
#[error("Nix cache returned {0}")]
pub(super) struct HttpStatus(pub(super) reqwest::StatusCode);

pub(super) fn download(client: &reqwest::Client, origin: &str, key: &str) -> io::Result<Reader> {
    if Settings::get().offline() {
        return Err(io::Error::other("missing Nix cache object in offline mode"));
    }
    if key.split('/').any(|s| {
        matches!(s, "" | "." | "..")
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
    }) {
        return Err(io::Error::other("invalid Nix binary cache key"));
    }
    send(client.get(format!("{origin}/{key}")))
}

pub(super) fn send(request: reqwest::RequestBuilder) -> io::Result<Reader> {
    let response = tokio::runtime::Handle::current()
        .block_on(request.header("Accept-Encoding", "identity").send())
        .map_err(io::Error::other)?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(io::Error::other(HttpStatus(response.status())));
    }
    let stream = response.bytes_stream().map_err(io::Error::other);
    Ok(Box::new(SyncIoBridge::new(StreamReader::new(stream))))
}

pub(super) fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_gzip()
        .no_zstd()
        .timeout(Settings::get().http_download_timeout())
}

pub(super) fn client() -> Result<reqwest::Client> {
    Ok(mise_tls::build_client(client_builder)?)
}

/// Fixed-origin binary cache transport for synchronous mise-pkg callbacks.
/// Call fetch from a blocking context within the Tokio runtime.
pub struct NixCache(reqwest::Client);

impl NixCache {
    pub fn new() -> Result<Self> {
        Ok(Self(client()?))
    }

    pub fn fetch(&self, key: &str) -> io::Result<Box<dyn Read>> {
        download(&self.0, CACHE, key)
    }
}

pub(super) fn install(output: &Output, slot: &Path) -> Result<()> {
    output.with_pin(|pin| install_verified(output, slot, pin))
}

fn install_verified(output: &Output, slot: &Path, pin: Pin<'_>) -> Result<()> {
    let (root, store_guard) = roots::prepare(output)?;
    fs::create_dir_all(slot)?;
    let owner = tempfile::NamedTempFile::new_in(&root)?;
    fs::write(owner.path(), slot.canonicalize()?.as_os_str().as_bytes())?;
    let prefix = tempfile::Builder::new()
        .prefix("")
        .rand_bytes(ID_LEN)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&root)?;
    // Make the copy discoverable before any package data is written. The
    // locked slot is still marked incomplete. A retry follows this exact
    // link even if the preferred store changed in the meantime.
    symlink(prefix.path(), slot.join(".mise-nix"))?;
    owner.persist(prefix.path().join(".owner"))?.sync_all()?;
    gc::sync_dir(slot)?;
    // Transfer cleanup to the slot before materializing read-only files.
    // TempDir cannot reliably remove those on failure.
    let prefix = prefix.keep();
    let payload = prefix.join("r");
    fs::DirBuilder::new().mode(0o700).create(&payload)?;
    let cache = NixCache::new()?;
    // Only save metadata after verification. Recheck signatures and the
    // root digest even when all the inputs came from the local cache.
    let metadata = root.join(format!("{}.json", output.metadata_key()));
    let mut infos: BTreeMap<String, String> = match File::open(&metadata) {
        Ok(file) => serde_json::from_reader(file.take(32 << 20))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(e.into()),
    };
    let store = root.join("store");
    let client = Default::default();
    let registry = gc::registry(&store)?;
    let (path, indexed) = match &pin {
        Pin::Indexed(pin) => {
            pin.check_prefix(&payload)?;
            (&pin.record().resolution.store_path, Some(pin.record()))
        }
        Pin::Native(tool) => (&tool.output().record().store_path, None),
    };
    let install = gc::install(&registry, &client, path, indexed, &mut infos, |key| {
        cache.fetch(key)
    })?;
    let replay = |key: &str| gc::replay(&infos, key);
    let report = match pin {
        Pin::Indexed(pin) => pin.install(&client, &store, &payload, replay)?,
        Pin::Native(tool) => tool.install(&client, &store, &payload, replay)?,
    };
    let pending = tempfile::NamedTempFile::new_in(&root)?;
    serde_json::to_writer(&pending, &infos)?;
    pending.persist(metadata)?;
    let package = report
        .objects
        .first()
        .ok_or_else(|| eyre!("empty Nix closure"))?;
    let bin = package.path.join("bin");
    ensure!(bin.is_dir(), "Nix output has no bin directory");
    File::create_new(slot.join(".mise-nix-record"))?
        .write_all(super::catalog::receipt(&output.lock())?.as_bytes())?;
    gc::publish(&registry, &[install], &infos, &prefix, None, || {
        symlink(bin, slot.join("bin"))?;
        Ok(())
    })?;
    drop(store_guard);
    roots::automatic::after_change(&root);
    Ok(())
}

pub(super) fn check_uninstall(slot: &Path) -> Result<Option<PathBuf>> {
    let Some((path, _guard)) = owned_prefix(slot)? else {
        return Ok(None);
    };
    gc::Retirement::load(&path, &Default::default())?;
    Ok(Some(path))
}

fn owned_prefix(slot: &Path) -> Result<Option<(PathBuf, File)>> {
    let prefix = match fs::read_link(slot.join(".mise-nix")) {
        Ok(path) => path,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let root = prefix
        .parent()
        .ok_or_else(|| eyre!("missing Nix prefix parent"))?;
    // A detached slot can outlive the store and its entire parent chain.
    // No payload can be removed when the recorded root is absent.
    if !root.try_exists()? {
        return Ok(None);
    }
    ensure!(
        roots::is_configured(root),
        "set MISE_NIX_ROOT to the original private directory to remove this Nix installation"
    );
    validate_root(root)?;
    // A standalone uninstall holds a slot lock but no install publication
    // lock. Exclude collection throughout each check and actual retirement.
    let guard = roots::lock_publication(root)?;
    if !prefix.try_exists()? {
        return Ok(None);
    }
    private(root)?;
    private(&prefix)?;
    if prefix.read_dir()?.next().is_none() {
        // Removal stopped after unlinking the marker. No payload remains
        // and we cannot claim an unmarked directory.
        return Ok(None);
    }
    check_prefix(root, &prefix, &slot.canonicalize()?)?;
    Ok(Some((prefix, guard)))
}

pub(super) fn uninstall(slot: &Path) -> Result<()> {
    if let Some((prefix, guard)) = owned_prefix(slot)? {
        remove_copy(&prefix, &Default::default())?;
        drop(guard);
        if let Some(root) = prefix.parent() {
            roots::automatic::after_change(root);
        }
    }
    Ok(())
}

// Only called after check_prefix. Leave the ownership proof intact until
// every payload entry (including any interrupted relocation) is gone.
fn remove_copy(prefix: &Path, client: &mise_pkg::nix::Client) -> Result<()> {
    let retirement = gc::Retirement::load(prefix, client)?;
    for entry in prefix.read_dir()? {
        let entry = entry?;
        if entry.file_name() != ".owner" && entry.file_name() != gc::RECORD {
            crate::file::remove_all(entry.path())?;
        }
    }
    if let Some(retirement) = retirement {
        // The slot link no longer resolves. Persist that fact first.
        gc::sync_dir(prefix)?;
        retirement.finish()?;
        fs::remove_file(prefix.join(gc::RECORD))?;
    }
    fs::remove_file(prefix.join(".owner"))?;
    fs::remove_dir(prefix)?;
    Ok(())
}

fn check_prefix(root: &Path, prefix: &Path, slot: &Path) -> Result<()> {
    let id = prefix.file_name().and_then(|n| n.to_str());
    ensure!(
        prefix.parent() == Some(root)
            && id
                .is_some_and(|s| s.len() == ID_LEN && s.bytes().all(|b| b.is_ascii_alphanumeric())),
        "unexpected Nix installation path"
    );
    private(prefix)?;
    let marker = prefix.join(".owner");
    let meta = marker.symlink_metadata()?;
    ensure!(
        meta.is_file()
            && meta.len() == slot.as_os_str().len() as u64
            && fs::read(marker)? == slot.as_os_str().as_bytes(),
        "Nix prefix belongs to another installation"
    );
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::os::unix::fs::OpenOptionsExt;

    #[test]
    fn missing_store_parent_leaves_only_the_slot_to_remove() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let slot = tmp.path().canonicalize()?;
        let root = slot.join("gone/store");
        symlink(root.join("ab"), slot.join(".mise-nix"))?;
        assert_eq!(check_uninstall(&slot)?, None);
        fs::create_dir_all(&root)?;
        assert!(check_uninstall(&slot).is_err());
        Ok(())
    }

    #[test]
    fn standalone_retirement_excludes_collection_until_the_prefix_is_gone() -> Result<()> {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let slot = tmp.path().canonicalize()?;
        let root = slot.join("custom");
        let prefix = root.join("ab");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&prefix)?;
        symlink(&prefix, slot.join(".mise-nix"))?;
        fs::write(prefix.join(".owner"), slot.as_os_str().as_bytes())?;
        let mut env = mise_util::testing::EnvVarGuard::new();
        env.set("MISE_NIX_ROOT", &root);
        let (path, guard) = owned_prefix(&slot)?.unwrap();
        let collector = File::open(&root)?;
        assert!(matches!(
            collector.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        remove_copy(&path, &Default::default())?;
        assert!(!prefix.exists());
        assert!(matches!(
            collector.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(guard);
        collector.try_lock()?;
        Ok(())
    }

    #[test]
    fn removal_requires_a_private_prefix_owned_by_this_slot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let slot = Path::new("/mise/installs/nix-jq/1.8.2");
        let prefix = root.join("ab");
        fs::DirBuilder::new().mode(0o700).create(&prefix)?;
        fs::write(prefix.join(".owner"), slot.as_os_str().as_bytes())?;
        fs::create_dir(prefix.join("r"))?;
        fs::write(prefix.join("r/partial"), b"incomplete")?;
        fs::set_permissions(prefix.join("r"), fs::Permissions::from_mode(0o555))?;
        assert!(check_prefix(root, &prefix, Path::new("/other")).is_err());
        assert!(check_prefix(root, &root.join("store"), slot).is_err());
        let link = root.join("cd");
        symlink(&prefix, &link)?;
        assert!(check_prefix(root, &link, slot).is_err());
        assert!(prefix.exists());
        check_prefix(root, &prefix, slot)?;
        remove_copy(&prefix, &Default::default())?;
        assert!(!prefix.exists());
        assert!(link.is_symlink());
        Ok(())
    }
    pub(in super::super) fn signed_fixture()
    -> Result<(mise_pkg::nix::Client, &'static str, String, Vec<u8>)> {
        signed_at("/nix/store/00000000000000000000000000000000-example")
    }

    pub(in super::super) fn signed_at(
        path: &str,
    ) -> Result<(mise_pkg::nix::Client, &str, String, Vec<u8>)> {
        use base64::{Engine, prelude::BASE64_STANDARD};
        use ed25519_dalek::{Signer, SigningKey};
        use mise_pkg::nix::Client;
        let key = SigningKey::from_bytes(&[7; 32]);
        let client = Client::new(&format!(
            "test:{}",
            BASE64_STANDARD.encode(key.verifying_key().to_bytes())
        ))?;
        let mut nar = Vec::new();
        for token in [
            "nix-archive-1",
            "(",
            "type",
            "regular",
            "contents",
            "data",
            ")",
        ] {
            nar.extend_from_slice(&(token.len() as u64).to_le_bytes());
            nar.extend_from_slice(token.as_bytes());
            nar.resize(nar.len().next_multiple_of(8), 0);
        }
        let hash = "sha256:1wqx8a5qs99r29xk5zqwq3gbm4f9ffq1g54wj3qwjckia6036l2m";
        let size = nar.len();
        let sig = key.sign(format!("1;{path};{hash};{size};").as_bytes());
        let info = format!(
            "StorePath: {path}\nURL: nar/{}.nar\nCompression: none\nFileHash: {hash}\nFileSize: {size}\nNarHash: {hash}\nNarSize: {size}\nReferences: \nSig: test:{}\n",
            &hash[7..],
            BASE64_STANDARD.encode(sig.to_bytes())
        );
        Ok((client, path, info, nar))
    }

    #[test]
    fn gc_receipts_survive_failed_publication_and_retire_only_the_owned_copy() -> Result<()> {
        use mise_pkg::nix::{
            Client,
            gc::{Entry, Inventory, Registry},
        };
        let temp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let parent = temp.path().canonicalize()?;
        let store = parent.join("store");
        let registry = gc::registry(&store)?;
        let (client, path, info, nar) = signed_fixture()?;
        let object = client.resolve(path, |_| Ok(info.as_bytes()))?.remove(0);
        let candidate = || -> Result<bool> {
            let entries = [Entry {
                object: &object,
                unreferenced_since: None,
            }];
            let inventory = Inventory {
                entries: &entries,
                roots: &[],
                complete: true,
            };
            Ok(Registry::open(&store)?.plan(&inventory, 1, 0)?.objects[0].is_candidate())
        };
        let slot = parent.join("slot");
        let create = |name: &str, fail: bool| -> Result<PathBuf> {
            let prefix = parent.join(name);
            fs::DirBuilder::new().mode(0o700).create(&prefix)?;
            fs::write(prefix.join(".owner"), slot.as_os_str().as_bytes())?;
            fs::create_dir(prefix.join("r"))?;
            let mut infos = gc::Infos::new();
            let install = gc::install(&registry, &client, path, None, &mut infos, |key| {
                Ok(if key.ends_with(".narinfo") {
                    info.as_bytes()
                } else {
                    nar.as_slice()
                })
            })?;
            gc::publish(&registry, &[install], &infos, &prefix, None, || {
                assert!(!candidate()?);
                ensure!(!fail, "slot already taken");
                Ok(())
            })?;
            Ok(prefix)
        };
        assert!(
            create("aa", true)
                .unwrap_err()
                .to_string()
                .contains("slot already taken")
        );
        assert!(candidate()?);
        // Simulate losing the process after the recovery file became
        // durable but before the registry activated this generation.
        let interrupted = parent.join("xy");
        fs::DirBuilder::new().mode(0o700).create(&interrupted)?;
        fs::write(interrupted.join(".owner"), slot.as_os_str().as_bytes())?;
        let error = registry
            .record_installation_with(&object, |id| {
                let mut file = File::options()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(interrupted.join(gc::RECORD))?;
                let record = serde_json::json!({
                    "prefix": interrupted,
                    "owners": { (path): id },
                    "infos": { (mise_pkg::narinfo_path(path).unwrap()): info }
                });
                serde_json::to_writer(&mut file, &record)?;
                file.sync_all()?;
                Err(io::Error::other("interrupted"))
            })
            .unwrap_err();
        error.cancel()?;
        assert!(candidate()?);
        check_prefix(&parent, &interrupted, &slot)?;
        remove_copy(&interrupted, &client)?;
        assert!(!interrupted.exists());
        let first = create("ab", false)?;
        let second = create("cd", false)?;
        let record = first.join(gc::RECORD);
        let original = fs::read(&record)?;
        for invalid in ["", "validbutnotfound"] {
            let mut damaged: serde_json::Value = serde_json::from_slice(&original)?;
            damaged["owners"][path] = invalid.into();
            fs::write(&record, serde_json::to_vec(&damaged)?)?;
            assert!(remove_copy(&first, &client).is_err());
            assert!(first.join("r").exists());
        }
        fs::copy(second.join(gc::RECORD), &record)?;
        assert!(remove_copy(&first, &client).is_err());
        fs::write(&record, &original)?;
        assert!(remove_copy(&first, &Client::default()).is_err());
        assert!(first.join("r").exists());
        check_prefix(&parent, &first, &slot)?;
        remove_copy(&first, &client)?;
        assert!(!candidate()?);
        remove_copy(&second, &client)?;
        assert!(candidate()?);
        assert_eq!(
            fs::read(store.join(path.strip_prefix("/nix/store/").unwrap()))?,
            b"data"
        );
        Ok(())
    }

    #[test]
    fn gc_bootstrap_never_recreates_a_missing_store() -> Result<()> {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let store = root.path().join("store");
        let lock = root.path().join(".mise-gc.lock");
        let foreign = root.path().join("foreign");
        fs::write(&foreign, "unrelated")?;
        fs::hard_link(&foreign, &lock)?;
        assert!(gc::registry(&store).is_err());
        fs::remove_file(&lock)?;
        std::thread::scope(|scope| {
            let concurrent = scope.spawn(|| gc::registry(&store));
            gc::registry(&store).unwrap();
            concurrent.join().unwrap().unwrap();
        });
        fs::rename(&store, root.path().join("offline"))?;
        assert!(gc::registry(&store).is_err());
        assert!(!store.exists());
        Ok(())
    }
}
