//! A content-addressed store of finished downloads.
//!
//! Files are kept by their BLAKE3 hash under `blobs/<hash>/<name>`, under the
//! name they were downloaded as, since installers read the format and the
//! binary's name from it. Two small indexes point
//! into them:
//!
//! - `urls/`: a request (URL and headers) to the blob it last returned and the
//!   validator (`ETag` or `Last-Modified`) the server sent with it, so a later
//!   request can ask the server whether it changed and take `304 Not Modified`
//!   as an answer.
//! - `pins/`: a checksum a tool pinned to a blob, so a download can be reused
//!   with no request at all, for one of the URLs it was downloaded from.
//!
//! Nothing in an index is trusted on its own. A blob is hashed again before
//! it is used, against the pin when there is one, and an entry that no longer
//! matches is dropped.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use jdx_err::Result;
use serde::{Deserialize, Serialize};

use super::DownloadValidator;
use crate::file;

/// The size `download_cache_max_size` falls back to when it can't be read.
const DEFAULT_MAX_CACHE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Blobs are evicted, least recently used first, past this total size.
/// `download_cache_max_size = "0"` is no limit.
pub(super) fn max_cache_bytes() -> u64 {
    let setting = mise_settings::Settings::get();
    match setting
        .download_cache_max_size
        .parse::<bytesize::ByteSize>()
    {
        Ok(size) if size.as_u64() == 0 => u64::MAX,
        Ok(size) => size.as_u64(),
        Err(err) => {
            debug!(
                "invalid download_cache_max_size {:?}: {err}",
                setting.download_cache_max_size
            );
            DEFAULT_MAX_CACHE_BYTES
        }
    }
}

/// How long after a blob was last used another install may still be placing it.
const IN_USE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Algorithms a pin may use. `md5` and `sha1` are not collision resistant
/// enough to name content by.
const PIN_ALGOS: &[&str] = &["sha256", "sha384", "sha512", "blake3"];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UrlEntry {
    validator: DownloadValidator,
    blake3: String,
    effective_filename: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PinEntry {
    blake3: String,
    /// The URLs this blob was downloaded from under the pin. A pin is reused
    /// only for one of them: a checksum from a lockfile or from release
    /// metadata must not hand back a file another URL served, such as another
    /// tool's archive or an older release. Entries written in an earlier form
    /// have none and are fetched once more.
    #[serde(default)]
    pinned_urls: Vec<PinnedUrl>,
}

/// One URL a pinned blob was downloaded from, and the file name that URL gave
/// it. The name is the server's choice, so each URL keeps its own: one URL's
/// redirect never names the file for another.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PinnedUrl {
    /// A hash of the URL, so the entry tells the same URL again and keeps
    /// nothing of the login or token it may carry.
    url_hash: String,
    effective_filename: Option<String>,
}

fn url_hash(url: &str) -> String {
    crate::hash::hash_blake3_to_str(url)
}

/// Tests that don't ask for a directory never touch the user's cache.
#[cfg(test)]
pub(super) static TEST_ROOT: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

fn root() -> Option<PathBuf> {
    #[cfg(test)]
    {
        TEST_ROOT.lock().unwrap().clone()
    }
    #[cfg(not(test))]
    {
        Some(crate::dirs::CACHE.join("downloads-cas"))
    }
}

fn is_hex(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn blob_dir(root: &Path, blake3: &str) -> PathBuf {
    root.join("blobs").join(blake3)
}

/// The file a blob directory holds, whatever name it was stored under.
fn blob_file(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.is_file())
}

/// Where an in-flight download is written: stable per request, so a partial
/// one can be resumed, and on the store's filesystem so it renames into place.
pub(super) fn staging_path(request_hash: &str, name: &str) -> Option<PathBuf> {
    Some(root()?.join("incoming").join(request_hash).join(name))
}

fn url_path(root: &Path, request_hash: &str) -> PathBuf {
    root.join("urls").join(format!("{request_hash}.json"))
}

/// Split a pin into its algorithm and lowercase digest, or `None` when it
/// could not safely name a file.
fn parse_pin(pin: &str) -> Option<(&str, String)> {
    let (algo, hex) = pin.split_once(':')?;
    (PIN_ALGOS.contains(&algo) && is_hex(hex)).then(|| (algo, hex.to_lowercase()))
}

/// Whether `path` hashes to `pin`, whichever algorithm it names. The caller
/// checks the same pin after the download, so one it can't check fails here
/// too.
fn matches_pin(path: &Path, pin: &str) -> bool {
    pin.split_once(':')
        .is_some_and(|(algo, hex)| crate::hash::ensure_checksum(path, hex, None, algo).is_ok())
}

fn pin_path(root: &Path, algo: &str, hex: &str) -> PathBuf {
    root.join("pins").join(algo).join(format!("{hex}.json"))
}

/// A stored download ready to be copied out.
pub(super) struct Hit {
    blob: PathBuf,
    pub(super) effective_filename: Option<String>,
    /// The index entry that led here, dropped if the blob doesn't verify.
    entry: PathBuf,
    verify: Verify,
}

enum Verify {
    /// The blob must hash to its own name, and to the tool's pinned checksum
    /// when there is one.
    Blake3 { name: String, pin: Option<String> },
    /// The blob must hash to the tool's pinned checksum.
    Pin { algo: String, hex: String },
}

/// What the server was last asked about, for a conditional request.
pub(super) struct Cached {
    pub(super) validator: DownloadValidator,
    hit: Hit,
}

impl Cached {
    pub(super) fn into_hit(self) -> Hit {
        self.hit
    }

    pub(super) fn effective_filename(&self) -> Option<String> {
        self.hit.effective_filename.clone()
    }
}

/// The download last kept for `request_hash`. With a `pin` it is only handed
/// back once it hashes to the pin too: an entry written by an unpinned
/// download of the same URL may hold bytes the pin would reject.
pub(super) fn lookup_url(request_hash: &str, pin: Option<&str>) -> Option<Cached> {
    let root = root()?;
    let entry = url_path(&root, request_hash);
    let url: UrlEntry = serde_json::from_slice(&std::fs::read(&entry).ok()?).ok()?;
    if !url.validator.is_valid() || !is_hex(&url.blake3) {
        return None;
    }
    let blob = blob_file(&blob_dir(&root, &url.blake3))?;
    Some(Cached {
        validator: url.validator,
        hit: Hit {
            blob,
            effective_filename: url.effective_filename,
            entry,
            verify: Verify::Blake3 {
                name: url.blake3,
                pin: pin.map(str::to_string),
            },
        },
    })
}

/// The download kept under `pin`, if it was downloaded from `url`.
pub(super) fn lookup_pin(pin: &str, url: &str) -> Option<Hit> {
    let root = root()?;
    let (algo, hex) = parse_pin(pin)?;
    let entry = pin_path(&root, algo, &hex);
    let pinned: PinEntry = serde_json::from_slice(&std::fs::read(&entry).ok()?).ok()?;
    if !is_hex(&pinned.blake3) {
        return None;
    }
    let hash = url_hash(url);
    let kept = pinned
        .pinned_urls
        .into_iter()
        .find(|kept| kept.url_hash == hash)?;
    let blob = blob_file(&blob_dir(&root, &pinned.blake3))?;
    Some(Hit {
        blob,
        effective_filename: kept.effective_filename,
        entry,
        verify: Verify::Pin {
            algo: algo.to_string(),
            hex,
        },
    })
}

impl Hit {
    /// The stored file, once it hashes to what it is expected to. Otherwise
    /// drop what pointed at it and return `None`.
    pub(super) fn verified(&self) -> Option<PathBuf> {
        let intact = match &self.verify {
            Verify::Blake3 { name, pin } => {
                crate::hash::file_hash_blake3(&self.blob, None).is_ok_and(|hash| hash == *name)
                    && pin
                        .as_deref()
                        .is_none_or(|pin| matches_pin(&self.blob, pin))
            }
            Verify::Pin { algo, hex } => {
                crate::hash::ensure_checksum(&self.blob, hex, None, algo).is_ok()
            }
        };
        if !intact {
            let _ = file::remove_file(&self.entry);
            // A blob that doesn't hash to its own name is damaged, whichever
            // index led here. One that does merely isn't what the pin names.
            if let Some(dir) = self.blob.parent() {
                let name = dir.file_name().map(|n| n.to_string_lossy().to_string());
                let damaged = crate::hash::file_hash_blake3(&self.blob, None)
                    .is_ok_and(|hash| Some(hash) != name);
                if damaged {
                    let _ = file::remove_all(dir);
                }
            }
            return None;
        }
        mark_used(&self.blob);
        Some(self.blob.clone())
    }
}

/// Mark `blob` as recently used, so later passes of [`evict`] leave it to the
/// install about to place it. A hint, not a lease: a pass that already read
/// the old time can still remove it.
fn mark_used(blob: &Path) {
    if let Ok(f) = std::fs::File::options().write(true).open(blob) {
        let _ = f.set_modified(SystemTime::now());
    }
}

/// Put `blob` at `dest` without ever leaving a partial file there. With `link`
/// the content is shared where the filesystem allows and copied where it
/// doesn't, such as across devices; without it the content is always copied.
pub(super) fn place(blob: &Path, dest: &Path, link: bool) -> Result<()> {
    let parent = dest.parent().unwrap_or(Path::new("."));
    file::create_dir_all(parent)?;
    // A directory of our own, so the name inside it is free to link to. A
    // `TempPath` would exist already, and Windows can't copy over a file that
    // is open.
    let scratch = tempfile::Builder::new()
        .prefix(".mise-place-")
        .tempdir_in(parent)
        .map_err(|err| placing(err, dest))?;
    let staged = scratch.path().join("file");
    if link {
        file::hard_link_or_copy(blob, &staged)?;
    } else {
        file::copy(blob, &staged)?;
    }
    // `persist` replaces an existing file on Windows too, where a plain rename
    // does not.
    tempfile::TempPath::try_from_path(&staged)
        .map_err(|err| placing(err, dest))?
        .persist(dest)
        .map_err(|err| placing(err.error, dest))?;
    Ok(())
}

/// Name the step and the path, with the Windows hint for an over-long path:
/// `tempfile` doesn't get the extended-length handling `std::fs` does, so this
/// is the call that fails first as a directory approaches `MAX_PATH`.
fn placing(err: std::io::Error, dest: &Path) -> jdx_err::Report {
    let msg = file::with_io_hint(
        format!(
            "failed to move the downloaded file into place: {}",
            file::display_path(dest)
        ),
        dest,
        &err,
    );
    jdx_err::Report::new(err).wrap_err(msg)
}

/// Write `contents` to `path` so a reader never sees a partial file. The
/// rename into place is retried while Windows briefly refuses to replace the
/// entry, which it does while another process has it open. The file stays
/// owner-only on Unix, as `tempfile` creates it. Entries keep URLs only as
/// hashes ([`PinnedUrl`]), but say which downloads this user made.
fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    use std::io::Write;

    let parent = path.parent().expect("index paths have a parent");
    file::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(contents)?;
    file::persist_atomic(tmp, path)
}

/// What kept a download: how to find it again.
pub(super) struct Keep<'a> {
    pub(super) request_hash: &'a str,
    /// The URL requested.
    pub(super) url: &'a str,
    /// The checksum the tool pinned.
    pub(super) pin: Option<&'a str>,
    pub(super) validator: Option<&'a DownloadValidator>,
    pub(super) effective_filename: Option<String>,
}

/// Keep `path`, just downloaded, by copying it into the store. Returns the
/// stored file, or `None` when there is nothing to index it by or it doesn't
/// match its pin.
pub(super) fn store(path: &Path, keep: Keep<'_>) -> Result<Option<PathBuf>> {
    keep_file(path, keep, false)
}

/// Keep `path`, which sits in the store's staging area, by moving it into the
/// store. Returns the stored file, or `None` as [`store`] does, with `path`
/// left where it was.
pub(super) fn ingest(path: &Path, keep: Keep<'_>) -> Result<Option<PathBuf>> {
    keep_file(path, keep, true)
}

fn keep_file(path: &Path, keep: Keep<'_>, move_in: bool) -> Result<Option<PathBuf>> {
    let Some(root) = root() else {
        return Ok(None);
    };
    // The caller checks the pin after the download and rejects the file.
    // Checking here too keeps a wrong file out of the store: indexed under its
    // URL, a `304 Not Modified` would hand it back to be rejected again, and
    // the right file would never be fetched.
    if keep.pin.is_some_and(|pin| !matches_pin(path, pin)) {
        debug!("not keeping a download that doesn't match its pin");
        return Ok(None);
    }
    let pin = keep.pin.and_then(parse_pin);
    if keep.validator.is_none() && pin.is_none() {
        return Ok(None);
    }
    let name = path.file_name().expect("downloads have a file name");
    let blake3 = crate::hash::file_hash_blake3(path, None)?;
    let dir = blob_dir(&root, &blake3);
    // An existing blob is reused only while it still hashes to its own name;
    // otherwise it is replaced by the file just downloaded.
    let existing = blob_file(&dir).filter(|existing| {
        let intact = crate::hash::file_hash_blake3(existing, None).is_ok_and(|h| h == blake3);
        if !intact {
            let _ = file::remove_all(&dir);
        }
        intact
    });
    let blob = match existing {
        Some(blob) => {
            // The caller places it after recording the pin, which may wait its
            // turn; this keeps later eviction passes from taking it meanwhile.
            mark_used(&blob);
            if move_in {
                let _ = file::remove_file(path);
            }
            blob
        }
        None => {
            let blob = dir.join(name);
            // Built beside its final place so the rename can't cross a device.
            let blobs = root.join("blobs");
            file::create_dir_all(&blobs)?;
            let building = tempfile::Builder::new()
                .prefix(".building-")
                .tempdir_in(&blobs)?;
            let staged = building.path().join(name);
            if move_in {
                file::rename(path, &staged)?;
            } else {
                file::copy(path, &staged)?;
            }
            let building = building.keep();
            if let Err(err) = std::fs::rename(&building, &dir) {
                let _ = file::remove_all(&building);
                // Another process stored the same download first.
                if blob_file(&dir).is_none() {
                    return Err(err.into());
                }
            }
            blob_file(&dir).unwrap_or(blob)
        }
    };
    if let Some(validator) = keep.validator {
        let entry = UrlEntry {
            validator: validator.clone(),
            blake3: blake3.clone(),
            effective_filename: keep.effective_filename.clone(),
        };
        write_atomic(
            &url_path(&root, keep.request_hash),
            &serde_json::to_vec(&entry)?,
        )?;
    }
    // The blob is in place, and possibly moved out of staging, so a pin that
    // can't be recorded costs only its reuse, never the download.
    if let Some((algo, hex)) = pin
        && let Err(err) = record_pin(&root, algo, &hex, blake3, &keep)
    {
        debug!("not recording the pin of a kept download: {err:#}");
    }
    evict(&root, blob.parent());
    Ok(Some(blob))
}

/// How long recording a pin waits for another process recording one. Each
/// holds the lock for one small read and write, so this is only exceeded by a
/// lock that is stuck.
const PIN_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// The threads of this process take turns at the pin index here before any of
/// them polls its file lock, so [`PIN_LOCK_WAIT`] is spent waiting only on
/// other processes. Were each thread to poll, the wait would run out for the
/// last of many: polls 10ms apart let about one through per poll, and a slow
/// Windows runner's read and replace take longer still. Its value is when a
/// turn last gave up on a stuck lock, so for one wait after that the turns
/// queued behind it try the lock once instead of each sitting out the whole
/// wait again.
static PIN_TURN: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// A shorter wait for a test that holds the lock on purpose, so it doesn't sit
/// out the whole of [`PIN_LOCK_WAIT`], or that shows waiting on this process's
/// own threads doesn't spend it.
#[cfg(test)]
pub(super) static TEST_PIN_LOCK_WAIT: std::sync::Mutex<Option<std::time::Duration>> =
    std::sync::Mutex::new(None);

fn pin_lock_wait() -> std::time::Duration {
    #[cfg(test)]
    if let Some(wait) = *TEST_PIN_LOCK_WAIT.lock().unwrap() {
        return wait;
    }
    PIN_LOCK_WAIT
}

/// A time for a test to set in place of the clock that [`PIN_TURN`] is read
/// against, so it decides when the shortcut after a stuck lock has run out.
/// Waiting for the lock itself still takes real time.
#[cfg(test)]
pub(super) static TEST_PIN_NOW: std::sync::Mutex<Option<std::time::Instant>> =
    std::sync::Mutex::new(None);

/// Forget that the pin lock was found stuck, so a test starts with the full
/// wait whatever an earlier one left.
#[cfg(test)]
pub(super) fn forget_stuck_pin_lock() {
    *PIN_TURN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

fn pin_now() -> std::time::Instant {
    #[cfg(test)]
    if let Some(now) = *TEST_PIN_NOW.lock().unwrap() {
        return now;
    }
    std::time::Instant::now()
}

/// Record `keep.url`, with the file name it gave, among the URLs the pin
/// `algo:hex` was kept from, replacing that URL's earlier record. Locked across
/// the read and the write, or two downloads of the same file from different
/// URLs would each write their own list and one URL would be lost.
pub(super) fn record_pin(
    root: &Path,
    algo: &str,
    hex: &str,
    blake3: String,
    keep: &Keep<'_>,
) -> Result<()> {
    let lock_path = root.join("pins.lock");
    let mut gave_up = PIN_TURN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut wait = pin_lock_wait();
    if gave_up.is_some_and(|at| pin_now().saturating_duration_since(at) < wait) {
        wait = std::time::Duration::ZERO;
    }
    let started = std::time::Instant::now();
    let _lock = loop {
        if let Some(lock) = crate::lock_file::LockFile::at(&lock_path).try_lock()? {
            *gave_up = None;
            break lock;
        }
        if started.elapsed() >= wait {
            // Only a turn that sat out the whole wait marks the lock stuck; one
            // that tried once would keep the shortcut going past its time.
            if !wait.is_zero() {
                *gave_up = Some(pin_now());
            }
            jdx_err::bail!("another process held the pin index for {wait:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let path = pin_path(root, algo, hex);
    let mut pinned_urls = recorded_urls(&path, &blake3)?;
    let hash = url_hash(keep.url);
    pinned_urls.retain(|kept| kept.url_hash != hash);
    pinned_urls.push(PinnedUrl {
        url_hash: hash,
        effective_filename: keep.effective_filename.clone(),
    });
    let entry = PinEntry {
        blake3,
        pinned_urls,
    };
    write_atomic(&path, &serde_json::to_vec(&entry)?)
}

/// The URLs the pin entry at `path` already holds for the blob `blake3`. Only
/// a missing entry has none. One that exists but can't be read is an error,
/// not an empty list: writing over it would drop every URL it holds, and
/// Windows refuses to open a file for a moment while it is being replaced or
/// scanned. An entry that doesn't parse, or names another blob, is of no use
/// to [`lookup_pin`] and is started over.
fn recorded_urls(path: &Path, blake3: &str) -> Result<Vec<PinnedUrl>> {
    let bytes = match file::retry_transient_lock(|| std::fs::read(path)) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(jdx_err::Report::new(err).wrap_err(format!(
                "failed to read the pin entry {}",
                file::display_path(path)
            )));
        }
    };
    Ok(serde_json::from_slice::<PinEntry>(&bytes)
        .ok()
        .filter(|existing| existing.blake3 == blake3)
        .map(|existing| existing.pinned_urls)
        .unwrap_or_default())
}

/// Past `download_cache_max_size` the least recently used blobs go first, except
/// `keep`, which the caller is about to use, and any used within `IN_USE`: a
/// blob is verified, which refreshes its time, moments before another install
/// places it, so a recent one may be mid-use. Staged downloads that were never
/// finished go after a week.
fn evict(root: &Path, keep: Option<&Path>) {
    let week = std::time::Duration::from_secs(7 * 24 * 60 * 60);
    if let Ok(read) = std::fs::read_dir(root.join("incoming")) {
        for entry in read.flatten() {
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > week);
            if stale {
                let _ = file::remove_all(entry.path());
            }
        }
    }
    let Ok(read) = std::fs::read_dir(root.join("blobs")) else {
        return;
    };
    let mut entries = Vec::new();
    let mut total = 0u64;
    for entry in read.flatten() {
        let dir = entry.path();
        if entry.file_name().to_string_lossy().starts_with('.')
            || !dir.is_dir()
            || keep == Some(dir.as_path())
        {
            continue;
        }
        // Names of one blob share a file where they can, so count the largest.
        let (mut size, mut used) = (0, SystemTime::UNIX_EPOCH);
        for file in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if let Ok(meta) = file.metadata() {
                size = size.max(meta.len());
                used = used.max(meta.modified().unwrap_or(SystemTime::UNIX_EPOCH));
            }
        }
        total += size;
        if used.elapsed().is_ok_and(|age| age < IN_USE) {
            continue;
        }
        entries.push((used, size, dir));
    }
    entries.sort();
    let limit = max_cache_bytes();
    for (_, size, dir) in entries {
        if total <= limit {
            break;
        }
        if file::remove_all(&dir).is_ok() {
            total -= size;
        }
    }
}
