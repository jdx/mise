//! On-disk caches keyed by mise build and platform, and pruning of cache directories.

use std::cmp::min;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use eyre::{Result, WrapErr};
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use itertools::Itertools;
use once_cell::sync::OnceCell;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::file;
use crate::file::{display_path, modified_duration};
use crate::platform::Platform;
use crate::rand::random_string;
use mise_settings::Settings;

pub use mise_cache_core::RemoteCacheMode as CacheRemoteMode;

pub fn effective_remote_cache_mode(configured: CacheRemoteMode) -> Option<CacheRemoteMode> {
    effective_remote_cache_mode_with(configured, |name| std::env::var(name).ok())
}

fn effective_remote_cache_mode_with(
    configured: CacheRemoteMode,
    get_env: impl Fn(&str) -> Option<String>,
) -> Option<CacheRemoteMode> {
    if trusted_cache_writer(&get_env) {
        return Some(configured);
    }
    match configured {
        CacheRemoteMode::ReadWrite | CacheRemoteMode::ReadOnly => Some(CacheRemoteMode::ReadOnly),
        CacheRemoteMode::WriteOnly => None,
    }
}

fn trusted_cache_writer(get_env: &impl Fn(&str) -> Option<String>) -> bool {
    if env_truthy(get_env("GITHUB_ACTIONS")) {
        return get_env("GITHUB_EVENT_NAME").as_deref() == Some("push")
            && get_env("GITHUB_REF_TYPE").as_deref() == Some("branch")
            && env_truthy(get_env("GITHUB_REF_PROTECTED"));
    }
    if env_truthy(get_env("GITLAB_CI")) {
        return get_env("CI_PIPELINE_SOURCE").as_deref() == Some("push")
            && get_env("CI_COMMIT_TAG").is_none()
            && get_env("CI_MERGE_REQUEST_IID").is_none()
            && env_truthy(get_env("CI_COMMIT_REF_PROTECTED"));
    }
    false
}

fn env_truthy(value: Option<String>) -> bool {
    value.is_some_and(|value| matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

#[derive(Debug)]
pub struct CacheManagerBuilder {
    cache_file_path: PathBuf,
    cache_keys: Vec<String>,
    fresh_duration: Option<Duration>,
    fresh_files: Vec<PathBuf>,
    private: bool,
    positional: bool,
}

static BASE_CACHE_KEYS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// Register the keys every cache file name is derived from, so a different mise
/// build (version, profile, target or features) never reads another's caches.
/// mise calls this at startup; building a cache before it panics, so a cache
/// can never be written under a name that ignores the build.
pub fn set_base_cache_keys(keys: Vec<String>) {
    let _ = BASE_CACHE_KEYS.set(keys);
}

impl CacheManagerBuilder {
    pub fn new(cache_file_path: impl AsRef<Path>) -> Self {
        let settings = Settings::get();
        let mut cache_keys = BASE_CACHE_KEYS
            .get()
            .expect("mise_util::cache::set_base_cache_keys must be called before building a cache")
            .clone();
        cache_keys.extend([
            settings.os().to_string(),
            settings.arch().to_string(),
            Platform::current().libc().unwrap_or_default().to_string(),
        ]);
        Self {
            cache_file_path: cache_file_path.as_ref().to_path_buf(),
            cache_keys,
            fresh_files: vec![],
            fresh_duration: None,
            private: false,
            positional: false,
        }
    }

    /// Write each struct as its fields in order, without their names. A file
    /// written this way is smaller and reads faster when it holds many small
    /// structs. Only for a type that skips and defaults no field, and that
    /// holds nothing read back by its shape (a `toml::Value`, an untagged
    /// enum): without names such a value can come back as something else.
    pub fn with_positional_fields(mut self) -> Self {
        self.positional = true;
        self
    }

    pub fn with_fresh_duration(mut self, duration: Option<Duration>) -> Self {
        self.fresh_duration = duration;
        self
    }

    pub fn with_fresh_file(mut self, path: PathBuf) -> Self {
        self.fresh_files.push(path);
        self
    }

    pub fn with_cache_key(mut self, key: String) -> Self {
        self.cache_keys.push(key);
        self
    }

    /// Keep the cached value from other users, for a value that may be a secret. On Unix the
    /// cache file is created owner-only and its directory is made owner-only too, so that
    /// directory has to hold private caches only.
    pub fn private(mut self) -> Self {
        self.private = true;
        self
    }

    /// 128 bits of a BLAKE3 digest of the keys, each prefixed with its length
    /// so the list is hashed rather than its concatenation. A key can come
    /// from project config (a tool's options), so finding a second key list
    /// that names the same file, and so serves another tool's cached data,
    /// must be out of reach.
    fn cache_key(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        for key in &self.cache_keys {
            hasher.update(&(key.len() as u64).to_le_bytes());
            hasher.update(key.as_bytes());
        }
        hasher.finalize().to_hex()[..32].to_string()
    }

    pub fn build<T>(self) -> CacheManager<T>
    where
        T: Serialize + DeserializeOwned,
    {
        let key = self.cache_key();
        let (base, ext) = file::split_file_name(&self.cache_file_path);
        let mut cache_file_path = self.cache_file_path;
        cache_file_path.set_file_name(format!("{base}-{key}.{ext}"));
        CacheManager {
            cache_file_path,
            cache: Box::new(OnceCell::new()),
            cache_async: Box::new(tokio::sync::OnceCell::new()),
            fetch_lock: Arc::default(),
            adopted_at: None,
            fresh_files: self.fresh_files,
            fresh_duration: self.fresh_duration,
            private: self.private,
            positional: self.positional,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CacheManager<T>
where
    T: Serialize + DeserializeOwned,
{
    cache_file_path: PathBuf,
    fresh_duration: Option<Duration>,
    fresh_files: Vec<PathBuf>,
    /// Whether the file and its directory are kept owner-only.
    private: bool,
    /// See [`CacheManagerBuilder::with_positional_fields`].
    positional: bool,
    cache: Box<OnceCell<T>>,
    cache_async: Box<tokio::sync::OnceCell<T>>,
    /// Held while fetching, so concurrent callers of one cache wait for the
    /// first fetch instead of each making the same request.
    fetch_lock: Arc<tokio::sync::Mutex<()>>,
    /// When the file whose contents [`Self::adopt_file_if_fresh_for`] put in
    /// memory was written, while that value is still the one in memory.
    adopted_at: Option<SystemTime>,
}

impl<T> CacheManager<T>
where
    T: Serialize + DeserializeOwned,
{
    pub fn get_or_try_init<F>(&self, fetch: F) -> Result<&T>
    where
        F: FnOnce() -> Result<T>,
    {
        let val = self.cache.get_or_try_init(|| {
            let path = &self.cache_file_path;
            if self.is_fresh() {
                match self.parse() {
                    Ok(val) => return Ok::<_, eyre::Report>(val),
                    Err(err) => {
                        warn!("failed to parse cache file: {} {:#}", path.display(), err);
                    }
                }
            }
            let val = (fetch)()?;
            if let Err(err) = self.write(&val) {
                warn!("failed to write cache file: {} {:#}", path.display(), err);
            }
            Ok(val)
        })?;
        Ok(val)
    }

    pub async fn get_or_try_init_async<F, Fut>(&self, fetch: F) -> Result<&T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let val = self
            .cache_async
            .get_or_try_init(|| async {
                let path = &self.cache_file_path;
                if self.is_fresh() {
                    match self.parse() {
                        Ok(val) => return Ok::<_, eyre::Report>(val),
                        Err(err) => {
                            warn!("failed to parse cache file: {} {:#}", path.display(), err);
                        }
                    }
                }
                let val = fetch().await?;
                if let Err(err) = self.write(&val) {
                    warn!("failed to write cache file: {} {:#}", path.display(), err);
                }
                Ok(val)
            })
            .await?;
        Ok(val)
    }

    /// Like [`Self::get_or_try_init_async`], but values rejected by `should_cache`
    /// are returned without populating the in-memory or on-disk cache.
    pub async fn get_or_try_init_async_if<F, Fut, P>(&self, fetch: F, should_cache: P) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
        P: Fn(&T) -> bool,
        T: Clone,
    {
        if let Some(val) = self.cache_async.get().or_else(|| self.cache.get())
            && should_cache(val)
        {
            return Ok(val.clone());
        }

        let _fetching = self.fetch_lock.lock().await;
        if let Some(val) = self.cache_async.get()
            && should_cache(val)
        {
            return Ok(val.clone());
        }

        let path = &self.cache_file_path;
        if self.is_fresh() {
            match self.parse() {
                Ok(val) => {
                    if should_cache(&val) {
                        let _ = self.cache.set(val.clone());
                        let _ = self.cache_async.set(val.clone());
                        return Ok(val);
                    }
                }
                Err(err) => {
                    warn!("failed to parse cache file: {} {:#}", path.display(), err);
                }
            }
        }

        let val = fetch().await?;
        if should_cache(&val) {
            if let Err(err) = self.write(&val) {
                warn!("failed to write cache file: {} {:#}", path.display(), err);
            }
            let _ = self.cache.set(val.clone());
            let _ = self.cache_async.set(val.clone());
        }
        Ok(val)
    }

    /// Fetch fresh data, write it to disk, and return it without consulting
    /// any cache. The in-memory cache cells are replaced with the fresh value
    /// so future non-refresh reads observe it instead of a stale previously-
    /// initialized one.
    pub async fn refresh_async<F, Fut>(&mut self, fetch: F) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
        T: Clone,
    {
        let val = fetch().await?;
        if let Err(err) = self.write(&val) {
            warn!(
                "failed to write cache file: {} {:#}",
                self.cache_file_path.display(),
                err
            );
        }
        *self.cache = OnceCell::with_value(val.clone());
        *self.cache_async = tokio::sync::OnceCell::new_with(Some(val.clone()));
        self.adopted_at = None;
        Ok(val)
    }

    /// Like [`Self::refresh_async`], but reuse a cache file written less than
    /// `max_age` ago (and still within the fresh duration), whoever wrote it.
    ///
    /// A refresh asks for an answer newer than the cache, and one written a
    /// moment ago by this process or an earlier command is as new as a second
    /// request would be.
    pub async fn refresh_async_unless_newer_than<F, Fut>(
        &mut self,
        max_age: Duration,
        fetch: F,
    ) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
        T: Clone,
    {
        let max_age = self
            .freshest_duration()
            .map_or(max_age, |fresh| min(fresh, max_age));
        let written_recently = self
            .cache_file_path
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| modified.elapsed().is_ok_and(|age| age < max_age));
        // The file rather than the in-memory value: another command may have
        // written it after this process read an older one.
        if written_recently && let Ok(val) = self.parse() {
            *self.cache = OnceCell::with_value(val.clone());
            *self.cache_async = tokio::sync::OnceCell::new_with(Some(val.clone()));
            self.adopted_at = None;
            return Ok(val);
        }
        self.refresh_async(fetch).await
    }

    /// Load the cache file into memory when it is still fresh and `accept`
    /// approves its contents given its age, and say whether it did.
    ///
    /// The file rather than any value already in memory, which another command
    /// may have rewritten since, so the age and the contents `accept` judges
    /// come from the same copy, and later reads use exactly that copy.
    pub fn adopt_file_if(&mut self, accept: impl FnOnce(Duration, &T) -> bool) -> bool
    where
        T: Clone,
    {
        self.adopt_file_if_fresh_for(self.fresh_duration, accept)
    }

    /// Like [`Self::adopt_file_if`], but the file is fresh for `fresh_duration`
    /// in place of the one this cache was built with (still bounded by any
    /// fresh files), for a caller that may keep it longer or shorter.
    pub fn adopt_file_if_fresh_for(
        &mut self,
        fresh_duration: Option<Duration>,
        accept: impl FnOnce(Duration, &T) -> bool,
    ) -> bool
    where
        T: Clone,
    {
        let Some((modified, age)) = self
            .cache_file_path
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| Some((modified, modified.elapsed().ok()?)))
        else {
            return false;
        };
        if self
            .freshest_duration_for(fresh_duration)
            .is_some_and(|fresh| age >= fresh)
        {
            return false;
        }
        let Ok(val) = self.parse() else {
            return false;
        };
        if !accept(age, &val) {
            return false;
        }
        *self.cache = OnceCell::with_value(val.clone());
        *self.cache_async = tokio::sync::OnceCell::new_with(Some(val));
        self.adopted_at = Some(modified);
        true
    }

    /// Read the cache file without checking freshness and without fetching or writing.
    pub fn get_cached(&self) -> Result<T>
    where
        T: Clone,
    {
        if let Some(val) = self.cache_async.get() {
            return Ok(val.clone());
        }
        if let Some(val) = self.cache.get() {
            return Ok(val.clone());
        }
        self.parse()
    }

    /// Drop a value [`Self::adopt_file_if_fresh_for`] put in memory once the
    /// file it came from is `max_age` old or older, so the next read checks the
    /// file again: a caller that adopted it for a longer duration than a later
    /// caller allows must not answer that later caller from memory. A value
    /// fetched in this process is kept, even if writing it to disk failed.
    pub fn forget_memory_older_than(&mut self, max_age: Duration) {
        let too_old = self
            .adopted_at
            .is_some_and(|modified| modified.elapsed().is_ok_and(|age| age >= max_age));
        if too_old {
            *self.cache = Default::default();
            *self.cache_async = Default::default();
            self.adopted_at = None;
        }
    }

    /// Whether a read would be answered without fetching: the value is in
    /// memory, or the cache file is fresh.
    pub fn has_fresh_value(&self) -> bool {
        self.cache_async.get().is_some() || self.cache.get().is_some() || self.is_fresh()
    }

    fn parse(&self) -> Result<T> {
        let path = &self.cache_file_path;
        trace!("reading {}", display_path(path));
        if self.private
            && let Some(parent) = path.parent()
        {
            // An earlier mise wrote this file with the default mode, and it is reused until it
            // expires. Closing the directory covers it; a cache that cannot be changed, such as
            // one another account owns, is still read.
            if let Err(err) = restrict_dir(parent) {
                debug!("{err:#}");
            }
        }
        let mut zlib = ZlibDecoder::new(File::open(path)?);
        let mut bytes = Vec::new();
        zlib.read_to_end(&mut bytes)?;
        Ok(rmp_serde::from_slice(&bytes)?)
    }

    pub fn write(&self, val: &T) -> Result<()> {
        trace!("writing {}", display_path(&self.cache_file_path));
        if let Some(parent) = self.cache_file_path.parent() {
            file::create_dir_all(parent)?;
            if self.private {
                restrict_dir(parent)?;
            }
        }
        let partial_path = self
            .cache_file_path
            .with_extension(format!("part-{}", random_string(8)));
        // The rename below keeps the mode the partial file was created with.
        let partial = if self.private {
            create_private(&partial_path)?
        } else {
            File::create(&partial_path)?
        };
        let mut zlib = ZlibEncoder::new(partial, Compression::fast());
        let bytes = if self.positional {
            rmp_serde::to_vec(&val)?
        } else {
            rmp_serde::to_vec_named(&val)?
        };
        zlib.write_all(&bytes)?;
        // Finish compression and close the file before publishing it to readers.
        drop(zlib.finish()?);
        file::rename(&partial_path, &self.cache_file_path)?;

        Ok(())
    }

    pub fn clear(&mut self) -> Result<()> {
        let path = &self.cache_file_path;
        trace!("clearing cache {}", path.display());
        if path.exists() {
            file::remove_file(path)?;
        }
        *self.cache = Default::default();
        *self.cache_async = Default::default();
        self.adopted_at = None;
        Ok(())
    }

    fn is_fresh(&self) -> bool {
        if !self.cache_file_path.exists() {
            return false;
        }
        if let Some(fresh_duration) = self.freshest_duration()
            && let Ok(metadata) = self.cache_file_path.metadata()
            && let Ok(modified) = metadata.modified()
        {
            return modified.elapsed().unwrap_or_default() < fresh_duration;
        }
        true
    }

    fn freshest_duration(&self) -> Option<Duration> {
        self.freshest_duration_for(self.fresh_duration)
    }

    fn freshest_duration_for(&self, fresh_duration: Option<Duration>) -> Option<Duration> {
        let mut freshest = fresh_duration;
        for path in self.fresh_files.iter().unique() {
            let duration = modified_duration(path).unwrap_or_default();
            freshest = Some(match freshest {
                None => duration,
                Some(freshest) => min(freshest, duration),
            })
        }
        freshest
    }
}

/// Take a private cache's directory away from everyone but its owner. The directory is opened
/// without following a symlink in its place, checked to belong to this user, and changed
/// through that handle, so a link or a directory swapped in between cannot make mise change
/// someone else's directory. A symlink or another user's directory is an error.
#[cfg(unix)]
fn restrict_dir(dir: &Path) -> Result<()> {
    use nix::fcntl::OFlag;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let private = || format!("failed to make {} private", display_path(dir));
    let handle = File::options()
        .read(true)
        .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW).bits())
        .open(dir)
        .wrap_err_with(|| format!("{} is not a directory of its own", display_path(dir)))
        .wrap_err_with(private)?;
    let metadata = handle.metadata().wrap_err_with(private)?;
    if metadata.uid() != nix::unistd::geteuid().as_raw() {
        eyre::bail!("{}: it belongs to another user", private());
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        handle
            .set_permissions(std::fs::Permissions::from_mode(0o700))
            .wrap_err_with(private)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn restrict_dir(_dir: &Path) -> Result<()> {
    Ok(())
}

/// Create a file that is owner-only from the start, so that its contents are never readable by
/// others, even briefly.
#[cfg(unix)]
fn create_private(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private(path: &Path) -> std::io::Result<File> {
    File::create(path)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PruneResults {
    pub size: u64,
    pub count: u64,
}

impl std::ops::AddAssign for PruneResults {
    fn add_assign(&mut self, other: Self) {
        self.size = self.size.saturating_add(other.size);
        self.count = self.count.saturating_add(other.count);
    }
}

#[derive(Debug, Clone)]
pub struct PruneOptions {
    pub dry_run: bool,
    pub verbose: bool,
    pub age: Duration,
    /// Paths the sweep leaves alone, along with the directories that hold
    /// them. A cache that ages its contents by its own rule, such as the task
    /// artifact cache, is pruned by its owner instead.
    pub exclude: Vec<PathBuf>,
}

/// Refreshes a cache root's private auto-prune marker and reports whether the
/// root contains entries eligible for a pruning pass.
pub fn prepare_auto_prune_root(cache_dir: &Path, age: Duration) -> Result<bool> {
    if !cache_dir.exists() {
        return Ok(false);
    }
    let auto_prune_file = cache_dir.join(".auto_prune");
    if let Ok(Ok(modified)) = auto_prune_file.metadata().map(|m| m.modified())
        && modified.elapsed().unwrap_or_default() < age
    {
        return Ok(false);
    }
    let empty = file::ls(cache_dir)?.is_empty();
    xx::file::touch_dir(&auto_prune_file)?;
    Ok(!empty)
}

/// A cache entry as it sits on disk, described by `symlink_metadata`.
///
/// Pruning is the one cache walk that deletes, so every decision it makes has to
/// come from the entry itself rather than from whatever the entry points at. A
/// cache root legitimately holds symlinks — the npm backend snapshots a built
/// package tree verbatim, links and their original absolute targets included —
/// and following one leads straight out of the cache and into a live install.
struct CacheEntry {
    path: PathBuf,
    metadata: std::fs::Metadata,
}

impl CacheEntry {
    /// A directory prune may descend into: a real one, never a link to one.
    fn is_dir(&self) -> bool {
        self.metadata.is_dir()
    }

    /// Whether the entry itself has gone untouched for `age`: neither read nor
    /// written.
    ///
    /// Writing does not move the access time, so a download still in progress
    /// keeps the access time it was created with. Aged by that alone, a download
    /// that runs longer than `age` would be deleted under the process writing
    /// it, as would a `mise lock` artifact in `lock-provenance`.
    ///
    /// The times come from the entry, so a symlink ages by its own record and
    /// not by the file it names.
    fn is_stale(&self, age: Duration) -> Result<bool> {
        let untouched = |time: std::time::SystemTime| time.elapsed().unwrap_or_default() > age;
        Ok(untouched(self.metadata.accessed()?) && untouched(self.metadata.modified()?))
    }
}

/// Whether a running process is using `entry`, by the convention mise's scratch
/// folders follow: folder `<name>` belongs to whoever holds the lock on
/// `<name>.lock` beside it. The OS drops that lock when the process ends,
/// however it ends, so a folder left by a dead process ages like anything else.
///
/// File times cannot tell this: a download that stalls, or an artifact waiting
/// while its provenance is checked, goes unread and unwritten for as long as
/// that takes, and is still in use. A lock file is kept for as long as its
/// folder exists, held or not: a process that creates folders in that folder
/// takes the lock first (see [`reserve`]), and a new file under the same name
/// would not be the one it locked.
fn held_by_a_live_process(entry: &CacheEntry) -> bool {
    if !entry.is_dir() && is_lock_file(&entry.path) {
        let folder = entry.path.with_extension("");
        if folder
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_dir())
        {
            return true;
        }
    }
    matches!(reserve(entry), Reservation::Busy)
}

fn is_lock_file(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "lock")
}

/// The lock that goes with `entry`: `<name>.lock` beside a folder, or the entry
/// itself when it is a lock file.
fn lock_path_of(entry: &CacheEntry) -> Option<PathBuf> {
    if entry.is_dir() {
        let mut lock_name = entry.path.file_name()?.to_os_string();
        lock_name.push(".lock");
        Some(entry.path.with_file_name(lock_name))
    } else if is_lock_file(&entry.path) {
        Some(entry.path.clone())
    } else {
        None
    }
}

enum Reservation {
    /// Nobody holds the lock. The lock taken, if there is one, is released on
    /// drop.
    Free { _lock: Option<std::fs::File> },
    /// A process holds the lock: the entry is in use.
    Busy,
}

/// Takes the lock that goes with `entry`, without waiting.
///
/// Prune holds it from the recheck of a folder to its removal. A process that
/// creates scratch folders in a folder takes the same lock while it does, so it
/// either finishes first, and the recheck sees what it made, or waits until the
/// folder is gone and creates it again.
fn reserve(entry: &CacheEntry) -> Reservation {
    let Some(lock_path) = lock_path_of(entry) else {
        return Reservation::Free { _lock: None };
    };
    // Only a regular file: opening a link would follow it out of the cache, and
    // opening a missing path would create it.
    if !lock_path
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_file())
    {
        return Reservation::Free { _lock: None };
    }
    // Read-only, through std rather than `fslock`: `fslock` opens for writing
    // and truncates, which would make the lock file look freshly written on
    // every pass. Both take the same OS lock (`flock`, `LockFileEx`), so they
    // see each other's.
    match std::fs::File::open(&lock_path) {
        Ok(file) => match file.try_lock() {
            Ok(()) => Reservation::Free { _lock: Some(file) },
            Err(_) => Reservation::Busy,
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Reservation::Free { _lock: None },
        Err(_) => Reservation::Busy,
    }
}

/// Lists `dir` without resolving any of its entries.
///
/// Entries that disappear mid-walk are dropped: another mise process pruning the
/// same root is not a reason to abandon this pass.
fn cache_entries(dir: &Path) -> Result<Vec<CacheEntry>> {
    let read_dir = match dir.read_dir() {
        Ok(read_dir) => read_dir,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(err) => return Err(err).wrap_err_with(|| format!("failed to read {}", dir.display())),
    };
    let mut entries = vec![];
    for entry in read_dir {
        let entry = entry?;
        let path = entry.path();
        // `DirEntry::metadata` does not follow links, unlike `Path::metadata`.
        match entry.metadata() {
            Ok(metadata) => entries.push(CacheEntry { path, metadata }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(err).wrap_err_with(|| format!("failed to stat {}", path.display()));
            }
        }
    }
    Ok(entries)
}

/// Deletes one classified entry, without resolving it.
///
/// A symlink goes through the repository's link remover, which unlinks a unix
/// symlink and deletes a Windows symlink or junction by handle after checking
/// its reparse tag — `remove_file` refuses the latter outright. Whatever the
/// link names is left alone either way.
fn remove_entry(entry: &CacheEntry) -> Result<()> {
    let result = if entry.is_dir() {
        file::remove_dir(&entry.path)
    } else if entry.metadata.is_symlink() {
        file::remove_symlink_or_junction(&entry.path)
    } else {
        file::remove_file(&entry.path)
    };
    forgive_if_gone(&entry.path, result)
}

/// Excuses a removal that failed because the entry is no longer there.
///
/// Another mise process pruning the same root may have taken it — before the
/// call, or from under a removal already walking it. Only an entry that is
/// genuinely gone is excused: a dangling link still stats here, and a stat that
/// fails for any other reason — an unreadable parent, say — leaves the removal
/// failure to be reported.
fn forgive_if_gone(path: &Path, result: Result<()>) -> Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(err) => match path.symlink_metadata() {
            Err(stat) if stat.kind() == std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(err),
        },
    }
}

/// Whether the path is a directory in its own right, as opposed to a link to
/// one. `read_dir` and `remove_dir_all` both resolve the path they are handed.
fn is_real_dir(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.file_type().is_dir())
}

pub fn prune(dir: &Path, opts: &PruneOptions) -> Result<PruneResults> {
    Ok(prune_dir(dir, false, opts)?.removed)
}

/// What one directory's pass did, and what it holds.
struct DirPrune {
    /// What this pass actually deleted below the directory.
    removed: PruneResults,
    /// Everything under the directory, deleted or not. A caller that evicts the
    /// whole directory counts this instead.
    held: PruneResults,
    /// Whether every entry under the directory is old enough to prune, which
    /// makes the directory evictable as a unit.
    all_stale: bool,
}

/// `descended` marks a directory prune classified itself, as opposed to a root
/// it was handed. A root is taken as given — `MISE_CACHE_DIR` may legitimately
/// be a symlink to the real cache — while a descent is confirmed below.
fn prune_dir(dir: &Path, descended: bool, opts: &PruneOptions) -> Result<DirPrune> {
    let mut removed = PruneResults { size: 0, count: 0 };
    let mut held = PruneResults { size: 0, count: 0 };
    let mut all_stale = true;
    let announce = |path: &Path| {
        if opts.dry_run || opts.verbose {
            info!("pruning {}", display_path(path));
        } else {
            debug!("pruning {}", display_path(path));
        }
    };
    let remove = |entry: &CacheEntry| {
        announce(&entry.path);
        if !opts.dry_run {
            remove_entry(entry)?;
        }
        Ok::<(), eyre::Report>(())
    };
    // Checked before the listing as well as after it: `read_dir` resolves the
    // path it is handed, so a link left in place of a directory would otherwise
    // have its target listed before the check below turned the pass away.
    if descended && !is_real_dir(dir) {
        return Ok(DirPrune {
            removed,
            held,
            all_stale: false,
        });
    }
    let entries = cache_entries(dir)?;
    // The classification that led here was made an instant earlier. If this path
    // is no longer a directory in its own right, that listing may describe
    // somewhere else entirely, so nothing under it is removed.
    if descended && !is_real_dir(dir) {
        return Ok(DirPrune {
            removed,
            held,
            all_stale: false,
        });
    }
    // Each evictable entry carries what it holds, so a directory taken whole is
    // counted from the pass that classified it rather than walked twice.
    let mut evictable: Vec<(CacheEntry, PruneResults)> = vec![];
    // A directory that holds scratch folders (see [`held_by_a_live_process`]) is
    // never taken whole, even when all of it is stale: a process may claim a new
    // folder in it between the check below and the removal. Its stale entries go
    // one by one instead; their names are never reused, so nothing new is lost.
    let mut holds_scratch = false;
    for entry in entries {
        // A scratch folder is a folder with its lock file beside it. A lock file
        // alone is not one: package trees carry `yarn.lock`, `Cargo.lock` and
        // the like, and must still go whole.
        if entry.is_dir()
            && lock_path_of(&entry).is_some_and(|lock| {
                lock.symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_file())
            })
        {
            holds_scratch = true;
        }
        if opts.exclude.contains(&entry.path) || held_by_a_live_process(&entry) {
            // Kept, so the directory holding it is never evicted whole.
            all_stale = false;
            continue;
        }
        if !entry.is_dir() {
            held.size += entry.metadata.len();
            held.count += 1;
            if !entry.is_stale(opts.age)? {
                all_stale = false;
                continue;
            }
            // Held back: if everything here turns out to be stale, the caller
            // takes the directory whole rather than hollowing it out.
            let size = entry.metadata.len();
            evictable.push((entry, PruneResults { size, count: 1 }));
            continue;
        }
        let below = prune_dir(&entry.path, true, opts)?;
        removed.size += below.removed.size;
        removed.count += below.removed.count;
        held.size += below.held.size;
        held.count += below.held.count;
        if below.all_stale {
            evictable.push((entry, below.held));
        } else {
            all_stale = false;
        }
    }
    // An empty directory holds nothing to age, so it goes by its own timestamps.
    if evictable.is_empty()
        && all_stale
        && let Ok(metadata) = dir.symlink_metadata()
    {
        all_stale = metadata.modified()?.elapsed().unwrap_or_default() > opts.age
            || metadata.accessed()?.elapsed().unwrap_or_default() > opts.age;
    }
    if all_stale && descended && !holds_scratch {
        // Everything under this directory is prunable, so the caller evicts it
        // in one piece. Removing the files one by one is what leaves a cache
        // entry standing but hollow — a directory tree with nothing in it —
        // which whatever wrote that entry may then read back as intact.
        return Ok(DirPrune {
            removed,
            held,
            all_stale: true,
        });
    }
    for (entry, holds) in evictable {
        if entry.is_dir() {
            // Held until the removal is done, so no scratch folder is created
            // in the directory after the recheck below has looked.
            let Reservation::Free {
                _lock: _reservation,
            } = reserve(&entry)
            else {
                all_stale = false;
                continue;
            };
            // Classified once already, and classified again here: a cache
            // writer may have published into the subtree since, and what is
            // about to be deleted is the whole of it rather than the entries
            // that were read. A subtree that now holds something fresh prunes
            // by file on this pass and is evicted by a later one.
            let recheck = prune_dir(&entry.path, true, opts)?;
            if !recheck.all_stale {
                removed.size += recheck.removed.size;
                removed.count += recheck.removed.count;
                all_stale = false;
                continue;
            }
            announce(&entry.path);
            if !opts.dry_run {
                // The repository's removal: it decides by `symlink_metadata`, so
                // a link goes as a link, and it retries when a writer recreates
                // entries under the walk, which a bare `remove_dir_all` reports
                // as a failed prune. It forgives a path that is already gone
                // when it looks, but not one that goes while it is walking, so
                // that case is forgiven here.
                forgive_if_gone(&entry.path, file::remove_all_with_retry(&entry.path))?;
            }
            removed.size += recheck.held.size;
            removed.count += recheck.held.count + 1;
        } else {
            // A lock file goes with its lock held. A process that opened it just
            // before waits until it is gone, then finds it no longer at its path
            // and takes a new one, rather than keeping a lock nobody else can see.
            let Reservation::Free {
                _lock: _reservation,
            } = reserve(&entry)
            else {
                all_stale = false;
                continue;
            };
            remove(&entry)?;
            removed.size += holds.size;
            removed.count += holds.count;
        }
    }
    Ok(DirPrune {
        removed,
        held,
        all_stale: all_stale && !holds_scratch,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn distinct_cache_keys_name_distinct_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = |keys: &[&str]| {
            keys.iter()
                .fold(
                    CacheManagerBuilder::new(dir.path().join("value.msgpack.z")),
                    |builder, key| builder.with_cache_key(key.to_string()),
                )
                .build::<String>()
                .cache_file_path
        };
        let mut seen = std::collections::HashSet::new();
        for i in 0..5000 {
            let key = format!("tool-{i}");
            assert!(seen.insert(path(&[&key])), "{key} shares a cache file");
        }
        // The list is hashed, not its concatenation.
        assert_ne!(path(&["ab", "c"]), path(&["a", "bc"]));
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_fetch() {
        let dir = tempfile::tempdir().unwrap();
        let cache = CacheManagerBuilder::new(dir.path().join("value.msgpack.z"))
            .with_fresh_duration(Some(Duration::from_secs(60)))
            .build::<String>();
        let fetches = std::sync::atomic::AtomicUsize::new(0);
        let fetch = async || {
            fetches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok("value".to_string())
        };
        let (a, b, c) = tokio::join!(
            cache.get_or_try_init_async_if(fetch, |_| true),
            cache.get_or_try_init_async_if(fetch, |_| true),
            cache.get_or_try_init_async_if(fetch, |_| true),
        );
        assert_eq!(
            (a.unwrap(), b.unwrap(), c.unwrap()),
            (
                "value".to_string(),
                "value".to_string(),
                "value".to_string()
            )
        );
        assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    fn refresh_cache(dir: &Path, fresh: Duration) -> CacheManager<String> {
        CacheManagerBuilder::new(dir.join("value.msgpack.z"))
            .with_fresh_duration(Some(fresh))
            .build()
    }

    #[tokio::test]
    async fn refresh_reuses_a_file_written_within_max_age() {
        let dir = tempfile::tempdir().unwrap();
        refresh_cache(dir.path(), Duration::from_secs(3600))
            .write(&"written".to_string())
            .unwrap();
        // A separate manager, as in a later command.
        let mut cache = refresh_cache(dir.path(), Duration::from_secs(3600));

        let val = cache
            .refresh_async_unless_newer_than(Duration::from_secs(60), async || {
                Ok("fetched".to_string())
            })
            .await
            .unwrap();

        assert_eq!(val, "written");
        assert_eq!(
            cache.get_or_try_init(|| Ok("unused".to_string())).unwrap(),
            "written"
        );
    }

    #[tokio::test]
    async fn refresh_refetches_a_file_older_than_max_age() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = refresh_cache(dir.path(), Duration::from_secs(3600));
        cache.write(&"written".to_string()).unwrap();
        let ten_minutes_ago = std::time::SystemTime::now() - Duration::from_secs(600);
        // The file name carries the build's cache keys, so find it.
        for entry in fs::read_dir(dir.path()).unwrap() {
            crate::file::set_times(&entry.unwrap().path(), None, Some(ten_minutes_ago)).unwrap();
        }

        let val = cache
            .refresh_async_unless_newer_than(Duration::from_secs(60), async || {
                Ok("fetched".to_string())
            })
            .await
            .unwrap();

        assert_eq!(val, "fetched");
    }

    /// A fresh duration shorter than `max_age` (`fetch_remote_versions_cache`
    /// set to `0`) means no file is recent enough to reuse.
    #[tokio::test]
    async fn refresh_honors_a_shorter_fresh_duration() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = refresh_cache(dir.path(), Duration::ZERO);
        cache.write(&"written".to_string()).unwrap();

        let val = cache
            .refresh_async_unless_newer_than(Duration::from_secs(60), async || {
                Ok("fetched".to_string())
            })
            .await
            .unwrap();

        assert_eq!(val, "fetched");
    }

    #[tokio::test]
    async fn adopt_file_if_loads_the_approved_file_over_memory() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = refresh_cache(dir.path(), Duration::from_secs(3600));
        // An older value in memory, and a newer file another command wrote.
        cache
            .get_or_try_init(|| Ok("in memory".to_string()))
            .unwrap();
        refresh_cache(dir.path(), Duration::from_secs(3600))
            .write(&"on disk".to_string())
            .unwrap();

        assert!(!cache.adopt_file_if(|_, val| val == "in memory"));
        assert!(cache.adopt_file_if(|age, val| age < Duration::from_secs(60) && val == "on disk"));
        assert_eq!(
            cache.get_or_try_init(|| Ok("fetched".to_string())).unwrap(),
            "on disk"
        );
    }

    #[tokio::test]
    async fn adopt_file_if_rejects_a_stale_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = refresh_cache(dir.path(), Duration::ZERO);
        cache.write(&"written".to_string()).unwrap();
        assert!(!cache.adopt_file_if(|_, _| true));
    }

    /// A caller's own fresh duration replaces the cache's, either way.
    #[tokio::test]
    async fn adopt_file_if_fresh_for_uses_the_given_duration() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = refresh_cache(dir.path(), Duration::ZERO);
        cache.write(&"written".to_string()).unwrap();
        assert!(!cache.adopt_file_if_fresh_for(Some(Duration::ZERO), |_, _| true));
        assert!(cache.adopt_file_if_fresh_for(Some(Duration::from_secs(60)), |_, _| true));

        let mut cache = refresh_cache(dir.path(), Duration::from_secs(60));
        assert!(!cache.adopt_file_if_fresh_for(Some(Duration::ZERO), |_, _| true));
    }

    #[tokio::test]
    async fn forget_memory_older_than_drops_only_an_old_value() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = refresh_cache(dir.path(), Duration::from_secs(3600));
        cache.write(&"written".to_string()).unwrap();
        assert!(cache.adopt_file_if(|_, _| true));
        cache.forget_memory_older_than(Duration::from_secs(60));
        assert!(cache.has_fresh_value());
        cache.forget_memory_older_than(Duration::ZERO);
        assert_eq!(
            cache
                .get_or_try_init_async(async || Ok("fetched".to_string()))
                .await
                .unwrap(),
            "written"
        );

        // A value fetched here is kept, whatever the file's age (a failed
        // write leaves an old file behind).
        let mut cache = refresh_cache(dir.path(), Duration::ZERO);
        cache
            .get_or_try_init_async(async || Ok("fetched here".to_string()))
            .await
            .unwrap();
        cache.forget_memory_older_than(Duration::ZERO);
        assert_eq!(cache.get_cached().unwrap(), "fetched here");

        let mut cache = refresh_cache(dir.path(), Duration::ZERO);
        assert!(cache.adopt_file_if_fresh_for(Some(Duration::from_secs(60)), |_, _| true));
        cache.forget_memory_older_than(Duration::ZERO);
        assert_eq!(
            cache
                .get_or_try_init_async(async || Ok("fetched".to_string()))
                .await
                .unwrap(),
            "fetched"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_private_cache_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let exec = dir.path().join("exec");
        let builder = || CacheManagerBuilder::new(exec.join("value"));

        // A directory an earlier mise left readable is closed when read.
        builder().build().write(&"earlier".to_string()).unwrap();
        fs::set_permissions(&exec, fs::Permissions::from_mode(0o755)).unwrap();
        let cache = builder().private().build::<String>();
        assert_eq!(
            cache.get_or_try_init(|| Ok("fetched".to_string())).unwrap(),
            "earlier"
        );
        assert_eq!(mode(&exec), 0o700);

        fs::remove_dir_all(&exec).unwrap();
        let cache = builder().private().build::<String>();
        cache.write(&"secret".to_string()).unwrap();
        assert_eq!(mode(&exec), 0o700);
        let files = fs::read_dir(&exec).unwrap().collect::<Vec<_>>();
        assert_eq!(files.len(), 1);
        for file in files {
            assert_eq!(mode(&file.unwrap().path()), 0o600);
        }
        assert_eq!(cache.get_cached().unwrap(), "secret");
    }

    /// A private cache whose directory is a symlink leaves the link's target as it is, and does
    /// not write a value there.
    #[cfg(unix)]
    #[test]
    fn a_private_cache_does_not_follow_a_symlinked_directory() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).unwrap();
        let exec = dir.path().join("exec");
        std::os::unix::fs::symlink(&shared, &exec).unwrap();
        let builder = || CacheManagerBuilder::new(exec.join("value"));

        let err = builder()
            .private()
            .build::<String>()
            .write(&"secret".to_string())
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("is not a directory of its own"),
            "{err:#}"
        );
        assert_eq!(mode(&shared), 0o755);
        assert_eq!(fs::read_dir(&shared).unwrap().count(), 0);

        // A value written there before is still read, and the target keeps its mode.
        builder().build().write(&"earlier".to_string()).unwrap();
        let cache = builder().private().build::<String>();
        assert_eq!(
            cache.get_or_try_init(|| Ok("fetched".to_string())).unwrap(),
            "earlier"
        );
        assert_eq!(mode(&shared), 0o755);
    }

    fn environment(values: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let values = values
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect::<BTreeMap<_, _>>();
        move |key| values.get(key).cloned()
    }

    #[test]
    fn remote_writes_require_a_protected_branch_ci_context() {
        assert_eq!(
            effective_remote_cache_mode_with(CacheRemoteMode::ReadWrite, environment(&[])),
            Some(CacheRemoteMode::ReadOnly)
        );
        assert_eq!(
            effective_remote_cache_mode_with(CacheRemoteMode::WriteOnly, environment(&[])),
            None
        );
        assert_eq!(
            effective_remote_cache_mode_with(
                CacheRemoteMode::ReadWrite,
                environment(&[
                    ("GITHUB_ACTIONS", "true"),
                    ("GITHUB_EVENT_NAME", "pull_request"),
                    ("GITHUB_REF_PROTECTED", "true"),
                    ("GITHUB_REF_TYPE", "branch"),
                ]),
            ),
            Some(CacheRemoteMode::ReadOnly)
        );
        assert_eq!(
            effective_remote_cache_mode_with(
                CacheRemoteMode::ReadWrite,
                environment(&[
                    ("GITHUB_ACTIONS", "true"),
                    ("GITHUB_EVENT_NAME", "push"),
                    ("GITHUB_REF_PROTECTED", "true"),
                    ("GITHUB_REF_TYPE", "branch"),
                ]),
            ),
            Some(CacheRemoteMode::ReadWrite)
        );
    }

    #[test]
    fn auto_prune_markers_are_scoped_per_cache_root() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        fs::write(first.path().join("artifact"), "first").unwrap();
        fs::write(second.path().join("artifact"), "second").unwrap();
        let age = Duration::from_secs(60);

        assert!(prepare_auto_prune_root(first.path(), age).unwrap());
        assert!(prepare_auto_prune_root(second.path(), age).unwrap());
        assert!(!prepare_auto_prune_root(first.path(), age).unwrap());
        assert!(first.path().join(".auto_prune").exists());
        assert!(second.path().join(".auto_prune").exists());
    }

    fn stale_prune_options() -> PruneOptions {
        PruneOptions {
            dry_run: false,
            verbose: false,
            age: Duration::from_secs(1),
            exclude: vec![],
        }
    }

    #[test]
    fn prune_leaves_excluded_paths_and_their_parents() {
        let cache = tempfile::tempdir().unwrap();
        let parent = cache.path().join("task-artifacts");
        let excluded = parent.join("v2");
        fs::create_dir_all(&excluded).unwrap();
        let kept = excluded.join("entry.tar.zst");
        fs::write(&kept, "entry").unwrap();
        let old_version = parent.join("v1");
        fs::create_dir_all(&old_version).unwrap();
        let pruned = old_version.join("entry.tar.zst");
        fs::write(&pruned, "entry").unwrap();
        for path in [&kept, &excluded, &pruned, &old_version, &parent] {
            backdate(path);
        }

        let opts = PruneOptions {
            exclude: vec![excluded.clone()],
            ..stale_prune_options()
        };
        prune(cache.path(), &opts).unwrap();

        assert!(kept.exists(), "prune removed an excluded entry");
        assert!(!old_version.exists(), "prune kept a stale sibling");
    }

    /// Backdates a path's own timestamps, leaving anything it links to alone.
    /// `set_symlink_times` opens a Windows reparse point without following
    /// it, so this describes the entry itself on every platform.
    fn backdate(path: &Path) {
        let stale = Some(std::time::UNIX_EPOCH);
        crate::file::set_symlink_times(path, stale, stale).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn prune_does_not_reach_through_a_symlink_out_of_the_cache() {
        let cache = tempfile::tempdir().unwrap();
        let install = tempfile::tempdir().unwrap();
        let package = install.path().join("packages").join("inner");
        fs::create_dir_all(&package).unwrap();
        let file = package.join("index.js");
        fs::write(&file, "module.exports = {}").unwrap();
        backdate(&file);
        backdate(&package);

        let entry = cache.path().join("side-effects").join("node_modules");
        fs::create_dir_all(&entry).unwrap();
        let link = entry.join("inner");
        std::os::unix::fs::symlink(&package, &link).unwrap();

        prune(cache.path(), &stale_prune_options()).unwrap();

        assert!(file.exists(), "prune deleted a file outside the cache");
        assert!(package.exists());
    }

    /// Stands in for a directory swapped for a symlink after prune classified it:
    /// the descent finds a link where it recorded a directory.
    #[cfg(unix)]
    #[test]
    fn a_descent_that_lands_on_a_link_removes_nothing() {
        let cache = tempfile::tempdir().unwrap();
        let install = tempfile::tempdir().unwrap();
        let file = install.path().join("index.js");
        fs::write(&file, "module.exports = {}").unwrap();
        backdate(&file);

        let swapped = cache.path().join("node_modules");
        std::os::unix::fs::symlink(install.path(), &swapped).unwrap();

        prune_dir(&swapped, true, &stale_prune_options()).unwrap();

        assert!(file.exists(), "a replaced directory was walked anyway");
    }

    /// A structured cache entry — a package manager's build output, say — is
    /// only usable whole. Taking its files one by one leaves the directory tree
    /// standing and empty, which whatever wrote it may read back as intact.
    #[test]
    fn a_wholly_stale_directory_goes_as_one() {
        let cache = tempfile::tempdir().unwrap();
        let entry = cache.path().join("side-effects/pkg@1.0.0/linux/abc");
        fs::create_dir_all(entry.join("build")).unwrap();
        for path in ["build/built.node", "package.json"] {
            let path = entry.join(path);
            fs::write(&path, "x").unwrap();
            backdate(&path);
        }

        prune(cache.path(), &stale_prune_options()).unwrap();

        assert!(
            !cache.path().join("side-effects").exists(),
            "a hollow directory tree was left behind"
        );
    }

    /// A lock file is deleted only with its lock taken, so one a process holds
    /// stays, however stale, even with no folder beside it.
    #[test]
    fn a_held_lock_file_is_not_deleted() {
        let cache = tempfile::tempdir().unwrap();
        let lock_path = cache.path().join("lock-provenance.lock");
        let held = std::fs::File::create(&lock_path).unwrap();
        held.lock().unwrap();
        backdate(&lock_path);

        prune(cache.path(), &stale_prune_options()).unwrap();
        assert!(lock_path.exists(), "prune deleted a held lock file");

        drop(held);
        prune(cache.path(), &stale_prune_options()).unwrap();
        assert!(!lock_path.exists(), "an unheld, stale lock file was kept");
    }

    /// A package manager's lockfile is not a scratch lock: a stale tree that
    /// holds one still goes whole rather than being hollowed out.
    #[test]
    fn a_stale_tree_with_a_package_lockfile_goes_as_one() {
        let cache = tempfile::tempdir().unwrap();
        let entry = cache.path().join("side-effects/pkg@1.0.0");
        fs::create_dir_all(entry.join("node_modules")).unwrap();
        for path in [
            "yarn.lock",
            "Cargo.lock",
            "package.json",
            "node_modules/x.js",
        ] {
            let path = entry.join(path);
            fs::write(&path, "x").unwrap();
            backdate(&path);
        }

        prune(cache.path(), &stale_prune_options()).unwrap();

        assert!(
            !cache.path().join("side-effects").exists(),
            "a tree holding a package lockfile was hollowed out"
        );
    }

    /// A removal that fails is reported, unless the reason it failed is that the
    /// entry is no longer there to remove.
    #[test]
    fn a_removal_is_excused_only_when_the_entry_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let present = dir.path().join("present");
        fs::write(&present, "x").unwrap();
        let gone = dir.path().join("gone");

        let failure = || Err(eyre::eyre!(std::io::Error::other("removal failed")));

        assert!(forgive_if_gone(&gone, failure()).is_ok());
        assert!(forgive_if_gone(&present, failure()).is_err());
        assert!(forgive_if_gone(&present, Ok(())).is_ok());
    }

    /// The mechanism behind it: a wholly stale directory hands itself to its
    /// caller untouched instead of deleting its own contents. A tree emptied
    /// file by file is readable as an intact entry in the meantime, by another
    /// process or by whatever runs after a prune that stops halfway.
    #[test]
    fn a_wholly_stale_directory_defers_to_its_caller() {
        let cache = tempfile::tempdir().unwrap();
        let entry = cache.path().join("pkg@1.0.0");
        fs::create_dir_all(entry.join("build")).unwrap();
        let built = entry.join("build/built.node");
        fs::write(&built, "x").unwrap();
        backdate(&built);

        let below = prune_dir(&entry, true, &stale_prune_options()).unwrap();

        assert!(below.all_stale, "the entry was not seen as evictable");
        assert_eq!(below.removed.count, 0, "the entry hollowed itself out");
        assert_eq!(below.held.count, 1);
        assert!(built.exists());
    }

    /// Where ages are mixed, the stale files still go individually: a content
    /// addressed store keeps hot and cold entries side by side in one
    /// directory, and it has to stay reclaimable.
    #[test]
    fn a_directory_in_use_keeps_its_shape_and_loses_its_stale_files() {
        let cache = tempfile::tempdir().unwrap();
        let shard = cache.path().join("store/files/ab");
        fs::create_dir_all(&shard).unwrap();
        let cold = shard.join("cold-blob");
        fs::write(&cold, "cold").unwrap();
        backdate(&cold);
        let hot = shard.join("hot-blob");
        fs::write(&hot, "hot").unwrap();

        let results = prune(cache.path(), &stale_prune_options()).unwrap();

        assert!(!cold.exists(), "a stale blob survived beside a fresh one");
        assert!(hot.exists());
        assert!(shard.exists(), "a directory still in use was removed");
        assert_eq!(results.count, 1);
    }

    /// A file still being written keeps the access time it was created with,
    /// so prune must not take it for one nobody has used.
    #[test]
    fn a_file_being_written_is_not_stale() {
        let cache = tempfile::tempdir().unwrap();
        let scratch = cache.path().join("lock-provenance/.tmpabc");
        fs::create_dir_all(&scratch).unwrap();
        let downloading = scratch.join("artifact.tar.gz");
        fs::write(&downloading, "partial").unwrap();
        let now = std::time::SystemTime::now();
        crate::file::set_times(&downloading, Some(std::time::UNIX_EPOCH), Some(now)).unwrap();

        let results = prune(cache.path(), &stale_prune_options()).unwrap();

        assert!(downloading.exists(), "prune deleted a download in progress");
        assert_eq!(results.count, 0);
    }

    /// A scratch folder whose lock is held is in use however old its files
    /// look: a stalled download or a long verification touches nothing. Once
    /// the lock is released, as when its process dies, it ages as usual.
    #[test]
    fn a_held_scratch_folder_is_kept_until_its_lock_is_released() {
        let cache = tempfile::tempdir().unwrap();
        let root = cache.path().join("lock-provenance");
        let scratch = root.join(".tmpabc");
        fs::create_dir_all(&scratch).unwrap();
        let artifact = scratch.join("artifact.tar.gz");
        fs::write(&artifact, "stalled").unwrap();
        let lock_path = root.join(".tmpabc.lock");
        let mut lock = fslock::LockFile::open(&lock_path).unwrap();
        assert!(lock.try_lock().unwrap());
        for path in [&artifact, &scratch, &lock_path, &root] {
            backdate(path);
        }

        prune(cache.path(), &stale_prune_options()).unwrap();
        assert!(artifact.exists(), "prune deleted a folder in use");
        assert!(lock_path.exists(), "prune deleted a held lock");

        drop(lock);
        let backdate_all = || {
            for path in [&artifact, &scratch, &lock_path, &root] {
                if path.symlink_metadata().is_ok() {
                    backdate(path);
                }
            }
        };
        backdate_all();
        prune(cache.path(), &stale_prune_options()).unwrap();
        assert!(!scratch.exists(), "an abandoned scratch folder was kept");
        // A lock file goes once its folder is gone, and the folder that held
        // them is emptied rather than taken whole, since a new scratch folder
        // may be claimed in it at any moment. Each goes on a later pass.
        assert!(root.is_dir());
        backdate_all();
        prune(cache.path(), &stale_prune_options()).unwrap();
        assert!(!lock_path.exists(), "an abandoned scratch lock was kept");
        backdate_all();
        prune(cache.path(), &stale_prune_options()).unwrap();
        assert!(!root.exists(), "an empty, stale scratch root was kept");
    }

    /// A process making a scratch folder holds the lock beside the folder it
    /// makes it in, and prune holds that lock from its last look at the folder
    /// to its removal. So a stale, empty scratch root is not removed while a
    /// folder is being made in it, which prune's look could not have seen.
    #[test]
    fn a_scratch_root_is_not_removed_while_a_folder_is_made_in_it() {
        let cache = tempfile::tempdir().unwrap();
        let root = cache.path().join("lock-provenance");
        fs::create_dir_all(&root).unwrap();
        let root_lock_path = cache.path().join("lock-provenance.lock");
        let mut claiming = fslock::LockFile::open(&root_lock_path).unwrap();
        assert!(claiming.try_lock().unwrap());
        backdate(&root);
        backdate(&root_lock_path);

        prune(cache.path(), &stale_prune_options()).unwrap();
        assert!(
            root.is_dir(),
            "prune removed a root a folder is being made in"
        );
        assert!(root_lock_path.exists(), "prune removed a held lock");

        drop(claiming);
        backdate(&root);
        backdate(&root_lock_path);
        prune(cache.path(), &stale_prune_options()).unwrap();
        assert!(!root.exists(), "an empty, stale scratch root was kept");
    }

    #[cfg(unix)]
    #[test]
    fn prune_removes_a_stale_link_without_touching_its_target() {
        let cache = tempfile::tempdir().unwrap();
        let install = tempfile::tempdir().unwrap();
        let target = install.path().join("packages");
        fs::create_dir_all(&target).unwrap();

        let entry = cache.path().join("side-effects");
        fs::create_dir_all(&entry).unwrap();
        let link = entry.join("inner");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        backdate(&link);

        prune(cache.path(), &stale_prune_options()).unwrap();

        assert!(link.symlink_metadata().is_err(), "stale link was kept");
        assert!(target.exists(), "prune removed the link's target");
    }

    #[cfg(unix)]
    #[test]
    fn prune_finishes_when_a_link_dangles() {
        let cache = tempfile::tempdir().unwrap();
        let entry = cache.path().join("side-effects");
        fs::create_dir_all(&entry).unwrap();
        std::os::unix::fs::symlink(cache.path().join("gone"), entry.join("inner")).unwrap();
        let stale = entry.join("meta.json");
        fs::write(&stale, "{}").unwrap();
        backdate(&stale);

        prune(cache.path(), &stale_prune_options()).unwrap();

        assert!(!stale.exists(), "a dangling link stopped the prune pass");
    }
}
