use super::super::{create_root, link_short_root, lock_publication, open_root};
use super::*;
use crate::backend::nix_backend::{
    gc,
    install::tests::{signed_at, signed_fixture},
};
use jdix_lib::nix::Object;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};

struct Fixture {
    _tmp: tempfile::TempDir,
    data: PathBuf,
    short: PathBuf,
    registry: Registry,
    client: Client,
    object: Object,
    payload: PathBuf,
    /// The metadata of what [Self::add] installed.
    infos: std::cell::RefCell<BTreeMap<String, String>>,
}

impl Fixture {
    fn new() -> Result<Self> {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let data = tmp.path().canonicalize()?;
        let short = data.join(".mpkg");
        create_root(&short, &data, false)?;
        let store = short.join("store");
        let registry = gc::registry(&store)?;
        let (client, logical, info, nar) = signed_fixture()?;
        let install = registry.install(&client, logical, |key| {
            Ok(if key.ends_with(".narinfo") {
                info.as_bytes()
            } else {
                nar.as_slice()
            })
        })?;
        let object = install.root().clone();
        drop(install);
        let payload = store.join(logical.strip_prefix("/nix/store/").unwrap());
        Ok(Self {
            _tmp: tmp,
            data,
            short,
            registry,
            client,
            object,
            payload,
            infos: Default::default(),
        })
    }

    // Exercise the transaction on disposable files even on CI's tmpfs.
    fn lock(&self) -> Result<Stores> {
        Stores::lock(
            &self.data,
            &self.short,
            &self.client,
            Purpose::Cleanup(|_, _| Ok(())),
        )
    }

    fn collect(&self, now: u64) -> Result<usize> {
        Ok(self.lock()?.managed[0].reclaim(&self.client, now)?.objects)
    }
}

#[test]
fn an_error_of_the_builds_and_one_of_the_store_are_both_returned() {
    let text = |result: Result<()>| result.unwrap_err().to_string();
    let (builds, store) = (|| Err(err!("builds")), || Err(err!("store")));
    assert_eq!(text(both(builds(), store())), "builds\nstore");
    assert_eq!(text(both(builds(), Ok(()))), "builds");
    assert_eq!(text(both(Ok(()), store())), "store");
    assert!(both(Ok(()), Ok(())).is_ok());
}

#[test]
fn preview_is_read_only_and_late_use_restarts_grace() -> Result<()> {
    let f = Fixture::new()?;
    let stores = f.lock()?;
    let store = &stores.managed[0];
    assert_eq!(store.preview(&f.client, 1)?.objects, 1);
    assert!(!f.short.join("store/.mise-pkg-roots-v1/grace-v1").exists());
    assert_eq!(store.reclaim(&f.client, GRACE + 1)?.objects, 0);
    let lease = f.registry.lease(&f.object)?;
    assert_eq!(store.reclaim(&f.client, 2 * GRACE + 1)?.objects, 0);
    drop(lease);
    drop(stores);
    assert_eq!(f.collect(3 * GRACE)?, 0);
    drop(f.registry.lease(&f.object)?);
    assert_eq!(f.collect(4 * GRACE)?, 0);
    assert_eq!(f.collect(5 * GRACE - 1)?, 0);
    assert_eq!(fs::read(&f.payload)?, b"data");
    assert_eq!(f.collect(5 * GRACE)?, 1);
    assert!(!f.payload.exists());
    assert_eq!(f.collect(6 * GRACE)?, 0);
    Ok(())
}

#[test]
fn external_owners_and_interrupted_launch_survive_reopen() -> Result<()> {
    for mode in ["pin", "install", "application"] {
        let f = Fixture::new()?;
        assert_eq!(f.collect(1)?, 0);
        match mode {
            "pin" => f.registry.pin(&f.object)?,
            "install" => {
                f.registry.record_installation(&f.object)?;
            }
            _ => {
                let _interrupted = f.registry.start_application(&f.object)?;
            }
        }
        assert_eq!(f.collect(2 * GRACE)?, 0);
        assert_eq!(f.collect(4 * GRACE)?, 0);
        assert_eq!(fs::read(&f.payload)?, b"data");
    }
    Ok(())
}

#[test]
fn local_prefix_still_protects_a_retired_id_and_invalid_proof_blocks_cleanup() -> Result<()> {
    let f = Fixture::new()?;
    let prefix = f.short.join("ab");
    fs::DirBuilder::new().mode(0o700).create(&prefix)?;
    fs::write(prefix.join(".owner"), b"/slot")?;
    let (_, logical, info, _) = signed_fixture()?;
    let mut infos = gc::Infos::new();
    let install = gc::install(&f.registry, &f.client, logical, None, &mut infos, |_| {
        Ok(info.as_bytes())
    })?;
    gc::publish(&f.registry, &[install], &infos, &prefix, None, || Ok(()))?;
    let record = prefix.join(gc::RECORD);
    let original = fs::read(&record)?;
    gc::Retirement::load(&prefix, &f.client)?
        .unwrap()
        .finish()?;
    assert_eq!(f.lock()?.managed[0].preview(&f.client, 1)?.objects, 0);
    assert_eq!(f.collect(1)?, 0);
    assert_eq!(f.collect(2 * GRACE)?, 0);
    // A large relocated tool is not part of the rehash or a GC target.
    let copy = prefix.join("r");
    fs::create_dir(&copy)?;
    let untouched = copy.join("large");
    File::create_new(&untouched)?.set_len(1025 << 20)?;
    let created = f.enroll()?;
    assert_eq!(f.automatic(created + DAY)?, 0);
    assert_eq!(f.automatic(created + DAY * 10)?, 0);
    assert_eq!(untouched.metadata()?.len(), 1025 << 20);
    assert_eq!(fs::read(&record)?, original);
    fs::write(&record, b"broken")?;
    assert!(f.automatic(created + DAY * 11).is_err());
    assert!(f.collect(4 * GRACE).is_err());
    fs::remove_file(&record)?;
    assert!(f.collect(4 * GRACE).is_err());
    assert_eq!(fs::read(&f.payload)?, b"data");
    Ok(())
}

#[test]
fn both_managed_roots_exclude_readers_and_uncertain_launches() -> Result<()> {
    let f = Fixture::new()?;
    let reader = lock_publication(&f.data)?;
    assert!(f.lock().is_err());
    drop(reader);
    let reader = open_root(&f.short, &f.data, false)?;
    assert!(f.lock().is_err());
    drop(reader);
    link_short_root(&f.data, &f.short)?;
    assert_eq!(f.lock()?.managed.len(), 1);
    let catalog = f.data.join("nix");
    fs::remove_file(&catalog)?;
    symlink(&f.data, &catalog)?;
    assert!(f.lock().is_err());
    fs::remove_file(&catalog)?;
    create_root(&catalog, &f.data, false)?;
    gc::registry(&catalog.join("store"))?;
    let runtime = f.short.join("runtime/store");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&runtime)?;
    let reader = File::open(&runtime)?;
    reader.lock_shared()?;
    let busy = f.lock().err().expect("a reader must block cleanup");
    assert!(busy.to_string().contains("another command is using"));
    drop(reader);
    let marker = runtime.join(".mise-running-unknown");
    fs::write(&marker, b"")?;
    let blocked = format!("{:?}", f.lock().err().expect("marker must block cleanup"));
    // The error names the marker so a person can clear a stale one.
    assert!(blocked.contains(&marker.display().to_string()));
    assert!(marker.exists());
    fs::remove_file(marker)?;
    let locked = f.lock()?;
    assert_eq!(locked.managed.len(), 2);
    for path in [&f.data, &f.short, &catalog, &runtime] {
        assert!(File::open(path)?.try_lock_shared().is_err());
    }
    drop(locked);
    fs::write(f.short.join("package-test.registering"), b"partial")?;
    assert!(f.lock().is_err());
    fs::remove_file(f.short.join("package-test.registering"))?;
    // A detached prefix can remain after a crash during recovery.
    fs::DirBuilder::new()
        .mode(0o700)
        .create(f.short.join("package-test.removing"))?;
    assert!(f.lock().is_err());
    assert_eq!(fs::read(&f.payload)?, b"data");
    Ok(())
}

#[test]
fn interrupted_removal_or_reservation_does_not_block_cleanup() -> Result<()> {
    let f = Fixture::new()?;
    // Uninstall stopped after removing the owner marker but before the
    // prefix, or a package publication stopped before its first journal.
    for name in ["a".repeat(super::super::ID_LEN), "pabc".into()] {
        let residue = f.short.join(name);
        fs::DirBuilder::new().mode(0o700).create(&residue)?;
        assert_eq!(f.lock()?.managed[0].preview(&f.client, 1)?.objects, 1);
        // Any remaining entry still needs an ownership proof.
        fs::write(residue.join("payload"), b"data")?;
        assert!(f.lock().is_err());
        fs::remove_file(residue.join("payload"))?;
    }
    // An empty directory with an unknown name is still refused.
    fs::DirBuilder::new()
        .mode(0o700)
        .create(f.short.join("unknown"))?;
    assert!(f.lock().is_err());
    Ok(())
}

#[test]
fn interrupted_narinfo_save_does_not_block_cleanup() -> Result<()> {
    let f = Fixture::new()?;
    let sidecar = f.short.join(format!("{}.json", "c".repeat(64)));
    gc::save_infos(&sidecar, &gc::Infos::new())?;
    // A later save stopped after writing its staging file.
    let (_, staged) = gc::stage_infos(&f.short)?.keep()?;
    fs::write(&staged, b"{")?;
    assert_eq!(f.lock()?.managed[0].preview(&f.client, 1)?.objects, 1);
    Ok(())
}

#[test]
fn refuses_foreign_roots_and_never_bootstraps() -> Result<()> {
    let f = Fixture::new()?;
    fs::write(f.short.join(".mise-data"), b"/foreign")?;
    assert!(f.lock().is_err());
    fs::write(
        f.short.join(".mise-data"),
        f.data.as_os_str().as_encoded_bytes(),
    )?;
    let marker = f.short.join(".mise-gc-v1");
    fs::remove_file(&marker)?;
    assert!(f.lock().is_err());
    assert!(!marker.exists());
    assert_eq!(fs::read(&f.payload)?, b"data");
    Ok(())
}

impl Fixture {
    fn enroll(&self) -> Result<SystemTime> {
        automatic::enroll_fresh(&self.data, &self.short)?;
        Ok(self.short.join(automatic::MARKER).metadata()?.modified()?)
    }

    fn automatic(&self, now: SystemTime) -> Result<usize> {
        let volume = |_: &Path, _: &File| Ok(());
        Ok(automatic::run(&self.data, &self.short, &self.client, now, volume)?.objects)
    }
}

const DAY: std::time::Duration = std::time::Duration::from_secs(86400);

#[test]
fn automatic_cadence_is_per_store_and_never_substitutes_for_grace() -> Result<()> {
    let f = Fixture::new()?;
    let created = f.enroll()?;
    let history = f.short.join("store/.mise-pkg-roots-v1/grace-v1");
    let held = exclusive(&f.short)?;
    // The early path must not even try to acquire the lock.
    assert_eq!(f.automatic(created - DAY)?, 0);
    assert_eq!(
        f.automatic(created + DAY - std::time::Duration::from_secs(1))?,
        0
    );
    assert!(f.automatic(created + DAY).is_err());
    assert!(!history.exists());
    drop(held);
    assert_eq!(f.automatic(created + DAY)?, 0);
    assert!(history.is_dir());
    let held = exclusive(&f.short)?;
    assert_eq!(f.automatic(created + DAY)?, 0);
    drop(held);
    assert_eq!(f.automatic(created + DAY * 7)?, 0);
    assert_eq!(fs::read(&f.payload)?, b"data");
    assert_eq!(f.automatic(created + DAY * 8)?, 1);
    assert!(!f.payload.exists());
    Ok(())
}

#[test]
fn interrupted_enrollment_only_disables_automatic_cleanup() -> Result<()> {
    let f = Fixture::new()?;
    f.enroll()?;
    let marker = f.short.join(automatic::MARKER);
    let history = f.short.join("store/.mise-pkg-roots-v1/grace-v1");
    for len in [1, 0] {
        File::options().write(true).open(&marker)?.set_len(len)?;
        let modified = marker.metadata()?.modified()?;
        assert!(f.automatic(modified + DAY).is_err());
        assert_eq!(marker.metadata()?.modified()?, modified);
        assert_eq!(f.lock()?.managed[0].preview(&f.client, 1)?.objects, 1);
        assert!(!history.exists());
    }
    let alias = f.data.join("alias");
    fs::hard_link(&marker, &alias)?;
    assert!(f.lock().is_err());
    fs::remove_file(alias)?;
    assert_eq!(f.collect(1)?, 0);
    assert_eq!(f.collect(1 + GRACE)?, 1);
    assert!(!f.payload.exists());
    assert!(fs::read(marker)?.is_empty());
    Ok(())
}

#[test]
fn automatic_requires_fresh_enrollment_and_the_same_registry() -> Result<()> {
    let f = Fixture::new()?;
    let future = SystemTime::now() + DAY * 30;
    assert_eq!(f.automatic(future)?, 0);
    assert!(!f.short.join(automatic::MARKER).exists());
    let created = f.enroll()?;
    let marker = f.short.join(automatic::MARKER);
    let alias = f.data.join("alias");
    fs::hard_link(&marker, &alias)?;
    assert!(f.automatic(created + DAY).is_err());
    fs::remove_file(alias)?;
    let store = f.short.join("store");
    fs::rename(&store, f.data.join("displaced"))?;
    Registry::initialize(&store)?;
    assert!(f.automatic(created + DAY).is_err());
    assert!(!store.join(".mise-pkg-roots-v1/grace-v1").exists());
    assert!(automatic::enroll_fresh(&f.data, &f.short).is_err());
    assert_eq!(marker.metadata()?.modified()?, created);
    Ok(())
}

#[test]
fn automatic_goes_on_after_a_restart_changed_the_device_number() -> Result<()> {
    let f = Fixture::new()?;
    let created = f.enroll()?;
    let marker = f.short.join(automatic::MARKER);
    let original = fs::read(&marker)?;
    // Pairs of a device and an inode number.
    let write = |at: usize| -> Result<()> {
        let mut bytes = original.clone();
        for pair in bytes.chunks_mut(16) {
            pair[at] ^= 1;
        }
        fs::write(&marker, bytes)?;
        Ok(File::open(&marker)?.set_modified(created)?)
    };
    write(8)?;
    let error = f.automatic(created + DAY).unwrap_err().to_string();
    assert_eq!(error, "Nix store identity changed");
    write(0)?;
    assert_eq!(f.automatic(created + DAY)?, 0);
    assert_eq!(f.automatic(created + DAY * 8)?, 1);
    assert!(!f.payload.exists());
    Ok(())
}

#[test]
fn automatic_skips_busy_stores_and_protects_intervening_leases() -> Result<()> {
    let f = Fixture::new()?;
    let created = f.enroll()?;
    assert_eq!(f.automatic(created + DAY)?, 0);
    let due = created + DAY * 9;
    for path in [
        &f.data,
        &f.short,
        &f.short.join("store"),
        &f.short.join("store/.mise-pkg-roots-v1"),
    ] {
        let _guard = exclusive(path)?;
        assert!(f.automatic(due).is_err());
    }
    let lease = f.registry.lease(&f.object)?;
    assert_eq!(f.automatic(due)?, 0);
    drop(lease);
    assert_eq!(f.automatic(due + DAY * 8)?, 0);
    {
        let _application = f.registry.start_application(&f.object)?;
        assert_eq!(f.automatic(due + DAY * 16)?, 0);
    }
    assert_eq!(f.automatic(due + DAY * 24)?, 0);
    assert_eq!(fs::read(&f.payload)?, b"data");
    Ok(())
}

#[test]
fn over_budget_or_unknown_state_cannot_authorize_automatic_deletion() -> Result<()> {
    let f = Fixture::new()?;
    let created = f.enroll()?;
    assert_eq!(f.automatic(created + DAY)?, 0);
    let due = created + DAY * 10;
    let large = f.short.join(format!("{}.json", "a".repeat(64)));
    File::create_new(&large)?.set_len(1025 << 20)?;
    assert_eq!(f.automatic(due)?, 0);
    fs::remove_file(&large)?;
    // A skipped scan still consumes the cadence, without changing grace.
    assert_eq!(f.automatic(due)?, 0);
    // Reject oversized proofs before parsing or following a package path.
    let proof = f.short.join("package-unknown.json");
    File::create_new(&proof)?.set_len(513 << 10)?;
    assert_eq!(f.automatic(due + DAY)?, 0);
    assert_eq!(proof.metadata()?.len(), 513 << 10);
    fs::remove_file(&proof)?;
    // A group is content verified, even if a nested path looks like a tool.
    let payload = f.short.join("pabc/r");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&payload)?;
    let group = payload.join("large");
    File::create_new(&group)?.set_len(1025 << 20)?;
    assert_eq!(f.automatic(due + DAY * 2)?, 0);
    assert_eq!(group.metadata()?.len(), 1025 << 20);
    fs::remove_file(&group)?;
    fs::remove_dir(&payload)?;
    fs::remove_dir(f.short.join("pabc"))?;
    let unknown = f.short.join("unrecognized");
    fs::write(&unknown, b"foreign")?;
    assert!(f.automatic(due + DAY * 3).is_err());
    assert_eq!(fs::read(&unknown)?, b"foreign");
    assert_eq!(fs::read(&f.payload)?, b"data");
    Ok(())
}

#[test]
fn automatic_budget_does_not_charge_store_object_contents() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    // GC hashes only the objects it may remove, so large objects, as
    // directories or single files, no longer skip the automatic pass.
    let directory = root.join("store/aaaa-tree");
    fs::create_dir_all(&directory)?;
    File::create_new(directory.join("blob"))?.set_len(1025 << 20)?;
    File::create_new(root.join("store/bbbb-file"))?.set_len(1025 << 20)?;
    assert!(automatic::within_budget(root, deadline)?);
    // The root registry under the store is still signed metadata.
    let registry = root.join("store/.mise-pkg-roots-v1");
    fs::create_dir_all(&registry)?;
    File::create_new(registry.join("proof"))?.set_len(513 << 10)?;
    assert!(!automatic::within_budget(root, deadline)?);
    Ok(())
}

#[test]
fn custom_roots_and_opt_out_disable_automatic_collection() {
    let mut env = mise_util::testing::EnvVarGuard::new();
    env.remove("MISE_NIX_ROOT").remove("MISE_NIX_AUTO_GC");
    assert!(automatic::enabled());
    for value in ["0", "false", "off", "", "unknown"] {
        env.set("MISE_NIX_AUTO_GC", value);
        assert!(!automatic::enabled());
        // Opting out skips passes but still enrolls a new store, so
        // unsetting the variable later restores automatic cleanup.
        assert!(automatic::eligible());
    }
    env.set("MISE_NIX_AUTO_GC", "1")
        .set("MISE_NIX_ROOT", "/custom");
    assert!(!automatic::enabled());
    assert!(!automatic::eligible());
}

#[test]
fn bootstrap_only_enrolls_a_new_store_once() -> Result<()> {
    for preexisting in [true, false] {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let data = tmp.path().canonicalize()?;
        let root = data.join("nix");
        create_root(&root, &data, false)?;
        let store = root.join("store");
        if preexisting {
            fs::DirBuilder::new().mode(0o700).create(&store)?;
        }
        gc::registry_with(
            &store,
            |_| true,
            |path| automatic::enroll_fresh(&data, path).unwrap(),
        )?;
        // Only a store mise created lets prefixes link its files.
        assert_eq!(Registry::open(&store)?.links_enabled()?, !preexisting);
        let marker = root.join(automatic::MARKER);
        assert_eq!(marker.exists(), !preexisting);
        if !preexisting {
            fs::remove_file(&marker)?;
        }
        gc::registry_with(
            &store,
            |_| panic!("must not opt in on restart"),
            |_| panic!("must not adopt or reenroll on restart"),
        )?;
        assert!(!marker.exists());
    }
    Ok(())
}

#[test]
fn automatic_reclaim_amortizes_verification_but_runtime_blockers_win() -> Result<()> {
    let f = Fixture::new()?;
    for n in 1..=8 {
        let path = format!("/nix/store/{n:032}-extra");
        let (_, logical, info, nar) =
            crate::backend::nix_backend::install::tests::signed_at(&path)?;
        drop(f.registry.install(&f.client, logical, |key| {
            Ok(if key.ends_with(".narinfo") {
                info.as_bytes()
            } else {
                nar.as_slice()
            })
        })?);
    }
    let created = f.enroll()?;
    assert_eq!(f.automatic(created + DAY)?, 0);
    let runtime = f.short.join("runtime/store");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&runtime)?;
    let marker = runtime.join(".mise-running-interrupted");
    fs::write(&marker, b"")?;
    assert!(f.automatic(created + DAY * 9).is_err());
    assert!(marker.is_file());
    assert_eq!(f.registry.objects(&f.client)?.len(), 9);
    fs::remove_file(marker)?;
    // Simulate the charge for a 608 MiB toolchain without allocating
    // or hashing it in unit tests. Never treat the sidecar as a target.
    let sidecar = f.short.join(format!("{}.json", "b".repeat(64)));
    File::create_new(&sidecar)?.set_len(608 << 20)?;
    let local = f.short.join("runtime/local");
    fs::create_dir(&local)?;
    let pin = local.join("generation");
    File::create_new(&pin)?.set_len(1025 << 20)?;
    assert_eq!(f.automatic(created + DAY * 10)?, 8);
    assert_eq!(f.automatic(created + DAY * 10)?, 0);
    assert_eq!(f.registry.objects(&f.client)?.len(), 1);
    assert_eq!(f.automatic(created + DAY * 11)?, 1);
    assert!(f.registry.objects(&f.client)?.is_empty());
    assert_eq!(pin.metadata()?.len(), 1025 << 20);
    assert_eq!(sidecar.metadata()?.len(), 608 << 20);
    Ok(())
}

#[test]
fn automatic_rechecks_each_candidate_and_never_uses_a_skipped_scan() -> Result<()> {
    let f = Fixture::new()?;
    let created = f.enroll()?;
    assert_eq!(f.automatic(created + DAY)?, 0);
    let store = f.short.join("store");
    // Too many direct children to even open an inventory. On a later
    // attempt below the cap, unknown children must still block sweeping.
    for n in 0..127 {
        File::create_new(store.join(format!("unknown-{n}")))?;
    }
    assert_eq!(f.automatic(created + DAY * 8)?, 0);
    fs::remove_file(store.join("unknown-0"))?;
    assert!(f.automatic(created + DAY * 9).is_err());
    assert!(store.join("unknown-1").exists());
    assert_eq!(fs::read(&f.payload)?, b"data");
    Ok(())
}

#[test]
fn repair_locks_without_the_receipts_cleanup_needs() -> Result<()> {
    let f = Fixture::new()?;
    // A package group that no longer verifies blocks cleanup, not repair.
    fs::write(f.short.join("package-edited.json"), b"broken")?;
    assert!(f.lock().is_err());
    let stores = Stores::lock(&f.data, &f.short, &f.client, Purpose::Repair)?;
    let store = &stores.managed[0];
    assert!(store.receipts.is_none());
    // Without its receipts a store must never clean.
    assert!(store.preview(&f.client, 1).is_err());
    assert!(store.reclaim(&f.client, 2 * GRACE).is_err());
    drop(stores);
    assert_eq!(fs::read(&f.payload)?, b"data");
    Ok(())
}

#[test]
fn a_cleanup_says_why_unused_objects_are_still_there() {
    for count in [0, 1, BATCH - 1] {
        let text = removed(count);
        assert!(text.starts_with(&format!("{count} Nix objects.")), "{text}");
        assert!(text.contains("7 days"), "{text}");
    }
    let text = removed(BATCH);
    assert!(text.contains("Another run may remove more"), "{text}");
}

#[cfg(target_os = "linux")]
#[test]
fn cleans_up_on_file_systems_that_keep_inode_numbers() {
    use nix::sys::statfs::{BTRFS_SUPER_MAGIC, FsType, OVERLAYFS_SUPER_MAGIC};
    let persistent = FilesystemSupport::PersistentInodes;
    assert!(is_cleanable(persistent, BTRFS_SUPER_MAGIC));
    assert!(is_cleanable(FilesystemSupport::Ephemeral, FsType(0)));
    let bcachefs = FsType(0xCA45_1A4E_u32 as _);
    assert!(!is_cleanable(persistent, bcachefs));
    let overlay = FilesystemSupport::Overlay;
    assert!(!is_cleanable(overlay, OVERLAYFS_SUPER_MAGIC));
    assert!(!is_cleanable(FilesystemSupport::Unknown, FsType(0)));
}

#[cfg(target_os = "linux")]
#[test]
fn a_refused_file_system_is_named_with_those_that_work() -> Result<()> {
    if let Ok(tmp) = tempfile::tempdir_in("/dev/shm") {
        check_volume(tmp.path(), &File::open(tmp.path())?)?;
    }
    let path = Path::new("/proc/tty");
    let error = check_volume(path, &File::open(path)?)
        .unwrap_err()
        .to_string();
    for part in ["in /proc/tty, as it is on proc,", "Btrfs", "mise implode"] {
        assert!(error.contains(part), "{error}");
    }
    Ok(())
}

#[test]
fn now_removes_everything_unused_at_once_and_nothing_else() -> Result<()> {
    let f = Fixture::new()?;
    for first in ["a", "b"] {
        for letter in "abcdfghijklmnpqrsvwxyz123456789".chars() {
            let rest = String::from(letter).repeat(31);
            f.add_hash(&format!("{first}{rest}"), &[])?;
        }
    }
    let lease = f.registry.lease(&f.object)?;
    let list = |f: &Fixture| -> Result<Vec<(String, u64)>> {
        let stores = f.lock()?;
        let store = &stores.managed[0];
        let found = store.preview(&f.client, 1)?;
        let list = store.unused(&f.client, 1, &found);
        assert_eq!(list.len(), found.objects);
        assert_eq!(
            list.iter().map(|entry| entry.1).sum::<u64>(),
            found.nar_bytes
        );
        Ok(list)
    };
    let all = |f: &Fixture| f.lock()?.managed[0].reclaim_all(&f.client, 1);
    let listed = list(&f)?;
    // More than one round.
    assert!(listed.len() > BATCH);
    assert!(
        listed
            .iter()
            .all(|(name, size)| name == "extra" && *size > 0)
    );
    // The list has not started any timer.
    assert_eq!(f.collect(1)?, 0);
    assert_eq!(all(&f)?.objects, listed.len());
    assert_eq!(fs::read(&f.payload)?, b"data");
    assert_eq!(all(&f)?.objects, 0);
    // No other mise may run.
    let reader = open_root(&f.short, &f.data, false)?;
    assert!(f.lock().is_err());
    drop((reader, lease));
    assert_eq!(all(&f)?.objects, 1);
    assert!(!f.payload.exists());
    Ok(())
}

impl Fixture {
    /// Install a package that refers to `references`, as `letter` repeated.
    fn add(&self, letter: char, references: &[&str]) -> Result<(String, PathBuf)> {
        self.add_hash(&String::from(letter).repeat(32), references)
    }

    fn add_hash(&self, hash: &str, references: &[&str]) -> Result<(String, PathBuf)> {
        let path = format!("/nix/store/{hash}-extra");
        let (_, logical, info, nar) =
            crate::backend::nix_backend::install::tests::signed_with(&path, references)?;
        // Those referred to are installed already, so only asked for by name.
        let mut infos = self.infos.borrow_mut();
        let object = self.object.store_path.as_str();
        infos.insert(
            jdix_lib::narinfo_path(object).unwrap(),
            signed_at(object)?.2,
        );
        infos.insert(jdix_lib::narinfo_path(&path).unwrap(), info);
        drop(self.registry.install(&self.client, logical, |key| {
            Ok(match infos.get(key) {
                Some(info) => info.as_bytes(),
                None => nar.as_slice(),
            })
        })?);
        let tree = self.short.join("store").join(&path["/nix/store/".len()..]);
        Ok((path, tree))
    }
}

/// Change a store file but not its size, time or mode, as a disk can.
fn damage(tree: &Path) -> Result<()> {
    let (mode, time) = (tree.metadata()?.permissions(), tree.metadata()?.modified()?);
    fs::set_permissions(tree, fs::Permissions::from_mode(0o644))?;
    fs::write(tree, b"DATA")?;
    File::options().write(true).open(tree)?.set_modified(time)?;
    fs::set_permissions(tree, mode)?;
    Ok(())
}

const WEEK: std::time::Duration = std::time::Duration::from_secs(GRACE);

fn warning(store: &Store, client: &Client, found: &Collected) -> Result<String> {
    let state = (
        store.registry.objects(client)?,
        store.registry.links_enabled()?,
    );
    let text = kept::report(&store.path.join("store"), &found.kept, Some(&state));
    let text = text.unwrap_or_default();
    // jdix's own API is of no use to a user.
    assert!(!text.contains("Registry::"), "{text}");
    Ok(text)
}

#[test]
fn a_damaged_package_is_kept_and_the_rest_is_removed() -> Result<()> {
    for linked in [false, true] {
        let f = Fixture::new()?;
        f.registry.enable_links()?;
        if linked {
            f.registry.record_links(&[&f.object])?;
        }
        let (_, unused) = f.add('1', &[])?;
        let (_, young) = f.add('2', &[])?;
        damage(&f.payload)?;
        let stores = f.lock()?;
        let store = &stores.managed[0];
        let repair = format!("run `mise nix store repair {}`", f.payload.display());

        let found = store.preview(&f.client, 1)?;
        assert_eq!((found.objects, found.kept.len()), (2, 1));
        let text = warning(store, &f.client, &found)?;
        assert!(text.contains(&repair), "{text}");
        assert!(text.contains("SHA-256 mismatch"), "{text}");
        assert!(!text.contains("newer mise installed"), "{text}");
        assert_eq!(
            text.matches(&format!("{}: ", f.payload.display())).count(),
            1
        );

        assert_eq!(store.reclaim(&f.client, 1)?.objects, 0);
        // Used since, so its seven days start again.
        let object = f.registry.objects(&f.client)?.remove(2);
        assert!(young.ends_with(object.store_path.trim_start_matches("/nix/store/")));
        drop(f.registry.lease(&object)?);
        let found = store.reclaim(&f.client, 1 + GRACE)?;
        assert_eq!((found.objects, found.kept.len()), (1, 1));
        assert!(warning(store, &f.client, &found)?.contains(&repair));
        assert!(!unused.exists() && young.exists());
        assert_eq!(fs::read(&f.payload)?, b"DATA");

        // The suggested repair helps, and later passes find nothing.
        assert!(f.registry.repair(&f.object)?);
        // The store has changed, so the seven days start again for the rest.
        assert_eq!(store.reclaim(&f.client, 1 + 2 * GRACE)?.objects, 0);
        let found = store.reclaim(&f.client, 1 + 3 * GRACE)?;
        assert_eq!((found.objects, found.kept.len()), (1, 0));
        assert_eq!(warning(store, &f.client, &found)?, "");
    }
    Ok(())
}

#[test]
fn a_damaged_package_in_use_is_neither_removed_nor_a_reason_to_stop() -> Result<()> {
    let f = Fixture::new()?;
    let (_, unused) = f.add('1', &[])?;
    f.registry.pin(&f.object)?;
    damage(&f.payload)?;
    assert_eq!(f.collect(1)?, 0);
    assert_eq!(f.collect(1 + GRACE)?, 1);
    assert!(!unused.exists());
    assert_eq!(fs::read(&f.payload)?, b"DATA");
    Ok(())
}

#[test]
fn a_repair_is_not_suggested_while_another_package_needs_the_damaged_one() -> Result<()> {
    let f = Fixture::new()?;
    f.registry.enable_links()?;
    let (user, tree) = f.add('1', &[&f.object.store_path])?;
    damage(&f.payload)?;
    let stores = f.lock()?;
    let store = &stores.managed[0];
    let found = store.preview(&f.client, 1)?;
    let text = warning(store, &f.client, &found)?;
    let user = user.trim_start_matches("/nix/store/");
    assert!(text.contains(&format!("{user} still needs it")), "{text}");
    assert_eq!(store.reclaim(&f.client, 1)?.objects, 0);
    // The one that needs it goes first, and then nothing does.
    let found = store.reclaim(&f.client, 1 + GRACE)?;
    assert_eq!((found.objects, found.kept.len()), (1, 1));
    assert!(!tree.exists());
    let text = warning(store, &f.client, &found)?;
    assert!(text.contains("to move it out of the store"), "{text}");
    Ok(())
}

#[test]
fn a_store_that_cannot_repair_does_not_suggest_it() -> Result<()> {
    let f = Fixture::new()?;
    damage(&f.payload)?;
    let stores = f.lock()?;
    let store = &stores.managed[0];
    let text = warning(store, &f.client, &store.preview(&f.client, 1)?)?;
    assert!(!text.contains("store repair"), "{text}");
    assert!(text.contains("leave it"), "{text}");
    drop(stores);
    // Nor for a package that another one needs.
    let f = Fixture::new()?;
    f.add('1', &[&f.object.store_path])?;
    damage(&f.payload)?;
    let stores = f.lock()?;
    let store = &stores.managed[0];
    let text = warning(store, &f.client, &store.preview(&f.client, 1)?)?;
    assert!(!text.contains("store repair"), "{text}");
    assert!(text.contains("still needs it"), "{text}");
    assert!(text.contains("can't set it aside"), "{text}");
    Ok(())
}

#[test]
fn a_package_that_stays_itself_is_not_one_to_wait_for() -> Result<()> {
    let f = Fixture::new()?;
    f.registry.enable_links()?;
    let (middle, _) = f.add('1', &[&f.object.store_path])?;
    let (top, top_tree) = f.add('2', &[&middle])?;
    damage(&f.payload)?;
    damage(&top_tree)?;
    let stores = f.lock()?;
    let store = &stores.managed[0];
    let found = store.preview(&f.client, 1)?;
    assert_eq!((found.objects, found.kept.len()), (0, 2));
    let text = warning(store, &f.client, &found)?;
    // `middle` stays because `top` needs it, so only `top` can go now.
    let name = |path: &str| path["/nix/store/".len()..].to_string();
    let expected = format!("{} still needs it and stays as well", name(&top));
    assert!(text.contains(&expected), "{text}");
    assert_eq!(text.matches("mise nix store repair").count(), 1, "{text}");
    assert!(
        text.contains(&format!("store repair {}`", top_tree.display())),
        "{text}"
    );
    assert!(!text.contains("a later cleanup removes it"), "{text}");
    drop(stores);
    // One that can go away is named before one that can't.
    let f = Fixture::new()?;
    f.registry.enable_links()?;
    let (_, stays) = f.add('1', &[&f.object.store_path])?;
    let (user, _) = f.add('2', &[&f.object.store_path])?;
    damage(&stays)?;
    damage(&f.payload)?;
    let stores = f.lock()?;
    let store = &stores.managed[0];
    let text = warning(store, &f.client, &store.preview(&f.client, 1)?)?;
    let expected = format!("{} still needs it. If a tool uses that", name(&user));
    assert!(text.contains(&expected), "{text}");
    Ok(())
}

// Stands for what a later jdix accepts and this one doesn't, as 1.8.1 did
// with links to `.`.
#[test]
fn a_package_only_a_newer_version_can_check_is_kept() -> Result<()> {
    let f = Fixture::new()?;
    let name = format!("{}-newer", "3".repeat(32));
    let tree = f.short.join("store").join(&name);
    fs::create_dir(&tree)?;
    symlink("/etc/newer", tree.join("link"))?;
    let epoch = || nix::sys::time::TimeSpec::new(1, 0);
    for path in [tree.join("link"), tree.clone()] {
        nix::sys::stat::utimensat(
            nix::fcntl::AT_FDCWD,
            &path,
            &epoch(),
            &epoch(),
            nix::sys::stat::UtimensatFlags::NoFollowSymlink,
        )?;
    }
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o555))?;
    let records = f.short.join("store/.mise-pkg-roots-v1/local-v1");
    fs::DirBuilder::new().mode(0o700).create(&records)?;
    let record = records.join(format!("{}.local", "3".repeat(32)));
    let (hash, inode) = (&f.object.nar_hash, tree.metadata()?.ino());
    let text = format!("mise-pkg local v1\n/nix/store/{name}\n{hash}\n1000\n{inode}\n\n");
    fs::write(&record, text)?;
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600))?;

    let stores = f.lock()?;
    let store = &stores.managed[0];
    assert_eq!(store.reclaim(&f.client, 1)?.objects, 0);
    let found = store.reclaim(&f.client, 1 + GRACE)?;
    assert_eq!((found.objects, found.kept.len()), (1, 1));
    assert!(!f.payload.exists() && tree.join("link").is_symlink());
    let text = warning(store, &f.client, &found)?;
    assert!(text.contains("symlink"), "{text}");
    // It may be fine, so nothing says to take it away without a condition.
    let update = "    if a newer mise installed it, update this mise and leave the package. If not";
    assert!(text.contains(update), "{text}");
    let otherwise = |advice| format!("If not, it is damaged: {advice}");
    let leave = otherwise("leave it, as this older store can't set it aside");
    assert!(text.contains(&leave), "{text}");
    store.registry.enable_links()?;
    let text = warning(store, &f.client, &found)?;
    let repair = otherwise("run `mise nix store repair ");
    assert!(text.contains(&repair), "{text}");
    // Lets the fixture remove it.
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[test]
fn a_damaged_package_nobody_can_read_stops_the_cleanup_and_names_the_repair() -> Result<()> {
    // Root reads everything.
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let f = Fixture::new()?;
    f.registry.enable_links()?;
    let (_, unused) = f.add('1', &[])?;
    assert_eq!(f.collect(1)?, 0);
    fs::set_permissions(&f.payload, fs::Permissions::from_mode(0o000))?;
    let text = f.collect(1 + GRACE).unwrap_err().to_string();
    let repair = format!("Run `mise nix store repair {}`", f.object.store_path);
    assert!(text.contains(&repair), "{text}");
    assert!(unused.exists());
    assert!(f.registry.repair(&f.object)?);
    assert_eq!(f.collect(1 + GRACE)?, 0);
    assert_eq!(f.collect(1 + 2 * GRACE)?, 1);
    Ok(())
}

#[test]
fn a_damaged_package_does_not_stop_the_automatic_cleanup() -> Result<()> {
    let f = Fixture::new()?;
    f.registry.enable_links()?;
    let (_, unused) = f.add('1', &[])?;
    damage(&f.payload)?;
    let created = f.enroll()?;
    assert_eq!(f.automatic(created + DAY)?, 0);
    assert_eq!(f.automatic(created + DAY + WEEK)?, 1);
    assert!(!unused.exists());
    assert_eq!(fs::read(&f.payload)?, b"DATA");
    Ok(())
}

impl Fixture {
    /// A private copy without a receipt for a tool in `slot`, made of the fixture's object.
    fn copy(&self, name: &str, slot: &Path) -> Result<PathBuf> {
        let prefix = self.short.join(name);
        fs::DirBuilder::new().mode(0o700).create(&prefix)?;
        fs::write(prefix.join(".owner"), slot.as_os_str().as_encoded_bytes())?;
        fs::create_dir(prefix.join("r"))?;
        fs::write(prefix.join("r/ABC-example"), b"data")?;
        Ok(prefix)
    }

    fn slot(&self, name: &str) -> Result<PathBuf> {
        let slot = self.data.join("installs/nix-sample").join(name);
        fs::create_dir_all(&slot)?;
        Ok(slot)
    }

    /// The numbers of unfinished and unclear copies, and of objects that a cleanup could remove.
    fn copies(&self) -> Result<(usize, usize, usize)> {
        let stores = self.lock()?;
        let store = &stores.managed[0];
        let receipts = store.receipts.as_ref().unwrap();
        let removable = store.preview(&self.client, 1)?.objects;
        Ok((receipts.unfinished.len(), receipts.unclear.len(), removable))
    }
}

#[test]
fn an_interrupted_install_does_not_stop_the_cleanup() -> Result<()> {
    let f = Fixture::new()?;
    f.add('1', &[])?;
    // Killed before the copy had its owner, or a receipt was renamed.
    fs::write(f.short.join(".tmpAb12Cd"), b"/slot")?;
    assert_eq!(f.copies()?, (0, 0, 2));
    // Or before it had anything else. A power loss can cut the owner short.
    let empty = f.short.join("aa");
    fs::DirBuilder::new().mode(0o700).create(&empty)?;
    for owner in ["", "/slot"] {
        fs::write(empty.join(".owner"), owner)?;
        assert_eq!(f.copies()?, (0, 0, 2));
    }
    // Killed while it was filled.
    let slot = f.slot("1.0")?;
    let prefix = f.copy("ab", &slot)?;
    symlink(&prefix, slot.join(".mise-nix"))?;
    assert_eq!(f.copies()?, (1, 0, 2));
    // Also if that was a reinstall that got as far as to be moved out of the way.
    let failed = slot.with_file_name(".1.0.mise-failed");
    fs::rename(&slot, &failed)?;
    assert_eq!(f.copies()?, (1, 0, 2));
    fs::rename(&failed, &slot)?;

    let created = f.enroll()?;
    assert_eq!(f.automatic(created + DAY)?, 0);
    assert_eq!(f.automatic(created + DAY + WEEK)?, 2);
    // A cleanup never touches a copy.
    assert_eq!(fs::read(prefix.join("r/ABC-example"))?, b"data");
    assert!(slot.join(".mise-nix").is_symlink());
    Ok(())
}

#[test]
fn a_copy_that_another_mise_still_fills_stops_the_cleanup() -> Result<()> {
    let f = Fixture::new()?;
    let slot = f.slot("1.0")?;
    symlink(f.copy("ab", &slot)?, slot.join(".mise-nix"))?;
    // As `roots::prepare` holds it for an install.
    let install = open_root(&f.short, &f.data, false)?;
    let created = f.enroll()?;
    assert!(f.lock().is_err());
    assert!(f.automatic(created + DAY).is_err());
    drop(install);
    assert_eq!(f.copies()?, (1, 0, 1));
    Ok(())
}

#[test]
fn a_tool_without_a_receipt_stays_with_its_packages_and_the_rest_is_removed() -> Result<()> {
    type Lay = fn(&Path, &Path) -> Result<()>;
    let cases: [(&str, Lay); 8] = [
        ("installed", |prefix, slot| {
            symlink(prefix, slot.join(".mise-nix"))?;
            Ok(symlink(prefix.join("r/ABC-example/bin"), slot.join("bin"))?)
        }),
        ("its programs under another name", |prefix, slot| {
            symlink(prefix, slot.join(".mise-nix"))?;
            Ok(symlink(prefix.join("r/x"), slot.join("old-bin"))?)
        }),
        ("its programs by a relative link", |prefix, slot| {
            symlink(prefix, slot.join(".mise-nix"))?;
            Ok(symlink(".mise-nix/r/gone", slot.join("old-bin"))?)
        }),
        ("its programs in a folder", |prefix, slot| {
            symlink(prefix, slot.join(".mise-nix"))?;
            Ok(fs::create_dir(slot.join("bin"))?)
        }),
        (
            "installed, and set aside for a reinstall",
            |prefix, slot| {
                let aside = slot.with_file_name(".1.0.mise-previous");
                fs::create_dir(&aside)?;
                symlink(prefix, aside.join(".mise-nix"))?;
                // The new one is not there yet.
                symlink("/gone", slot.join(".mise-nix"))?;
                Ok(symlink(prefix.join("r/x/bin"), aside.join("bin"))?)
            },
        ),
        ("complete, and not marked", |prefix, slot| {
            symlink(prefix, slot.join(".mise-nix"))?;
            Ok(fs::write(slot.join(".mise-nix-record"), b"record")?)
        }),
        ("not linked", |_, _| Ok(())),
        // It can be on a disk that is not there now.
        ("without its folder", |_, slot| Ok(fs::remove_dir(slot)?)),
    ];
    for (name, lay) in cases {
        let f = Fixture::new()?;
        let (_, unused) = f.add('1', &[])?;
        let slot = f.slot("1.0")?;
        let prefix = f.copy("ab", &slot)?;
        lay(&prefix, &slot)?;
        assert_eq!(f.copies()?, (0, 1, 1), "{name}");
        let stores = f.lock()?;
        let store = &stores.managed[0];
        let text = store.receipts.as_ref().unwrap().unclear[0].text();
        assert!(text.starts_with("nix:sample@1.0 stays"), "{name}: {text}");
        assert_eq!(store.reclaim_all(&f.client, 1)?.objects, 1, "{name}");
        drop(stores);
        assert!(!unused.exists(), "{name}");
        assert_eq!(fs::read(&f.payload)?, b"data", "{name}");
        assert_eq!(fs::read(prefix.join("r/ABC-example"))?, b"data", "{name}");
        // Nobody knows what such a copy needs, so nothing is removed at all.
        fs::write(prefix.join("r/ABC-other"), b"data")?;
        let text = format!("{:#}", f.lock().err().expect(name));
        for part in ["nix:sample@1.0", "other is not in the store"] {
            assert!(text.contains(part), "{name}: {text}");
        }
    }
    Ok(())
}

#[test]
fn a_complete_copy_counts_as_interrupted_only_while_its_install_is_marked() -> Result<()> {
    use crate::toolset::install_state;
    let f = Fixture::new()?;
    let slot = f.slot("7.31")?;
    let prefix = f.copy("ab", &slot)?;
    symlink(&prefix, slot.join(".mise-nix"))?;
    fs::write(slot.join(".mise-nix-record"), b"record")?;
    assert_eq!(f.copies()?, (0, 1, 0));
    let tool = crate::args::BackendArg::from("nix:gc-marked-sample");
    install_state::mark_incomplete(&tool, "7.31", &slot)?;
    let marked = f.copies();
    // Not one that is installed all the same, as after a postinstall hook that failed.
    symlink(prefix.join("r/ABC-example"), slot.join("bin"))?;
    let installed = f.copies();
    install_state::clear_incomplete_marker(&tool, "7.31")?;
    assert_eq!((marked?, installed?), ((1, 0, 1), (0, 1, 0)));
    Ok(())
}

/// The command that `text` says to run, from its last pair of backticks.
fn advice(text: &str) -> &str {
    text.rsplit('`').nth(1).unwrap()
}

fn shell(command: &str) -> bool {
    let mut shell = std::process::Command::new("sh");
    let shell = shell.args(["-c", command]);
    let status = shell.stderr(std::process::Stdio::null()).status();
    status.unwrap().success()
}

impl Fixture {
    /// Make the copy `prefix` like a real one: a read-only folder that shares its file with the
    /// store.
    fn share(&self, prefix: &Path) -> Result<()> {
        let package = prefix.join("r/ABC-example");
        fs::remove_file(&package)?;
        fs::create_dir(&package)?;
        fs::hard_link(&self.payload, package.join("data"))?;
        fs::set_permissions(&package, fs::Permissions::from_mode(0o555))?;
        Ok(())
    }

    fn texts(&self) -> Result<Vec<String>> {
        let stores = self.lock()?;
        let receipts = stores.managed[0].receipts.as_ref().unwrap();
        let unclear = receipts.unclear.iter().map(|unclear| unclear.text());
        let replaced = receipts.replaced.iter();
        let replaced = replaced.map(|(prefix, slot)| unregistered::replaced_text(prefix, slot));
        Ok(unclear.chain(replaced).collect())
    }
}

#[test]
fn a_copy_without_its_tool_goes_with_the_command_that_the_cleanup_names() -> Result<()> {
    // Root can write to read-only folders.
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let f = Fixture::new()?;
    let mode = f.payload.metadata()?.mode();
    let slot = f.slot("1.0")?;
    let prefix = f.copy("ab", &slot)?;
    f.share(&prefix)?;
    // The user deleted the folder of the tool. Or its disk is not there.
    fs::remove_dir(&slot)?;
    let text = f.texts()?.remove(0);
    assert!(
        text.contains("`mise install --force nix:sample@1.0`"),
        "{text}"
    );
    assert!(text.contains("if you deleted the tool's folder"), "{text}");
    let command = advice(&text).to_owned();

    // Without that command, it fails halfway. The name of the owner is gone then.
    let plain = format!("rm -rf {}", shell_words::quote(prefix.to_str().unwrap()));
    assert!(!shell(&plain));
    assert!(!prefix.join(".owner").exists() && prefix.join("r/ABC-example/data").exists());
    let (_, unused) = f.add('1', &[])?;
    assert_eq!(f.copies()?, (0, 1, 1));
    let text = f.texts()?.remove(0);
    assert!(text.contains(prefix.to_str().unwrap()), "{text}");
    assert_eq!(advice(&text), command);
    assert_eq!(f.lock()?.managed[0].reclaim_all(&f.client, 1)?.objects, 1);
    assert!(!unused.exists() && f.payload.exists());
    // Also if its packages are not in the store any more.
    fs::create_dir(prefix.join("r/ABC-gone"))?;
    fs::create_dir(prefix.join("r/strange"))?;
    assert_eq!(f.copies()?, (0, 1, 0));

    assert!(shell(&command));
    assert!(!prefix.exists());
    // The store still has its file, as it was.
    assert_eq!(f.payload.metadata()?.mode(), mode);
    assert_eq!(f.copies()?, (0, 0, 1));
    Ok(())
}

#[test]
fn a_copy_is_not_kept_once_its_tool_has_another_one() -> Result<()> {
    let f = Fixture::new()?;
    let slot = f.slot("1.0")?;
    let old = f.copy("ab", &slot)?;
    fs::write(old.join("r/ABC-extra"), b"data")?;
    f.add('1', &[])?;
    assert_eq!(f.copies()?, (0, 1, 0));
    // What `mise install --force` makes, but also without a receipt.
    let new = f.copy("cd", &slot)?;
    symlink(&new, slot.join(".mise-nix"))?;
    symlink(new.join("r/ABC-example/bin"), slot.join("bin"))?;
    assert_eq!(f.copies()?, (0, 1, 1));
    let texts = f.texts()?;
    assert!(texts[0].contains(new.to_str().unwrap()), "{texts:?}");
    assert!(
        texts[1].contains("no longer uses its old copy"),
        "{texts:?}"
    );
    assert!(shell(advice(&texts[1])));
    assert!(!old.exists() && new.exists());
    // Not if the tool still has a link to it.
    let old = f.copy("ab", &slot)?;
    symlink(old.join("r/ABC-example/lib"), slot.join("lib"))?;
    assert_eq!(f.copies()?.1, 2);
    fs::remove_file(slot.join("lib"))?;
    assert_eq!(f.copies()?.1, 1);
    // Nor if the other copy is not its own.
    fs::write(new.join(".owner"), "/another/slot")?;
    assert_eq!(f.copies()?.1, 2);
    Ok(())
}

#[test]
fn the_man_pages_of_a_tool_without_a_receipt_stay_too() -> Result<()> {
    let f = Fixture::new()?;
    let (_, man) = f.add('1', &[])?;
    let slot = f.slot("1.0")?;
    let prefix = f.copy("ab", &slot)?;
    symlink(&prefix, slot.join(".mise-nix"))?;
    symlink(prefix.join("r/ABC-example/bin"), slot.join("bin"))?;
    fs::create_dir(prefix.join("m"))?;
    assert_eq!(f.copies()?, (0, 1, 1));
    fs::write(prefix.join("m/ABC-extra"), b"data")?;
    assert_eq!(f.copies()?, (0, 1, 0));
    assert_eq!(f.lock()?.managed[0].reclaim_all(&f.client, 1)?.objects, 0);
    assert!(man.exists());
    Ok(())
}

#[test]
fn an_installed_tool_whose_copy_lost_its_owner_is_named() -> Result<()> {
    let f = Fixture::new()?;
    let slot = dirs::INSTALLS.join("nix-gc-lost-owner/1.0");
    fs::create_dir_all(&slot)?;
    let prefix = f.copy("ab", &slot)?;
    fs::remove_file(prefix.join(".owner"))?;
    symlink(&prefix, slot.join(".mise-nix"))?;
    let texts = f.texts();
    fs::write(prefix.join("r/ABC-other"), b"data")?;
    let refused = f.texts();
    fs::remove_dir_all(slot.parent().unwrap())?;
    let texts = texts?;
    assert!(
        texts[0].starts_with("nix:gc-lost-owner@1.0 stays"),
        "{texts:?}"
    );
    assert_eq!(
        advice(&texts[0]),
        "mise install --force nix:gc-lost-owner@1.0"
    );
    let refused = format!("{:#}", refused.unwrap_err());
    assert!(refused.contains("other is not in the store"), "{refused}");
    Ok(())
}
