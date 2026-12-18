use super::catalog::Pin;
use super::roots::{self, ID_LEN, private, validate_root};
use super::{CACHE, Output};
use crate::config::{Settings, SettingsExt};
use eyre::{Result, ensure, eyre};
use futures_util::TryStreamExt;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Cursor, Read, Write};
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
    let response = tokio::runtime::Handle::current()
        .block_on(
            client
                .get(format!("{origin}/{key}"))
                .header("Accept-Encoding", "identity")
                .send(),
        )
        .map_err(io::Error::other)?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(io::Error::other(HttpStatus(response.status())));
    }
    let stream = response.bytes_stream().map_err(io::Error::other);
    Ok(Box::new(SyncIoBridge::new(StreamReader::new(stream))))
}

pub(super) fn client() -> Result<reqwest::Client> {
    Ok(mise_tls::build_client(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .no_zstd()
            .timeout(Settings::get().http_download_timeout())
    })?)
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
    let (root, _store_guard) = roots::prepare(output)?;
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
    owner.persist(prefix.path().join(".owner"))?;
    // Transfer cleanup to the slot before materializing read-only files.
    // TempDir cannot reliably remove those on failure.
    let payload = prefix.keep().join("r");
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
    let fetch = |key: &str| -> io::Result<Reader> {
        if !key.ends_with(".narinfo") {
            return cache.fetch(key);
        }
        if !infos.contains_key(key) {
            let mut text = String::new();
            cache.fetch(key)?.take(65537).read_to_string(&mut text)?;
            infos.insert(key.to_owned(), text);
        }
        Ok(Box::new(Cursor::new(infos[key].clone())))
    };
    let store = root.join("store");
    let client = Default::default();
    let report = match pin {
        Pin::Indexed(pin) => pin.install(&client, &store, &payload, fetch)?,
        Pin::Native(tool) => tool.install(&client, &store, &payload, fetch)?,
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
    symlink(bin, slot.join("bin"))?;
    Ok(())
}

pub(super) fn check_uninstall(slot: &Path) -> Result<Option<PathBuf>> {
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
    Ok(Some(prefix))
}

pub(super) fn uninstall(slot: &Path) -> Result<()> {
    if let Some(prefix) = check_uninstall(slot)? {
        remove_copy(&prefix)?;
    }
    Ok(())
}

// Only called after check_prefix. Leave the ownership proof intact until
// every payload entry (including any interrupted relocation) is gone.
fn remove_copy(prefix: &Path) -> Result<()> {
    for entry in prefix.read_dir()? {
        let entry = entry?;
        if entry.file_name() != ".owner" {
            crate::file::remove_all(entry.path())?;
        }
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
mod tests {
    use super::*;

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
        remove_copy(&prefix)?;
        assert!(!prefix.exists());
        assert!(link.is_symlink());
        Ok(())
    }
}
