//! Locked cleanup of regular stores. A prefix is evidence to keep an
//! object. No prefix, slot, receipt or flake cache is a deletion target.
use super::{
    NixRoot, check_locked_directory, leftover_hint, open_directory, owned_by_mise, private,
    short_root, validate_root,
};
use crate::config::Settings;
use crate::daemons::prune::human_size;
use crate::dirs;
#[cfg(target_os = "linux")]
use jdix_lib::nix::gc::{FilesystemSupport, filesystem_support};
use jdix_lib::nix::{
    Client,
    gc::{Collected, Entry, Inventory, Registry, Root, RootKind},
};
use jdx_err::{Result, WrapErr, ensure, err};
#[cfg(target_os = "linux")]
use nix::sys::statfs::FsType;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub(in crate::backend::nix_backend) mod automatic;
mod kept;
mod receipts;
mod repair;
#[cfg(test)]
mod tests;
mod unregistered;

const GRACE: u64 = 7 * 24 * 60 * 60;
const BATCH: usize = 32;
/// For messages.
const CLEANABLE: &str = if cfg!(target_os = "macos") {
    "APFS"
} else {
    "ext4, XFS, Btrfs, ZFS or F2FS, which in a container is a volume on one"
};

impl NixRoot {
    /// Only for dedicated managed roots. External consumers must participate
    /// in the same registry from before lookup through their last use.
    ///
    /// With `now`, everything goes that nothing uses, not only what an earlier cleanup saw
    /// unused 7 days before. Every lock and check is the same.
    pub fn prune_store(dry_run: bool, now: bool) -> Result<()> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        ensure!(
            std::env::var_os("MISE_NIX_ROOT").is_none(),
            "cannot collect a custom MISE_NIX_ROOT"
        );
        // First, as this works on every file system.
        let builds = super::super::flake::collect_local_builds(dry_run, now);
        // An error there is no reason to keep the unused objects of a store.
        let store = Self::prune_objects((dry_run, now), *builds.as_ref().unwrap_or(&true));
        both(builds.map(drop), store)
    }

    /// With `builds`, there are local builds, so a missing store is nothing to mention.
    fn prune_objects((dry_run, now): (bool, bool), builds: bool) -> Result<()> {
        let client = Client::default();
        let purpose = Purpose::Cleanup(check_volume);
        let stores = Stores::lock(&dirs::DATA, &short_root()?, &client, purpose)?;
        if stores.managed.is_empty() && !builds {
            info!("No managed Nix store found");
        }
        for store in &stores.managed {
            let unfinished = store.receipts.as_ref().map(|r| r.unfinished.as_slice());
            if let Some(text) = unregistered::unfinished_text(unfinished.unwrap_or_default()) {
                info!("{text}");
            }
            store.warn_unclear();
            let time = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            let path = store.path.display();
            let found = if dry_run {
                let found = store
                    .preview(&client, time)
                    .wrap_err_with(|| format!("cannot verify Nix inventory at {path}"))?;
                if now {
                    for (name, size) in store.unused(&client, time, &found) {
                        info!("{path} [dryrun] {name} ({})", human_size(size));
                    }
                    info!("{path} [dryrun] {}", total(&found));
                    store.warn_kept(&client, &found);
                    continue;
                }
                info!(
                    "{path} [dryrun] up to {} unused Nix objects. A cleanup without --dry-run removes those that an earlier one saw unused at least 7 days before, up to {BATCH} per run",
                    found.objects
                );
                found
            } else if now {
                let found = store
                    .reclaim_all(&client, time)
                    .wrap_err_with(|| format!("cannot complete Nix cleanup at {path}"))?;
                info!("{path} removed {}", total(&found));
                found
            } else {
                let found = store
                    .reclaim(&client, time)
                    .wrap_err_with(|| format!("cannot complete Nix cleanup at {path}"))?;
                info!("{path} removed {}", removed(found.objects));
                found
            };
            // A warning, not a failure: everything else was cleaned up, as
            // `mise prune` does when it can't read a project's config.
            store.warn_kept(&client, &found);
        }
        Ok(())
    }
}

/// Tools share files with the store, so less can become free.
fn total(found: &Collected) -> String {
    format!(
        "{} unused Nix objects, up to {}",
        found.objects,
        human_size(found.nar_bytes)
    )
}

/// With both errors in one, as a warning is not shown with --quiet. What stops both, such as a
/// marker in the store, is said once, as the command in it only works once.
fn both(first: Result<()>, second: Result<()>) -> Result<()> {
    match (first, second) {
        (Err(first), Err(second)) if format!("{first:#}").contains(&format!("{second:#}")) => {
            Err(first)
        }
        (Err(first), Err(second)) => Err(err!("{first:#}\n{second:#}")),
        (first, second) => first.and(second),
    }
}

fn removed(count: usize) -> String {
    if count >= BATCH {
        format!("{count} Nix objects, the most for one run. Another run may remove more")
    } else {
        format!(
            "{count} Nix objects. An unused one stays until 7 days after a cleanup first saw it unused, or until you run this with --now"
        )
    }
}

fn present(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn exclusive(path: &Path) -> Result<File> {
    let file = open_directory(path)?;
    // Installs and running flake shells hold this lock shared.
    super::removal::try_lock_exclusive(&file, path)?;
    check_locked_directory(&file, path)?;
    Ok(file)
}

/// What a caller locks the stores for.
#[derive(Clone, Copy)]
enum Purpose {
    /// Cleanup trusts inode numbers across runs, so it checks the volume
    /// (tests pass a check that accepts any), and it needs every
    /// receipt as a root.
    Cleanup(fn(&Path, &File) -> Result<()>),
    /// Repair takes the same locks to set one object aside. It reads no
    /// receipts, so an edited package group elsewhere cannot block it, and
    /// compares inodes only within one run, so any volume will do.
    Repair,
}

#[derive(Default)]
struct Stores {
    managed: Vec<Store>,
    _data: Option<File>,
}

impl Stores {
    // Match publication and implode order. Lock and validate BOTH possible
    // locations before starting. Never bootstrap a registry or follow a link
    // supplied by the data directory to discover another cleanup target.
    fn lock(data: &Path, short: &Path, client: &Client, purpose: Purpose) -> Result<Self> {
        if !present(data)? {
            return Ok(Self::default());
        }
        let data = data.canonicalize()?;
        let guard = exclusive(&data)?;
        let meta = guard.metadata()?;
        ensure!(
            meta.uid() == nix::unistd::geteuid().as_raw() && meta.mode() & 0o022 == 0,
            "insecure mise data directory"
        );
        let mut managed = Vec::new();
        let catalog = data.join("nix");
        if catalog.is_symlink() {
            ensure!(
                catalog.read_link()? == short && present(short)?,
                "unexpected Nix store link"
            );
        } else if present(&catalog)? {
            managed.extend(Store::open(&data, &catalog, client, purpose)?);
        }
        if present(short)? {
            managed.extend(Store::open(&data, short, client, purpose)?);
        }
        Ok(Self {
            managed,
            _data: Some(guard),
        })
    }
}

struct Store {
    path: PathBuf,
    registry: Registry,
    /// None when locked for repair, which must never reclaim.
    receipts: Option<receipts::Receipts>,
    _runtime: Option<File>,
    _parent: File,
}

impl Store {
    fn open(data: &Path, path: &Path, client: &Client, purpose: Purpose) -> Result<Option<Self>> {
        validate_root(path)?;
        let parent = exclusive(path)?;
        let volume = match purpose {
            Purpose::Cleanup(volume) => Some(volume),
            Purpose::Repair => None,
        };
        if !Self::validate(data, path, volume, &parent)? {
            lock_runtime(path)?;
            return Ok(None);
        }
        match purpose {
            Purpose::Cleanup(_) => Self::locked(path, client, parent, None),
            Purpose::Repair => Self::unscanned(path, parent),
        }
        .map(Some)
    }

    fn validate(
        data: &Path,
        path: &Path,
        volume: Option<fn(&Path, &File) -> Result<()>>,
        parent: &File,
    ) -> Result<bool> {
        ensure!(
            !data.starts_with(path) && owned_by_mise(path, data),
            "unowned Nix root at {}{}",
            path.display(),
            leftover_hint(path, data).map_or(String::new(), |hint| format!(". {hint}"))
        );
        let owner = path.join(".mise-data").symlink_metadata()?;
        ensure!(
            owner.nlink() == 1 && owner.uid() == nix::unistd::geteuid().as_raw(),
            "invalid Nix root marker"
        );
        let store = path.join("store");
        let marker = path.join(".mise-gc-v1");
        if !present(&marker)? && !present(&store)? {
            return Ok(false);
        }
        if let Some(volume) = volume {
            volume(path, parent)?;
        }
        let meta = marker
            .symlink_metadata()
            .wrap_err_with(|| format!("cannot verify {}", marker.display()))?;
        ensure!(
            meta.is_file()
                && meta.nlink() == 1
                && meta.len() == 0
                && meta.uid() == nix::unistd::geteuid().as_raw(),
            "invalid Nix GC marker"
        );
        Ok(true)
    }

    fn locked(
        path: &Path,
        client: &Client,
        parent: File,
        deadline: Option<Instant>,
    ) -> Result<Self> {
        let mut store = Self::unscanned(path, parent)?;
        let receipts = receipts::scan(path, &store.registry, client, deadline)
            .wrap_err_with(|| format!("cannot verify Nix owners at {}", path.display()))?;
        store.receipts = Some(receipts);
        Ok(store)
    }

    /// Locked, with the registry open, but without reading any receipt.
    fn unscanned(path: &Path, parent: File) -> Result<Self> {
        let runtime = lock_runtime(path)?;
        let store = path.join("store");
        let registry = Registry::open(&store)
            .wrap_err_with(|| format!("cannot open Nix registry at {}", store.display()))?;
        Ok(Self {
            path: path.to_owned(),
            registry,
            receipts: None,
            _runtime: runtime,
            _parent: parent,
        })
    }

    fn roots(&self) -> io::Result<Vec<Root<'_>>> {
        let receipts = self.receipts.as_ref().ok_or_else(|| {
            io::Error::other("the Nix store was locked without its receipts, so cannot be cleaned")
        })?;
        Ok((receipts.objects.iter())
            .map(|object| Root {
                kind: RootKind::Receipt,
                store_path: &object.store_path,
                nar_hash: &object.nar_hash,
            })
            .collect())
    }

    /// What a cleanup could remove, ignoring grace, so an upper bound. Leaves
    /// the grace history as it is.
    fn preview(&self, client: &Client, now: u64) -> Result<Collected> {
        self.registry
            .preview_collect(client, now, || self.roots())
            .map_err(crate::backend::nix_backend::gc::name_repair)
    }

    /// The names and sizes of what [Self::preview] `found`. Empty if they can't be told, as
    /// jdix lists nothing in a store with a damaged object.
    fn unused(&self, client: &Client, now: u64, found: &Collected) -> Vec<(String, u64)> {
        let list = || -> io::Result<Vec<(String, u64)>> {
            let objects = self.registry.objects(client)?;
            let entries: Vec<_> = (objects.iter())
                .map(|object| Entry {
                    object,
                    unreferenced_since: None,
                })
                .collect();
            let inventory = Inventory {
                complete: true,
                entries: &entries,
                roots: &self.roots()?,
            };
            let plan = self.registry.plan(&inventory, now, 0)?;
            Ok((plan.candidate_order().ordered.iter())
                .map(|object| {
                    let name = object.store_path.rsplit('/').next().unwrap_or_default();
                    // Without the hash.
                    let name = name.split_once('-').map_or(name, |(_, name)| name);
                    (name.to_owned(), object.nar_size)
                })
                .collect())
        };
        let mut list = match list() {
            Ok(list) if list.len() == found.objects => list,
            Ok(_) => return Vec::new(),
            Err(e) => {
                debug!("cannot list the unused Nix objects: {e}");
                return Vec::new();
            }
        };
        list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        list
    }

    fn reclaim(&self, client: &Client, now: u64) -> Result<Collected> {
        self.reclaim_batch(client, now, GRACE, BATCH)
    }

    /// Without the days of grace, and until nothing is left.
    fn reclaim_all(&self, client: &Client, now: u64) -> Result<Collected> {
        let mut all = Collected::default();
        loop {
            let found = self.reclaim_batch(client, now, 0, BATCH)?;
            all.kept = found.kept;
            if found.objects == 0 {
                return Ok(all);
            }
            all.objects += found.objects;
            all.nar_bytes += found.nar_bytes;
        }
    }

    /// An object that fails its check is kept and listed, and the rest is
    /// removed. An unreadable record, root or lock still ends the pass.
    fn reclaim_batch(
        &self,
        client: &Client,
        now: u64,
        grace: u64,
        limit: usize,
    ) -> Result<Collected> {
        // Host locks still exclude every prefix change. The registry freshly
        // authenticates inventory, pins, applications and leases under its
        // own exclusive lock. Never pass a preview to the writer.
        self.registry
            .collect(client, now, grace, limit, || self.roots())
            .map_err(crate::backend::nix_backend::gc::name_repair)
    }

    /// Name the copies without a receipt that may be in use.
    fn warn_unclear(&self) {
        for unclear in self.receipts.iter().flat_map(|receipts| &receipts.unclear) {
            warn!("{}", unclear.text());
        }
    }

    /// Name what the pass that `found` it could not check. Never an error, as
    /// the pass is done.
    fn warn_kept(&self, client: &Client, found: &Collected) {
        if found.kept.is_empty() {
            return;
        }
        // The host locks are still held, so this is what the pass has seen.
        let state = || {
            Ok((
                self.registry.objects(client)?,
                self.registry.links_enabled()?,
            ))
        };
        let state: io::Result<_> = state();
        if let Err(e) = &state {
            debug!("cannot tell what needs the damaged Nix packages: {e}");
        }
        let store = self.path.join("store");
        if let Some(text) = kept::report(&store, &found.kept, state.ok().as_ref()) {
            warn!("{text}");
        }
    }
}

/// Whether an interrupted cleanup on this file system can be finished later, which needs
/// inode numbers that stay the same.
#[cfg(target_os = "linux")]
fn is_cleanable(support: FilesystemSupport, magic: FsType) -> bool {
    // jdix lists it, but nobody has tested it there.
    const BCACHEFS: FsType = FsType(0xCA45_1A4E_u32 as _);
    support.supports_reclaim() && magic != BCACHEFS
}

/// Whether cleanup works for a store in `place`, for `mise doctor`.
pub(super) fn can_clean_up(place: &Path) -> Result<bool> {
    let place = place.canonicalize()?;
    let volume = nix::sys::statfs::statfs(&place)?;
    #[cfg(target_os = "linux")]
    let supported = is_cleanable(filesystem_support(&place)?, volume.filesystem_type());
    #[cfg(target_os = "macos")]
    let supported = volume.filesystem_type_name() == "apfs";
    Ok(supported)
}

fn check_volume(path: &Path, parent: &File) -> Result<()> {
    let volume = nix::sys::statfs::fstatfs(parent)?;
    #[cfg(target_os = "linux")]
    let (supported, name) = {
        let mounts = std::fs::read("/proc/self/mountinfo")?;
        let visible = crate::linux_mounts::visible(&mounts);
        ensure!(
            !visible.is_empty() && visible.iter().all(|m| !m.mount_point.starts_with(path)),
            "cannot collect a mounted Nix root or cross a nested mount"
        );
        let name = (visible.iter())
            .filter(|mount| path.starts_with(&mount.mount_point))
            .max_by_key(|mount| mount.mount_point.as_os_str().len())
            .map_or("an unknown file system".into(), |mount| {
                mount.fstype.to_string_lossy().into_owned()
            });
        let support = filesystem_support(path)?;
        (is_cleanable(support, volume.filesystem_type()), name)
    };
    #[cfg(target_os = "macos")]
    let (supported, name) = {
        let name = volume.filesystem_type_name();
        (name == "apfs", name)
    };
    ensure!(
        supported,
        "mise can't clean up the Nix store in {}, as it is on {name}, where an interrupted cleanup \
         could not be finished safely. Installed tools work there, but unused packages stay on \
         disk. Cleanup needs a local disk with {CLEANABLE}. `mise implode` deletes all of mise's \
         data, with all tools",
        path.display()
    );
    #[cfg(target_os = "macos")]
    ensure!(
        path.join("store").symlink_metadata()?.dev() == parent.metadata()?.dev(),
        "mise can't clean up the Nix store in {}, as its store folder is on another volume",
        path.display()
    );
    Ok(())
}

// A workload may outlive its supervisor. Only the launcher can clear its
// marker after confirmed exit. Never rely on a PID, elapsed time or Drop.
pub(in crate::backend::nix_backend) fn lock_runtime(root: &Path) -> Result<Option<File>> {
    let runtime = root.join("runtime");
    if !present(&runtime)? {
        return Ok(None);
    }
    private(&runtime)?;
    let path = runtime.join("store");
    // Holds the workload markers. A runtime directory without it, as an
    // interrupted repair can leave, has none: the flake runtime creates it
    // before any workload starts.
    if !present(&path)? {
        return Ok(None);
    }
    private(&path)?;
    let guard = exclusive(&path)?;
    super::super::flake::check_no_markers(
        &path,
        Some(&guard),
        "the Nix store can't be cleaned up",
    )?;
    Ok(Some(guard))
}
