//! The signed hosted catalog has its own authority and rollback state.
use super::{install, roots};
use crate::config::{Settings, SettingsExt};
use crate::dirs;
use crate::file::display_path;
use jdix_index::{
    Shard,
    feed::{Client, ClientError, DamagedFile},
};
use jdx_err::{Result, WrapErr, ensure};
use std::fs::{self, File};
use std::io::{
    self,
    ErrorKind::{PermissionDenied, ReadOnlyFilesystem},
};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
#[path = "hosted_tests.rs"]
mod tests;

mod outage;
pub(super) use outage::{Unavailable, got_no_answer, is_outage, root_cause};

const ORIGIN: &str = "https://nix.jdx.dev";
// KEY is jdx/mise-pkg catalog/signing-key.hex at
// 4a0f46aca7944705c553a9e105e0f660e0447777 (the key rotation, mise-pkg#401).
// FLOOR is the first checkpoint that key signed. Both are pinned here, so the
// client never takes its trust root from the feed.
const KEY: &str = "18e5c808134f37ef2e23cfb8f62009f4c146466f770c152244dcb4d1bb63298d";
const FLOOR: &str = "1:4a7bd3cc860819c9b3f9be003b843ca19189f13af3ed904286cb761a06c1fad3";
const INDEX: &str = "nix-index";
const MARKER: &str = "nix-index.initialized";
const LOCK: &str = "nix-index.lock";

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
    let open = |write: bool| {
        File::options()
            .read(true)
            .write(write)
            .create(write && create)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)
    };
    // The lock doesn't need write access, so a state folder that can only be read works.
    let lock = match open(true) {
        Err(e) if matches!(e.kind(), PermissionDenied | ReadOnlyFilesystem) => {
            open(false).map_err(|_| e)
        }
        lock => lock,
    }
    .wrap_err_with(|| format!("opening {}", display_path(path)))?;
    let meta = lock.metadata()?;
    ensure!(private_empty_file(&meta), "invalid Nix index lock file");
    lock.lock()
        .wrap_err_with(|| format!("locking {}", display_path(path)))?;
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

/// mise's state directory can't be created, or it or the folder above isn't only the user's.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Untrusted(String);

/// Refuse `folder`, which is mise's state directory or above it, if another user owns it or can
/// change it.
fn check_state(folder: &Path, meta: &fs::Metadata) -> Result<()> {
    let name = display_path(folder);
    if meta.is_symlink() {
        return Err(Untrusted(format!(
            "{name} is a symlink. Set MISE_STATE_DIR to the real folder"
        ))
        .into());
    }
    if !meta.is_dir() {
        return Err(Untrusted(format!("{name} is not a folder")).into());
    }
    if crate::config::config_file::metadata_owned_by_user(meta) {
        return Ok(());
    }
    let user = nix::unistd::geteuid().as_raw();
    let sudo = std::env::var_os("SUDO_UID").is_some();
    Err(Untrusted(not_yours(folder, meta.uid(), user, sudo)).into())
}

/// Why `folder`, which `owner` owns, can't have mise's state for `user`, and what to do. This has
/// no command that changes the folder: it can be one that others need, such as /usr/share or /tmp.
fn not_yours(folder: &Path, owner: u32, user: u32, sudo: bool) -> String {
    let name = display_path(folder);
    if owner == user {
        return format!(
            "other users can write to {name}, which mise needs for its state. Set MISE_STATE_DIR \
             to a folder that only you can write to"
        );
    }
    let who = |id| match id {
        0 => "root".to_string(),
        id => format!("user {id}"),
    };
    let belongs = format!(
        "{name}, which mise needs for its state, belongs to {}, and mise runs as {}",
        who(owner),
        who(user)
    );
    // `sudo` can keep the user's HOME.
    if user == 0 && sudo {
        format!("{belongs}. Run mise without `sudo`, or use `sudo -H` to install for root")
    } else {
        format!("{belongs}. Set MISE_STATE_DIR to a folder of your own")
    }
}

/// `result` of [open], where `step` says nothing more about a folder that can't be used.
fn opened(result: Result<Client>, step: &'static str) -> Result<Client> {
    result.map_err(|error| match error.is::<Untrusted>() {
        true => error,
        false => error.wrap_err(step),
    })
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
            .create(state)
            .map_err(|error| match super::roots::no_permission(state, &error) {
                Some(message) => Untrusted(message).into(),
                None => jdx_err::Report::new(error),
            })?;
    }
    let current = state.symlink_metadata()?;
    if current.is_symlink() {
        check_state(state, &current)?;
    }
    let guard = File::options()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(state)?;
    let held = guard.metadata()?;
    let current = state.symlink_metadata()?;
    ensure!(
        (held.dev(), held.ino()) == (current.dev(), current.ino()),
        "expected a trusted mise state directory at {}",
        state.display()
    );
    check_state(state, &held)?;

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

/// The saved file of the index that `error` is about. With a network, jdix downloads such a file
/// again.
fn damaged(error: &io::Error) -> Option<&Path> {
    Some(error.get_ref()?.downcast_ref::<DamagedFile>()?.path())
}

/// Which saved file of the index is damaged, and what to do.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Damaged(String);

// Only a tool's own verified bucket can establish the absence of a target. A
// missing object on disk or a network failure must remain a lookup error.
#[derive(Debug, thiserror::Error)]
#[error("verified hosted manifest has no matching Nix shard")]
pub(super) struct Absent;

fn lookup_error(tool: &str, system: &str, error: ClientError) -> jdx_err::Report {
    match error {
        ClientError::Io(ref io) if let Some(file) = damaged(io) => {
            let file = display_path(file);
            let host = ORIGIN.trim_start_matches("https://");
            debug!("{error}");
            Damaged(format!(
                "{file} is damaged. mise replaces it when it can reach {host}, but not in offline \
                 mode"
            ))
            .into()
        }
        ClientError::Index(jdix_index::Error::Missing) => {
            super::catalog::unsupported(tool, system).wrap_err(Absent)
        }
        other => other.into(),
    }
}

/// Whether `error` says only that the index or nixpkgs could not be asked: mise is offline, or
/// got no answer. Anything that was received and is wrong is a different error.
pub(super) fn is_unreachable(error: &jdx_err::Report) -> bool {
    error.is::<Stale>()
        || error.is::<NoConnection>()
        || super::flake::is_missing_input(error)
        || error
            .chain()
            .any(|cause| cause.downcast_ref::<io::Error>().is_some_and(is_outage))
        || error
            .downcast_ref::<Failure>()
            .is_some_and(|failure| failure.is_unreachable)
}

/// There is no way to the server. This is the whole message, without what mise asked it for.
#[derive(Debug, thiserror::Error)]
#[error("can't reach {host}: {reason}. Check the network connection")]
pub(super) struct NoConnection {
    host: String,
    reason: String,
}

/// The server gave no answer, and what is saved can't be used either. That is a problem of its
/// own, such as a damaged file, so [explain_no_connection] keeps it.
#[derive(Debug, thiserror::Error)]
#[error("cannot get a newer Nix index, and the saved one can't be used ({0})")]
struct SavedUnusable(String);

/// `error`, or only that a server can't be reached. Do this last: nothing knows the cause then.
///
/// This drops the steps that led to the request, so nothing may report another problem only in
/// those. The first I/O error has to be the request's own: jdix adds what is wrong with a saved
/// copy to an error in between, or turns the whole into a text.
pub(super) fn explain_no_connection(error: jdx_err::Report) -> jdx_err::Report {
    let unreached = (error.chain())
        .find_map(|cause| cause.downcast_ref::<io::Error>())
        .and_then(outage::unreached);
    let Some((host, reason)) = unreached else {
        return error;
    };
    debug!("{error:#}");
    if let Some(SavedUnusable(saved)) = error.downcast_ref() {
        return Failure {
            message: format!(
                "can't reach {host} for a newer Nix index: {reason}, and the saved one can't be \
                 used: {saved}"
            ),
            is_unreachable: is_unreachable(&error),
        }
        .into();
    }
    NoConnection { host, reason }.into()
}

/// `error`, which says that there is no newer index, with why the `saved` one can't be used.
/// Without one, there is nothing to add.
fn without_newer(state: &Path, error: jdx_err::Report, saved: &jdx_err::Report) -> jdx_err::Report {
    let unfetched = matches!(saved.downcast_ref(), Some(ClientError::Unfetched));
    if unfetched || outage::first_use(state).unwrap_or(false) {
        debug!("{saved:#}");
        return error;
    }
    error.wrap_err(SavedUnusable(format!("{saved:#}")))
}

/// An error kept for others who need the same answer. [is_unreachable] still knows it.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub(super) struct Failure {
    message: String,
    is_unreachable: bool,
}

impl From<jdx_err::Report> for Failure {
    fn from(error: jdx_err::Report) -> Self {
        Self {
            message: format!("{error:#}"),
            is_unreachable: is_unreachable(&error),
        }
    }
}

/// The saved index is too old to use, and there was no answer to a request for a newer one.
#[derive(Debug, thiserror::Error)]
#[error("the saved Nix index is too old, and no newer one can be downloaded now")]
struct Stale;

enum ReadPolicy {
    Strict,
    AutomaticOffline,
}

/// Whether the server did not say which index is the newest. For a locked tool this can be wider
/// than [Unavailable], since no other source is chosen.
fn no_pointer(error: &jdx_err::Report) -> bool {
    error.is::<Unavailable>()
        || error
            .downcast_ref::<io::Error>()
            .is_some_and(outage::got_no_answer)
}

/// What a lookup may do if the index can't be reached.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Request {
    /// Nothing, without `MISE_OFFLINE=1`.
    Exact,
    /// Use the saved index, or choose another source if it doesn't have the tool.
    Automatic,
    /// Use the saved index. The lock entry names the record that it must have, and the
    /// index is checked as always: its signature, age and rollback floor.
    Locked,
}

fn refresh(tool: &str, system: &str, request: Request) -> Result<ReadPolicy> {
    let automatic = request == Request::Automatic;
    let settings = Settings::get();
    if settings.offline() {
        if automatic && outage::first_use(&dirs::STATE)? {
            return Err(Unavailable.into());
        }
        return Ok(if automatic {
            ReadPolicy::AutomaticOffline
        } else {
            ReadPolicy::Strict
        });
    }
    if settings.prefer_offline() && with_cached(tool, system, |_| Ok(())).is_ok() {
        return Ok(ReadPolicy::Strict);
    }
    let http = install::client()?;
    let mut pointer = if request != Request::Exact {
        match outage::pointer(|key| install::download(&http, ORIGIN, key)) {
            Ok(pointer) => Some(pointer),
            Err(error)
                if automatic && error.is::<Unavailable>() && !outage::first_use(&dirs::STATE)? =>
            {
                // Require a fresh, authenticated offline lookup even when
                // the channel pointer is temporarily unavailable.
                return Ok(ReadPolicy::AutomaticOffline);
            }
            // Say why there is no newer index only if the saved one can't be used.
            Err(error) if request == Request::Locked && no_pointer(&error) => {
                return match with_cached(tool, system, |_| Ok(())) {
                    Ok(()) => Ok(ReadPolicy::Strict),
                    Err(saved) => Err(without_newer(&dirs::STATE, error, &saved).wrap_err(
                        format!("refreshing hosted Nix index for {tool} on {system}"),
                    )),
                };
            }
            Err(error) => {
                return Err(error).wrap_err_with(|| {
                    format!("refreshing hosted Nix index for {tool} on {system}")
                });
            }
        }
    } else {
        None
    };
    let client = opened(open(&dirs::STATE, true), "opening hosted Nix index state")?;
    let result = client.refresh(tool, system, now()?, |key| {
        if let Some((expected, bytes)) = pointer.take() {
            if key != expected {
                return Err(io::Error::other("unexpected Nix channel pointer"));
            }
            return Ok(Box::new(io::Cursor::new(bytes)) as Box<dyn io::Read>);
        }
        install::download(&http, ORIGIN, key)
    });
    match result {
        // Both outcomes persist their proof. Recheck time and floor at use.
        Ok(_) | Err(ClientError::Index(jdix_index::Error::Missing)) => Ok(ReadPolicy::Strict),
        Err(error) => Err(lookup_error(tool, system, error))
            .wrap_err_with(|| format!("refreshing hosted Nix index for {tool} on {system}")),
    }
}

/// Called on the blocking pool, before reserving installation paths.
pub(super) fn lookup<T>(
    tool: &str,
    system: &str,
    request: Request,
    consume: impl FnOnce(&Shard) -> Result<T>,
) -> Result<T> {
    read(tool, system, refresh(tool, system, request)?, consume)
}

/// Recheck freshness and the rollback floor at consumption. Never initialize
/// state, consult the network or retain a previously authorized shard here.
pub(super) fn with_cached<T>(
    tool: &str,
    system: &str,
    consume: impl FnOnce(&Shard) -> Result<T>,
) -> Result<T> {
    read(tool, system, ReadPolicy::Strict, consume)
}

fn read<T>(
    tool: &str,
    system: &str,
    policy: ReadPolicy,
    consume: impl FnOnce(&Shard) -> Result<T>,
) -> Result<T> {
    let client = open(&dirs::STATE, false);
    let client = opened(client, "opening existing hosted Nix index state")?;
    client
        .with_cached(tool, system, now, consume)
        .map_err(|error| match error {
            // The client distinguishes a never-fetched digest from deletion
            // under its publication lock. No I/O error authorizes fallback.
            ClientError::Unfetched if matches!(policy, ReadPolicy::AutomaticOffline) => {
                jdx_err::Report::new(error).wrap_err(Unavailable)
            }
            ClientError::Feed(jdix_index::feed::Error::Expired)
                if matches!(policy, ReadPolicy::AutomaticOffline) =>
            {
                jdx_err::Report::new(error).wrap_err(Stale)
            }
            other => lookup_error(tool, system, other),
        })
        .wrap_err_with(|| format!("verifying cached Nix index for {tool} on {system}"))?
}
