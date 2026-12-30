//! Only the host publishes prefixes. Keep an install guard for each selected
//! output until its individual receipt is durable and the prefix is visible.
use super::private;
use jdix_lib::nix::{
    Client, Object,
    gc::{LeasedInstall, Registry},
};
use jdix_store::DEFAULT_CONCURRENCY;
use jdx_err::{Result, WrapErr, ensure, err};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(crate) const RECORD: &str = ".mise-gc.json";
const MAX_RECORD: u64 = 64 << 20;
pub(crate) type Infos = BTreeMap<String, String>;

/// Narinfos saved after a verified install, so an offline reinstall can
/// reuse store objects. They are only a cache: every install rechecks
/// their signatures, and cleanup treats the file as a sidecar.
const MAX_INFOS: u64 = 32 << 20;

/// Saves are not synced, so after a crash the file can be empty or cut
/// short. Treat one that does not parse like a missing one: the install
/// then fetches the narinfos, or fails offline as it would without a cache.
pub(crate) fn load_infos(path: &Path) -> Result<Infos> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Infos::new()),
        Err(e) => return Err(e.into()),
    };
    Ok(
        serde_json::from_reader(file.take(MAX_INFOS)).unwrap_or_else(|err| {
            debug!("ignoring unreadable narinfos at {}: {err}", path.display());
            Infos::new()
        }),
    )
}

/// Each writer stages its own file, named like a sidecar (64 alphanumeric
/// characters), so concurrent installs of one output never share it and
/// one left by an interrupted save does not block cleanup. The rename is
/// atomic, so the last complete save wins. It is not synced: a full sync
/// on every install costs more than losing an optional cache in a crash.
/// Narinfos too large to load back are not saved.
pub(crate) fn save_infos(path: &Path, infos: &Infos) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| err!("invalid Nix metadata path {}", path.display()))?;
    let data = serde_json::to_vec(infos)?;
    if data.len() as u64 > MAX_INFOS {
        debug!(
            "not saving {} bytes of narinfos to {}",
            data.len(),
            path.display()
        );
        return Ok(());
    }
    let mut pending = stage_infos(parent)?;
    io::Write::write_all(&mut pending, &data)?;
    pending.persist(path)?;
    Ok(())
}

pub(crate) fn stage_infos(parent: &Path) -> io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new()
        .prefix("")
        .suffix(".json")
        .rand_bytes(64)
        .tempfile_in(parent)
}

pub(crate) fn sync_dir(path: &Path) -> Result<()> {
    let dir = File::open(path)?;
    dir.sync_all()?;
    #[cfg(target_os = "macos")]
    rustix::fs::fcntl_fullfsync(&dir).map_err(io::Error::from)?;
    Ok(())
}

pub(crate) fn registry(store: &Path) -> Result<Registry> {
    registry_with(
        store,
        super::roots::automatic::manages,
        super::roots::automatic::enroll,
    )
}

/// `links` decides whether a fresh store lets prefixes hard-link its
/// files. Only a root where mise creates and removes every prefix may.
pub(super) fn registry_with(
    store: &Path,
    links: impl FnOnce(&Path) -> bool,
    on_create: impl FnOnce(&Path),
) -> Result<Registry> {
    let parent = store
        .parent()
        .ok_or_else(|| err!("missing Nix store parent"))?;
    private(parent)?;
    // Serialize first use only. Never bootstrap an empty registry on restart
    // if the store or its root evidence disappeared.
    let marker = parent.join(".mise-gc-v1");
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(parent.join(".mise-gc.lock"))?;
    let meta = lock.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.mode() & 0o077 == 0
            && meta.uid() == nix::unistd::geteuid().as_raw(),
        "invalid Nix GC lock"
    );
    lock.lock()?;
    match marker.symlink_metadata() {
        Ok(meta) => {
            ensure!(meta.is_file() && meta.len() == 0, "invalid Nix GC marker");
            Ok(Registry::open(store)?)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // Registry initialization also accepts preexisting trees. Only
            // the winner of a fresh mkdir can attest exclusive ownership.
            let fresh = match fs::DirBuilder::new().mode(0o700).create(store) {
                Ok(()) => true,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
                Err(e) => return Err(e.into()),
            };
            let registry = Registry::initialize(store)?;
            // Opt in before the marker. Linking only saves space, so a crash
            // in between leaves a store that copies, never one that breaks.
            if fresh && links(parent) {
                registry.enable_links()?;
            }
            File::create_new(marker)?.sync_all()?;
            sync_dir(parent)?;
            if fresh {
                on_create(parent);
            }
            Ok(registry)
        }
        Err(e) => Err(e.into()),
    }
}

// Bind the cache pass to the selected output and retain only narinfos.
// Archive bodies stream through the store verifier once. The store's workers
// call fetch concurrently.
pub(crate) fn install<'a, R: Read>(
    registry: &'a Registry,
    client: &Client,
    root: &str,
    pin: Option<&jdix_lib::nix::catalog::InstallRecord>,
    infos: &mut Infos,
    fetch: impl Fn(&str) -> io::Result<R> + Sync,
) -> Result<LeasedInstall<'a>> {
    let root_key = jdix_lib::narinfo_path(root).ok_or_else(|| err!("invalid Nix root"))?;
    let known = Mutex::new(std::mem::take(infos));
    let install = registry.install_concurrent(client, root, DEFAULT_CONCURRENCY, |key| {
        // `fetch` does so too, but isn't asked for what is known.
        super::install::check_wanted()?;
        if !key.ends_with(".narinfo") {
            return Ok(Body::Archive(fetch(key)?));
        }
        let lock = || known.lock().unwrap_or_else(|e| e.into_inner());
        let saved = lock().get(key).cloned();
        // Never hold the lock across a request.
        let text = match saved {
            Some(text) => text,
            None => {
                let mut text = String::new();
                fetch(key)?.take(65537).read_to_string(&mut text)?;
                lock().insert(key.to_owned(), text.clone());
                text
            }
        };
        if key == root_key && pin.is_some_and(|pin| !pin.matches_narinfo(text.as_bytes())) {
            return Err(io::Error::other(
                "root narinfo does not match the signed catalog",
            ));
        }
        Ok(Body::Info(io::Cursor::new(text.into_bytes())))
    });
    *infos = known.into_inner().unwrap_or_else(|e| e.into_inner());
    install.map_err(name_repair)
}

enum Body<R> {
    Info(io::Cursor<Vec<u8>>),
    Archive(R),
}

impl<R: Read> Read for Body<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Info(body) => body.read(buf),
            Self::Archive(body) => body.read(buf),
        }
    }
}

/// How jdix says that the contents of an object are not what was signed.
pub(super) const DAMAGED: &str = " no longer matches its signed hash";

/// mise-pkg names its own API when an edit through a prefix link damaged a
/// store object. Name the mise command that repairs it instead.
pub(crate) fn name_repair<E>(error: E) -> jdx_err::Report
where
    E: std::error::Error + Send + Sync + 'static,
{
    // A damaged object that a cleanup can't even read, so that it stops.
    const UNREAD: &str = " fails its check (";
    const FIX: &str =
        "Repair it with Registry::repair, then reinstall it and the prefixes that link it";
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(current) = cause {
        let text = current.to_string();
        if let Some((path, _)) = text.split_once(UNREAD)
            && path.starts_with("/nix/store/")
        {
            let text = text.replace(&format!(". {FIX}"), "");
            return err!(
                "{text}. Nothing was removed from this store, because it could name something that is \
                 still needed. Run `mise nix store repair {path}`, then reinstall the tools that use it"
            );
        }
        if let Some((before, _)) = text.split_once(DAMAGED)
            && text.contains(FIX)
        {
            let path = before.rsplit(' ').next().unwrap_or(before);
            let command =
                format!("Run `mise nix store repair {path}`, then reinstall the tools it lists");
            return err!(text.replace(FIX, &command));
        }
        cause = current.source();
    }
    error.into()
}

// Reuse the exact verified metadata for the existing higher-level relocation
// APIs. A missing metadata entry or a second archive request is an error.
pub(crate) fn replay<'a>(infos: &'a Infos, key: &str) -> io::Result<&'a [u8]> {
    infos
        .get(key)
        .map(String::as_bytes)
        .ok_or_else(|| io::Error::other("missing verified Nix metadata"))
}

// persist_noclobber can fall back to link + unlink. A crash in between
// would leave a two-link journal that cannot safely be read on retry.
// Require the same atomic no-replace operation as the store registry.
pub(crate) fn publish_new(mut pending: tempfile::NamedTempFile, path: &Path) -> Result<()> {
    rename_new(pending.path(), path)?;
    pending.disable_cleanup(true);
    Ok(())
}

fn rename_new(source: &Path, path: &Path) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, source, CWD, path, RenameFlags::NOREPLACE)
        .map_err(io::Error::from)
        .wrap_err_with(|| {
            format!(
                "cannot publish {} with atomic no-replace rename",
                path.display()
            )
        })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    prefix: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<Reservation>,
    owners: BTreeMap<String, String>,
    infos: Infos,
}

// A short prefix name can be reused. Bind a group journal to the exact
// reservation and keep the proof until its directory removal is durable.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reservation {
    journal: PathBuf,
    /// Only older versions of mise compare it. Btrfs, ZFS and others change
    /// it each time they are mounted.
    device: u64,
    inode: u64,
    state: Phase,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    Registered,
    Retired,
    Detached,
    Absent,
}

impl Record {
    fn read(path: &Path) -> Result<Option<Self>> {
        let file = match File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let meta = file.metadata()?;
        ensure!(
            meta.is_file()
                && meta.len() <= MAX_RECORD
                && meta.nlink() == 1
                && meta.uid() == nix::unistd::geteuid().as_raw()
                && meta.mode() & 0o077 == 0,
            "unsafe Nix GC receipt"
        );
        let record: Record =
            serde_json::from_reader(io::BufReader::new(file.take(MAX_RECORD + 1)))?;
        // Only a group journal written before payload may name no owners.
        // A prefix's own GC receipt always records what it uses.
        ensure!(
            !record.owners.is_empty() || record.group.is_some(),
            "empty Nix GC receipt"
        );
        Ok(Some(record))
    }

    fn save(&self, path: &Path, first: bool) -> Result<()> {
        let parent = path
            .parent()
            .ok_or_else(|| err!("missing receipt parent"))?;
        let pending = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&pending, self)?;
        ensure!(
            pending.as_file().metadata()?.len() <= MAX_RECORD,
            "Nix registration too large"
        );
        pending.as_file().sync_all()?;
        // Only this writer owns the prefix and group reservation. Never
        // replace a receipt left by a different installation.
        if first {
            publish_new(pending, path)?;
        } else {
            pending.persist(path)?;
        }
        sync_dir(parent)
    }
}

// Under the group writer lock, before any payload exists. The journal
// names the reserved directory by its inode, so an interrupted
// install can be retired by the next writer without guessing. It also keeps
// the short name reserved and blocks store collection until recovery.
pub(crate) fn reserve_group(prefix: &Path, journal: &Path) -> Result<()> {
    let meta = prefix.symlink_metadata()?;
    ensure!(meta.is_dir(), "invalid Nix group reservation");
    Record {
        group: Some(Reservation {
            journal: journal.to_owned(),
            device: meta.dev(),
            inode: meta.ino(),
            state: Phase::Registered,
        }),
        prefix: prefix.to_owned(),
        owners: BTreeMap::new(),
        infos: Infos::new(),
    }
    .save(journal, true)
}

// Call only while holding the prefix reservation. The callback's last step
// must be atomic publication. An error must mean no publication.
pub(crate) fn publish(
    registry: &Registry,
    installs: &[LeasedInstall<'_>],
    infos: &Infos,
    prefix: &Path,
    group_journal: Option<&Path>,
    publish: impl FnOnce() -> Result<()>,
) -> Result<()> {
    ensure!(!installs.is_empty(), "empty Nix installation");
    let group = if let Some(path) = group_journal {
        let meta = prefix.symlink_metadata()?;
        Some(Reservation {
            journal: path.to_owned(),
            device: meta.dev(),
            inode: meta.ino(),
            state: Phase::Registered,
        })
    } else {
        None
    };
    let mut record = Record {
        group,
        prefix: prefix.to_owned(),
        owners: BTreeMap::new(),
        infos: Infos::new(),
    };
    for install in installs {
        for entry in install.objects() {
            let key = jdix_lib::narinfo_path(&entry.object.store_path)
                .ok_or_else(|| err!("invalid Nix path"))?;
            let info = infos
                .get(&key)
                .ok_or_else(|| err!("missing Nix metadata"))?;
            record.infos.entry(key).or_insert_with(|| info.clone());
        }
    }
    let receipt = prefix.join(RECORD);
    // Tools already have a durable link from their slot. Groups use a
    // stable journal under the group writer lock until every ID is recorded.
    let journal = group_journal.unwrap_or(&receipt);
    sync_dir(prefix)?;
    sync_dir(
        prefix
            .parent()
            .ok_or_else(|| err!("missing prefix parent"))?,
    )?;
    // reserve_group already created a group's journal.
    let mut saved = group_journal.is_some();
    let register = || -> Result<()> {
        for install in installs {
            let object = install.root();
            ensure!(
                !record.owners.contains_key(&object.store_path),
                "duplicate Nix installation"
            );
            if let Err(err) = registry.record_installation_with(object, |id| {
                record
                    .owners
                    .insert(object.store_path.clone(), id.to_owned());
                record
                    .save(journal, !saved)
                    .map_err(|e| io::Error::other(e.to_string()))?;
                saved = true;
                Ok(())
            }) {
                err.cancel()
                    .wrap_err_with(|| format!("failed to cancel Nix registration after {err}"))?;
                return Err(err.into());
            }
        }
        if group_journal.is_some() {
            // Keep the journal until the group receipt or the removal
            // of the unpublished prefix is durable.
            // A saved copy from an older, repaired generation must never
            // serve as a pending journal authorizing prefix deletion.
            record.group = None;
            record.save(&receipt, true)?;
        }
        publish()
    };
    if let Err(err) = register() {
        let roots = installs.iter().filter_map(|install| {
            let object = install.root();
            record.owners.get(&object.store_path).map(|id| (object, id))
        });
        retire_all(registry, roots)
            .wrap_err_with(|| format!("incomplete Nix registration rollback after {err}"))?;
        // Retired IDs do not prove the prefix is gone. Leave the group
        // journal for recovery under the writer lock, even after rollback.
        return Err(err);
    }
    Ok(())
}

pub(crate) fn clear_journal(path: &Path) -> Result<()> {
    fs::remove_file(path)?;
    sync_dir(
        path.parent()
            .ok_or_else(|| err!("missing journal parent"))?,
    )
}

// A failed retirement must never prevent another owner from being retired.
// The full journal remains valid across retries of already-retired IDs.
fn retire_all<'a>(
    registry: &Registry,
    roots: impl Iterator<Item = (&'a Object, &'a String)>,
) -> Result<()> {
    let mut errors = Vec::new();
    for (object, id) in roots {
        if let Err(err) = registry.retire_installation(object, id) {
            errors.push(format!("{}: {err}", object.store_path));
        }
    }
    ensure!(
        errors.is_empty(),
        "could not retire Nix receipts: {}",
        errors.join(", ")
    );
    Ok(())
}

// The lock and checked group receipt supply the exact independent roots.
// A GC record supplies only untrusted narinfos and generation identifiers.
#[cfg(target_os = "linux")]
pub(crate) fn replay_group(
    prefix: &Path,
    roots: &[&str],
    client: &Client,
) -> Result<jdix_store::VerifiedGroup> {
    let record = Record::read(&prefix.join(RECORD))?
        .ok_or_else(|| err!("missing Nix package group registration"))?;
    ensure!(
        record.group.is_none()
            && record.prefix == prefix
            && record.owners.len() == roots.len()
            && roots.iter().all(|path| record.owners.contains_key(*path)),
        "wrong Nix package group registration"
    );
    let store = prefix
        .parent()
        .ok_or_else(|| err!("missing group parent"))?
        .join("store");
    let group = client.replay_group(roots, &store, record.infos)?;
    let registry = Registry::open(&store)?;
    for root in group.roots() {
        registry.check_installation(&root.object, &record.owners[&root.object.store_path])?;
    }
    Ok(group)
}

// Read only after checking the independent prefix ownership proof. Authenticate
// the full original metadata locally, without consulting the network or lockfile.
pub(crate) struct Retirement {
    store: PathBuf,
    roots: Vec<(Object, String)>,
}

impl Retirement {
    pub(crate) fn load(prefix: &Path, client: &Client) -> Result<Option<Self>> {
        let Some(record) = Record::read(&prefix.join(RECORD))? else {
            return Ok(None);
        };
        ensure!(
            record.prefix == prefix && record.group.is_none(),
            "wrong Nix GC receipt"
        );
        let attempt = Self::from_record(&record, client)?;
        // Validate every generation before allowing destructive uninstall.
        attempt.check_owners()?;
        Ok(Some(attempt))
    }

    fn check_owners(&self) -> Result<()> {
        if self.roots.is_empty() {
            return Ok(());
        }
        let registry = Registry::open(&self.store)?;
        for (object, id) in &self.roots {
            registry.check_installation(object, id)?;
        }
        Ok(())
    }

    // A still-present prefix is independent evidence of use, even if an
    // interrupted retirement already moved the corresponding registry ID.
    pub(super) fn objects(self) -> impl Iterator<Item = Object> {
        self.roots.into_iter().map(|(object, _)| object)
    }

    fn from_record(record: &Record, client: &Client) -> Result<Self> {
        let parent = record
            .prefix
            .parent()
            .ok_or_else(|| err!("missing Nix prefix parent"))?;
        // Authenticate the journal even when the store is unavailable.
        // A completed publication or removal needs no registry access.
        let store = parent.join("store");
        let mut roots = Vec::new();
        for (path, id) in &record.owners {
            let object = client
                .resolve(path, |key| replay(&record.infos, key))?
                .into_iter()
                .next()
                .ok_or_else(|| err!("empty Nix closure"))?;
            roots.push((object, id.clone()));
        }
        Ok(Self { store, roots })
    }

    // Only after durable unpublication. Keep the local marker for retries
    // until every matching generation has retired successfully.
    pub(crate) fn finish(&self) -> Result<()> {
        // A reservation that never registered anything needs no registry.
        if self.roots.is_empty() {
            return Ok(());
        }
        retire_all(
            &Registry::open(&self.store)?,
            self.roots.iter().map(|(root, id)| (root, id)),
        )
    }
}

// The group writer lock must span the publication check, retirement,
// directory cleanup and removal of this journal.
pub(crate) struct GroupJournal {
    record: Record,
    reservation: Reservation,
    retirement: Retirement,
}

impl GroupJournal {
    fn read(path: &Path) -> Result<Option<(Record, Reservation)>> {
        let Some(mut record) = Record::read(path)? else {
            return Ok(None);
        };
        let reservation = record
            .group
            .take()
            .ok_or_else(|| err!("missing Nix group reservation"))?;
        ensure!(
            reservation.journal == path && record.prefix.parent() == path.parent(),
            "wrong Nix group journal"
        );
        Ok(Some((record, reservation)))
    }

    // Allocation can only exclude a name. It never needs to authenticate
    // a different group's owners or take its writer lock.
    pub(crate) fn pending_prefix(path: &Path) -> Result<Option<PathBuf>> {
        Ok(Self::read(path)?.and_then(|(record, reservation)| {
            matches!(reservation.state, Phase::Registered | Phase::Retired).then_some(record.prefix)
        }))
    }

    pub(crate) fn open(path: &Path, client: &Client) -> Result<Option<Self>> {
        let Some((record, reservation)) = Self::read(path)? else {
            return Ok(None);
        };
        let retirement = Retirement::from_record(&record, client)?;
        Ok(Some(Self {
            record,
            reservation,
            retirement,
        }))
    }

    pub(crate) fn prefix(&self) -> &Path {
        &self.record.prefix
    }

    pub(crate) fn retired(&self) -> bool {
        self.reservation.state != Phase::Registered
    }

    pub(crate) fn detached(&self) -> bool {
        self.reservation.state == Phase::Detached
    }

    pub(crate) fn absent(&self) -> bool {
        self.reservation.state == Phase::Absent
    }

    // Reserved before payload, interrupted before the first registration.
    pub(crate) fn unregistered(&self) -> bool {
        self.record.owners.is_empty()
    }

    pub(crate) fn reserved(&self, meta: &fs::Metadata) -> bool {
        meta.is_dir() && self.reservation.inode == meta.ino()
    }

    pub(crate) fn check_directory(&self, meta: &fs::Metadata) -> Result<()> {
        ensure!(self.reserved(meta), "Nix package reservation changed");
        Ok(())
    }

    // A receipt can outlive its prefix. Only discard the journal when the
    // original directory retains a separate copy of every registration or
    // the published directory is durably gone and its IDs have been retired.
    pub(crate) fn recover_published<'a>(
        self,
        parent: &Path,
        selected: impl Iterator<Item = &'a str>,
    ) -> Result<()> {
        let paths = selected.collect::<std::collections::BTreeSet<_>>();
        ensure!(
            self.record.owners.keys().map(String::as_str).eq(paths),
            "wrong published Nix package owners"
        );
        let root = self.prefix();
        match root.symlink_metadata() {
            Ok(meta) => {
                self.check_directory(&meta)?;
                private(root)?;
                let local = Record::read(&root.join(RECORD))?
                    .ok_or_else(|| err!("missing published Nix registration"))?;
                ensure!(
                    !self.retired()
                        && local.group.is_none()
                        && local.prefix == root
                        && local.owners == self.record.owners
                        && local.infos == self.record.infos,
                    "published Nix registration changed"
                );
                self.check_directory(&root.symlink_metadata()?)?;
                return Ok(());
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        self.retire_missing(parent)
    }

    // The name may be occupied by a different directory. Only the
    // original inode matters for absence. Never follow a link
    // or drop registrations when the reservation moved to a sibling.
    fn check_missing(&self, parent: &Path) -> Result<()> {
        for entry in parent.read_dir()? {
            ensure!(
                !self.reserved(&entry?.metadata()?),
                "Nix package reservation moved"
            );
        }
        match self.prefix().symlink_metadata() {
            Ok(meta) => ensure!(
                meta.is_dir() && !self.reserved(&meta),
                "Nix package reservation reappeared"
            ),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        Ok(())
    }

    pub(crate) fn retire_missing(mut self, parent: &Path) -> Result<()> {
        if self.detached() || self.absent() {
            return Ok(());
        }
        self.check_missing(parent)?;
        if !self.retired() {
            self.retirement.check_owners()?;
        }
        sync_dir(parent)?;
        self.check_missing(parent)?;
        if !self.retired() {
            self.retirement.finish()?;
        }
        self.persist(Phase::Absent)
    }

    fn persist(&mut self, state: Phase) -> Result<()> {
        self.reservation.state = state;
        self.record.group = Some(self.reservation.clone());
        self.record.save(&self.reservation.journal, false)
    }

    fn sync_parent(&self) -> Result<()> {
        sync_dir(
            self.prefix()
                .parent()
                .ok_or_else(|| err!("missing Nix group parent"))?,
        )
    }

    pub(crate) fn retire(&mut self) -> Result<()> {
        if self.retired() {
            // A preceding rename may be visible but not durable yet.
            return self.sync_parent();
        }
        self.retirement.finish()?;
        self.persist(Phase::Retired)
    }

    // The short name can be reused immediately after rename. From here on
    // recovery must only inspect the private name under this group lock.
    pub(crate) fn detach(&mut self, target: &Path, renamed: bool) -> Result<()> {
        self.retire()?;
        if !renamed {
            self.check_directory(&self.prefix().symlink_metadata()?)?;
            rename_new(self.prefix(), target)?;
        }
        self.check_directory(&target.symlink_metadata()?)?;
        if !self.detached() {
            self.sync_parent()?;
            self.persist(Phase::Detached)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn unreadable_narinfos_load_as_empty() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(format!("{}.json", "a".repeat(64)));
        let infos = Infos::from([("k.narinfo".to_owned(), "v".to_owned())]);
        save_infos(&path, &infos)?;
        assert_eq!(load_infos(&path)?, infos);
        fs::write(&path, b"{\"k.nar")?;
        assert!(load_infos(&path)?.is_empty());
        Ok(())
    }

    #[test]
    fn installs_check_the_pin_and_keep_each_narinfo() -> Result<()> {
        use crate::backend::nix_backend::install::tests::signed_fixture;
        use jdix_lib::nix::catalog::InstallRecord;
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let registry = registry(&tmp.path().canonicalize()?.join("store"))?;
        let (client, path, info, nar) = signed_fixture()?;
        let key = jdix_lib::narinfo_path(path).unwrap();
        let requests = Mutex::new(Vec::new());
        let fetch = |key: &str| {
            requests.lock().unwrap().push(key.to_owned());
            Ok(if key.ends_with(".narinfo") {
                info.as_bytes()
            } else {
                nar.as_slice()
            })
        };
        let mut pin: InstallRecord = serde_json::from_value(serde_json::json!({
            "resolution": {
                "tool": "example", "version": "1", "system": "x86_64-linux",
                "flake": { "type": "github", "owner": "fixture", "repo": "tools", "rev": "a".repeat(40) },
                "attr": "example", "output": "out", "store_path": path,
            },
            "narinfo_sha256": "0".repeat(64),
            "max_prefix_bytes": 32,
        }))?;
        // A narinfo with a valid signature is still not the pinned one.
        let mut infos = Infos::new();
        let error = install(&registry, &client, path, Some(&pin), &mut infos, fetch)
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("does not match the signed catalog"));
        assert_eq!(*requests.lock().unwrap(), std::slice::from_ref(&key));

        pin.narinfo_sha256 = hex::encode(Sha256::digest(info.as_bytes()));
        drop(install(
            &registry,
            &client,
            path,
            Some(&pin),
            &mut infos,
            fetch,
        )?);
        assert_eq!(infos, Infos::from([(key.clone(), info.clone())]));
        // The first attempt left its narinfo in the map, so this one only
        // needed the archive. Callers write the map to disk after a
        // successful install.
        assert_eq!(requests.lock().unwrap().len(), 2);
        Ok(())
    }

    #[test]
    fn atomic_publication_preserves_existing_names_and_rejects_extra_links() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("group.registering");
        let pending = tempfile::NamedTempFile::new_in(dir.path())?;
        fs::write(pending.path(), b"original")?;
        let source = pending.path().to_owned();
        publish_new(pending, &path)?;
        assert!(!source.exists());
        assert_eq!(path.symlink_metadata()?.nlink(), 1);
        assert!(publish_new(tempfile::NamedTempFile::new_in(dir.path())?, &path).is_err());
        assert_eq!(fs::read(&path)?, b"original");
        fs::hard_link(&path, dir.path().join("alias"))?;
        let error = Record::read(&path).err().unwrap();
        assert!(error.to_string().contains("unsafe Nix GC receipt"));
        assert_eq!(path.symlink_metadata()?.nlink(), 2);
        Ok(())
    }
}
