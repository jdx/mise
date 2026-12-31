//! Opportunistic collection for regular stores created by this writer.
//! Never infer participation from a preexisting registry or empty directory.
use super::{
    NixRoot, Store, check_locked_directory, check_volume, exclusive, open_directory, owned_by_mise,
    private, short_root, validate_root,
};
use crate::backend::nix_backend::gc;
use crate::dirs;
use jdix_lib::nix::{Client, gc::Collected};
use jdx_err::{Result, ensure};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(super) const MARKER: &str = ".mise-auto-gc-v1";
const REGISTRY: &str = "store/.mise-pkg-roots-v1";
const INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_SCAN: Duration = Duration::from_millis(350);
// One revalidation pays for a small dependency-ordered batch. The
// interactive path never starts a second pass to fill the batch.
const BATCH: usize = 8;

impl NixRoot {
    // The group writer and all its install guards have already gone away.
    pub(crate) fn after_install(self) {
        drop(self._root);
        after_change(&self.path);
    }
}

pub(in crate::backend::nix_backend) fn enabled() -> bool {
    eligible() && std::env::var_os("MISE_NIX_AUTO_GC").is_none_or(|s| s == "1" || s == "true")
}

// A custom root is never eligible. MISE_NIX_AUTO_GC only decides whether a
// pass runs, so a store created while it was off can still be cleaned later.
pub(super) fn eligible() -> bool {
    std::env::var_os("MISE_NIX_ROOT").is_none()
}

fn managed(root: &Path) -> Result<Option<PathBuf>> {
    if !eligible() {
        return Ok(None);
    }
    let data = dirs::DATA.canonicalize()?;
    if root != data.join("nix") && root != short_root()? {
        return Ok(None);
    }
    Ok(Some(data))
}

/// Whether mise alone creates and removes the prefixes of this root, so
/// they may hard-link files from its store.
pub(in crate::backend::nix_backend) fn manages(root: &Path) -> bool {
    match managed(root) {
        Ok(data) => data.is_some(),
        Err(e) => {
            debug!("Nix store links unavailable: {e:#}");
            false
        }
    }
}

pub(in crate::backend::nix_backend) fn enroll(root: &Path) {
    if let Err(e) = enroll_managed(root) {
        debug!("Nix automatic cleanup unavailable: {e:#}");
    }
}

fn enroll_managed(root: &Path) -> Result<()> {
    if let Some(data) = managed(root)? {
        validate_root(root)?;
        ensure!(owned_by_mise(root, &data), "unowned Nix root");
        enroll_fresh(&data, root)?;
    }
    Ok(())
}

// Called once under the bootstrap lock. A crash or error can only lose
// eligibility. Never repair, replace or adopt an existing marker.
pub(super) fn enroll_fresh(data: &Path, root: &Path) -> Result<()> {
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(root.join(MARKER))?;
    file.write_all(&identity(data, root, &file)?)?;
    file.sync_all()?;
    gc::sync_dir(root)
}

// Moving a store or restoring it from a copy can conservatively disable
// automatic cleanup. Manual inspection stays available. The device numbers
// are only for older versions of mise, which compare them: see [same_inodes].
fn identity(data: &Path, root: &Path, file: &File) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for meta in [
        file.metadata()?,
        data.symlink_metadata()?,
        root.symlink_metadata()?,
        root.join(".mise-data").symlink_metadata()?,
        root.join(".mise-gc-v1").symlink_metadata()?,
        root.join("store").symlink_metadata()?,
        root.join(REGISTRY).symlink_metadata()?,
    ] {
        bytes.extend(meta.dev().to_le_bytes());
        bytes.extend(meta.ino().to_le_bytes());
    }
    Ok(bytes)
}

/// Whether two results of [identity] name the same store. Btrfs, ZFS and
/// others get a new device number each time they are mounted, so the saved
/// one says nothing. A copy of a store has other inode numbers.
fn same_inodes(saved: &[u8], now: &[u8]) -> bool {
    let inodes = |bytes: &[u8]| -> Vec<Vec<u8>> {
        (bytes.chunks(16)).map(|pair| pair[8..].to_vec()).collect()
    };
    saved.len() == now.len() && now.len().is_multiple_of(16) && inodes(saved) == inodes(now)
}

pub(in crate::backend::nix_backend) fn after_change(root: &Path) {
    // The user waits for mise to exit.
    if super::super::super::install::check_wanted().is_err() {
        return;
    }
    // Maintenance must never turn a completed installation into a failure.
    if let Err(e) = run_managed(root) {
        debug!(
            "Skipping automatic Nix cleanup at {}: {e:#}",
            root.display()
        );
    }
    // Also someone who only installs tools gets the space of deleted projects back.
    super::super::super::flake::clean_local_builds(None);
}

fn run_managed(root: &Path) -> Result<()> {
    if !enabled() {
        return Ok(());
    }
    if let Some(data) = managed(root)? {
        run(
            &data,
            root,
            &Client::default(),
            SystemTime::now(),
            check_volume,
        )?;
    }
    Ok(())
}

fn shared(path: &Path) -> Result<File> {
    let file = open_directory(path)?;
    file.try_lock_shared()?;
    check_locked_directory(&file, path)?;
    Ok(file)
}

pub(super) fn run(
    data: &Path,
    root: &Path,
    client: &Client,
    now: SystemTime,
    volume: fn(&Path, &File) -> Result<()>,
) -> Result<Collected> {
    let nothing = || Ok(Collected::default());
    let marker = root.join(MARKER);
    let due = |meta: &fs::Metadata| -> io::Result<bool> {
        Ok(now
            .duration_since(meta.modified()?)
            .is_ok_and(|age| age >= INTERVAL))
    };
    // No scan, checkpoint or lock until the timestamp is due.
    match marker.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return nothing(),
        Ok(meta) if !meta.is_file() || !due(&meta)? => return nothing(),
        Ok(_) => (),
        Err(e) => return Err(e.into()),
    }

    let publication = shared(data)?;
    let meta = publication.metadata()?;
    ensure!(
        meta.uid() == nix::unistd::geteuid().as_raw() && meta.mode() & 0o022 == 0,
        "insecure mise data directory"
    );
    validate_root(root)?;
    let parent = exclusive(root)?;
    if !Store::validate(data, root, Some(volume), &parent)? {
        return nothing();
    }
    let mut file = File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(&marker)?;
    let meta = file.metadata()?;
    if !due(&meta)? {
        return nothing();
    }
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.mode() & 0o7777 == 0o600
            && meta.uid() == nix::unistd::geteuid().as_raw(),
        "invalid automatic Nix cleanup marker"
    );
    private(&root.join("store"))?;
    private(&root.join(REGISTRY))?;
    let expected = identity(data, root, &file)?;
    let mut bytes = Vec::new();
    (&mut file)
        .take(expected.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(same_inodes(&bytes, &expected), "Nix store identity changed");
    // Receipt validation normally takes shared locks. Acquire them without
    // waiting first, then release before reclaim takes its exclusive lock.
    drop(exclusive(&root.join("store"))?);
    let store = shared(&root.join("store"))?;
    let registry = shared(&root.join(REGISTRY))?;
    // Charge attempts, including over-budget scans. A failed stamp cancels
    // this attempt. The timestamp is never evidence of unreachability.
    file.set_modified(now)?;
    let deadline = Instant::now() + MAX_SCAN;
    if !within_budget(root, deadline)? {
        return nothing();
    }
    let locked = Store::locked(root, client, parent, Some(deadline))?;
    drop(registry);
    drop(store);
    if Instant::now() >= deadline {
        return nothing();
    }
    // At most once a day, as this runs no more often.
    locked.warn_unclear();
    let time = now.duration_since(UNIX_EPOCH)?.as_secs();
    let found = locked.reclaim_batch(client, time, super::GRACE, BATCH)?;
    locked.warn_kept(client, &found);
    Ok(found)
}

// Reclaim hashes only the objects it may remove, but still verifies every
// group digest and signed record under lock. Leave stores with many objects
// or much metadata to explicit prune. Never interrupt an admitted detach.
// The time check is an admission budget, not an I/O timeout.
pub(super) fn within_budget(root: &Path, deadline: Instant) -> Result<bool> {
    // Charge what every pass rehashes: group prefixes and records, not the
    // store objects themselves. A store with a mixed toolchain of Go,
    // Node.js and Python holds hundreds of MiB of objects.
    let mut bytes = 1u64 << 30;
    // Signed metadata can cost much more to verify per byte than payloads.
    let mut proofs = 512 * 1024u64;
    let registry = root.join(REGISTRY);
    let mut objects = 128usize;
    let store = root.join("store");
    let runtime = root.join("runtime");
    let verbatim = runtime.join("store");
    let mut entries = walkdir::WalkDir::new(root)
        .follow_root_links(false)
        .max_depth(64)
        .max_open(64)
        .into_iter();
    for _ in 0..98_304 {
        let Some(entry) = entries.next() else {
            return Ok(true);
        };
        let entry = entry?;
        if entry.depth() == 64 || Instant::now() >= deadline {
            return Ok(false);
        }
        // Count names that can block collection without walking local
        // generations or the contents of verbatim runtime objects.
        if entry.path().starts_with(&runtime) {
            if entry.depth() >= 2 && entry.path() != verbatim && entry.file_type().is_dir() {
                entries.skip_current_dir();
            }
            continue;
        }
        // Tool discovery and collection read the owner and GC record
        // next to r and m, never the relocated payload. Group prefixes, on the
        // other hand, have a verified content digest. Count those in full.
        if entry.depth() == 2
            && (entry.file_name() == "r" || entry.file_name() == super::super::super::install::MAN)
            && entry.file_type().is_dir()
            && entry
                .path()
                .parent()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
                .is_some_and(|name| super::receipts::id(name, super::super::ID_LEN))
        {
            entries.skip_current_dir();
            continue;
        }
        if entry.path().parent() == Some(&store) {
            if objects == 0 {
                return Ok(false);
            }
            objects -= 1;
            // GC hashes only the objects it may remove, and the count
            // bounds how many there are. The root registry stays charged.
            if entry.path() != registry {
                if entry.file_type().is_dir() {
                    entries.skip_current_dir();
                }
                continue;
            }
        }
        if entry.file_type().is_file() {
            let size = entry.metadata()?.len();
            let receipt = match entry.depth() {
                1 => entry
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(b"package-"),
                2 => entry.file_name() == gc::RECORD,
                _ => false,
            };
            if receipt || entry.path().starts_with(&registry) {
                let Some(left) = proofs.checked_sub(size) else {
                    return Ok(false);
                };
                proofs = left;
            }
            let Some(left) = bytes.checked_sub(size) else {
                return Ok(false);
            };
            bytes = left;
        }
    }
    Ok(false)
}
