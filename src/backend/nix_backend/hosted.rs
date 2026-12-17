//! The signed hosted catalog has its own authority and rollback state.
//! No lookup here can consult the embedded preview.
use super::{install, roots};
use crate::config::{Settings, SettingsExt};
use crate::dirs;
use eyre::{Result, WrapErr, ensure};
use mise_pkg_index::{
    Shard,
    feed::{Client, ClientError},
};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
#[path = "hosted_tests.rs"]
mod tests;

const ORIGIN: &str = "https://nix.jdx.dev";
// jdx/mise-pkg catalog/signing-key.hex and confirmed journal entry at
// c201e2091ed7d6e8b23efa550c66a100f7b9f90f. Neither comes from the feed.
const KEY: &str = "fac0ddea394980840d0a00e0ea3cccdfcd18fbe20fc757172648d78bbedc1c53";
const FLOOR: &str = "2:af005a45c426eaee48da643bb5a19c0ff30df4bfde7079dd3e174e46ddf6d540";
const INDEX: &str = "nix-index";
const MARKER: &str = "nix-index.initialized";
const LOCK: &str = "nix-index.lock";

pub(super) fn check_entry(info: Option<&super::PlatformInfo>) -> Result<()> {
    fn digest(value: Option<&str>, prefix: &str) -> bool {
        value.and_then(|s| s.strip_prefix(prefix)).is_some_and(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
    }
    let info = info.ok_or_else(|| eyre::eyre!("missing Nix lock entry"))?;
    ensure!(
        digest(info.nix_record.as_deref(), "v1-sha256:"),
        "missing or invalid Nix record in mise.lock"
    );
    ensure!(
        digest(info.checksum.as_deref(), "sha256:"),
        "missing or invalid Nix catalog checksum in mise.lock"
    );
    if let Some(url) = &info.url {
        let hash = url
            .strip_prefix(super::CACHE)
            .and_then(|s| s.strip_prefix('/'))
            .and_then(|s| s.strip_suffix(".narinfo"));
        ensure!(
            hash.is_some_and(|h| h.len() == 32
                && h.bytes()
                    .all(|b| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&b))),
            "invalid Nix cache URL in mise.lock"
        );
    }
    Ok(())
}

fn now() -> io::Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs())
}

fn private_empty_file(meta: &fs::Metadata) -> bool {
    meta.is_file()
        && meta.nlink() == 1
        && meta.uid() == nix::unistd::geteuid().as_raw()
        && meta.mode() & 0o077 == 0
        && meta.len() == 0
}

fn lock_index(path: &Path, create: bool) -> Result<File> {
    // DATA may be STATE. An installer already holds a shared lock on DATA
    // while rechecking its pin, so never take an exclusive lock on STATE.
    let lock = File::options()
        .read(true)
        .write(true)
        .create(create)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    let meta = lock.metadata()?;
    ensure!(private_empty_file(&meta), "invalid Nix index lock file");
    lock.lock()?;
    let current = path.symlink_metadata()?;
    ensure!(
        (meta.dev(), meta.ino()) == (current.dev(), current.ino()),
        "Nix index lock changed while waiting"
    );
    Ok(lock)
}

// Broken symlinks also count as existing state.
fn missing(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

// Publish the first checkpoint and its marker together. The staged directory
// can only exist before the first refresh. Moving it out leaves a permanent
// empty marker so deleting a live index can never reset the rollback floor.
fn stage_index(state: &Path, marker: &Path, key: [u8; 32]) -> Result<()> {
    let temp = tempfile::Builder::new()
        .prefix(".nix-index-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(state)?;
    let staged = temp.path().join(INDEX);
    fs::DirBuilder::new().mode(0o700).create(&staged)?;
    Client::new(&staged, key, FLOOR.parse()?).initialize()?;
    File::open(temp.path())?.sync_all()?;
    fs::rename(temp.path(), marker)?;
    let _ = temp.keep();
    Ok(())
}

// STATE is mise's persistent trust directory. Serialize first use there,
// before the feed's own namespace and publication lock exist. Release this
// lock before any transport or caller callback.
fn open(state: &Path, initialize: bool) -> Result<Client> {
    ensure!(
        state.is_absolute(),
        "expected an absolute mise state directory"
    );
    if initialize {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(state)?;
    }
    let guard = File::options()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(state)?;
    let held = guard.metadata()?;
    let current = state.symlink_metadata()?;
    ensure!(
        (held.dev(), held.ino()) == (current.dev(), current.ino())
            && crate::config::config_file::metadata_owned_by_user(&held),
        "expected a trusted mise state directory at {}",
        state.display()
    );

    let root = state.join(INDEX);
    let marker = state.join(MARKER);
    let _lock = lock_index(&state.join(LOCK), initialize)?;
    let mut key = [0; 32];
    hex::decode_to_slice(KEY, &mut key)?;
    if initialize && missing(&marker)? {
        ensure!(
            missing(&root)?,
            "refusing to initialize an existing Nix index"
        );
        stage_index(state, &marker, key)?;
    }
    roots::private(&marker)?;
    let staged = marker.join(INDEX);
    if !missing(&staged)? {
        ensure!(initialize && missing(&root)?, "unfinished Nix index setup");
        roots::private(&staged)?;
        Client::new(&staged, key, FLOOR.parse()?).checkpoint()?;
        guard.sync_all()?;
        fs::rename(&staged, &root)?;
    }
    // Persist the destination before the removal of the staged entry.
    // Repeat both syncs if an earlier process stopped after the rename.
    guard.sync_all()?;
    File::open(&marker)?.sync_all()?;
    roots::private(&root)?;
    let client = Client::new(&root, key, FLOOR.parse()?);
    client.checkpoint()?;
    Ok(client)
}

// Only a verified manifest can establish the absence of a target. A
// missing object on disk or a network failure must remain a lookup error.
fn lookup_error(tool: &str, system: &str, error: ClientError) -> eyre::Report {
    match error {
        ClientError::Index(mise_pkg_index::Error::Missing) => {
            super::catalog::unsupported(tool, system)
        }
        other => other.into(),
    }
}

/// Called on the blocking pool, before reserving installation paths.
pub(super) fn refresh(tool: &str, system: &str) -> Result<()> {
    if Settings::get().offline() {
        return with_cached(tool, system, |_| Ok(()));
    }
    let client = open(&dirs::STATE, true).wrap_err("opening hosted Nix index state")?;
    let http = install::client()?;
    client
        .refresh(tool, system, now()?, |key| {
            install::download(&http, ORIGIN, key)
        })
        .map_err(|error| lookup_error(tool, system, error))
        .wrap_err_with(|| format!("refreshing hosted Nix index for {tool} on {system}"))?;
    Ok(())
}

/// Recheck freshness and the rollback floor at consumption. Never initialize
/// state, consult the network or retain a previously authorized shard here.
pub(super) fn with_cached<T>(
    tool: &str,
    system: &str,
    consume: impl FnOnce(&Shard) -> Result<T>,
) -> Result<T> {
    let client = open(&dirs::STATE, false).wrap_err("opening existing hosted Nix index state")?;
    client
        .with_cached(tool, system, now, consume)
        .map_err(|error| lookup_error(tool, system, error))
        .wrap_err_with(|| format!("verifying cached Nix index for {tool} on {system}"))?
}
