//! Locked cleanup of regular stores. A prefix is evidence to keep an
//! object. No prefix, slot, receipt or flake cache is a deletion target.
use super::{
    NixRoot, check_locked_directory, leftover_hint, open_directory, owned_by_mise, private,
    short_root, validate_root,
};
use crate::config::Settings;
use crate::dirs;
use jdix_lib::nix::{
    Client, Object,
    gc::{Collected, Registry, Root, RootKind},
};
use jdx_err::{Result, WrapErr, ensure};
use std::fs::{self, File};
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

const GRACE: u64 = 7 * 24 * 60 * 60;
const BATCH: usize = 32;

impl NixRoot {
    /// Only for dedicated managed roots. External consumers must participate
    /// in the same registry from before lookup through their last use.
    pub fn prune_store(dry_run: bool) -> Result<()> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        ensure!(
            std::env::var_os("MISE_NIX_ROOT").is_none(),
            "cannot collect a custom MISE_NIX_ROOT"
        );
        // First, as it works on every file system, and what killed a build also stops the rest.
        remove_unfinished_builds(&dirs::DATA, &short_root()?, dry_run)?;
        let client = Client::default();
        let purpose = Purpose::Cleanup(check_volume);
        let stores = Stores::lock(&dirs::DATA, &short_root()?, &client, purpose)?;
        if stores.managed.is_empty() {
            info!("No managed Nix store found");
        }
        for store in &stores.managed {
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            let path = store.path.display();
            let found = if dry_run {
                let found = store
                    .preview(&client, now)
                    .wrap_err_with(|| format!("cannot verify Nix inventory at {path}"))?;
                info!(
                    "{path} [dryrun] up to {} unused Nix objects. A cleanup without --dry-run removes those that an earlier one saw unused at least 7 days before, up to {BATCH} per run",
                    found.objects
                );
                found
            } else {
                let found = store
                    .reclaim(&client, now)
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

fn remove_unfinished_builds(data: &Path, short: &Path, dry_run: bool) -> Result<()> {
    if !present(data)? {
        return Ok(());
    }
    let data = data.canonicalize()?;
    for root in [data.join("nix"), short.to_owned()] {
        let local = root.join("runtime/local");
        if root.is_symlink() || !present(&local)? || !owned_by_mise(&root, &data) {
            continue;
        }
        // Not through a link, which could lead to files of the user.
        if let Err(err) = private(&root.join("runtime")).and_then(|()| private(&local)) {
            warn!("not looking for unfinished local Nix builds: {err:#}");
            continue;
        }
        let count = super::super::flake::remove_unfinished(&local, dry_run)?;
        if count > 0 {
            let done = if dry_run { "[dryrun]" } else { "removed" };
            info!("{} {done} unfinished builds: {count}", root.display());
        }
    }
    Ok(())
}

fn removed(count: usize) -> String {
    if count >= BATCH {
        format!("{count} Nix objects, the most for one run. Another run may remove more")
    } else {
        format!(
            "{count} Nix objects. An unused one stays until 7 days after a cleanup first saw it unused"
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
    /// (tests pass a check that accepts their tmpfs), and it needs every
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
    receipts: Option<Vec<Object>>,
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
        let receipts = receipts::scan(path, client, deadline)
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
        Ok(receipts
            .iter()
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

    fn reclaim(&self, client: &Client, now: u64) -> Result<Collected> {
        self.reclaim_batch(client, now, BATCH)
    }

    /// An object that fails its check is kept and listed, and the rest is
    /// removed. An unreadable record, root or lock still ends the pass.
    fn reclaim_batch(&self, client: &Client, now: u64, limit: usize) -> Result<Collected> {
        // Host locks still exclude every prefix change. The registry freshly
        // authenticates inventory, pins, applications and leases under its
        // own exclusive lock. Never pass a preview to the writer.
        self.registry
            .collect(client, now, GRACE, limit, || self.roots())
            .map_err(crate::backend::nix_backend::gc::name_repair)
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

/// Whether cleanup can trust the inode numbers of this file system.
pub(super) fn can_clean_up(volume: &nix::sys::statfs::Statfs) -> bool {
    #[cfg(target_os = "linux")]
    {
        use nix::sys::statfs::{EXT4_SUPER_MAGIC, FsType};
        // nix leaves XFS_SUPER_MAGIC out on musl, so spell out the magic
        // ("XFSB") to keep the musl release targets building.
        const XFS_SUPER_MAGIC: FsType = FsType(0x5846_5342);
        matches!(volume.filesystem_type(), EXT4_SUPER_MAGIC | XFS_SUPER_MAGIC)
    }
    #[cfg(target_os = "macos")]
    {
        volume.filesystem_type_name() == "apfs"
    }
}

fn check_volume(path: &Path, parent: &File) -> Result<()> {
    let volume = nix::sys::statfs::fstatfs(parent)?;
    #[cfg(target_os = "linux")]
    {
        let mounts = fs::read("/proc/self/mountinfo")?;
        let visible = crate::linux_mounts::visible(&mounts);
        ensure!(
            !visible.is_empty() && visible.iter().all(|m| !m.mount_point.starts_with(path)),
            "cannot collect a mounted Nix root or cross a nested mount"
        );
    }
    ensure!(
        can_clean_up(&volume),
        "mise can only clean up a Nix store on ext4, XFS or APFS. {} is on another file system, \
         such as Btrfs, ZFS or the overlay of a container. Installed tools work there, but \
         unused packages stay on disk",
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
fn lock_runtime(root: &Path) -> Result<Option<File>> {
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
    for entry in fs::read_dir(&path)? {
        let marker = entry?.path();
        // Liveness is not provable here, so only a person can clear a
        // marker that an interrupted launcher left behind.
        ensure!(
            !marker
                .file_name()
                .is_some_and(|name| name.as_encoded_bytes().starts_with(b".mise-running-")),
            "unfinished Nix workload, skipping cleanup. Once every program mise ran \
             from the Nix store has exited, whichever mise command started it and \
             including anything those programs started, remove {} and retry",
            marker.display()
        );
    }
    Ok(Some(guard))
}
