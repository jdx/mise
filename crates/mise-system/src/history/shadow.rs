//! The bare repository mise owns under `$MISE_STATE_DIR/history/repo.git`.
//!
//! Tracked-file versions form ordinary parented commits on the local branch.
//! The files are the commit tree itself, not a snapshot wrapper. Boundary
//! metadata is recorded in a commit-message trailer, never a recovery tree.
//!
//! Files are captured as raw blobs under a scratch index from literal
//! pathspecs mise's own walker produced: the root's `.gitignore` is bypassed
//! on purpose (an ignored file is often exactly the secret a rollback must
//! restore), git never indexes a `.git` component so the user's own
//! repositories are untouched, and nested repositories become gitlinks
//! rather than content. The user's checkouts and indexes are never touched.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use jdx_err::{Result, WrapErr, bail};
use serde::{Deserialize, Serialize};

use super::store::{Checkpoint, RootRecord, repo_dir_in};
use mise_util::file::display_path;
use mise_util::git::{GitPlumbing, PlumbingCall};

/// Only the enrollment-derived part of a checkpoint is shared. Keep one
/// validated blob per rebuild, even when every commit changes the manifest.
pub(crate) struct SavedManifest {
    oid: gix::ObjectId,
    permissions: BTreeMap<String, u32>,
    modes: BTreeMap<String, u32>,
    coverage: super::store::Coverage,
}

impl SavedManifest {
    fn matches(&self, entry: &gix::object::tree::Entry<'_>) -> bool {
        entry.mode().value() == 0o100644 && entry.object_id() == self.oid
    }

    fn read<'a>(tree: &gix::Tree<'_>, cache: &'a mut Option<Self>) -> Result<Option<&'a Self>> {
        let Some(entry) = tree.lookup_entry_by_path(super::manifest::PATH)? else {
            return Ok(None);
        };
        if cache.as_ref().is_some_and(|saved| saved.matches(&entry)) {
            return Ok(cache.as_ref());
        }
        let manifest = super::manifest::Manifest::read_gix_entry(&entry, true)?;
        let tracked = manifest.saved_tracking()?;
        let mut modes = BTreeMap::new();
        let layout = super::sync::layout::Roots::current();
        // only the record under the key that governs the path on this
        // machine counts, the same key the pull planner applies: another
        // stream's record for a directory whose governing stream has
        // none (the default) is not this checkpoint's mode
        for (portable, bits) in &manifest.permissions {
            if let Some(path) = layout.locate(portable).path()
                && super::tracked::governing_key(&layout, &tracked.entries, path).as_deref()
                    == Some(portable)
            {
                modes.insert(mise_util::file::display_path(path), *bits);
            }
        }
        let coverage = tracked.coverage(&super::tracked::Walk {
            entries: tracked.entries.clone(),
            ..Default::default()
        });

        *cache = Some(Self {
            oid: entry.object_id(),
            permissions: manifest.permissions,
            modes,
            coverage,
        });
        Ok(cache.as_ref())
    }
}

/// Regular files above this size are left out of a snapshot.
pub(crate) const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// An entry with more files than this is cut short.
pub(crate) const MAX_FILES: u64 = 100_000;
/// An entry with more bytes than this is cut short.
pub(crate) const MAX_BYTES: u64 = 1024 * 1024 * 1024;

#[cfg(test)]
thread_local! {
    static READ_META_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_read_meta_calls() {
    READ_META_CALLS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn read_meta_calls() -> usize {
    READ_META_CALLS.with(std::cell::Cell::get)
}

/// One top-level root of a snapshot tree and the files to add under it,
/// relative to `path`.
#[derive(Clone, Debug)]
pub struct CaptureRoot {
    pub label: String,
    pub path: PathBuf,
    pub files: Vec<PathBuf>,
    pub bytes: u64,
}

#[derive(Debug)]
pub(crate) struct CaptureResult {
    /// The snapshot tree (empty tree when nothing was captured).
    pub tree: String,
    pub roots: Vec<RootRecord>,
    pub warnings: Vec<String>,
    /// Files which were discovered but could not be read. They are not deletions.
    pub omitted: Vec<super::store::PathReason>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: String,
    pub oid: String,
    pub size: Option<u64>,
    pub path: String,
}

#[derive(Debug, Default)]
pub struct DiffOpts {
    /// Full patch instead of a per-file summary.
    pub patch: bool,
    /// Write the diff to the terminal as git produces it instead of
    /// returning it: `output` comes back empty.
    pub stream: bool,
    pub color: bool,
    /// Restrict the comparison to a path inside each tree.
    pub paths: Option<(String, String)>,
    /// What the two trees are, such as `checkpoint 2`, to say which one could
    /// not be decrypted.
    pub sides: Option<(String, String)>,
}

#[derive(Debug)]
pub struct DiffResult {
    pub output: Vec<u8>,
    pub changed: bool,
}

/// One path replaced inside a composed tree.
#[derive(Clone, Debug)]
pub(crate) struct Overlay {
    /// Path inside the tree (`home/.config/app/state.json`).
    pub path: String,
    /// `(mode, oid)` to put there, or `None` to leave the path absent.
    pub object: Option<(String, String)>,
}

/// One changed path between two snapshot trees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Change {
    /// `A`, `M`, `D`, or `T`.
    pub status: char,
    /// Path inside the snapshot tree (`home/.zshrc`).
    pub path: String,
}

#[derive(Debug)]
pub struct HistoryRepo {
    git: GitPlumbing,
    /// Comparison and decrypted bytes live only for this process. They must
    /// never become objects merely because a preflight or diff read them.
    transient: std::sync::Mutex<TransientObjects>,
}

#[derive(Default)]
struct TransientObjects {
    blobs: BTreeMap<String, Vec<u8>>,
    decrypted: BTreeMap<String, (String, String)>,
}

impl std::fmt::Debug for TransientObjects {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TransientObjects")
            .field("blob_count", &self.blobs.len())
            .field("decrypted_count", &self.decrypted.len())
            .finish_non_exhaustive()
    }
}

/// A replaceable index, not history: enough to reuse randomized ciphertext
/// when a live file and its recipients have not changed. Never published.
#[derive(Deserialize, Serialize)]
struct EncryptionCacheEntry {
    fingerprint: String,
    mode: String,
    scheme: String,
    oid: String,
}

/// A scratch git index belonging to one call, removed when that call ends.
///
/// Compositions run concurrently inside a single process: the dotfiles
/// watcher saves a checkpoint on its own thread while the synchronization
/// it started plans on another. Naming the scratch index after the process
/// alone let those share one file, and a composition that reset the index
/// under another discarded every entry the other had inserted so far. The
/// tree written from what was left dropped a sorted prefix of its paths,
/// which a checkpoint then recorded as deliberate deletions and published
/// to every other machine.
struct ScratchIndex {
    path: PathBuf,
    owner: PathBuf,
    /// Held for as long as this composition runs, so another process can
    /// tell it apart from one whose process is gone. Taken before the
    /// index is used and released in [`Drop`].
    lock: Option<fslock::LockFile>,
}

/// Distinguishes this process's scratch indexes from every other
/// process's, for as long as this process runs. A process id would not:
/// the system reuses them, so a name built from one can collide with a
/// name an earlier process is still using.
fn scratch_nonce() -> &'static str {
    static NONCE: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| format!("{:032x}", rand::random::<u128>()));
    &NONCE
}

impl ScratchIndex {
    /// A scratch index in `dir`, distinct from every other live one.
    fn new(dir: &Path, purpose: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        sweep_scratch_indexes(dir);
        let path = dir.join(format!(
            "mise-index-{}-{purpose}-{}",
            scratch_nonce(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let mut owner = path.clone().into_os_string();
        owner.push(".owner");
        let owner = PathBuf::from(owner);
        let _ = std::fs::remove_file(&path);
        let lock = mise_util::lock_file::LockFile::at(&owner)
            .try_lock()
            .ok()
            .flatten();
        if lock.is_none() {
            // never leave behind an owner file this composition does not
            // hold: a sweep would lock it, read the composition as ended,
            // and remove the index out from under it. Without one the
            // index cannot be judged, so it is kept instead.
            let _ = std::fs::remove_file(&owner);
        }
        Self { path, owner, lock }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        // release before removing: Windows refuses to remove a file whose
        // lock handle is still open
        drop(self.lock.take());
        let _ = std::fs::remove_file(&self.owner);
    }
}

/// Removes scratch indexes, and the `.owner` and git `.lock` files beside
/// them, that were left behind by a process killed mid-composition.
///
/// Runs once per directory, before that directory has handed out a scratch
/// index of this process's own.
///
/// The owner file decides. A composition takes its lock before git writes
/// the index and holds it until the composition ends; the kernel releases
/// it when the process dies, and keeps holding it while the process is
/// merely stopped or its machine suspended. So a lock this process can
/// take means the owner is gone. Anything that cannot be judged is left
/// alone: no owner file, an owner still locked, or no index written yet.
/// Guessing from age instead would eventually delete the index of a
/// composition suspended midway and truncate the very snapshot this all
/// exists to protect.
fn sweep_scratch_indexes(dir: &Path) {
    use std::sync::{LazyLock, Mutex};

    static SWEPT: LazyLock<Mutex<BTreeSet<PathBuf>>> =
        LazyLock::new(|| Mutex::new(BTreeSet::new()));

    let Ok(mut swept) = SWEPT.lock() else { return };
    if !swept.insert(dir.to_path_buf()) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut indexes: BTreeSet<String> = BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("mise-index-") {
            continue;
        }
        // an index and its adjuncts belong to one composition
        let index = name
            .strip_suffix(".owner")
            .or_else(|| name.strip_suffix(".lock"))
            .unwrap_or(&name);
        indexes.insert(index.to_string());
    }
    for index in indexes {
        let path = dir.join(&index);
        let owner = dir.join(format!("{index}.owner"));
        if !path.exists() || !owner.exists() {
            continue;
        }
        let Ok(Some(reclaimed)) = mise_util::lock_file::LockFile::at(&owner).try_lock() else {
            continue;
        };
        // removed while the owner file stays locked, so nothing can take
        // this index back in between and lose the composition its own
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(dir.join(format!("{index}.lock")));
        // released first: Windows refuses to remove a file whose lock
        // handle is still open, and an owner file left with no index
        // beside it is one no later sweep looks at again
        drop(reclaimed);
        let _ = std::fs::remove_file(&owner);
    }
}

/// Keep content fingerprints useful for cache lookup without publishing a
/// dictionary-testable hash of a secret in the disposable cache.
fn encryption_cache_key(dir: &Path) -> Result<[u8; 32]> {
    use std::io::Write;

    super::store::create_private_dir(dir)?;
    let path = dir.join("encryption-cache.key");
    match std::fs::read(&path) {
        Ok(bytes) => bytes
            .try_into()
            .map_err(|_| jdx_err::err!("invalid encryption cache key: {}", display_path(&path))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let key: [u8; 32] = rand::random();
            let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
            temporary.write_all(&key)?;
            temporary.as_file().sync_all()?;
            match temporary.persist_noclobber(&path) {
                Ok(_) => Ok(key),
                Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    encryption_cache_key(dir)
                }
                Err(error) => Err(error.error.into()),
            }
        }
        Err(error) => Err(error.into()),
    }
}

impl HistoryRepo {
    pub(crate) const HISTORY_REF: &'static str = "refs/heads/main";
    const MATCHER_TRAILER: &'static str = "Mise-History-Matcher: ";
    pub(crate) const RECORD_TRAILER: &'static str = "Mise-History: ";
    pub fn path_in(state_dir: &Path) -> PathBuf {
        repo_dir_in(state_dir)
    }

    /// Opens the repository, creating it on first use. `Ok(None)` means no
    /// git binary mise is willing to run is available.
    pub(crate) fn open_or_init_in(state_dir: &Path) -> Result<Option<Self>> {
        Self::open_with(state_dir, true)
    }

    /// Opens the repository only if it exists; `Ok(None)` when it does not,
    /// or when git is unavailable.
    pub(crate) fn open_existing_in(state_dir: &Path) -> Result<Option<Self>> {
        Self::open_with(state_dir, false)
    }

    fn open_with(state_dir: &Path, create: bool) -> Result<Option<Self>> {
        if mise_util::git::plumbing_binary().is_none() {
            return Ok(None);
        }
        let git = GitPlumbing::new(Self::path_in(state_dir));
        let created = create && !git.exists();
        if create {
            git.init_bare()
                .wrap_err_with(|| format!("initializing {}", display_path(git.git_dir())))?;
        } else if !git.exists() {
            return Ok(None);
        }
        // the binary may exist and still be unusable (a stub, a broken
        // install): probe it once so callers can say capture is unavailable
        git.run(PlumbingCall::new(["rev-parse", "--is-bare-repository"]))
            .wrap_err_with(|| format!("opening {}", display_path(git.git_dir())))?;
        let repo = Self {
            git,
            transient: Default::default(),
        };
        if created {
            // whatever reaches `home/` from now on, by a capture or a pull,
            // is in this `~`: see `super::home_root`
            super::home_root::record(&repo, &Default::default())?;
        }
        if !repo.list_refs("refs/checkpoints/")?.is_empty() {
            bail!(
                "this store uses the old unreleased checkpoint format; use a separate MISE_STATE_DIR for the new history format; existing data has not been changed"
            );
        }
        Ok(Some(repo))
    }

    pub fn dir(&self) -> &Path {
        self.git.git_dir()
    }

    /// `sha1` or `sha256`.
    pub(crate) fn object_format(&self) -> Result<String> {
        self.git.object_format()
    }

    /// Rewrites this history in `format`, moving the original to `backup`,
    /// and returns each object's new id. Callers hold the store lock and
    /// move the bookkeeping that names objects ([`super::convert`]).
    pub(crate) fn convert(
        &self,
        format: &str,
        backup: &Path,
        before_swap: impl FnOnce(&mise_util::git::ObjectMap) -> Result<()>,
    ) -> Result<mise_util::git::ObjectMap> {
        let map =
            self.git
                .convert_bare(format, backup, super::convert::rewrite_message, before_swap)?;
        // remembered ids name objects of the old format
        *self
            .transient
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Default::default();
        Ok(map)
    }

    /// The tracked set as a tree to commit: a local-only path keeps what
    /// this history already held for it ([`Self::carry_local`]).
    pub(crate) fn capture_tracked(
        &self,
        walk: &super::tracked::Walk,
        recipient_strings: &[String],
        interactive: bool,
    ) -> Result<CaptureResult> {
        self.capture_walk(walk, recipient_strings, interactive, true)
    }

    /// The tracked set as it is on disk, to compare against. A local-only
    /// path is absent here like any other excluded file, so a rollback or
    /// diff of a directory around it never sees, nor restores, it.
    pub(crate) fn capture_live(
        &self,
        walk: &super::tracked::Walk,
        recipient_strings: &[String],
        interactive: bool,
    ) -> Result<CaptureResult> {
        self.capture_walk(walk, recipient_strings, interactive, false)
    }

    fn capture_walk(
        &self,
        walk: &super::tracked::Walk,
        recipient_strings: &[String],
        interactive: bool,
        carry_local: bool,
    ) -> Result<CaptureResult> {
        let mut manifest = walk.manifest.clone();
        manifest.recipients = recipient_strings.to_vec();
        if manifest.recipients.is_empty()
            && manifest.enrollment.iter().any(|entry| entry.encrypt)
            && let Some(head) = self.ref_oid(Self::HISTORY_REF)?
            && let Some(previous) = super::manifest::Manifest::read(self, &head)?
        {
            manifest.recipients = previous.recipients;
        }
        manifest.recipients.sort();
        manifest.recipients.dedup();
        let mut result = self.capture_tracked_files(walk, &manifest.recipients, interactive)?;
        result.tree = manifest.preserve_other_files(self, &result.tree)?;
        if carry_local {
            result.tree = self.carry_local(walk, &result.tree)?;
        }
        result.tree = manifest.write(self, &result.tree)?;
        Ok(result)
    }

    /// **A local-only path keeps whatever this history already held for
    /// it.** It is never captured here, so without this a commit would read
    /// its absence as a deletion, and publishing it would remove a file
    /// another machine shares at that path.
    fn carry_local(&self, walk: &super::tracked::Walk, tree: &str) -> Result<String> {
        if walk.local.is_empty() {
            return Ok(tree.to_string());
        }
        let Some(head) = self.ref_oid(Self::HISTORY_REF)? else {
            return Ok(tree.to_string());
        };
        let roots = super::sync::layout::Roots::current();
        let mut overlays = vec![];
        // The owning declaration may have been dropped by keep_local_out.
        // Preserve every previously saved stream, including selected variants.
        for entry in self.ls_tree(&head)? {
            if roots
                .locate(&entry.path)
                .path()
                .is_some_and(|path| walk.local.iter().any(|local| path.starts_with(local)))
            {
                overlays.push(Overlay {
                    object: Some((entry.mode, entry.oid)),
                    path: entry.path,
                });
            }
        }
        self.compose(tree, &overlays)
    }

    fn capture_tracked_files(
        &self,
        walk: &super::tracked::Walk,
        recipient_strings: &[String],
        interactive: bool,
    ) -> Result<CaptureResult> {
        if !walk.files.values().any(|(_, policy)| policy.encrypt) {
            return self.capture(&walk.roots);
        }
        if recipient_strings.is_empty() {
            bail!(
                "encrypted tracked files require [history.encryption].recipients; nothing was committed"
            );
        }
        let mut normalized = recipient_strings.to_vec();
        normalized.sort();
        normalized.dedup();
        let scheme = mise_util::hash::hash_sha256_to_str(&normalized.join("\n"));
        let cache_path = self.dir().parent().unwrap().join("index/encryption.json");
        let cache_key = encryption_cache_key(self.dir().parent().unwrap())?;
        let mut cache: BTreeMap<String, EncryptionCacheEntry> = std::fs::read(&cache_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let head = self.ref_oid(Self::HISTORY_REF)?;
        let mut roots = walk.roots.clone();
        let mut overlays = vec![];
        let mut recipients = None;
        let encrypted_by_root: Vec<Vec<PathBuf>> = roots
            .iter()
            .map(|root| {
                root.files
                    .iter()
                    .filter(|rel| {
                        walk.files
                            .get(&root.path.join(rel))
                            .is_some_and(|(_, policy)| policy.encrypt)
                    })
                    .cloned()
                    .collect()
            })
            .collect();
        let history_path = |label: &str, rel: &Path| -> Result<String> {
            Ok(format!(
                "{label}/{}",
                rel.to_str()
                    .ok_or_else(|| jdx_err::err!("non-UTF-8 tracked path"))?
                    .replace('\\', "/")
            ))
        };
        // one lookup for every encrypted path rather than a git process each
        let mut in_history = match &head {
            Some(head) => {
                let paths = roots
                    .iter()
                    .zip(&encrypted_by_root)
                    .flat_map(|(root, encrypted)| {
                        encrypted.iter().map(|rel| history_path(&root.label, rel))
                    })
                    .collect::<Result<Vec<_>>>()?;
                self.objects_at(head, &paths)?
            }
            None => BTreeMap::new(),
        };
        for (root, encrypted) in roots.iter_mut().zip(encrypted_by_root) {
            root.files.retain(|rel| !encrypted.contains(rel));
            for rel in encrypted {
                let live = root.path.join(&rel);
                let metadata = std::fs::symlink_metadata(&live)?;
                let (mode, bytes) = if metadata.file_type().is_symlink() {
                    (
                        "120000",
                        path_bytes(&std::fs::read_link(&live)?).into_owned(),
                    )
                } else if metadata.is_file() {
                    #[cfg(unix)]
                    let executable = {
                        use std::os::unix::fs::PermissionsExt;
                        metadata.permissions().mode() & 0o100 != 0
                    };
                    #[cfg(not(unix))]
                    let executable = match in_history.get(&history_path(&root.label, &rel)?) {
                        Some(previous) => self.previous_executable(previous)?,
                        None => false,
                    };
                    let bytes = mise_util::agecrypt::read_bounded(
                        std::fs::File::open(&live)?,
                        mise_util::agecrypt::MAX_PLAINTEXT_BYTES,
                    )?;
                    (if executable { "100755" } else { "100644" }, bytes)
                } else {
                    bail!("cannot encrypt non-file {}", display_path(&live));
                };
                let path = history_path(&root.label, &rel)?;
                let fingerprint = blake3::keyed_hash(&cache_key, &bytes).to_hex().to_string();
                let cached = cache
                    .get(&path)
                    .filter(|entry| {
                        entry.fingerprint == fingerprint
                            && entry.mode == mode
                            && entry.scheme == scheme
                    })
                    .filter(|entry| {
                        self.blob_starts_with(&entry.oid, b"mise-encrypted-file-v1\n")
                            .unwrap_or(false)
                    });
                let previous = in_history.remove(&path);
                let oid = match cached {
                    Some(entry) if previous.as_ref().is_none_or(|(_, oid)| *oid == entry.oid) => {
                        entry.oid.clone()
                    }
                    _ => {
                        // keep what history already encrypts for this content:
                        // a fresh cache (a machine that just adopted the setup)
                        // or a merge that took another machine's envelope would
                        // otherwise publish a new envelope for the same plaintext
                        let previous = previous.filter(|previous| {
                            super::sync::files::holds(self, &path, previous, mode, &bytes, &scheme)
                        });
                        let oid = match (previous, cached) {
                            (Some((_, oid)), _) => oid,
                            (None, Some(entry)) => entry.oid.clone(),
                            (None, None) => {
                                let recipients = match &recipients {
                                    Some(recipients) => recipients,
                                    None => recipients.insert(
                                        normalized
                                            .iter()
                                            .map(|recipient| {
                                                mise_util::agecrypt::parse_recipient_mode(
                                                    recipient,
                                                    interactive,
                                                )?
                                                .ok_or_else(|| {
                                                    jdx_err::err!(
                                                        "invalid encrypted-file recipient"
                                                    )
                                                })
                                            })
                                            .collect::<Result<Vec<_>>>()?,
                                    ),
                                };
                                let encoded = super::sync::files::encode(
                                    &path, mode, &bytes, &scheme, recipients,
                                )?;
                                self.hash_blob(&encoded)?
                            }
                        };
                        cache.insert(
                            path.clone(),
                            EncryptionCacheEntry {
                                fingerprint,
                                mode: mode.into(),
                                scheme: scheme.clone(),
                                oid: oid.clone(),
                            },
                        );
                        oid
                    }
                };
                overlays.push(Overlay {
                    path,
                    object: Some(("100644".into(), oid)),
                });
            }
        }
        // No encrypted input is ever handed to git add or hash-object.
        let mut captured = self.capture(&roots)?;
        captured.tree = self.compose(&captured.tree, &overlays)?;
        captured.roots = walk
            .roots
            .iter()
            .map(|root| RootRecord {
                label: root.label.clone(),
                path: root.path.clone(),
                files: root.files.len() as u64,
                bytes: root.bytes,
            })
            .collect();
        super::store::create_private_dir(cache_path.parent().unwrap())?;
        // NamedTempFile starts private, including when replacing an older cache
        // with broader permissions. Never expose fingerprints during the write.
        let mut temporary = tempfile::NamedTempFile::new_in(cache_path.parent().unwrap())?;
        serde_json::to_writer(temporary.as_file_mut(), &cache)?;
        temporary.as_file().sync_all()?;
        mise_util::file::persist_atomic(temporary, &cache_path)?;
        Ok(captured)
    }

    /// Builds the snapshot tree for `roots`: one subtree per root holding
    /// exactly the listed files.
    pub(crate) fn capture(&self, roots: &[CaptureRoot]) -> Result<CaptureResult> {
        let mut omitted = vec![];
        let mut entries: Vec<(String, String)> = vec![]; // (oid, name)
        let mut records = vec![];
        for root in roots {
            let record = RootRecord {
                label: root.label.clone(),
                path: root.path.clone(),
                files: root.files.len() as u64,
                bytes: root.bytes,
            };
            if root.files.is_empty() {
                records.push(record);
                continue;
            }
            let tree = self
                .tree_for_root(root, &mut omitted)
                .wrap_err_with(|| format!("snapshotting {}", display_path(&root.path)))?;
            entries.push((tree, root.label.clone()));
            records.push(record);
        }
        entries.sort_by(|a, b| a.1.cmp(&b.1));
        let listing = entries
            .iter()
            .map(|(oid, name)| format!("040000 tree {oid}\t{name}\n"))
            .collect::<String>();
        let tree = self.mktree(&listing)?;
        Ok(CaptureResult {
            tree,
            roots: records,
            warnings: omitted
                .iter()
                .map(|failure| format!("{} was not captured: {}", failure.path, failure.reason))
                .collect(),
            omitted,
        })
    }

    /// Adds a root's files under a scratch index and returns the tree id.
    fn tree_for_root(
        &self,
        root: &CaptureRoot,
        omitted: &mut Vec<super::store::PathReason>,
    ) -> Result<String> {
        let mut overlays = vec![];
        #[cfg(not(unix))]
        let head = self.ref_oid(Self::HISTORY_REF)?;
        for rel in &root.files {
            let live = root.path.join(rel);
            let captured = (|| -> Result<Overlay> {
                let meta = std::fs::symlink_metadata(&live)?;
                let (mode, oid) = if meta.file_type().is_symlink() {
                    (
                        "120000",
                        self.hash_blob(path_bytes(&std::fs::read_link(&live)?).as_ref())?,
                    )
                } else if meta.is_dir() {
                    // a nested repository may use the other object format
                    (
                        "160000",
                        mise_util::git::gitlink_id(
                            &mise_util::git::Git::new(&live).current_sha()?,
                            self.gix()?.object_hash().to_string().as_str(),
                        ),
                    )
                } else if meta.is_file() {
                    #[cfg(unix)]
                    let executable = {
                        use std::os::unix::fs::PermissionsExt;
                        meta.permissions().mode() & 0o100 != 0
                    };
                    #[cfg(not(unix))]
                    let executable = self.recorded_executable(
                        head.as_deref(),
                        &format!(
                            "{}/{}",
                            root.label,
                            rel.to_string_lossy().replace('\\', "/")
                        ),
                    )?;
                    let bytes = mise_util::agecrypt::read_bounded(
                        std::fs::File::open(&live)?,
                        mise_util::agecrypt::MAX_PLAINTEXT_BYTES,
                    )?;
                    (
                        if executable { "100755" } else { "100644" },
                        self.hash_blob(&bytes)?,
                    )
                } else {
                    bail!("cannot capture non-file {}", display_path(&live));
                };
                Ok(Overlay {
                    path: rel
                        .to_str()
                        .ok_or_else(|| jdx_err::err!("non-UTF-8 tracked path"))?
                        .replace('\\', "/"),
                    object: Some((mode.into(), oid)),
                })
            })();
            match captured {
                Ok(overlay) => overlays.push(overlay),
                Err(error) => omitted.push(super::store::PathReason {
                    path: display_path(&live),
                    reason: format!("unreadable: {error:#}"),
                }),
            }
        }
        self.compose(&self.empty_object("tree")?, &overlays)
    }

    /// Whether history already records `path` as executable. NTFS has no
    /// executable bit, so a save from there keeps the recorded mode, like
    /// Git's `core.fileMode = false`, instead of committing the bit's removal.
    #[cfg(any(not(unix), test))]
    fn recorded_executable(&self, head: Option<&str>, path: &str) -> Result<bool> {
        let Some(head) = head else {
            return Ok(false);
        };
        match self.object_at(head, path)? {
            Some(previous) => self.previous_executable(&previous),
            None => Ok(false),
        }
    }

    /// Whether a previously saved object of an encrypted path was executable:
    /// an envelope records the real mode (its tree entry is always `100644`),
    /// while a file saved before encryption was enabled is a plain entry.
    #[cfg(any(not(unix), test))]
    fn previous_executable(&self, previous: &(String, String)) -> Result<bool> {
        // a directory or symlink there holds no file mode, and its object is
        // not a blob an envelope could be read from
        if !matches!(previous.0.as_str(), "100644" | "100755") {
            return Ok(false);
        }
        // an unparsable envelope marker is plaintext that merely starts like
        // one, so it only falls back to the entry's own mode
        Ok(
            match super::sync::files::envelope_mode(self, previous)
                .ok()
                .flatten()
            {
                Some(mode) => mode == "100755",
                None => previous.0 == "100755",
            },
        )
    }

    /// One level of tree from an `ls-tree`-style listing.
    pub(crate) fn mktree(&self, listing: &str) -> Result<String> {
        self.output_str(PlumbingCall::new(["mktree"]).stdin(listing.as_bytes()))
    }

    /// A tree holding exactly `entries` (`(mode, oid, path)`, paths nested
    /// as deep as they like), built in a scratch index so the repository's
    /// own index is never touched. Objects need not exist for gitlinks
    /// (`160000`), as in any tree git writes.
    #[cfg(test)]
    pub(crate) fn write_tree(&self, entries: &[(String, String, String)]) -> Result<String> {
        if entries.is_empty() {
            return self.empty_object("tree");
        }
        let scratch = ScratchIndex::new(self.dir(), "write-tree");
        let index = scratch.path();
        let mut info: Vec<u8> = vec![];
        for (mode, oid, path) in entries {
            info.extend_from_slice(format!("{mode} {oid}\t{path}").as_bytes());
            info.push(0);
        }
        // index-only operations; git still insists on a work tree
        self.git.run(
            PlumbingCall::new(["update-index", "-z", "--index-info"])
                .work_tree(self.dir())
                .index_file(index)
                .stdin(&info),
        )?;
        self.output_str(PlumbingCall::new(["write-tree"]).index_file(index))
    }

    /// Commit the tracked-file tree and minimal metadata to ordinary history.
    #[cfg(test)]
    pub(crate) fn write_checkpoint(
        &self,
        snapshot_tree: Option<&str>,
        checkpoint: &Checkpoint,
    ) -> Result<String> {
        let commit = self.write_checkpoint_commit(snapshot_tree, checkpoint)?;
        self.advance_head(&commit)?;
        Ok(commit)
    }

    /// The trailer that records which matcher version captured a commit,
    /// on a line of its own after the message.
    pub(crate) fn matcher_trailer(matcher: u32) -> String {
        format!("\n{}{matcher}", Self::MATCHER_TRAILER)
    }

    /// Create an ordinary child commit. The caller advances the branch with
    /// an expected-head check; recovery blobs never enter this tree.
    pub(crate) fn write_checkpoint_commit(
        &self,
        snapshot_tree: Option<&str>,
        checkpoint: &Checkpoint,
    ) -> Result<String> {
        let tree = match snapshot_tree {
            Some(tree) => tree.to_owned(),
            None => match self.ref_oid(Self::HISTORY_REF)? {
                Some(head) => self.output_tree_of(&head)?,
                None => self.empty_object("tree")?,
            },
        };
        let record = checkpoint.for_commit();
        let mut message = format!(
            "{}\n\n{}{}",
            checkpoint.description,
            Self::RECORD_TRAILER,
            serde_json::to_string(&record)?
        );
        // A separate trailer preserves compatibility with older clients,
        // whose Mise-History JSON record rejects unknown fields.
        if let Some(matcher) = checkpoint.tree.coverage.matcher {
            message.push_str(&Self::matcher_trailer(matcher));
        }
        let parent = self.ref_oid(Self::HISTORY_REF)?;
        self.commit_tree(&tree, parent.as_deref().into_iter().collect(), &message)
    }

    /// Like [`Self::write_checkpoint_commit`], replacing the head commit
    /// `folded` instead of following it: the new commit takes its parents
    /// and its author date, so it still says when the change began.
    pub(crate) fn write_folded_checkpoint_commit(
        &self,
        snapshot_tree: &str,
        checkpoint: &Checkpoint,
        folded: &str,
    ) -> Result<String> {
        let record = checkpoint.for_commit();
        let mut message = format!(
            "{}\n\n{}{}",
            checkpoint.description,
            Self::RECORD_TRAILER,
            serde_json::to_string(&record)?
        );
        if let Some(matcher) = checkpoint.tree.coverage.matcher {
            message.push_str(&format!("\n{}{matcher}", Self::MATCHER_TRAILER));
        }
        let parents = self.parents_of(folded)?;
        let author_date = self.author_date(folded)?;
        self.commit_tree_dated(
            snapshot_tree,
            parents.iter().map(String::as_str).collect(),
            &message,
            Some(&author_date),
        )
    }

    /// A commit's author date in Git's raw form (`<seconds> <offset>`).
    pub(crate) fn author_date(&self, commit: &str) -> Result<String> {
        self.output_str(PlumbingCall::new([
            "show",
            "-s",
            "--format=%ad",
            "--date=raw",
            commit,
        ]))
        .map(|date| date.trim().to_string())
    }

    #[cfg(test)]
    fn advance_head(&self, commit: &str) -> Result<()> {
        // The commit's parent is the head observed when it was prepared.
        // A concurrent writer must never have its commit overwritten.
        let parents = self.output_str(PlumbingCall::new(["show", "-s", "--format=%P", commit]))?;
        let expected = parents.split_whitespace().next();
        self.update_history_head(commit, expected)
    }

    pub(crate) fn update_history_head(&self, commit: &str, expected: Option<&str>) -> Result<()> {
        self.update_ref(Self::HISTORY_REF, commit, expected)?;
        self.git.run(PlumbingCall::new([
            "symbolic-ref",
            "HEAD",
            Self::HISTORY_REF,
        ]))
    }

    /// Removes the history branch only when it still points at `expected`.
    pub(crate) fn delete_history_head(&self, expected: &str) -> Result<()> {
        self.git.run(PlumbingCall::new([
            "update-ref",
            "-d",
            Self::HISTORY_REF,
            expected,
        ]))
    }

    /// Ordinary ancestry is the source of truth, not per-checkpoint refs.
    #[cfg(test)]
    pub(crate) fn checkpoint_refs(&self) -> Result<Vec<(String, String)>> {
        Ok(self
            .history_messages()?
            .into_iter()
            .map(|(commit, _)| (commit.clone(), commit))
            .collect())
    }

    /// Every commit and message in ordinary ancestry, newest first.
    ///
    /// Reading messages through gix avoids starting a Git process for every
    /// checkpoint merely to distinguish annotations from file history. Open
    /// the repository for each walk so objects and refs written by Git are
    /// always visible.
    pub(crate) fn history_messages(&self) -> Result<Vec<(String, String)>> {
        let repo = self.gix()?;
        let Some(mut head) = repo.try_find_reference(Self::HISTORY_REF)? else {
            return Ok(vec![]);
        };
        let head = head.peel_to_id()?.detach();
        let commits = gix::traverse::commit::topo::Builder::new(&repo)
            .with_tips([head])
            .sorting(gix::traverse::commit::topo::Sorting::TopoOrder)
            .build()?;
        let mut messages = vec![];
        for commit in commits {
            let commit = commit?;
            let object = repo.find_commit(commit.id)?;
            let message = object.message_raw()?;
            let message = String::from_utf8_lossy(message.as_ref()).trim().to_string();
            messages.push((commit.id.to_string(), message));
        }
        Ok(messages)
    }

    /// This repository through gix, for reads that would otherwise start a
    /// Git process per commit. Open it for each walk so objects and refs
    /// written by Git are always visible.
    pub(crate) fn gix(&self) -> Result<gix::Repository> {
        gix::open_opts(self.dir(), gix::open::Options::isolated())
            .wrap_err_with(|| format!("opening {} with gix", display_path(self.dir())))
    }

    /// Visits every file at or under one of `paths` in each of `commits`, in
    /// order, skipping repeated subtrees at the same path. An unchanged
    /// parent tree also covers every requested sibling in that group.
    pub(crate) fn visit_paths_in<'a>(
        &self,
        commits: impl IntoIterator<Item = &'a String>,
        paths: &BTreeSet<String>,
        mut visit: impl FnMut(&str, TreeEntry) -> Result<()>,
    ) -> Result<()> {
        let repo = self.gix()?;
        // Sibling encrypted files often live in a directory unchanged
        // across thousands of commits. Remember one tree per group, only
        // within this audit (a later audit may protect different paths).
        let paths: Vec<_> = paths.iter().collect();
        let mut groups: Vec<_> = paths
            .chunk_by(|a, b| Path::new(a).parent() == Path::new(b).parent())
            .map(|group| (group, None))
            .collect();
        let mut subtrees = BTreeSet::new();
        for commit in commits {
            let tree = repo
                .find_commit(gix::ObjectId::from_hex(commit.as_bytes())?)?
                .tree()?;
            for (group, last) in &mut groups {
                if group.len() > 1
                    && let Some(parent) = Path::new(group[0])
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                    && let Some(entry) = tree.lookup_entry_by_path(parent)?
                    && entry.mode().is_tree()
                {
                    let oid = entry.object_id();
                    if *last == Some(oid) {
                        continue;
                    }
                    *last = Some(oid);
                }
                for &path in *group {
                    let Some(entry) = tree.lookup_entry_by_path(path)? else {
                        continue;
                    };
                    let mode = entry.mode();
                    if mode.is_tree() {
                        if !subtrees.insert((path.clone(), entry.object_id())) {
                            continue;
                        }
                        let subtree = entry.object()?.into_tree();
                        for mut nested in Self::gix_tree_entries(&repo, &subtree)? {
                            nested.path = format!("{path}/{}", nested.path);
                            visit(commit, nested)?;
                        }
                    } else {
                        let mut bytes = [0; 6];
                        let size = mode
                            .is_blob_or_symlink()
                            .then(|| repo.find_header(entry.object_id()).map(|h| h.size()))
                            .transpose()?;
                        visit(
                            commit,
                            TreeEntry {
                                mode: std::str::from_utf8(mode.as_bytes(&mut bytes))?.to_string(),
                                oid: entry.object_id().to_string(),
                                size,
                                path: path.clone(),
                            },
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn read_meta(&self, commit: &str) -> Result<Checkpoint> {
        Self::read_meta_in(&self.gix()?, commit, &mut None)
    }

    /// The portable streams `commit`'s own record names as omitted or
    /// incomplete, exactly as written. [`Self::read_meta`] turns them into
    /// display paths, which drops the variant a stream belongs to.
    pub(crate) fn uncaptured_streams(&self, commit: &str) -> Result<Vec<String>> {
        let repo = self.gix()?;
        let id = gix::ObjectId::from_hex(commit.as_bytes())?;
        let commit_object = repo.find_commit(id)?;
        let message = commit_object.message_raw()?;
        let message = String::from_utf8_lossy(message.as_ref());
        let Some(trailer) = message
            .trim()
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix(Self::RECORD_TRAILER))
        else {
            return Ok(vec![]);
        };
        let record: super::store::CommitRecord = serde_json::from_str(trailer)
            .wrap_err_with(|| format!("reading history metadata for {commit}"))?;
        Ok(record
            .omitted
            .into_iter()
            .chain(record.incomplete)
            .collect())
    }

    /// [`Self::read_meta`] through an open repository, so a walk over many
    /// commits opens it once rather than once per commit.
    pub(crate) fn read_meta_in(
        repo: &gix::Repository,
        commit: &str,
        cache: &mut Option<SavedManifest>,
    ) -> Result<Checkpoint> {
        #[cfg(test)]
        READ_META_CALLS.with(|count| count.set(count.get() + 1));
        let id = gix::ObjectId::from_hex(commit.as_bytes())?;
        let commit_object = repo.find_commit(id)?;
        let tree = commit_object.tree()?;
        let manifest = SavedManifest::read(&tree, cache)?;
        let message = commit_object.message_raw()?;
        let message = String::from_utf8_lossy(message.as_ref()).trim().to_string();
        let own_record = message
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix(Self::RECORD_TRAILER));
        let mut record = Checkpoint {
            schema_version: super::store::SCHEMA_VERSION,
            uuid: commit.into(),
            machine: super::store::Machine {
                id: "git".into(),
                name: "git".into(),
            },
            created_at: String::new(),
            mise_version: String::new(),
            trigger: super::store::Trigger::Edit,
            description: String::new(),
            description_source: super::store::DescriptionSource::User,
            summary: String::new(),
            task: None,
            labels: vec![],
            tree: super::store::TreeInfo {
                snapshot: None,
                available: true,
                reason: None,
                roots: vec![],
                coverage: Default::default(),
                modes: Default::default(),
            },
            changes: Default::default(),
            operation: None,
        };
        record.tree.coverage.matcher = message
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix(Self::MATCHER_TRAILER))
            .map(str::parse)
            .transpose()
            .wrap_err_with(|| format!("reading history matcher version for {commit}"))?;
        record.created_at = commit_object
            .time()?
            .format(gix::date::time::format::ISO8601_STRICT)?;
        record.description = message
            .lines()
            .next()
            .unwrap_or("edited tracked files")
            .into();
        record.summary = record.description.clone();
        if let Some(trailer) = own_record {
            let metadata: super::store::CommitRecord = serde_json::from_str(trailer)
                .wrap_err_with(|| format!("reading history metadata for {commit}"))?;
            record.trigger = metadata.trigger;
            record.description_source = metadata.description_source;
            record.task = metadata.task;
            record.labels = metadata.labels;
            let missing = |path: String| super::store::PathReason {
                path: super::tracked::tree_path_to_display(&path),
                reason: "not captured in this commit".into(),
            };
            record.tree.coverage.omitted = metadata.omitted.into_iter().map(missing).collect();
            record.tree.coverage.incomplete =
                metadata.incomplete.into_iter().map(missing).collect();
            record.operation = metadata.operation.map(|op| op.localize()).transpose()?;
        }
        record.tree.snapshot = Some(tree.id().to_string());
        record.changes = Default::default();
        let parent = commit_object.parent_ids().next().map(|id| id.detach());
        record.changes.since = parent.map(|id| id.to_string());
        let parent_tree = parent
            .map(|parent| repo.find_commit(parent))
            .transpose()?
            .map(|commit| commit.tree())
            .transpose()?;
        for change in Self::gix_changes(repo, parent_tree.as_ref(), &tree)? {
            if change.path.starts_with(".mise-history/") {
                continue;
            }
            let path = super::tracked::tree_path_to_display(&change.path);
            match change.status {
                'A' => record.changes.added.push(path),
                'D' => record.changes.removed.push(path),
                _ => record.changes.modified.push(path),
            }
        }
        // The commit tree is authoritative even if a normal Git operation
        // reused a message containing metadata from an older commit.
        record.tree.snapshot = Some(tree.id().to_string());
        record.tree.available = true;
        if let Some(manifest) = manifest {
            let previous = parent_tree
                .as_ref()
                .map(|tree| tree.lookup_entry_by_path(super::manifest::PATH))
                .transpose()?
                .flatten();
            if !previous
                .as_ref()
                .is_some_and(|entry| manifest.matches(entry))
            {
                let previous = previous
                    .map(|entry| super::manifest::Manifest::read_gix_entry(&entry, true))
                    .transpose()?
                    .unwrap_or_default();
                for path in manifest
                    .permissions
                    .keys()
                    .chain(previous.permissions.keys())
                    .collect::<BTreeSet<_>>()
                {
                    if manifest.permissions.get(path) != previous.permissions.get(path) {
                        let path = super::tracked::tree_path_to_display(path);
                        if !record.changes.touches(&path) {
                            record.changes.modified.push(path);
                        }
                    }
                }
            }
            record.tree.modes = manifest.modes.clone();
            let mut coverage = manifest.coverage.clone();
            // The writer's matcher determines known absences; rebuilding
            // metadata must not reinterpret an old snapshot as current.
            coverage.matcher = record.tree.coverage.matcher;
            for entry in &mut coverage.entries {
                entry.state = record
                    .tree
                    .coverage
                    .entries
                    .iter()
                    .find(|prior| prior.path == entry.path && prior.variant == entry.variant)
                    .map_or_else(|| "saved".into(), |prior| prior.state.clone());
            }
            coverage.omitted.append(&mut record.tree.coverage.omitted);
            coverage
                .incomplete
                .append(&mut record.tree.coverage.incomplete);
            // the nested list is the only record of a skipped repository —
            // nothing is written to the tree for it — so it has to be
            // carried forward like the other two
            coverage.nested.append(&mut record.tree.coverage.nested);
            let files = Self::gix_tree_entries(repo, &tree)?;
            // **Another machine's checkpoint did not save this machine's
            // version of a per-machine file.** Its tree has no stream for
            // this machine, which must not read as a saved absence: a
            // rollback to it would delete the file here. Only this machine
            // writes its stream, so a stream its parent held and this
            // commit does not is this machine's own saved deletion, which
            // stays an absence.
            let layout = super::sync::layout::Roots::current();
            let parent_trees = commit_object
                .parent_ids()
                .map(|id| repo.find_commit(id.detach())?.tree().map_err(Into::into))
                .collect::<Result<Vec<_>>>()?;
            for entry in &coverage.entries {
                let Some(variant) = entry
                    .variant
                    .as_deref()
                    .filter(|variant| variant.starts_with(super::select::MACHINE_STREAM_PREFIX))
                else {
                    continue;
                };
                let local = super::tracked::normalize_target(Path::new(&entry.path));
                let Some(stream) = layout.branch_path(&local, Some(variant)) else {
                    continue;
                };
                let held = files.iter().any(|file| {
                    file.path == stream
                        || file
                            .path
                            .strip_prefix(&stream)
                            .is_some_and(|rest| rest.starts_with('/'))
                });
                let deleted_here = parent_trees.iter().try_fold(false, |found, parent| {
                    Ok::<_, jdx_err::Report>(
                        found || parent.lookup_entry_by_path(&stream)?.is_some(),
                    )
                })?;
                if !held && !deleted_here {
                    coverage.omitted.push(super::store::PathReason {
                        path: entry.path.clone(),
                        reason: "this checkpoint holds no version from this machine".into(),
                    });
                }
            }
            record.tree.coverage = coverage;
            let mut roots: BTreeMap<String, RootRecord> = BTreeMap::new();
            for file in files {
                let located = layout.locate(&file.path);
                let Some(path) = located.path() else {
                    continue;
                };
                // a gitlink is derivable from the tree, so the record needs
                // no trailer field an older client would refuse to parse
                if file.mode == "160000" {
                    record.tree.coverage.nested.push(super::store::PathReason {
                        path: mise_util::file::display_path(path),
                        reason: super::tracked::NESTED_REPOSITORY_REASON.into(),
                    });
                }
                let label = file.path.split('/').next().unwrap_or_default().to_string();
                let root = roots.entry(label.clone()).or_insert_with(|| RootRecord {
                    label,
                    ..Default::default()
                });
                root.files += 1;
                root.bytes += file.size.unwrap_or_default();
            }
            record.tree.roots = roots.into_values().collect();
        }
        for root in &mut record.tree.roots {
            root.path = match root.label.split('@').next().unwrap_or_default() {
                "home" => mise_util::dirs::TILDE_HOME.to_path_buf(),
                "config" => super::tracked::global_config_dir(),
                "fs" => PathBuf::from(std::path::MAIN_SEPARATOR.to_string()),
                other => bail!("unknown history path root: {other}"),
            };
        }
        Ok(record)
    }

    fn gix_tree_entries(repo: &gix::Repository, tree: &gix::Tree<'_>) -> Result<Vec<TreeEntry>> {
        let mut entries = tree
            .traverse()
            .breadthfirst
            .files()?
            .into_iter()
            .filter(|entry| entry.mode.is_no_tree())
            .map(|entry| {
                let path = std::str::from_utf8(entry.filepath.as_ref())
                    .wrap_err("history cannot represent a non-UTF-8 filename; refusing to change its bytes")?
                    .to_string();
                let mut mode = [0; 6];
                let mode = std::str::from_utf8(entry.mode.as_bytes(&mut mode))?.to_string();
                let size = entry
                    .mode
                    .is_blob_or_symlink()
                    .then(|| repo.find_header(entry.oid).map(|header| header.size()))
                    .transpose()?;
                Ok(TreeEntry {
                    mode,
                    oid: entry.oid.to_string(),
                    size,
                    path,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(entries)
    }

    fn gix_changes(
        repo: &gix::Repository,
        from: Option<&gix::Tree<'_>>,
        to: &gix::Tree<'_>,
    ) -> Result<Vec<Change>> {
        let from = if let Some(tree) = from {
            Self::gix_tree_entries(repo, tree)?
        } else {
            vec![]
        }
        .into_iter()
        .map(|entry| (entry.path, (entry.mode, entry.oid)))
        .collect::<BTreeMap<_, _>>();
        let to = Self::gix_tree_entries(repo, to)?
            .into_iter()
            .map(|entry| (entry.path, (entry.mode, entry.oid)))
            .collect::<BTreeMap<_, _>>();
        let mut changes = vec![];
        for path in from.keys().chain(to.keys()).collect::<BTreeSet<_>>() {
            let status = match (from.get(path), to.get(path)) {
                (None, Some(_)) => 'A',
                (Some(_), None) => 'D',
                (Some(left), Some(right)) if left != right => 'M',
                _ => continue,
            };
            changes.push(Change {
                status,
                path: path.clone(),
            });
        }
        Ok(changes)
    }

    /// Recursive listing of a tree (or a path inside it).
    pub fn ls_tree(&self, spec: &str) -> Result<Vec<TreeEntry>> {
        if let Some(id) = Self::object_id(spec) {
            let repo = self.gix()?;
            let tree = repo
                .find_object(id)
                .wrap_err_with(|| format!("reading {spec}"))?
                .peel_to_tree()?;
            // sorted by full path, which is the order `ls-tree -r` walks in
            return Self::gix_tree_entries(&repo, &tree);
        }
        let out = self
            .git
            .output(PlumbingCall::new(["ls-tree", "-r", "-l", "-z", spec]))?;
        let mut entries = vec![];
        for record in out.split(|byte| *byte == 0) {
            if record.is_empty() {
                continue;
            }
            let record = std::str::from_utf8(record).wrap_err(
                "history cannot represent a non-UTF-8 filename; refusing to change its bytes",
            )?;
            let Some((meta, path)) = record.split_once('\t') else {
                continue;
            };
            let mut fields = meta.split_whitespace();
            let (Some(mode), Some(_kind), Some(oid), Some(size)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            entries.push(TreeEntry {
                mode: mode.to_string(),
                oid: oid.to_string(),
                size: size.parse().ok(),
                path: path.to_string(),
            });
        }
        Ok(entries)
    }

    /// The type of the object at `spec`, or `None` when nothing is there.
    pub(crate) fn object_type(&self, spec: &str) -> Result<Option<String>> {
        let output = self
            .git
            .output_unchecked(PlumbingCall::new(["cat-file", "-t", spec]))?;
        if output.status.success() {
            Ok(Some(
                String::from_utf8_lossy(&output.stdout).trim().to_string(),
            ))
        } else {
            Ok(None)
        }
    }

    /// An empty object of `kind` (`tree` or `blob`), written so it can stand
    /// in for a side of a diff where a path does not exist.
    pub fn empty_object(&self, kind: &str) -> Result<String> {
        match kind {
            "tree" => self.mktree(""),
            _ => self.hash_blob(b""),
        }
    }

    pub fn cat_object(&self, oid: &str) -> Result<Vec<u8>> {
        if let Some(bytes) = self.transient_blob(oid) {
            return Ok(bytes);
        }
        if let Some(id) = Self::object_id(oid) {
            return self.gix_blob(id, u64::MAX);
        }
        self.git
            .output(PlumbingCall::new(["cat-file", "blob", oid]))
            .wrap_err_with(|| format!("reading {oid}"))
    }

    /// A full object id, which gix reads without starting Git. Anything
    /// else is a revision only Git resolves here.
    fn object_id(spec: &str) -> Option<gix::ObjectId> {
        spec.bytes()
            .all(|byte| byte.is_ascii_hexdigit())
            .then(|| gix::ObjectId::from_hex(spec.as_bytes()).ok())
            .flatten()
    }

    /// The blob `id`, refusing anything over `limit` bytes before reading
    /// it, as `cat-file blob` refuses an object that is not a blob.
    fn gix_blob(&self, id: gix::ObjectId, limit: u64) -> Result<Vec<u8>> {
        let repo = self.gix()?;
        let header = repo
            .find_header(id)
            .wrap_err_with(|| format!("reading {id}"))?;
        if header.kind() != gix::object::Kind::Blob {
            bail!("reading {id}: a {} is not a blob", header.kind());
        }
        if header.size() > limit {
            bail!("object exceeds the encrypted content size limit");
        }
        Ok(repo
            .find_object(id)
            .wrap_err_with(|| format!("reading {id}"))?
            .detach()
            .data)
    }

    pub(crate) fn blob_starts_with(&self, oid: &str, prefix: &[u8]) -> Result<bool> {
        if let Some(bytes) = self.transient_blob(oid) {
            return Ok(bytes.starts_with(prefix));
        }
        if let Some(id) = Self::object_id(oid) {
            // gix reads a full object id without starting Git; a blob
            // shorter than the prefix cannot match, so it is never read
            let repo = self.gix()?;
            let header = repo
                .find_header(id)
                .wrap_err_with(|| format!("reading {id}"))?;
            if header.kind() != gix::object::Kind::Blob {
                bail!("reading {id}: a {} is not a blob", header.kind());
            }
            if header.size() < prefix.len() as u64 {
                return Ok(false);
            }
            let object = repo
                .find_object(id)
                .wrap_err_with(|| format!("reading {id}"))?;
            return Ok(object.data.starts_with(prefix));
        }
        self.git.blob_starts_with(oid, prefix)
    }

    pub(crate) fn cat_object_bounded(&self, oid: &str, limit: u64) -> Result<Vec<u8>> {
        if let Some(bytes) = self.transient_blob(oid) {
            if bytes.len() as u64 > limit {
                bail!("object exceeds the encrypted content size limit");
            }
            return Ok(bytes);
        }
        if let Some(id) = Self::object_id(oid) {
            return self.gix_blob(id, limit);
        }
        let size: u64 = self
            .output_str(PlumbingCall::new(["cat-file", "-s", oid]))?
            .trim()
            .parse()?;
        if size > limit {
            jdx_err::bail!("object exceeds the encrypted content size limit");
        }
        self.cat_object(oid)
    }

    /// Writes `bytes` as a blob, as `hash-object -w --stdin` does (no
    /// filters), without starting Git once per file of a snapshot.
    pub(crate) fn hash_blob(&self, bytes: &[u8]) -> Result<String> {
        Ok(self
            .gix()?
            .write_blob(bytes)
            .wrap_err("writing a blob")?
            .to_string())
    }

    /// Compute the normal Git identity without writing an object. Read APIs
    /// can resolve it in memory until this repository handle is dropped.
    pub(crate) fn transient_blob_id(&self, bytes: &[u8]) -> Result<String> {
        let oid =
            gix::objs::compute_hash(self.gix()?.object_hash(), gix::object::Kind::Blob, bytes)?
                .to_string();
        self.transient
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .blobs
            .insert(oid.clone(), bytes.to_vec());
        Ok(oid)
    }

    fn transient_blob(&self, oid: &str) -> Option<Vec<u8>> {
        self.transient
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .blobs
            .get(oid)
            .cloned()
    }

    pub(crate) fn decrypted_object(&self, ciphertext: &str) -> Option<(String, String)> {
        self.transient
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .decrypted
            .get(ciphertext)
            .cloned()
    }

    pub(crate) fn remember_decrypted(&self, ciphertext: &str, object: (String, String)) {
        self.transient
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .decrypted
            .insert(ciphertext.into(), object);
    }

    /// Compares two trees, from `a` to `b`. With `paths`, a path that exists
    /// on only one side is compared against an empty tree or blob so an
    /// added or removed path shows up as its whole contents.
    pub fn diff(&self, a: &str, b: &str, opts: &DiffOpts) -> Result<DiffResult> {
        if !super::sync::files::encrypted_paths(self, Some(a))?.is_empty()
            || !super::sync::files::encrypted_paths(self, Some(b))?.is_empty()
        {
            return self.decrypted_diff(a, b, opts);
        }
        let (from, to) = match &opts.paths {
            Some((from_path, to_path)) => {
                let from = format!("{a}:{from_path}");
                let to = format!("{b}:{to_path}");
                match (self.object_type(&from)?, self.object_type(&to)?) {
                    (Some(_), Some(_)) => (from, to),
                    (Some(kind), None) => (from, self.empty_object(&kind)?),
                    (None, Some(kind)) => (self.empty_object(&kind)?, to),
                    (None, None) => {
                        let path = if from_path == to_path {
                            from_path.clone()
                        } else {
                            format!("{from_path} / {to_path}")
                        };
                        bail!("{path} is not in either snapshot");
                    }
                }
            }
            None => (a.to_string(), b.to_string()),
        };
        let call = PlumbingCall::new([
            "diff",
            "--no-ext-diff",
            "--exit-code",
            if opts.patch { "--patch" } else { "--stat" },
            if opts.color {
                "--color=always"
            } else {
                "--color=never"
            },
            &from,
            &to,
        ]);
        if opts.stream {
            let status = self.git.status_inherited(call)?;
            return match status.code() {
                Some(0) => Ok(DiffResult {
                    output: vec![],
                    changed: false,
                }),
                Some(1) => Ok(DiffResult {
                    output: vec![],
                    changed: true,
                }),
                _ => bail!("git diff failed ({status})"),
            };
        }
        let output = self.git.output_unchecked(call)?;
        match output.status.code() {
            Some(0) => Ok(DiffResult {
                output: output.stdout,
                changed: false,
            }),
            Some(1) => Ok(DiffResult {
                output: output.stdout,
                changed: true,
            }),
            _ => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                bail!("git diff failed ({}): {}", output.status, stderr.trim())
            }
        }
    }

    /// Decrypt only for this requested comparison. Git's no-index diff sees
    /// private temporary files, never plaintext objects in the repository.
    fn decrypted_diff(&self, a: &str, b: &str, opts: &DiffOpts) -> Result<DiffResult> {
        use std::io::Write;
        let mut paths = BTreeSet::new();
        for (tree, prefix) in [
            (a, opts.paths.as_ref().map(|p| p.0.as_str())),
            (b, opts.paths.as_ref().map(|p| p.1.as_str())),
        ] {
            for entry in self.ls_tree(tree)? {
                if entry.path.starts_with(".mise-history/") {
                    continue;
                }
                if let Some(prefix) = prefix {
                    if entry.path == prefix {
                        paths.insert(String::new());
                    } else if let Some(relative) = entry.path.strip_prefix(&format!("{prefix}/")) {
                        paths.insert(relative.to_string());
                    }
                } else {
                    paths.insert(entry.path);
                }
            }
        }
        if paths.is_empty() && opts.paths.is_some() {
            bail!("path is not in either snapshot");
        }
        let mut output = vec![];
        let mut changed = false;
        for relative in paths {
            let path = |prefix: &str| {
                if relative.is_empty() {
                    prefix.to_string()
                } else {
                    format!("{prefix}/{relative}")
                }
            };
            let (left_path, right_path) = opts.paths.as_ref().map_or_else(
                || (relative.clone(), relative.clone()),
                |(left, right)| (path(left), path(right)),
            );
            let side = |tree: &str, path: &str, name: Option<&String>| {
                self.restored_object_at(tree, path)
                    .wrap_err_with(|| match name {
                        Some(name) => format!("comparing needs the version in {name}"),
                        None => format!("comparing needs both versions of {path}"),
                    })
            };
            let left = side(a, &left_path, opts.sides.as_ref().map(|s| &s.0))?;
            let right = side(b, &right_path, opts.sides.as_ref().map(|s| &s.1))?;
            if left == right {
                continue;
            }
            changed = true;
            if !opts.patch {
                output.extend_from_slice(format!("{right_path} | changed\n").as_bytes());
                continue;
            }
            let mut left_file = tempfile::NamedTempFile::new()?;
            let mut right_file = tempfile::NamedTempFile::new()?;
            if let Some((mode, oid)) = &left
                && mode != "160000"
            {
                left_file.write_all(&self.cat_object(oid)?)?;
            }
            if let Some((mode, oid)) = &right
                && mode != "160000"
            {
                right_file.write_all(&self.cat_object(oid)?)?;
            }
            let left_name = left_file.path().to_string_lossy().to_string();
            let right_name = right_file.path().to_string_lossy().to_string();
            let diff = self.git.output_unchecked(PlumbingCall::new([
                "diff",
                "--no-index",
                "--no-ext-diff",
                "--no-textconv",
                "--patch",
                "--color=never",
                "--",
                &left_name,
                &right_name,
            ]))?;
            if !matches!(diff.status.code(), Some(0 | 1)) {
                bail!("git diff failed: {}", String::from_utf8_lossy(&diff.stderr));
            }
            let text = String::from_utf8_lossy(&diff.stdout)
                .replace(left_name.trim_start_matches('/'), &left_path)
                .replace(right_name.trim_start_matches('/'), &right_path);
            output.extend_from_slice(text.as_bytes());
            if left.as_ref().map(|v| &v.0) != right.as_ref().map(|v| &v.0) {
                output.extend_from_slice(
                    format!(
                        "{right_path}: mode {} -> {}\n",
                        left.as_ref().map_or("absent", |v| v.0.as_str()),
                        right.as_ref().map_or("absent", |v| v.0.as_str())
                    )
                    .as_bytes(),
                );
            }
        }
        Ok(DiffResult { output, changed })
    }

    /// The paths that differ between two snapshot trees (`None` = the empty
    /// tree), without rename detection so a rename reads as remove + add.
    pub(crate) fn changes(&self, from: Option<&str>, to: &str) -> Result<Vec<Change>> {
        let empty;
        let from = match from {
            Some(tree) => tree,
            None => {
                empty = self.empty_object("tree")?;
                &empty
            }
        };
        let out = self.git.output(PlumbingCall::new([
            "diff-tree",
            "-r",
            "-z",
            "--name-status",
            "--no-renames",
            from,
            to,
        ]))?;
        let mut fields = out.split(|byte| *byte == 0);
        let mut changes = vec![];
        while let Some(status) = fields.next() {
            if status.is_empty() {
                continue;
            }
            let Some(path) = fields.next() else {
                break;
            };
            let status = String::from_utf8_lossy(status);
            let Some(status) = status.chars().next() else {
                continue;
            };
            changes.push(Change {
                status,
                path: std::str::from_utf8(path).wrap_err("history cannot represent a non-UTF-8 filename; refusing to change its bytes")?.to_string(),
            });
        }
        Ok(changes)
    }

    /// The parents of a commit.
    pub(crate) fn parents_of(&self, commit: &str) -> Result<Vec<String>> {
        Ok(self
            .output_str(PlumbingCall::new(["rev-parse", &format!("{commit}^@")]))?
            .lines()
            .map(str::to_owned)
            .collect())
    }

    /// The tree of a commit.
    pub(crate) fn output_tree_of(&self, commit: &str) -> Result<String> {
        // `<commit>:` (an empty path) names the commit's root tree. The
        // `^{tree}` spelling would not survive MSYS2's git, whose runtime
        // brace-expands it to `^tree` before git sees it.
        self.output_str(PlumbingCall::new(["rev-parse", &format!("{commit}:")]))
    }

    /// The object at `path` inside `tree_ish`: its mode and oid.
    pub fn object_at(&self, tree_ish: &str, path: &str) -> Result<Option<(String, String)>> {
        if let Some(id) = Self::object_id(tree_ish) {
            let repo = self.gix()?;
            // a missing object holds nothing, as `ls-tree` reports it
            let Some(object) = repo.try_find_object(id)? else {
                return Ok(None);
            };
            // a blob holds no paths; any other failure to reach a tree is
            // the repository's, not an absence
            if object.kind == gix::object::Kind::Blob {
                return Ok(None);
            }
            let tree = object.peel_to_tree()?;
            // as `ls-tree` prints it: six octal digits, so a tree is 040000
            return Ok(tree.lookup_entry_by_path(path)?.map(|entry| {
                (
                    format!("{:06o}", entry.mode().value()),
                    entry.object_id().to_string(),
                )
            }));
        }
        let output = self
            .git
            .output_unchecked(PlumbingCall::new(["ls-tree", "-z", tree_ish, "--", path]))?;
        if !output.status.success() {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let Some(record) = text.split('\0').find(|record| !record.is_empty()) else {
            return Ok(None);
        };
        let Some((meta, _)) = record.split_once('\t') else {
            return Ok(None);
        };
        let mut fields = meta.split_whitespace();
        let (Some(mode), Some(_kind), Some(oid)) = (fields.next(), fields.next(), fields.next())
        else {
            return Ok(None);
        };
        Ok(Some((mode.to_string(), oid.to_string())))
    }

    /// [`Self::object_at`] for several paths, in as few git calls as the
    /// command-line limit allows; paths absent from `tree_ish` are left out,
    /// and a failed lookup is an error rather than an absent path.
    pub(crate) fn objects_at(
        &self,
        tree_ish: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, (String, String)>> {
        // keep each command line well under Windows' 32,767-character limit
        const MAX_ARGS_LEN: usize = 16 * 1024;
        let mut objects = BTreeMap::new();
        let mut batch: Vec<&str> = vec![];
        let mut batch_len = 0;
        for (i, path) in paths.iter().enumerate() {
            batch.push(path);
            batch_len += path.len() + 1;
            if batch_len < MAX_ARGS_LEN && i + 1 < paths.len() {
                continue;
            }
            // never call ls-tree with no paths, which lists the whole tree
            let mut args = vec!["ls-tree", "-z", tree_ish, "--"];
            args.append(&mut batch);
            batch_len = 0;
            let output = self.git.output(PlumbingCall::new(args))?;
            for record in output.split(|byte| *byte == 0) {
                let record = String::from_utf8_lossy(record);
                let Some((meta, path)) = record.split_once('\t') else {
                    continue;
                };
                let mut fields = meta.split_whitespace();
                let (Some(mode), Some(_kind), Some(oid)) =
                    (fields.next(), fields.next(), fields.next())
                else {
                    continue;
                };
                objects.insert(path.to_string(), (mode.to_string(), oid.to_string()));
            }
        }
        Ok(objects)
    }

    /// Read live-file contents for restoration. Decrypted objects exist only
    /// in this process; callers must never compose them into a Git tree.
    pub(crate) fn restored_object_at(
        &self,
        tree: &str,
        path: &str,
    ) -> Result<Option<(String, String)>> {
        let Some(object) = self.object_at(tree, path)? else {
            return Ok(None);
        };
        if matches!(object.0.as_str(), "040000" | "160000") {
            return Ok(Some(object));
        }
        let encrypted = super::manifest::Manifest::read(self, tree)?.is_some_and(|manifest| {
            manifest.encrypted_paths().iter().any(|prefix| {
                path == prefix
                    || path
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        });
        if encrypted {
            return super::sync::files::decrypt(
                self,
                path,
                &object,
                console::user_attended_stderr(),
            )
            .map(Some);
        }
        Ok(Some(object))
    }

    /// Builds a tree from `base` with `overlays` applied: each path is
    /// removed from the tree and, when an object is given, replaced by it.
    ///
    /// **Applied to a listing in memory, then written in one index update.**
    /// Asking Git to apply each overlay cost two processes apiece, and a
    /// snapshot overlays every tracked file, so `mise dot status` on a few
    /// hundred files spent seconds starting Git. The result is the tree
    /// [`Self::compose_by_git`] builds, failures included: a path added
    /// beneath a file is refused, as `update-index` refuses it, while a
    /// subtree replaces a file in its way, as `read-tree --prefix` does.
    pub(crate) fn compose(&self, base: &str, overlays: &[Overlay]) -> Result<String> {
        if overlays.is_empty() {
            return Ok(base.to_string());
        }
        let mut entries: BTreeMap<String, (String, String)> = self
            .ls_tree(base)?
            .into_iter()
            .map(|entry| (entry.path, (entry.mode, entry.oid)))
            .collect();
        for overlay in overlays {
            // what `ls-files -- :(literal)<path>` lists: the path and everything under it
            let dir = format!("{}/", overlay.path);
            entries.remove(&overlay.path);
            let under: Vec<String> = entries
                .range(dir.clone()..)
                .take_while(|(path, _)| path.starts_with(&dir))
                .map(|(path, _)| path.clone())
                .collect();
            for path in under {
                entries.remove(&path);
            }
            let ancestors: Vec<&str> = overlay
                .path
                .match_indices('/')
                .map(|(at, _)| &overlay.path[..at])
                .filter(|ancestor| entries.contains_key(*ancestor))
                .collect();
            match &overlay.object {
                None => {}
                Some((mode, oid)) if mode == "040000" => {
                    let subtree = self.ls_tree(oid)?;
                    if !subtree.is_empty() {
                        for ancestor in &ancestors {
                            entries.remove(*ancestor);
                        }
                    }
                    for entry in subtree {
                        entries.insert(format!("{dir}{}", entry.path), (entry.mode, entry.oid));
                    }
                }
                Some((mode, oid)) => {
                    if let Some(ancestor) = ancestors.first() {
                        bail!(
                            "'{}' appears as both a file and as a directory ({ancestor} is a file)",
                            overlay.path
                        );
                    }
                    entries.insert(overlay.path.clone(), (mode.clone(), oid.clone()));
                }
            }
        }
        if entries.is_empty() {
            return self.empty_object("tree");
        }
        let mut info: Vec<u8> = vec![];
        for (path, (mode, oid)) in &entries {
            info.extend_from_slice(format!("{mode} {oid}\t{path}").as_bytes());
            info.push(0);
        }
        let scratch = ScratchIndex::new(self.dir(), "compose");
        let index = scratch.path();
        // index-only operations; git still insists on a work tree
        self.git.run(
            PlumbingCall::new(["update-index", "-z", "--index-info"])
                .work_tree(self.dir())
                .index_file(index)
                .stdin(&info),
        )?;
        self.write_tree_retrying(index)
    }

    /// `git write-tree` over `index`, tried again when Windows refuses a loose
    /// object write.
    ///
    /// **Two writers of one object collide on Windows.** Composing trees at
    /// the same time writes the same blobs and subtrees, and Git cannot
    /// replace a loose object another process holds open, so it fails with
    /// `Permission denied`. The object is then written by the other process,
    /// and a second attempt finds it already there.
    fn write_tree_retrying(&self, index: &Path) -> Result<String> {
        retry_on_permission_denied(|| {
            self.output_str(PlumbingCall::new(["write-tree"]).index_file(index))
        })
    }

    /// [`Self::compose`] as Git applies it, one overlay at a time: the
    /// reference the in-memory version is held to.
    #[cfg(test)]
    pub(crate) fn compose_by_git(&self, base: &str, overlays: &[Overlay]) -> Result<String> {
        if overlays.is_empty() {
            return Ok(base.to_string());
        }
        let scratch = ScratchIndex::new(self.dir(), "compose");
        let index = scratch.path();
        self.git
            .run(PlumbingCall::new(["read-tree", base]).index_file(index))?;
        for overlay in overlays {
            let listed = self.git.output(
                PlumbingCall::new([
                    "ls-files",
                    "-z",
                    "--",
                    &format!(":(literal){}", overlay.path),
                ])
                .index_file(index),
            )?;
            let mut removals: Vec<u8> = vec![];
            for entry in listed.split(|byte| *byte == 0) {
                if entry.is_empty() {
                    continue;
                }
                removals.extend_from_slice(entry);
                removals.push(0);
            }
            // index-only operations; git still insists on a work tree
            if !removals.is_empty() {
                self.git.run(
                    PlumbingCall::new(["update-index", "--force-remove", "-z", "--stdin"])
                        .work_tree(self.dir())
                        .index_file(index)
                        .stdin(&removals),
                )?;
            }
            if let Some((mode, oid)) = &overlay.object {
                if mode == "040000" {
                    let prefix = format!("--prefix={}/", overlay.path);
                    self.git.run(
                        PlumbingCall::new(["read-tree", &prefix, oid])
                            .work_tree(self.dir())
                            .index_file(index),
                    )?;
                } else {
                    let info = format!("{mode},{oid},{}", overlay.path);
                    self.git.run(
                        PlumbingCall::new(["update-index", "--add", "--cacheinfo", &info])
                            .work_tree(self.dir())
                            .index_file(index),
                    )?;
                }
            }
        }
        self.output_str(PlumbingCall::new(["write-tree"]).index_file(index))
    }

    /// The commit a ref points at, if the ref exists.
    pub(crate) fn ref_oid(&self, name: &str) -> Result<Option<String>> {
        // **Every pull reads these refs dozens of times**, and a Git process
        // apiece made them most of the processes a short pull started. A
        // full ref name gix resolves itself; anything else is a revision
        // only Git resolves here.
        if name == "HEAD" || name.starts_with("refs/") {
            // `rev-parse --verify` prints what the ref names without reading
            // that object, so neither does this; a symbolic ref is followed
            // as deep as Git follows one
            let repo = self.gix()?;
            let mut name = name.to_string();
            for _ in 0..5 {
                let Some(reference) = repo.try_find_reference(name.as_str())? else {
                    return Ok(None);
                };
                match reference.target() {
                    gix::refs::TargetRef::Object(id) => return Ok(Some(id.to_string())),
                    gix::refs::TargetRef::Symbolic(target) => name = target.as_bstr().to_string(),
                }
            }
            bail!("{name}: too many levels of symbolic refs");
        }
        let output = self.git.output_unchecked(PlumbingCall::new([
            "rev-parse",
            "--verify",
            "--quiet",
            name,
        ]))?;
        if !output.status.success() {
            return Ok(None);
        }
        let oid = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok((!oid.is_empty()).then_some(oid))
    }

    /// Every ref under `prefix` as `(name, oid)`.
    pub(crate) fn list_refs(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let out = self.output_str(PlumbingCall::new([
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            prefix,
        ]))?;
        Ok(out
            .lines()
            .filter_map(|line| {
                let (name, oid) = line.split_once(' ')?;
                Some((name.to_string(), oid.to_string()))
            })
            .collect())
    }

    /// A commit of `tree` with the given parents.
    pub(crate) fn commit_tree(
        &self,
        tree: &str,
        parents: Vec<&str>,
        message: &str,
    ) -> Result<String> {
        self.commit_tree_dated(tree, parents, message, None)
    }

    /// [`Self::commit_tree`] with an author date (Git's raw form) other than
    /// now.
    fn commit_tree_dated(
        &self,
        tree: &str,
        parents: Vec<&str>,
        message: &str,
        author_date: Option<&str>,
    ) -> Result<String> {
        let mut args = vec!["commit-tree".to_string(), tree.to_string()];
        for parent in parents {
            args.push("-p".to_string());
            args.push(parent.to_string());
        }
        // The message goes on stdin: a large operation lists every affected
        // path, which overflows the kernel's per-argument limit as `-m`.
        let mut body = message.to_string();
        if !body.ends_with('\n') {
            body.push('\n');
        }
        let email = super::config::git_email()?;
        let name = super::config::git_name()?;
        let mut call = PlumbingCall::new(args)
            .stdin(body.as_bytes())
            .env("GIT_AUTHOR_NAME", name.as_str())
            .env("GIT_AUTHOR_EMAIL", email.as_str())
            .env("GIT_COMMITTER_NAME", name)
            .env("GIT_COMMITTER_EMAIL", email);
        if let Some(date) = author_date {
            call = call.env("GIT_AUTHOR_DATE", date);
        }
        self.output_str(call)
    }

    /// A commit carrying another commit's identity: its author and committer
    /// as `[name, email, "seconds offset"]`, and its message verbatim.
    pub(crate) fn commit_tree_as(
        &self,
        tree: &str,
        parents: Vec<&str>,
        message: &[u8],
        author: &[String; 3],
        committer: &[String; 3],
    ) -> Result<String> {
        let mut args = vec!["commit-tree".to_string(), tree.to_string()];
        for parent in parents {
            args.push("-p".to_string());
            args.push(parent.to_string());
        }
        self.output_str(
            PlumbingCall::new(args)
                .stdin(message)
                .env("GIT_AUTHOR_NAME", author[0].as_str())
                .env("GIT_AUTHOR_EMAIL", author[1].as_str())
                .env("GIT_AUTHOR_DATE", author[2].as_str())
                .env("GIT_COMMITTER_NAME", committer[0].as_str())
                .env("GIT_COMMITTER_EMAIL", committer[1].as_str())
                .env("GIT_COMMITTER_DATE", committer[2].as_str()),
        )
    }

    /// A tree from `mktree -z` records (`<mode> <type> <oid>\t<name>\0`).
    pub(crate) fn mktree_z(&self, listing: &[u8]) -> Result<String> {
        self.output_str(PlumbingCall::new(["mktree", "-z"]).stdin(listing))
    }

    /// Forgets the reflog, which keeps replaced commits reachable.
    pub(crate) fn expire_reflog(&self) -> Result<()> {
        self.git.run(PlumbingCall::new([
            "reflog",
            "expire",
            "--expire=now",
            "--expire-unreachable=now",
            "--all",
        ]))
    }

    /// Deletes every object no ref reaches.
    pub(crate) fn prune_now(&self) -> Result<()> {
        self.git
            .run(PlumbingCall::new(["repack", "-a", "-d", "-q"]))?;
        self.git.run(PlumbingCall::new(["prune", "--expire=now"]))
    }

    /// Moves `name` to `commit` only if it still points at `expected`
    /// (`None`: must not exist).
    pub(crate) fn update_ref(
        &self,
        name: &str,
        commit: &str,
        expected: Option<&str>,
    ) -> Result<()> {
        jdx_err::ensure!(
            matches!(commit.len(), 40 | 64),
            "unsupported Git object id: {commit}"
        );
        let zero = "0".repeat(commit.len());
        self.git.run(PlumbingCall::new([
            "update-ref",
            name,
            commit,
            expected.unwrap_or(&zero),
        ]))
    }

    /// Deletes a ref if it exists.
    pub(crate) fn delete_ref(&self, name: &str) -> Result<()> {
        if self.ref_oid(name)?.is_some() {
            self.git
                .run(PlumbingCall::new(["update-ref", "-d", name]))?;
        }
        Ok(())
    }

    /// Find all common ancestors without treating Git failures as absence.
    pub(crate) fn merge_bases(&self, local: &str, remote: &str) -> Result<Vec<String>> {
        let output =
            self.git
                .output_unchecked(PlumbingCall::new(["merge-base", "--all", local, remote]))?;
        if output.status.code() == Some(1) {
            return Ok(vec![]);
        }
        if !output.status.success() {
            bail!(
                "cannot determine dotfile Git ancestry: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let text = String::from_utf8(output.stdout)?;
        Ok(text.lines().map(str::to_owned).collect())
    }

    /// Merge complete ordinary trees using Git's recursive merge-base handling.
    /// Conflict trees are never adopted or written into live configuration.
    pub(crate) fn merge_tree(&self, local: &str, remote: &str) -> Result<(String, Vec<String>)> {
        let output = self.git.output_unchecked(PlumbingCall::new([
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            local,
            remote,
        ]))?;
        if !output.status.success() && output.status.code() != Some(1) {
            bail!(
                "cannot merge dotfile Git history: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let text = String::from_utf8(output.stdout)?;
        let mut fields = text.split('\0');
        let tree = fields
            .next()
            .filter(|tree| !tree.is_empty())
            .ok_or_else(|| jdx_err::err!("Git did not return a merged tree"))?
            .to_owned();
        let conflicts = fields
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect();
        self.merge_union_paths(local, remote, tree, conflicts)
    }

    /// Resolves the conflicts of `merge = "union"` files in a merged tree, the
    /// same way reconciliation merges them: Git's own result holds conflict
    /// markers, which would otherwise be adopted alongside other files.
    fn merge_union_paths(
        &self,
        local: &str,
        remote: &str,
        tree: String,
        conflicts: Vec<String>,
    ) -> Result<(String, Vec<String>)> {
        use super::manifest::Manifest;
        if conflicts.is_empty() {
            return Ok((tree, conflicts));
        }
        let bases = self.merge_bases(local, remote)?;
        let [base] = bases.as_slice() else {
            return Ok((tree, conflicts));
        };
        let (Some(before), Some(ours), Some(theirs)) = (
            Manifest::read(self, base)?,
            Manifest::read(self, local)?,
            Manifest::read(self, remote)?,
        ) else {
            return Ok((tree, conflicts));
        };
        // entries that disagree about their settings are reported by the
        // callers that merge the manifest itself
        let Ok(manifest) = Manifest::merge(&before, &ours, &theirs) else {
            return Ok((tree, conflicts));
        };
        let mut overlays = vec![];
        let mut unresolved = vec![];
        for path in conflicts {
            let versions = if manifest.union_merges(&path) {
                (
                    self.object_at(base, &path)?,
                    self.object_at(local, &path)?,
                    self.object_at(remote, &path)?,
                )
            } else {
                (None, None, None)
            };
            let (Some(b), Some(o), Some(t)) = versions else {
                unresolved.push(path);
                continue;
            };
            let regular = |mode: &str| matches!(mode, "100644" | "100755");
            if ![&b.0, &o.0, &t.0].into_iter().all(|mode| regular(mode)) {
                unresolved.push(path);
                continue;
            }
            let merged = self.merge3(
                &self.cat_object(&b.1)?,
                &self.cat_object(&o.1)?,
                &self.cat_object(&t.1)?,
                true,
            )?;
            let Some(merged) = merged else {
                unresolved.push(path);
                continue;
            };
            let mode = if o.0 == b.0 { t.0 } else { o.0 };
            overlays.push(Overlay {
                object: Some((mode, self.hash_blob(&merged)?)),
                path,
            });
        }
        if overlays.is_empty() {
            return Ok((tree, unresolved));
        }
        Ok((self.compose(&tree, &overlays)?, unresolved))
    }

    /// Every object, including blobs of earlier versions, reachable from `head`.
    pub(crate) fn reachable_objects(
        &self,
        head: &str,
    ) -> Result<std::collections::BTreeSet<String>> {
        let out = self.output_str(PlumbingCall::new(["rev-list", "--objects", head]))?;
        Ok(out
            .lines()
            .filter_map(|line| line.split(' ').next())
            .map(str::to_string)
            .collect())
    }

    /// Up to `limit` commits reachable from `head`, newest first.
    pub(crate) fn rev_list(&self, head: &str, limit: usize) -> Result<Vec<String>> {
        let count = format!("--max-count={limit}");
        let mut args = vec!["rev-list", "--topo-order"];
        if limit != usize::MAX {
            args.push(&count);
        }
        args.push(head);
        let out = self.output_str(PlumbingCall::new(args))?;
        Ok(out.lines().map(str::to_string).collect())
    }

    /// The paths under `stream` that some commit reachable from `head`
    /// deleted: files that were saved and no longer are, whether or not a
    /// later commit saved them again.
    pub(crate) fn deleted_paths_under(&self, head: &str, stream: &str) -> Result<BTreeSet<String>> {
        let literal = format!(":(literal){stream}");
        let out = self.output_str(PlumbingCall::new([
            "log",
            "-z",
            "--format=",
            "--name-only",
            "--diff-filter=D",
            "--no-renames",
            "--full-history",
            // a merge that drops a file deletes it against each parent
            "-m",
            head,
            "--",
            &literal,
        ]))?;
        Ok(out
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_string)
            .collect())
    }

    pub(crate) fn rev_list_after(&self, head: &str, verified: &str) -> Result<Vec<String>> {
        let exclude = format!("^{verified}");
        let out = self.output_str(PlumbingCall::new([
            "rev-list",
            "--topo-order",
            head,
            &exclude,
        ]))?;
        Ok(out.lines().map(str::to_string).collect())
    }

    /// Three-way merges blob contents; `None` when they conflict or are not
    /// text.
    pub(crate) fn merge3(
        &self,
        base: &[u8],
        ours: &[u8],
        theirs: &[u8],
        union: bool,
    ) -> Result<Option<Vec<u8>>> {
        for content in [base, ours, theirs] {
            if content.contains(&0) {
                return Ok(None);
            }
        }
        let dir = tempfile::tempdir()?;
        let (b, o, t) = (
            dir.path().join("base"),
            dir.path().join("ours"),
            dir.path().join("theirs"),
        );
        std::fs::write(&b, base)?;
        std::fs::write(&o, ours)?;
        std::fs::write(&t, theirs)?;
        let mut args = vec!["merge-file", "-p"];
        if union {
            args.push("--union");
        }
        let (o, b, t) = (
            o.to_string_lossy(),
            b.to_string_lossy(),
            t.to_string_lossy(),
        );
        args.extend(["-L", "local", "-L", "base", "-L", "remote", &o, &b, &t]);
        let output = self.git.output_unchecked(PlumbingCall::new(args))?;
        // exit status is the number of conflicts; negative on error
        match output.status.code() {
            Some(0) => Ok(Some(output.stdout)),
            Some(code) if code > 0 => Ok(None),
            _ => bail!(
                "git merge-file failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }
    }

    /// Copies every ref (and the objects behind them) into the repository at
    /// `destination`, as a `+refs/*:refs/*` fetch would. The refspec's globs
    /// would reach MSYS2's git expanded against the working directory, so this
    /// is a mirror push instead, run as plumbing: the user's push settings
    /// (`push.gpgSign`, `push.pushOption`) would fail a push to a local
    /// repository.
    pub(crate) fn mirror_into(&self, destination: &Path) -> Result<()> {
        // a mirror push of no refs fails, where the fetch did nothing
        if self.list_refs("refs/")?.is_empty() {
            return Ok(());
        }
        let url = url::Url::from_file_path(destination)
            .map_err(|_| jdx_err::err!("cannot address {}", display_path(destination)))?;
        self.git.run(PlumbingCall::new([
            // the user's configuration is not read, so `GIT_PROTOCOL_FROM_USER=0`
            // would otherwise refuse the file transport of this private copy
            "-c",
            "protocol.file.allow=always",
            "push",
            "--quiet",
            "--mirror",
            url.as_str(),
        ]))
    }

    /// Runs a network command with the user's git configuration.
    pub(crate) fn network<'a>(
        &self,
        args: impl IntoIterator<Item = &'a str>,
    ) -> Result<std::process::Output> {
        self.git.network_output(PlumbingCall::new(args))
    }

    pub(crate) const ANNOTATION_TRAILER: &'static str = "Mise-Annotation: ";

    /// An annotation is an empty ordinary child commit, so labels and
    /// descriptions travel with the same ancestry without rewriting it.
    pub(crate) fn write_annotation(
        &self,
        target: &str,
        annotation: &super::store::Annotation,
    ) -> Result<()> {
        let head = self
            .ref_oid(Self::HISTORY_REF)?
            .ok_or_else(|| jdx_err::err!("no history to annotate"))?;
        if !self
            .rev_list(&head, usize::MAX)?
            .iter()
            .any(|commit| commit == target)
        {
            bail!("the annotated commit is not in the current history");
        }
        let message = format!(
            "annotate dotfile history\n\n{}{}",
            Self::ANNOTATION_TRAILER,
            serde_json::to_string(&(target, annotation))?
        );
        let commit = self.commit_tree(&self.output_tree_of(&head)?, vec![&head], &message)?;
        self.update_history_head(&commit, Some(&head))
    }

    pub(crate) fn read_annotation(
        &self,
        commit: &str,
    ) -> Result<Option<(String, super::store::Annotation)>> {
        let message = self.output_str(PlumbingCall::new(["show", "-s", "--format=%B", commit]))?;
        Self::annotation_from_message(&message)
    }

    pub(crate) fn annotation_from_message(
        message: &str,
    ) -> Result<Option<(String, super::store::Annotation)>> {
        message
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix(Self::ANNOTATION_TRAILER))
            .map(|text| serde_json::from_str(text).map_err(Into::into))
            .transpose()
    }

    fn output_str(&self, call: PlumbingCall<'_>) -> Result<String> {
        self.git.output_str(call)
    }
}

#[cfg(unix)]
pub(crate) fn path_bytes(path: &Path) -> std::borrow::Cow<'_, [u8]> {
    use std::os::unix::ffi::OsStrExt;
    std::borrow::Cow::Borrowed(path.as_os_str().as_bytes())
}

#[cfg(not(unix))]
pub(crate) fn path_bytes(path: &Path) -> std::borrow::Cow<'_, [u8]> {
    std::borrow::Cow::Owned(path.to_string_lossy().replace('\\', "/").into_bytes())
}

pub(crate) fn unavailable_reason() -> String {
    if cfg!(target_os = "macos") && Path::new("/usr/bin/git").exists() {
        "Xcode Command Line Tools are not installed (run `xcode-select --install`)".into()
    } else {
        "git not found".into()
    }
}

/// Runs `run`, again after a short pause while it fails with `Permission
/// denied`, up to five attempts in all; any other error is returned at once.
fn retry_on_permission_denied<T>(mut run: impl FnMut() -> Result<T>) -> Result<T> {
    const ATTEMPTS: u32 = 5;
    let mut attempt = 1;
    loop {
        match run() {
            Err(err) if attempt < ATTEMPTS && format!("{err:#}").contains("Permission denied") => {
                std::thread::sleep(std::time::Duration::from_millis(25 * u64::from(attempt)));
                attempt += 1;
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sha256_history_can_be_written_and_read() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("repo.git");
        let output = std::process::Command::new(mise_util::git::plumbing_binary().unwrap())
            .args(["init", "--bare", "--quiet", "--object-format=sha256"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success());
        let repo = super::HistoryRepo {
            git: mise_util::git::GitPlumbing::new(path),
            transient: Default::default(),
        };
        let tree = repo.empty_object("tree").unwrap();
        let commit = repo.commit_tree(&tree, vec![], "sha256 history").unwrap();
        assert_eq!(commit.len(), 64);
        repo.update_history_head(&commit, None).unwrap();
        assert_eq!(
            repo.history_messages().unwrap(),
            vec![(commit.clone(), "sha256 history".into())]
        );
        let checkpoint = repo.read_meta(&commit).unwrap();
        assert_eq!(checkpoint.uuid, commit);
        assert_eq!(checkpoint.description, "sha256 history");
    }

    /// A message past the kernel's per-argument limit (128 KiB) still commits.
    #[test]
    fn commit_tree_accepts_a_message_larger_than_one_argument() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("repo.git");
        let output = std::process::Command::new(mise_util::git::plumbing_binary().unwrap())
            .args(["init", "--bare", "--quiet", "--object-format=sha1"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success());
        let repo = super::HistoryRepo {
            git: mise_util::git::GitPlumbing::new(path),
            transient: Default::default(),
        };
        let tree = repo.empty_object("tree").unwrap();
        let message = format!("apply\n\n{}", "x".repeat(200 * 1024));
        let commit = repo.commit_tree(&tree, vec![], &message).unwrap();
        assert_eq!(commit.len(), 40);
        let git = repo.gix().unwrap();
        let object = git
            .find_commit(gix::ObjectId::from_hex(commit.as_bytes()).unwrap())
            .unwrap();
        assert_eq!(
            object.message_raw().unwrap(),
            format!("{message}\n").as_bytes()
        );
    }

    /// Blobs written in-process get the ids `hash-object` gives them, in
    /// either object format, and Git reads back the same bytes.
    #[test]
    fn blob_ids_match_git_hash_object() {
        let Some(binary) = mise_util::git::plumbing_binary() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let contents: [&[u8]; 6] = [
            b"",
            b"line\n",
            b"crlf\r\nline\r\n",
            b"\0\xff\xfe binary \x00\n",
            b"../target/of/a/symlink",
            &vec![7; 8 * 1024 * 1024 + 1],
        ];
        for format in ["sha1", "sha256"] {
            let path = temp.path().join(format!("{format}.git"));
            let output = std::process::Command::new(binary)
                .args(["init", "--bare", "--quiet"])
                .arg(format!("--object-format={format}"))
                .arg(&path)
                .output()
                .unwrap();
            assert!(output.status.success());
            let repo = super::HistoryRepo {
                git: mise_util::git::GitPlumbing::new(path),
                transient: Default::default(),
            };
            for bytes in contents {
                let expected = repo
                    .output_str(PlumbingCall::new(["hash-object", "--stdin"]).stdin(bytes))
                    .unwrap();
                assert_eq!(repo.transient_blob_id(bytes).unwrap(), expected);
                assert!(repo.object_type(&expected).unwrap().is_none());
                assert_eq!(repo.hash_blob(bytes).unwrap(), expected);
                assert_eq!(repo.hash_blob(bytes).unwrap(), expected);
                assert_eq!(
                    repo.git
                        .output(PlumbingCall::new(["cat-file", "blob", &expected]))
                        .unwrap(),
                    bytes
                );
            }
        }
    }

    /// The header check reads full object ids in-process and agrees with
    /// the Git-backed check on matches, mismatches, short blobs and trees.
    #[test]
    fn blob_starts_with_matches_git() {
        let temp = tempfile::tempdir().unwrap();
        let repo = super::HistoryRepo::open_or_init_in(temp.path())
            .unwrap()
            .unwrap();
        let magic: &[u8] = b"mise-encrypted-file-v1\n";
        let encrypted = repo.hash_blob(b"mise-encrypted-file-v1\nbody").unwrap();
        let plain = repo.hash_blob(b"mise-encrypted-file-v2\nbody").unwrap();
        let short = repo.hash_blob(b"mise").unwrap();
        for (oid, expected) in [(&encrypted, true), (&plain, false), (&short, false)] {
            assert_eq!(repo.blob_starts_with(oid, magic).unwrap(), expected);
            assert_eq!(repo.git.blob_starts_with(oid, magic).unwrap(), expected);
        }
        let tree = repo.empty_object("tree").unwrap();
        assert!(repo.blob_starts_with(&tree, magic).is_err());
        assert!(repo.blob_starts_with(&"0".repeat(40), magic).is_err());
    }

    #[test]
    fn history_messages_match_git_topological_order() {
        let temp = tempfile::tempdir().unwrap();
        let repo = super::HistoryRepo::open_or_init_in(temp.path())
            .unwrap()
            .unwrap();
        let tree = repo.empty_object("tree").unwrap();
        let base = repo.commit_tree(&tree, vec![], "base").unwrap();
        let first = repo.commit_tree(&tree, vec![&base], "first").unwrap();
        let second = repo.commit_tree(&tree, vec![&base], "second").unwrap();
        let merge = repo
            .commit_tree(&tree, vec![&first, &second], "merge")
            .unwrap();
        repo.update_history_head(&merge, None).unwrap();

        let messages = repo.history_messages().unwrap();
        let commits = messages
            .iter()
            .map(|(commit, _)| commit.clone())
            .collect::<Vec<_>>();
        assert_eq!(commits, repo.rev_list(&merge, usize::MAX).unwrap());
        for (commit, message) in messages {
            let expected = [
                (&base, "base"),
                (&first, "first"),
                (&second, "second"),
                (&merge, "merge"),
            ]
            .into_iter()
            .find_map(|(expected_commit, expected_message)| {
                (expected_commit == &commit).then_some(expected_message)
            });
            assert_eq!(Some(message.as_str()), expected);
        }
    }

    #[test]
    fn mirror_into_copies_every_ref_and_skips_an_empty_history() {
        let temp = tempfile::tempdir().unwrap();
        let source = repo(&temp.path().join("source"));
        let destination = repo(&temp.path().join("destination"));
        source.mirror_into(destination.dir()).unwrap();
        assert!(destination.list_refs("refs/").unwrap().is_empty());

        let tree = source.empty_object("tree").unwrap();
        let commit = source.commit_tree(&tree, vec![], "saved files").unwrap();
        source.update_history_head(&commit, None).unwrap();
        source.update_ref("refs/mise/other", &commit, None).unwrap();
        source.mirror_into(destination.dir()).unwrap();
        assert_eq!(
            destination.list_refs("refs/").unwrap(),
            source.list_refs("refs/").unwrap()
        );
        assert_eq!(destination.output_tree_of(&commit).unwrap(), tree);
    }

    #[test]
    fn annotations_are_ordinary_commits_not_parallel_refs() {
        let temp = tempfile::tempdir().unwrap();
        let repo = super::HistoryRepo::open_or_init_in(temp.path())
            .unwrap()
            .unwrap();
        let tree = crate::history::manifest::Manifest::default()
            .write(&repo, &repo.empty_object("tree").unwrap())
            .unwrap();
        let original = repo.commit_tree(&tree, vec![], "saved files").unwrap();
        repo.update_history_head(&original, None).unwrap();
        let annotation = crate::history::store::Annotation {
            description: Some("configure editor".into()),
            labels: Some(vec!["working".into()]),
            updated_at: crate::history::store::now_rfc3339(),
            ..Default::default()
        };
        repo.write_annotation(&original, &annotation).unwrap();
        let head = repo
            .ref_oid(super::HistoryRepo::HISTORY_REF)
            .unwrap()
            .unwrap();
        assert_ne!(head, original);
        assert_eq!(repo.output_tree_of(&head).unwrap(), tree);
        assert_eq!(
            repo.rev_list(&head, usize::MAX).unwrap(),
            vec![head.clone(), original.clone()]
        );
        let (target, restored) = repo.read_annotation(&head).unwrap().unwrap();
        assert_eq!(target, original);
        assert_eq!(restored.description, annotation.description);
        assert_eq!(restored.labels, annotation.labels);
        assert!(repo.list_refs("refs/notes/").unwrap().is_empty());
    }

    use super::*;
    use std::process::Command;

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn repo(tmp: &Path) -> HistoryRepo {
        HistoryRepo::open_or_init_in(&tmp.join("state"))
            .unwrap()
            .expect("git is required for these tests")
    }

    fn root(label: &str, path: &Path, files: &[&str]) -> CaptureRoot {
        CaptureRoot {
            label: label.into(),
            path: path.to_path_buf(),
            files: files.iter().map(PathBuf::from).collect(),
            bytes: 0,
        }
    }

    fn paths_of(repo: &HistoryRepo, tree: &str) -> Vec<String> {
        repo.ls_tree(tree)
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect()
    }

    #[test]
    fn rebuilding_preserves_the_writers_matcher_version() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let manifest = super::super::manifest::Manifest {
            enrollment: vec![super::super::manifest::Enrollment {
                path: "home/.native".into(),
                autosave: true,
                encrypt: false,
                allow_plaintext: None,
                variants: vec![],
                exclude: Some(vec!["sessions/**".into()]),
                include: None,
                merge: None,
            }],
            ..Default::default()
        };
        let tree = manifest
            .write(&repo, &repo.empty_object("tree").unwrap())
            .unwrap();
        let current = super::super::tracked::MATCHER_VERSION;
        for matcher in [None, Some(current), Some(current + 1)] {
            let mut checkpoint =
                crate::history::checkpoint::test_checkpoint("matcher", Some(&tree));
            checkpoint.tree.coverage.matcher = matcher;
            let commit = repo.write_checkpoint(Some(&tree), &checkpoint).unwrap();
            let rebuilt = repo.read_meta(&commit).unwrap();
            assert_eq!(rebuilt.tree.coverage.matcher, matcher);
            let state = super::super::replay::classify_coverage(
                &rebuilt.tree.coverage,
                "~/.native/new.txt",
            );
            if matcher == Some(current) {
                assert!(matches!(state, super::super::replay::PathState::Absent));
            } else {
                assert!(matches!(
                    state,
                    super::super::replay::PathState::Unevaluable(_)
                ));
            }
        }
    }

    /// The merged repository tree is adopted alongside the files a pull
    /// writes, so a union file must not hold conflict markers in it.
    #[test]
    fn merged_trees_keep_both_sides_of_union_files() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let manifest = super::super::manifest::Manifest {
            enrollment: vec![super::super::manifest::Enrollment {
                path: "home/notes".into(),
                autosave: true,
                encrypt: false,
                allow_plaintext: None,
                variants: vec![],
                exclude: None,
                include: None,
                merge: Some("union".into()),
            }],
            ..Default::default()
        };
        let commit = |index: &str, plain: &str, parents: Vec<&str>| {
            let blob = |content: &str| repo.hash_blob(content.as_bytes()).unwrap();
            let tree = repo
                .write_tree(&[
                    ("100644".into(), blob(index), "home/notes/index".into()),
                    ("100644".into(), blob(plain), "home/.plain".into()),
                ])
                .unwrap();
            let tree = manifest.write(&repo, &tree).unwrap();
            repo.commit_tree(&tree, parents, "test").unwrap()
        };
        let base = commit("start\n", "start\n", vec![]);
        let local = commit("start\nlocal\n", "local\n", vec![&base]);
        let remote = commit("start\nremote\n", "remote\n", vec![&base]);

        let (tree, conflicts) = repo.merge_tree(&local, &remote).unwrap();

        assert_eq!(conflicts, vec!["home/.plain".to_string()]);
        let (_, oid) = repo.object_at(&tree, "home/notes/index").unwrap().unwrap();
        assert_eq!(repo.cat_object(&oid).unwrap(), b"start\nlocal\nremote\n");
    }

    #[test]
    fn omitted_capture_paths_survive_rebuilding_from_git() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let manifest = super::super::manifest::Manifest {
            enrollment: vec![super::super::manifest::Enrollment {
                path: "home/.native".into(),
                autosave: true,
                encrypt: false,
                allow_plaintext: None,
                variants: vec![],
                exclude: None,
                include: None,
                merge: None,
            }],
            ..Default::default()
        };
        let tree = manifest
            .write(&repo, &repo.empty_object("tree").unwrap())
            .unwrap();
        let tracked = manifest.tracking().unwrap();
        let mut checkpoint = crate::history::checkpoint::test_checkpoint("omitted", Some(&tree));
        checkpoint.tree.coverage = tracked.coverage(&super::super::tracked::Walk {
            entries: tracked.entries.clone(),
            ..Default::default()
        });
        checkpoint
            .tree
            .coverage
            .omitted
            .push(super::super::store::PathReason {
                path: mise_util::file::display_path(mise_util::dirs::HOME.join(".native/large")),
                reason: "size limit".into(),
            });
        checkpoint
            .tree
            .coverage
            .incomplete
            .push(super::super::store::PathReason {
                path: mise_util::file::display_path(
                    mise_util::dirs::HOME.join(".native/unreadable"),
                ),
                reason: "scan limit".into(),
            });
        // a repository the capture skipped: the trailer is frozen for
        // released clients, so it cannot have a field of its own, and it
        // travels as the omission it is. A machine that rebuilds from Git
        // has to know about the skip — otherwise, once that directory
        // loses its `.git`, its files look like ones this checkpoint held
        // and did not have, and a rollback deletes them.
        checkpoint
            .tree
            .coverage
            .nested
            .push(super::super::store::PathReason {
                path: mise_util::file::display_path(mise_util::dirs::HOME.join(".native/plugin")),
                reason: super::super::tracked::NESTED_REPOSITORY_REASON.into(),
            });
        let commit = repo.write_checkpoint(Some(&tree), &checkpoint).unwrap();
        let rebuilt = repo.read_meta(&commit).unwrap();
        let omitted: Vec<_> = rebuilt
            .tree
            .coverage
            .omitted
            .iter()
            .map(|item| item.path.as_str())
            .collect();
        assert!(
            omitted.contains(&"~/.native/large"),
            "omissions lost: {omitted:?}"
        );
        assert!(
            omitted.contains(&"~/.native/plugin"),
            "the skipped repository did not survive the round trip: {omitted:?}"
        );
        assert_eq!(
            rebuilt.tree.coverage.incomplete[0].path,
            "~/.native/unreadable"
        );
        // sync reads the same record as portable streams
        let mut streams = repo.uncaptured_streams(&commit).unwrap();
        streams.sort();
        assert_eq!(
            streams,
            [
                "home/.native/large",
                "home/.native/plugin",
                "home/.native/unreadable"
            ]
        );
    }

    #[test]
    fn capture_ignores_attributes_and_preserves_raw_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join(".gitattributes"), "* text eol=lf\n").unwrap();
        std::fs::write(home.join("native"), b"a\r\nb\r\n").unwrap();
        let Some(repo) = HistoryRepo::open_or_init_in(&tmp.path().join("store")).unwrap() else {
            return;
        };
        let captured = repo.capture(&[root("home", &home, &["native"])]).unwrap();
        let (_, oid) = repo
            .object_at(&captured.tree, "home/native")
            .unwrap()
            .unwrap();
        assert_eq!(repo.cat_object(&oid).unwrap(), b"a\r\nb\r\n");
    }

    #[test]
    fn capture_takes_exactly_the_listed_files() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join(".config/app")).unwrap();
        std::fs::write(home.join(".zshrc"), "one\n").unwrap();
        std::fs::write(home.join(".config/app/a.toml"), "a\n").unwrap();
        std::fs::write(home.join(".config/app/skipped"), "no\n").unwrap();
        std::fs::write(home.join(".gitignore"), "*\n").unwrap();
        let repo = repo(tmp.path());
        let result = repo
            .capture(&[root(
                "home",
                &home,
                &[".zshrc", ".config/app/a.toml", ".gitignore"],
            )])
            .unwrap();
        assert_eq!(
            paths_of(&repo, &result.tree),
            vec!["home/.config/app/a.toml", "home/.gitignore", "home/.zshrc"]
        );
        assert_eq!(result.roots[0].files, 3);
        let gix = gix::open_opts(repo.dir(), gix::open::Options::isolated()).unwrap();
        let tree = gix
            .find_tree(gix::ObjectId::from_hex(result.tree.as_bytes()).unwrap())
            .unwrap();
        assert_eq!(
            HistoryRepo::gix_tree_entries(&gix, &tree).unwrap(),
            repo.ls_tree(&result.tree).unwrap()
        );
        // the same content is the same tree
        let again = repo
            .capture(&[root(
                "home",
                &home,
                &[".zshrc", ".config/app/a.toml", ".gitignore"],
            )])
            .unwrap();
        assert_eq!(again.tree, result.tree);
    }

    /// Composing in memory builds the tree Git builds one overlay at a time,
    /// and refuses what Git refuses.
    #[test]
    fn compose_matches_git() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let blob = |content: &str| repo.hash_blob(content.as_bytes()).unwrap();
        let put = |path: &str, mode: &str, oid: &str| Overlay {
            path: path.into(),
            object: Some((mode.into(), oid.into())),
        };
        let absent = |path: &str| Overlay {
            path: path.into(),
            object: None,
        };
        let empty = repo.empty_object("tree").unwrap();
        let gitlink = "1111111111111111111111111111111111111111";
        let base = repo
            .compose_by_git(
                &empty,
                &[
                    put("home/a", "100644", &blob("a")),
                    put("home/dir/x", "100644", &blob("x")),
                    put("home/dir/y", "100755", &blob("y")),
                    put("home/dir/sub/z", "100644", &blob("z")),
                    put("home/dir-b/q", "100644", &blob("q")),
                    put("home/dir.txt", "100644", &blob("t")),
                    put("home/dir0", "100644", &blob("0")),
                    put("home/link", "120000", &blob("a")),
                    put("home/mod", "160000", gitlink),
                ],
            )
            .unwrap();
        let subtree = repo
            .compose_by_git(
                &empty,
                &[
                    put("s1", "100644", &blob("s1")),
                    put("deep/s2", "100644", &blob("s2")),
                ],
            )
            .unwrap();
        let cases: Vec<(&str, Vec<Overlay>)> = vec![
            ("replace a file", vec![put("home/a", "100644", &blob("a2"))]),
            ("remove a file", vec![absent("home/dir/x")]),
            ("remove a directory", vec![absent("home/dir")]),
            (
                "remove a sibling that sorts beside a directory",
                vec![absent("home/dir-b")],
            ),
            (
                "file over a directory",
                vec![put("home/dir", "100644", &blob("d"))],
            ),
            (
                "subtree over a file",
                vec![put("home/a", "040000", &subtree)],
            ),
            (
                "subtree beneath a file",
                vec![put("home/a/new", "040000", &subtree)],
            ),
            (
                "empty subtree beneath a file",
                vec![put("home/a/new", "040000", &empty)],
            ),
            (
                "file beneath a file",
                vec![put("home/a/new", "100644", &blob("n"))],
            ),
            (
                "a later overlay undoes an earlier one",
                vec![put("home/new/f", "100644", &blob("f")), absent("home/new")],
            ),
            (
                "the last overlay of a path wins",
                vec![
                    put("home/a", "100644", &blob("first")),
                    put("home/a", "100755", &blob("second")),
                ],
            ),
            (
                "gitlink over a directory",
                vec![put("home/dir/sub", "160000", gitlink)],
            ),
            (
                "symlink over a file",
                vec![put("home/dir0", "120000", &blob("x"))],
            ),
            ("remove everything", vec![absent("home")]),
            (
                "file beneath a file added earlier",
                vec![
                    put("home/fresh", "100644", &blob("f")),
                    put("home/fresh/inner", "100644", &blob("i")),
                ],
            ),
        ];
        for (name, overlays) in cases {
            let memory = repo.compose(&base, &overlays);
            let git = repo.compose_by_git(&base, &overlays);
            // only a path added beneath a file is refused; anything else
            // failing both ways would hide a broken comparison
            let refused = name.starts_with("file beneath a file");
            match (&memory, &git) {
                (Ok(memory), Ok(git)) if !refused => assert_eq!(memory, git, "{name}"),
                (Err(_), Err(_)) if refused => {}
                _ => panic!("{name}: in memory {memory:?}, by git {git:?}"),
            }
        }
    }

    /// The reads gix serves answer exactly as the Git commands they replace.
    #[test]
    fn gix_reads_match_git() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let file = repo.hash_blob(b"content").unwrap();
        let tree = repo
            .compose(
                &repo.empty_object("tree").unwrap(),
                &[
                    Overlay {
                        path: "home/dir/file".into(),
                        object: Some(("100644".into(), file.clone())),
                    },
                    Overlay {
                        path: "home/tool".into(),
                        object: Some(("100755".into(), file.clone())),
                    },
                ],
            )
            .unwrap();
        let commit = repo.commit_tree(&tree, vec![], "first").unwrap();
        repo.update_history_head(&commit, None).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg(format!("--git-dir={}", repo.dir().display()))
                .args(args)
                .output()
                .unwrap();
            out.status
                .success()
                .then(|| String::from_utf8(out.stdout).unwrap())
        };
        let ls_tree = |tree_ish: &str, path: &str| {
            git(&["ls-tree", tree_ish, "--", path]).and_then(|out| {
                let (meta, _) = out.split_once('\t')?;
                let fields: Vec<_> = meta.split_whitespace().collect();
                Some((fields[0].to_string(), fields[2].to_string()))
            })
        };
        let missing = "0".repeat(commit.len());
        for tree_ish in [&commit, &tree, &file, &missing] {
            for path in [
                "home/dir/file",
                "home/dir",
                "home/tool",
                "home/absent",
                "absent/deeper",
            ] {
                assert_eq!(
                    repo.object_at(tree_ish, path).unwrap(),
                    ls_tree(tree_ish, path),
                    "{tree_ish} {path}"
                );
            }
        }
        // a ref naming a missing object still resolves, as with Git
        std::fs::write(
            repo.dir().join("refs/heads/dangling"),
            format!("{missing}\n"),
        )
        .unwrap();
        for name in [
            HistoryRepo::HISTORY_REF,
            "HEAD",
            "refs/heads/absent",
            "refs/heads/dangling",
        ] {
            assert_eq!(
                repo.ref_oid(name).unwrap(),
                git(&["rev-parse", "--verify", "--quiet", name]).map(|out| out.trim().to_string()),
                "{name}"
            );
        }
        let mut deep = vec![];
        for (index, path) in ["a-b", "a/x", "a.c", "ab/y", "a/z/w", "home/dir/file"]
            .into_iter()
            .enumerate()
        {
            deep.push(Overlay {
                path: path.into(),
                object: Some((
                    "100644".into(),
                    repo.hash_blob(format!("{index}").as_bytes()).unwrap(),
                )),
            });
        }
        let deep = repo.compose(&tree, &deep).unwrap();
        for spec in [&deep, &commit] {
            let listed: Vec<_> = repo
                .ls_tree(spec)
                .unwrap()
                .into_iter()
                .map(|entry| {
                    format!(
                        "{} {} {:?} {}",
                        entry.mode, entry.oid, entry.size, entry.path
                    )
                })
                .collect();
            let expected: Vec<_> = git(&["ls-tree", "-r", "-l", spec])
                .unwrap()
                .lines()
                .map(|line| {
                    let (meta, path) = line.split_once('\t').unwrap();
                    let fields: Vec<_> = meta.split_whitespace().collect();
                    format!(
                        "{} {} {:?} {path}",
                        fields[0],
                        fields[2],
                        fields[3].parse::<u64>().ok()
                    )
                })
                .collect();
            assert_eq!(listed, expected);
        }
        assert_eq!(repo.cat_object(&file).unwrap(), b"content");
        assert!(repo.cat_object(&tree).is_err());
        assert!(repo.cat_object(&missing).is_err());
        assert_eq!(repo.cat_object_bounded(&file, 7).unwrap(), b"content");
        assert!(repo.cat_object_bounded(&file, 6).is_err());
    }

    #[test]
    fn audit_visits_changed_siblings_and_identical_trees_at_other_paths() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let Some(repo) = HistoryRepo::open_or_init_in(tmp.path())? else {
            return Ok(());
        };
        let paths: BTreeSet<String> = ["home/a/x", "home/a/y", "home/b/x", "home/b/y"]
            .into_iter()
            .map(String::from)
            .collect();
        let blob = repo.hash_blob(b"first")?;
        let files: Vec<_> = paths
            .iter()
            .map(|path| Overlay {
                path: path.clone(),
                object: Some(("100644".into(), blob.clone())),
            })
            .collect();
        let tree = repo.compose(&repo.empty_object("tree")?, &files)?;
        let first = repo.commit_tree(&tree, vec![], "first")?;
        let same = repo.commit_tree(&tree, vec![&first], "same")?;
        let changed = repo.compose(
            &tree,
            &[Overlay {
                path: "home/a/y".into(),
                object: Some(("100644".into(), repo.hash_blob(b"second")?)),
            }],
        )?;
        let next = repo.commit_tree(&changed, vec![&same], "next")?;
        let mut seen = Vec::new();
        repo.visit_paths_in([&first, &same, &next], &paths, |_, entry| {
            seen.push(entry.path);
            Ok(())
        })?;
        assert_eq!(
            seen,
            [
                "home/a/x", "home/a/y", "home/b/x", "home/b/y", "home/a/x", "home/a/y"
            ]
        );
        Ok(())
    }

    #[test]
    fn cached_manifest_requires_the_same_blob_and_regular_mode() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let Some(repo) = HistoryRepo::open_or_init_in(tmp.path())? else {
            return Ok(());
        };
        let empty = repo.empty_object("tree")?;
        let oid = repo.hash_blob(&serde_json::to_vec(
            &crate::history::manifest::Manifest::default(),
        )?)?;
        let gix = repo.gix()?;
        let tree = |mode: &str, blob: &str| -> Result<_> {
            let id = repo.compose(
                &empty,
                &[Overlay {
                    path: crate::history::manifest::PATH.into(),
                    object: Some((mode.into(), blob.into())),
                }],
            )?;
            Ok(gix.find_tree(gix::ObjectId::from_hex(id.as_bytes())?)?)
        };
        let mut cache = None;
        let regular = tree("100644", &oid)?;
        assert!(SavedManifest::read(&regular, &mut cache)?.is_some());
        assert!(SavedManifest::read(&regular, &mut cache)?.is_some());
        assert!(SavedManifest::read(&tree("100755", &oid)?, &mut cache).is_err());
        assert!(
            SavedManifest::read(&tree("100644", &repo.hash_blob(b"invalid")?)?, &mut cache)
                .is_err()
        );
        let absent = gix.find_tree(gix::ObjectId::from_hex(empty.as_bytes())?)?;
        assert!(SavedManifest::read(&absent, &mut cache)?.is_none());
        Ok(())
    }

    #[test]
    fn gix_tree_entries_report_large_blob_size() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let size = 8 * 1024 * 1024;
        let oid = repo.hash_blob(&vec![0; size]).unwrap();
        let tree = repo
            .compose(
                &repo.empty_object("tree").unwrap(),
                &[Overlay {
                    path: "home/large".into(),
                    object: Some(("100644".into(), oid.clone())),
                }],
            )
            .unwrap();
        let gix = gix::open_opts(repo.dir(), gix::open::Options::isolated()).unwrap();
        let tree = gix
            .find_tree(gix::ObjectId::from_hex(tree.as_bytes()).unwrap())
            .unwrap();
        assert_eq!(
            HistoryRepo::gix_tree_entries(&gix, &tree).unwrap(),
            vec![TreeEntry {
                mode: "100644".into(),
                oid,
                size: Some(size as u64),
                path: "home/large".into(),
            }]
        );
    }

    /// A checkpoint records a directory's mode only under the key that
    /// governs it on this machine: another platform's containing record for
    /// a directory whose own stream has no record (the default) is not this
    /// checkpoint's mode, so a rollback does not recreate it private.
    #[cfg(unix)]
    #[test]
    fn read_meta_takes_a_directory_mode_from_its_governing_stream_only() -> jdx_err::Result<()> {
        use crate::files::{FileMode, FilePolicy};
        use crate::history::checkpoint::test_checkpoint;
        use crate::history::manifest::{Enrollment, Manifest};
        use crate::history::sync::layout::Roots;
        use crate::history::tracked::{TrackedEntry, normalize};

        let state = tempfile::tempdir()?;
        let Some(repo) = HistoryRepo::open_or_init_in(state.path())? else {
            return Ok(());
        };
        let roots = Roots::current();
        let scratch = tempfile::Builder::new()
            .prefix(".history-read-meta-")
            .tempdir_in(&roots.home)?;
        let configs = normalize(scratch.path()).join("configs");
        let private = configs.join("private");
        std::fs::create_dir_all(&private)?;
        let policy = FilePolicy::for_mode(FileMode::Track);
        let outer = TrackedEntry::new(configs.clone(), "track", policy);
        let mut inner = TrackedEntry::new(private.clone(), "track", policy);
        inner.variant = Some("linux".into());
        let blob = repo.hash_blob(b"{}")?;
        let files = repo.compose(
            &repo.empty_object("tree")?,
            &[
                Overlay {
                    path: outer.tree_path(&private.join("settings.json"))?,
                    object: Some(("100644".into(), blob.clone())),
                },
                Overlay {
                    path: inner.tree_path(&private.join("notes"))?,
                    object: Some(("100644".into(), blob)),
                },
            ],
        )?;
        let variant = |os: &str| crate::history::select::Variant {
            os: vec![os.into()],
            ..Default::default()
        };
        let enrollment = |path: String, variants| Enrollment {
            path,
            autosave: true,
            encrypt: false,
            allow_plaintext: None,
            variants,
            exclude: None,
            include: None,
            merge: None,
        };
        let containing = outer.tree_path(&private)?;
        let permissions = std::collections::BTreeMap::from([(containing.clone(), 0o700)]);
        // the directory is enrolled per platform with no record of its own;
        // the retained record is another platform's, captured through the
        // outer enrollment where the nested one is not selected
        let nested = Manifest {
            enrollment: vec![
                enrollment(outer.tree_path(&configs)?, vec![]),
                enrollment(containing.clone(), vec![variant("linux"), variant("macos")]),
            ],
            permissions: permissions.clone(),
            ..Default::default()
        };
        let tree = nested.write(&repo, &files)?;
        let commit = repo.write_checkpoint(Some(&tree), &test_checkpoint("nested", Some(&tree)))?;
        let record = repo.read_meta(&commit)?;
        assert!(
            !record.tree.modes.contains_key(&display_path(&private)),
            "{:?}",
            record.tree.modes
        );
        // without the nested enrollment the outer stream governs the
        // directory, and its record is this checkpoint's mode
        let outer_only = Manifest {
            enrollment: vec![enrollment(outer.tree_path(&configs)?, vec![])],
            permissions,
            ..Default::default()
        };
        let tree = outer_only.write(&repo, &files)?;
        let commit = repo.write_checkpoint(Some(&tree), &test_checkpoint("outer", Some(&tree)))?;
        let record = repo.read_meta(&commit)?;
        assert_eq!(record.tree.modes.get(&display_path(&private)), Some(&0o700));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn read_meta_preserves_enrollment_after_a_directory_becomes_a_symlink() -> jdx_err::Result<()> {
        use crate::history::checkpoint::test_checkpoint;
        use crate::history::manifest::{Enrollment, Manifest};
        use crate::history::sync::layout::Roots;

        let state = tempfile::tempdir()?;
        let Some(repo) = HistoryRepo::open_or_init_in(state.path())? else {
            return Ok(());
        };
        let roots = Roots::current();
        let scratch = tempfile::Builder::new()
            .prefix(".history-saved-symlink-")
            .tempdir_in(&roots.home)?;
        let directory = scratch.path().join("skill");
        std::fs::create_dir(&directory)?;
        let path = directory.join("SKILL.md");
        let portable = roots.branch_path(&path, None).unwrap();
        let manifest = Manifest {
            enrollment: vec![Enrollment {
                path: portable.clone(),
                autosave: true,
                encrypt: false,
                allow_plaintext: None,
                variants: vec![],
                exclude: None,
                include: None,
                merge: None,
            }],
            ..Default::default()
        };
        let blob = repo.hash_blob(b"old skill")?;
        let files = repo.compose(
            &repo.empty_object("tree")?,
            &[Overlay {
                path: portable,
                object: Some(("100644".into(), blob)),
            }],
        )?;
        let tree = manifest.write(&repo, &files)?;
        let commit = repo.write_checkpoint(Some(&tree), &test_checkpoint("skill", Some(&tree)))?;
        let before = repo.read_meta(&commit)?;

        std::fs::remove_dir(&directory)?;
        std::os::unix::fs::symlink("shared-skill", &directory)?;
        assert!(
            manifest.tracking().is_err(),
            "live enrollment must remain protected"
        );
        let after = repo.read_meta(&commit)?;
        assert_eq!(before.tree.coverage.entries, after.tree.coverage.entries);
        assert_eq!(before.tree.snapshot, after.tree.snapshot);
        assert_eq!(before.changes.added, after.changes.added);
        Ok(())
    }

    #[test]
    fn ordinary_commits_preserve_ancestry_without_recovery_blobs() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".zshrc"), "one\n").unwrap();
        let repo = repo(tmp.path());
        let captured = repo.capture(&[root("home", &home, &[".zshrc"])]).unwrap();
        let checkpoint = crate::history::checkpoint::test_checkpoint("abc", Some(&captured.tree));
        let commit = repo
            .write_checkpoint(Some(&captured.tree), &checkpoint)
            .unwrap();
        assert_eq!(
            repo.checkpoint_refs().unwrap(),
            vec![(commit.clone(), commit.clone())]
        );
        let meta = repo.read_meta(&commit).unwrap();
        assert_eq!(meta.uuid, commit);
        let empty = repo.empty_object("tree").unwrap();
        let reused_metadata = repo
            .write_checkpoint_commit(Some(&empty), &checkpoint)
            .unwrap();
        assert_eq!(
            repo.read_meta(&reused_metadata).unwrap().tree.snapshot,
            Some(empty)
        );
        assert!(repo.object_at(&commit, "snapshot").unwrap().is_none());
        assert!(repo.object_at(&commit, "blobs/deadbeef").unwrap().is_none());
        assert_eq!(paths_of(&repo, &commit), vec!["home/.zshrc"]);
        let mut second = checkpoint.clone();
        second.uuid = "second".into();
        let next = repo
            .write_checkpoint(Some(&captured.tree), &second)
            .unwrap();
        assert_eq!(
            repo.rev_list(&next, 10).unwrap(),
            vec![next.clone(), commit]
        );
        assert_eq!(repo.ref_oid(HistoryRepo::HISTORY_REF).unwrap(), Some(next));
        assert!(repo.list_refs("refs/checkpoints/").unwrap().is_empty());
        let stale = repo
            .write_checkpoint_commit(Some(&captured.tree), &checkpoint)
            .unwrap();
        let parent = repo.ref_oid(HistoryRepo::HISTORY_REF).unwrap().unwrap();
        let manual = repo
            .commit_tree(&captured.tree, vec![&parent], "edit with ordinary git")
            .unwrap();
        repo.advance_head(&manual).unwrap();
        assert!(repo.advance_head(&stale).is_err());
        assert_eq!(
            repo.ref_oid(HistoryRepo::HISTORY_REF).unwrap(),
            Some(manual.clone())
        );
        let manual_record = repo.read_meta(&manual).unwrap();
        assert_eq!(manual_record.uuid, manual);
        assert_eq!(manual_record.description, "edit with ordinary git");
        assert!(manual_record.operation.is_none());
    }

    #[test]
    fn encryption_cache_keys_are_private_stable_and_store_specific() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let key = encryption_cache_key(first.path()).unwrap();
        assert_eq!(key, encryption_cache_key(first.path()).unwrap());
        let other = encryption_cache_key(second.path()).unwrap();
        assert_ne!(key, other);
        assert_ne!(
            blake3::keyed_hash(&key, b"guessable-secret"),
            blake3::keyed_hash(&other, b"guessable-secret")
        );
        let path = first.path().join("encryption-cache.key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::write(&path, b"broken").unwrap();
        assert!(encryption_cache_key(first.path()).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"broken");
    }

    #[test]
    fn encrypted_capture_never_stores_plaintext_objects_and_reuses_ciphertext() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let path = home.join("secret");
        let plaintext = b"never-store-this-plaintext-in-git";
        std::fs::write(&path, plaintext).unwrap();
        let repo = repo(tmp.path());
        let identity = age::pq::Identity::generate();
        let recipients = vec![identity.to_public().to_string()];
        let mut walk = super::super::tracked::Walk {
            roots: vec![root("home", &home, &["secret"])],
            ..Default::default()
        };
        let mut policy = crate::files::FilePolicy::for_mode(crate::files::FileMode::Track);
        policy.encrypt = true;
        walk.files.insert(path, (0, policy));
        let first = repo.capture_tracked(&walk, &recipients, false).unwrap();
        let second = repo.capture_tracked(&walk, &recipients, false).unwrap();
        assert_eq!(first.tree, second.tree);
        let cache_path = repo.dir().parent().unwrap().join("index/encryption.json");
        let cache = std::fs::read_to_string(&cache_path).unwrap();
        assert!(!cache.contains(&blake3::hash(plaintext).to_hex().to_string()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(cache_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let (_, encrypted) = repo.object_at(&first.tree, "home/secret").unwrap().unwrap();
        assert!(
            repo.cat_object(&encrypted)
                .unwrap()
                .starts_with(b"mise-encrypted-file-v1\n")
        );
        let plaintext_oid = repo
            .output_str(PlumbingCall::new(["hash-object", "--stdin"]).stdin(plaintext))
            .unwrap();
        assert!(repo.cat_object(&plaintext_oid).is_err());
        assert!(repo.capture_tracked(&walk, &[], false).is_err());
    }

    #[test]
    fn recovery_preimages_stay_outside_git_objects() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let bytes = vec![42; super::super::journal::BLOB_INLINE_MAX as usize + 1];
        let blob = super::super::journal::Blob::store_in(tmp.path(), &bytes).unwrap();
        assert!(blob.inline.is_none());
        let oid = repo
            .output_str(PlumbingCall::new(["hash-object", "--stdin"]).stdin(&bytes))
            .unwrap();
        assert!(repo.cat_object(&oid).is_err());
        assert_eq!(
            std::fs::read(super::super::journal::blobs_dir_in(tmp.path()).join(blob.sha256))
                .unwrap(),
            bytes
        );
    }

    #[test]
    fn changes_and_diff_between_trees() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".zshrc"), "one\n").unwrap();
        std::fs::write(home.join(".old"), "old\n").unwrap();
        let repo = repo(tmp.path());
        let a = repo
            .capture(&[root("home", &home, &[".zshrc", ".old"])])
            .unwrap();
        std::fs::write(home.join(".zshrc"), "two\n").unwrap();
        std::fs::write(home.join(".new"), "new\n").unwrap();
        let b = repo
            .capture(&[root("home", &home, &[".zshrc", ".new"])])
            .unwrap();
        let changes = repo.changes(Some(&a.tree), &b.tree).unwrap();
        assert_eq!(
            changes,
            vec![
                Change {
                    status: 'A',
                    path: "home/.new".into()
                },
                Change {
                    status: 'D',
                    path: "home/.old".into()
                },
                Change {
                    status: 'M',
                    path: "home/.zshrc".into()
                },
            ]
        );
        let gix = gix::open_opts(repo.dir(), gix::open::Options::isolated()).unwrap();
        let a_tree = gix
            .find_tree(gix::ObjectId::from_hex(a.tree.as_bytes()).unwrap())
            .unwrap();
        let b_tree = gix
            .find_tree(gix::ObjectId::from_hex(b.tree.as_bytes()).unwrap())
            .unwrap();
        assert_eq!(
            HistoryRepo::gix_changes(&gix, Some(&a_tree), &b_tree).unwrap(),
            changes
        );
        let initial = repo.changes(None, &a.tree).unwrap();
        assert_eq!(initial.len(), 2);
        assert!(initial.iter().all(|change| change.status == 'A'));
        let same = repo.diff(&a.tree, &a.tree, &DiffOpts::default()).unwrap();
        assert!(!same.changed);
        let patch = repo
            .diff(
                &a.tree,
                &b.tree,
                &DiffOpts {
                    patch: true,
                    paths: Some(("home/.zshrc".into(), "home/.zshrc".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        let text = String::from_utf8_lossy(&patch.output);
        assert!(text.contains("-one") && text.contains("+two"), "{text}");
        let added = repo
            .diff(
                &a.tree,
                &b.tree,
                &DiffOpts {
                    patch: true,
                    paths: Some(("home/.new".into(), "home/.new".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(String::from_utf8_lossy(&added.output).contains("+new"));
        let missing = repo
            .diff(
                &a.tree,
                &b.tree,
                &DiffOpts {
                    paths: Some(("home/nope".into(), "home/nope".into())),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(missing.to_string().contains("not in either snapshot"));
    }

    #[test]
    fn previous_executable_falls_back_to_a_plain_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let blob = repo.hash_blob(b"#!/bin/sh").unwrap();
        assert!(
            repo.previous_executable(&("100755".into(), blob.clone()))
                .unwrap()
        );
        assert!(!repo.previous_executable(&("100644".into(), blob)).unwrap());
        // plaintext that only starts like an envelope is not one
        let marker = repo.hash_blob(b"mise-encrypted-file-v1\n").unwrap();
        assert!(
            repo.previous_executable(&("100755".into(), marker))
                .unwrap()
        );
        let tree = repo.empty_object("tree").unwrap();
        assert!(!repo.previous_executable(&("040000".into(), tree)).unwrap());
    }

    #[test]
    fn recorded_executable_follows_history() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let blob = repo.hash_blob(b"#!/bin/sh").unwrap();
        let tree = repo
            .write_tree(&[
                ("100755".into(), blob.clone(), "home/run.sh".into()),
                ("100644".into(), blob, "home/plain".into()),
            ])
            .unwrap();
        assert!(
            repo.recorded_executable(Some(&tree), "home/run.sh")
                .unwrap()
        );
        assert!(!repo.recorded_executable(Some(&tree), "home/plain").unwrap());
        assert!(!repo.recorded_executable(Some(&tree), "home/new").unwrap());
        assert!(!repo.recorded_executable(None, "home/run.sh").unwrap());
    }

    #[test]
    fn objects_at_finds_paths_across_several_git_calls() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let blob = repo.hash_blob(b"secret").unwrap();
        // about 24k characters of paths, more than one command line holds.
        // `compose` spawns git a couple of times per overlay, so long paths
        // keep the process count (and the macOS runtime) low.
        let dir = ["a", "b", "c"].map(|c| c.repeat(60)).join("/");
        let paths: Vec<String> = (0..120)
            .map(|i| format!("home/{dir}/file-{i:05}.json"))
            .collect();
        let overlays: Vec<Overlay> = paths
            .iter()
            .map(|path| Overlay {
                path: path.clone(),
                object: Some(("100644".into(), blob.clone())),
            })
            .collect();
        let empty = repo.empty_object("tree").unwrap();
        let tree = repo.compose(&empty, &overlays).unwrap();
        let mut wanted = paths.clone();
        wanted.push("home/absent".into());
        let objects = repo.objects_at(&tree, &wanted).unwrap();
        assert_eq!(objects.len(), paths.len());
        for path in &paths {
            assert_eq!(objects[path], ("100644".to_string(), blob.clone()));
        }
        assert!(repo.objects_at(&tree, &[]).unwrap().is_empty());
    }

    #[test]
    fn compose_replaces_paths_without_a_separate_saved_history() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join("app")).unwrap();
        std::fs::write(home.join("app/state.json"), "v1\n").unwrap();
        std::fs::write(home.join(".zshrc"), "one\n").unwrap();
        let repo = repo(tmp.path());
        let v1 = repo
            .capture(&[root("home", &home, &["app/state.json", ".zshrc"])])
            .unwrap();
        let (mode, saved) = repo
            .object_at(&v1.tree, "home/app/state.json")
            .unwrap()
            .unwrap();
        assert_eq!(mode, "100644");
        std::fs::write(home.join("app/state.json"), "v2 live\n").unwrap();
        let v2 = repo
            .capture(&[root("home", &home, &["app/state.json", ".zshrc"])])
            .unwrap();
        let composed = repo
            .compose(
                &v2.tree,
                &[Overlay {
                    path: "home/app/state.json".into(),
                    object: Some((mode, saved.clone())),
                }],
            )
            .unwrap();
        assert_eq!(
            repo.object_at(&composed, "home/app/state.json")
                .unwrap()
                .unwrap()
                .1,
            saved
        );
        // an overlay without an object removes the path
        let without = repo
            .compose(
                &v2.tree,
                &[Overlay {
                    path: "home/app/state.json".into(),
                    object: None,
                }],
            )
            .unwrap();
        assert!(
            repo.object_at(&without, "home/app/state.json")
                .unwrap()
                .is_none()
        );
        assert!(repo.object_at(&without, "home/.zshrc").unwrap().is_some());
    }

    #[test]
    fn permission_denied_is_retried_until_it_clears() {
        let mut calls = 0;
        let result = retry_on_permission_denied(|| {
            calls += 1;
            if calls < 3 {
                bail!("unable to write file: Permission denied");
            }
            Ok(calls)
        });
        assert_eq!(result.unwrap(), 3);
    }

    #[test]
    fn permission_denied_gives_up_after_five_attempts() {
        let mut calls = 0;
        let result: Result<()> = retry_on_permission_denied(|| {
            calls += 1;
            bail!("unable to write file: Permission denied")
        });
        assert!(result.is_err());
        assert_eq!(calls, 5);
    }

    #[test]
    fn other_errors_are_not_retried() {
        let mut calls = 0;
        let result: Result<()> = retry_on_permission_denied(|| {
            calls += 1;
            bail!("fatal: not a git repository")
        });
        assert!(result.is_err());
        assert_eq!(calls, 1);
    }

    #[test]
    fn concurrent_composition_keeps_every_overlay() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let empty = repo.empty_object("tree").unwrap();
        let blob = repo.hash_blob(b"held\n").unwrap();
        // Each thread composes a snapshot of its own. A scratch index shared
        // between them loses whatever one thread inserted before another
        // reset it -- a sorted prefix of the paths, which a checkpoint then
        // records as deliberate deletions and publishes to every machine.
        const THREADS: usize = 3;
        // every round starts composing at once, so the calls really do
        // overlap instead of happening to be scheduled one after another
        let start = std::sync::Barrier::new(THREADS);
        let lost: Vec<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..THREADS)
                .map(|thread| {
                    let (repo, empty, blob) = (&repo, empty.as_str(), blob.as_str());
                    let start = &start;
                    scope.spawn(move || {
                        let overlays: Vec<Overlay> = (0..8)
                            .map(|n| Overlay {
                                path: format!("home/{thread}/file-{n}"),
                                object: Some(("100644".into(), blob.to_string())),
                            })
                            .collect();
                        let mut lost = vec![];
                        for _ in 0..3 {
                            start.wait();
                            let tree = match repo.compose(empty, &overlays) {
                                Ok(tree) => tree,
                                Err(err) => {
                                    lost.push(format!("compose failed: {err:#}"));
                                    continue;
                                }
                            };
                            // never panic past the barrier: the other
                            // threads would block on it and the failure
                            // would surface as a hang instead
                            let present: BTreeSet<String> = match repo.ls_tree(&tree) {
                                Ok(entries) => {
                                    entries.into_iter().map(|entry| entry.path).collect()
                                }
                                Err(err) => {
                                    lost.push(format!("listing the tree failed: {err:#}"));
                                    continue;
                                }
                            };
                            lost.extend(
                                overlays
                                    .iter()
                                    .map(|overlay| &overlay.path)
                                    .filter(|path| !present.contains(*path))
                                    .cloned(),
                            );
                        }
                        lost
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| handle.join().unwrap())
                .collect()
        });
        assert!(
            lost.is_empty(),
            "{} composed paths were lost, first: {}",
            lost.len(),
            lost[0]
        );
        let left: Vec<_> = std::fs::read_dir(repo.dir())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("mise-index-"))
            .collect();
        assert!(
            left.is_empty(),
            "scratch indexes were left behind: {left:?}"
        );
    }

    #[test]
    fn abandoned_scratch_indexes_are_swept_and_live_ones_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let other = "00000000000000000000000000000001";
        let live = format!("mise-index-{other}-compose-0");
        let dead = format!("mise-index-{other}-compose-1");
        let unowned = format!("mise-index-{other}-compose-2");
        let starting = format!("mise-index-{other}-compose-3");
        let unrelated = "packed-refs".to_string();
        for name in [&live, &dead, &unowned, &unrelated] {
            std::fs::write(dir.path().join(name), b"index").unwrap();
        }
        // git's own lock, left when it was killed writing the dead index
        std::fs::write(dir.path().join(format!("{dead}.lock")), b"lock").unwrap();
        // a composition whose process is gone released its owner file; one
        // that is still running -- or suspended -- has not
        for name in [&live, &dead] {
            std::fs::write(dir.path().join(format!("{name}.owner")), b"").unwrap();
        }
        // a composition that has created its owner file but has not taken
        // the lock yet, so git has not written its index either
        std::fs::write(dir.path().join(format!("{starting}.owner")), b"").unwrap();
        let _held = mise_util::lock_file::LockFile::at(&dir.path().join(format!("{live}.owner")))
            .try_lock()
            .unwrap()
            .expect("the owner file starts unlocked");

        sweep_scratch_indexes(dir.path());

        let gone = |name: &str| !dir.path().join(name).exists();
        assert!(gone(&dead), "an abandoned index was kept");
        assert!(gone(&format!("{dead}.owner")), "its owner file was kept");
        assert!(gone(&format!("{dead}.lock")), "its git lock was kept");
        assert!(!gone(&live), "a running composition's index was swept");
        assert!(
            !gone(&format!("{live}.owner")),
            "a running composition's owner file was swept"
        );
        assert!(!gone(&unowned), "an index with no owner file was swept");
        assert!(
            !gone(&format!("{starting}.owner")),
            "the owner file of a composition still starting up was swept"
        );
        assert!(!gone(&unrelated), "an unrelated file was swept");
    }

    #[test]
    fn nested_repositories_become_gitlinks() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let nested = home.join(".config/plugin");
        std::fs::create_dir_all(&nested).unwrap();
        git_in(&nested, &["init", "-q"]);
        std::fs::write(nested.join("file"), "x\n").unwrap();
        git_in(&nested, &["add", "file"]);
        git_in(
            &nested,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "init",
            ],
        );
        std::fs::write(nested.join("untracked"), "y\n").unwrap();
        std::fs::write(home.join(".zshrc"), "one\n").unwrap();
        let repo = repo(tmp.path());
        let result = repo
            .capture(&[root("home", &home, &[".zshrc", ".config/plugin"])])
            .unwrap();
        let entries = repo.ls_tree(&result.tree).unwrap();
        let link = entries
            .iter()
            .find(|entry| entry.path == "home/.config/plugin")
            .expect("gitlink recorded");
        assert_eq!(link.mode, "160000");
        // the nested repository itself was not touched
        assert_eq!(git_in(&nested, &["status", "--porcelain"]), "?? untracked");
    }
}
