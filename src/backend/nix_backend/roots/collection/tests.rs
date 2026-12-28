use super::super::{create_root, link_short_root, lock_publication, open_root};
use super::*;
use crate::backend::nix_backend::{gc, install::tests::signed_fixture};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};

struct Fixture {
    _tmp: tempfile::TempDir,
    data: PathBuf,
    short: PathBuf,
    registry: Registry,
    client: Client,
    object: Object,
    payload: PathBuf,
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
        self.lock()?.managed[0].reclaim(&self.client, now)
    }
}

#[test]
fn preview_is_read_only_and_late_use_restarts_grace() -> Result<()> {
    let f = Fixture::new()?;
    let stores = f.lock()?;
    let store = &stores.managed[0];
    assert_eq!(store.preview(&f.client, 1)?, 1);
    assert!(!f.short.join("store/.mise-pkg-roots-v1/grace-v1").exists());
    assert_eq!(store.reclaim(&f.client, GRACE + 1)?, 0);
    let lease = f.registry.lease(&f.object)?;
    assert_eq!(store.reclaim(&f.client, 2 * GRACE + 1)?, 0);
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
    assert_eq!(f.lock()?.managed[0].preview(&f.client, 1)?, 0);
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
        assert_eq!(f.lock()?.managed[0].preview(&f.client, 1)?, 1);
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
    assert_eq!(f.lock()?.managed[0].preview(&f.client, 1)?, 1);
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
        automatic::run(&self.data, &self.short, &self.client, now, |_, _| Ok(()))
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
        assert_eq!(f.lock()?.managed[0].preview(&f.client, 1)?, 1);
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
fn cleanup_on_an_unsupported_file_system_names_the_supported_ones() -> Result<()> {
    // Usually a tmpfs.
    let Ok(tmp) = tempfile::tempdir_in("/dev/shm") else {
        return Ok(());
    };
    let parent = File::open(tmp.path())?;
    if nix::sys::statfs::fstatfs(&parent)?.filesystem_type() != nix::sys::statfs::TMPFS_MAGIC {
        return Ok(());
    }
    let error = check_volume(tmp.path(), &parent).unwrap_err().to_string();
    assert!(
        error.contains(&format!(
            "only clean up a Nix store on ext4, XFS or APFS. {} is on another file system",
            tmp.path().display()
        )),
        "{error}"
    );
    Ok(())
}
