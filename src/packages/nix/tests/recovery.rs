use super::*;
use jdix_lib::nix::gc::LeasedInstall;

fn with_recovery(
    check: impl FnOnce(&Recovery<'_>, &Registry, &Inventory<'_>) -> Result<()>,
) -> Result<()> {
    with_group(|fixture, parent, registry, inventory| {
        assert!(read(parent, &fixture.group)?.is_some());
        let path = receipt_path(parent, &fixture.group)?;
        let published: Receipt = serde_json::from_reader(File::open(&path)?)?;
        let (prefix, selected) = collection_receipt(parent, &path, None)?;
        assert_eq!(prefix, published.root);
        // An expired automatic-cleanup deadline stops before hashing files.
        let expired = collection_receipt(parent, &path, Some(std::time::Instant::now()));
        assert!(format!("{:?}", expired.unwrap_err()).contains("time budget"));
        assert_eq!(
            selected,
            inventory
                .entries
                .iter()
                .map(|e| e.object.store_path.clone())
                .collect()
        );
        let case = Recovery {
            fixture,
            parent,
            store: parent.join("store"),
            unavailable: parent.join("unavailable"),
            journal: journal_path(&path, &published.root)?,
            receipt: path,
            record: published.root.join(gc::RECORD),
            marker: published.root.join(".mise-package"),
            root: published.root,
        };
        check(&case, registry, inventory)
    })
}

#[test]
fn publication_recovery_is_offline_and_rejects_hardlinks() -> Result<()> {
    with_recovery(|case, _, inventory| case.check_published(inventory))
}

#[test]
fn published_recovery_requires_the_original_reservation_and_ids() -> Result<()> {
    with_recovery(|case, _, inventory| {
        interrupted(&case.root, &case.journal)?;
        case.check_published_reservation(inventory)
    })
}

#[test]
fn missing_published_prefix_retires_only_proven_owners() -> Result<()> {
    with_group(|fixture, parent, _, inventory| {
        check_missing_registration(parent, &fixture.group, &fixture.client, inventory, true)
    })
}

#[test]
fn missing_unpublished_prefix_retires_only_proven_owners() -> Result<()> {
    with_group(|fixture, parent, _, inventory| {
        check_missing_registration(parent, &fixture.group, &fixture.client, inventory, false)
    })
}

#[test]
fn unpublished_recovery_checks_readers_and_retries_partial_retirement() -> Result<()> {
    with_recovery(|case, _, inventory| {
        let retirement = gc::Retirement::load(&case.root, &case.fixture.client)?.unwrap();
        case.check_unpublished(inventory)?;
        case.check_partial_retirement(inventory)?;
        retirement.finish() // Retrying a normal retirement is idempotent too.
    })
}

#[test]
fn rollback_retains_reservation_evidence_across_failures() -> Result<()> {
    with_recovery(|case, registry, inventory| {
        let original = fs::read(&case.marker)?;
        fs::remove_file(&case.receipt)?;
        gc::Retirement::load(&case.root, &case.fixture.client)?
            .unwrap()
            .finish()?;
        file::remove_all(&case.root)?;
        case.check_rollback(registry, inventory, &original)
    })
}

#[test]
fn retired_reservation_finishes_offline_and_ignores_reused_names() -> Result<()> {
    with_recovery(|case, registry, inventory| {
        interrupted(&case.root, &case.journal)?;
        fs::remove_file(&case.receipt)?;
        case.check_retired(registry, inventory)
    })
}

#[test]
fn interrupted_detach_rechecks_identity_before_removing_anything() -> Result<()> {
    with_recovery(|case, _, _| {
        interrupted(&case.root, &case.journal)?;
        fs::remove_file(&case.receipt)?;
        let cleanup = case.receipt.with_extension("removing");
        gc::GroupJournal::open(&case.journal, &case.fixture.client)?
            .unwrap()
            .retire()?;
        fs::create_dir(&cleanup)?;
        fs::set_permissions(&cleanup, fs::Permissions::from_mode(0o700))?;
        let foreign = cleanup.join("other");
        fs::write(&foreign, "unrelated")?;
        assert!(case.retry().is_err());
        assert_eq!(fs::read(&foreign)?, b"unrelated");
        assert!(case.record.is_file());
        assert!(case.journal.is_file());
        fs::remove_file(foreign)?;
        fs::remove_dir(&cleanup)?;
        // The rename persisted, but the journal still says Retired.
        fs::rename(&case.root, &cleanup)?;
        fs::create_dir(&case.root)?;
        fs::write(case.root.join("new"), "reused")?;
        fs::rename(&case.store, &case.unavailable)?;
        assert!(case.retry().is_err());
        assert!(!case.journal.exists());
        assert!(!cleanup.exists());
        assert_eq!(fs::read(case.root.join("new"))?, b"reused");
        fs::rename(&case.unavailable, &case.store)?;
        Ok(())
    })
}

fn check_missing_registration(
    parent: &Path,
    group: &NixGroup,
    client: &jdix_lib::nix::Client,
    inventory: &Inventory<'_>,
    visible: bool,
) -> Result<()> {
    let path = receipt_path(parent, group)?;
    let _guard = LockFile::at(&path.with_extension("lock")).lock()?;
    let published: Receipt = serde_json::from_reader(File::open(&path)?)?;
    let journal = journal_path(&path, &published.root)?;
    interrupted(&published.root, &journal)?;
    let saved = fs::read(&journal)?;
    let receipt = fs::read(&path)?;
    if !visible {
        fs::remove_file(&path)?;
    }
    let store = parent.join("store");
    let registry = jdix_lib::nix::gc::Registry::open(&store)?;
    let recover = || recover_group(parent, group, client, &path, &journal, None);
    file::remove_all(&published.root)?;
    fs::rename(&store, parent.join("offline"))?;
    assert!(recover().is_err());
    assert!(!store.exists());
    assert_eq!(fs::read(&journal)?, saved);
    fs::rename(parent.join("offline"), &store)?;

    // Check all IDs before retiring any of them. A malformed second owner
    // must leave the first one and the journal intact.
    let mut damaged: serde_json::Value = serde_json::from_slice(&saved)?;
    let last = group.outputs.iter().map(|o| &o.store_path).max().unwrap();
    damaged["owners"][last.as_str()] = "invalid".into();
    fs::write(&journal, serde_json::to_vec(&damaged)?)?;
    assert!(recover().is_err());
    assert!(journal.is_file());
    let retained = registry.plan(inventory, 1, 0)?;
    assert!(retained.objects.iter().all(|d| !d.is_candidate()));

    fs::write(&journal, saved)?;
    let reader = registry.lease(inventory.entries[0].object)?;
    recover()?;
    assert!(!journal.exists());
    assert!(!published.root.exists());
    if visible {
        assert_eq!(fs::read(path)?, receipt);
    } else {
        assert!(!path.exists());
    }
    let live = registry.plan(inventory, 1, 0)?;
    assert_eq!(live.objects.iter().filter(|d| d.is_candidate()).count(), 1);
    drop(reader);
    let released = registry.plan(inventory, 1, 0)?;
    assert_eq!(released.objects.len(), 2);
    assert!(released.objects.iter().all(|d| d.is_candidate()));
    Ok(())
}

struct Recovery<'a> {
    fixture: &'a SignedGroup,
    parent: &'a Path,
    store: PathBuf,
    unavailable: PathBuf,
    receipt: PathBuf,
    journal: PathBuf,
    record: PathBuf,
    marker: PathBuf,
    root: PathBuf,
}

impl Recovery<'_> {
    fn retry(&self) -> Result<()> {
        materialize(
            self.parent,
            &self.store,
            &self.fixture.group,
            &self.fixture.outputs,
            &self.fixture.client,
            |_| -> io::Result<&[u8]> { Err(io::Error::other("offline")) },
        )
    }

    fn check_published(&self, inventory: &Inventory<'_>) -> Result<()> {
        // Receipt rename won, but the parent sync or journal cleanup failed.
        // Retrying must preserve the live registration and require no transport.
        interrupted(&self.root, &self.journal)?;
        // The group stays usable, but install must still run the writer.
        assert!(!ready(self.parent, &self.fixture.group)?);
        let alias = self.parent.join("journal-alias");
        fs::hard_link(&self.journal, &alias)?;
        assert!(self.retry().is_err());
        assert!(self.journal.is_file());
        assert!(self.record.is_file());
        fs::remove_file(alias)?;
        fs::rename(&self.store, &self.unavailable)?;
        self.retry()?;
        assert!(!self.store.exists());
        assert!(!self.journal.exists());
        assert!(ready(self.parent, &self.fixture.group)?);
        fs::rename(&self.unavailable, &self.store)?;
        let retained = Registry::open(&self.store)?.plan(inventory, 1, 0)?;
        assert!(retained.objects.iter().all(|d| !d.is_candidate()));
        Ok(())
    }

    fn check_unpublished(&self, inventory: &Inventory<'_>) -> Result<()> {
        // An unpublished registration must prove ownership and exclude readers
        // before either of its two owners can be retired.
        fs::rename(&self.receipt, self.parent.join("unpublished"))?;
        fs::copy(&self.record, &self.journal)?;
        assert!(self.retry().is_err());
        assert!(self.journal.exists());
        assert!(self.record.is_file());
        fs::remove_file(&self.journal)?;
        interrupted(&self.root, &self.journal)?;
        fs::remove_file(&self.record)?;
        gc::sync_dir(self.parent)?;
        let original = fs::read(&self.marker)?;
        fs::rename(&self.store, &self.unavailable)?;
        assert!(self.retry().is_err());
        assert!(self.journal.exists());
        assert!(self.root.join(OBJECTS).is_file());
        assert!(!self.store.exists());
        fs::rename(&self.unavailable, &self.store)?;
        fs::write(&self.marker, "wrong group")?;
        assert!(self.retry().is_err());
        assert!(self.journal.exists());
        fs::write(&self.marker, &original)?;
        // A group marker alone cannot identify a recycled short name.
        let moved = self.parent.join("moved");
        fs::rename(&self.root, &moved)?;
        fs::create_dir(&self.root)?;
        fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))?;
        fs::write(&self.marker, &original)?;
        let unrelated = self.root.join("other");
        fs::write(&unrelated, "unrelated")?;
        assert!(self.retry().is_err());
        assert_eq!(fs::read(&unrelated)?, b"unrelated");
        assert!(self.journal.exists());
        file::remove_all(&self.root)?;
        std::os::unix::fs::symlink(&moved, &self.root)?;
        assert!(self.retry().is_err());
        assert!(self.root.is_symlink());
        fs::remove_file(&self.root)?;
        fs::rename(&moved, &self.root)?;
        let reader = File::open(&self.root)?;
        reader.lock_shared()?;
        assert!(self.retry().is_err());
        assert!(self.journal.exists());
        assert!(self.root.join(OBJECTS).is_file());
        assert!(
            Registry::open(&self.store)?
                .plan(inventory, 1, 0)?
                .objects
                .iter()
                .all(|d| !d.is_candidate())
        );
        drop(reader);
        Ok(())
    }

    fn check_partial_retirement(&self, inventory: &Inventory<'_>) -> Result<()> {
        // Force the first retirement to fail. The other must still complete,
        // and retrying both IDs must be safe.
        let valid = fs::read(&self.journal)?;
        let mut damaged: serde_json::Value = serde_json::from_slice(&valid)?;
        let first = inventory
            .entries
            .iter()
            .map(|e| &e.object.store_path)
            .min()
            .unwrap();
        damaged["owners"][first.as_str()] = "invalid".into();
        fs::write(&self.journal, serde_json::to_vec(&damaged)?)?;
        assert!(self.retry().is_err());
        assert!(self.journal.exists());
        assert!(self.root.join(OBJECTS).is_file());
        let partial = Registry::open(&self.store)?.plan(inventory, 1, 0)?;
        assert_eq!(
            partial.objects.iter().filter(|d| d.is_candidate()).count(),
            1
        );
        fs::write(&self.journal, valid)?;
        assert!(self.retry().is_err()); // The new download fails after recovery.
        assert!(!self.journal.exists());
        assert!(!self.root.exists());
        assert!(
            Registry::open(&self.store)?
                .plan(inventory, 1, 0)?
                .objects
                .iter()
                .all(|d| d.is_candidate())
        );
        Ok(())
    }

    fn check_rollback(
        &self,
        registry: &Registry,
        inventory: &Inventory<'_>,
        original: &[u8],
    ) -> Result<()> {
        let mut infos = gc::Infos::new();
        let mut guards = Vec::new();
        for entry in inventory.entries {
            guards.push(gc::install(
                registry,
                &self.fixture.client,
                &entry.object.store_path,
                None,
                &mut infos,
                |key| Ok(self.fixture.cache[key].as_slice()),
            )?);
        }
        self.check_reservation(registry, &guards, &infos, original)?;
        // Make the store unavailable to the rollback itself. The journal
        // must outlive the failed callback, even after the guards are gone.
        let failure = gc::publish(
            registry,
            &guards,
            &infos,
            &self.root,
            Some(&self.journal),
            || {
                fs::rename(&self.store, &self.unavailable)?;
                jdx_err::bail!("publication failed")
            },
        )
        .unwrap_err();
        fs::rename(&self.unavailable, &self.store)?;
        drop(guards);
        assert!(
            failure
                .to_string()
                .contains("incomplete Nix registration rollback")
        );
        assert!(self.journal.exists());
        assert!(
            registry
                .plan(inventory, 1, 0)?
                .objects
                .iter()
                .all(|d| !d.is_candidate())
        );
        Ok(())
    }

    fn check_reservation(
        &self,
        registry: &Registry,
        guards: &[LeasedInstall<'_>],
        infos: &gc::Infos,
        original: &[u8],
    ) -> Result<()> {
        fs::create_dir(&self.root)?;
        fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))?;
        fs::write(&self.marker, original)?;
        // Stop after successful rollback but before removing the reservation.
        // Recovery cannot discard the journal until the prefix is gone.
        assert!(
            gc::publish(
                registry,
                guards,
                infos,
                &self.root,
                Some(&self.journal),
                || jdx_err::bail!("publication failed"),
            )
            .is_err()
        );
        let reader = File::open(&self.root)?;
        reader.lock_shared()?;
        assert!(self.retry().is_err());
        assert!(self.journal.is_file());
        assert!(self.record.is_file());
        drop(reader);
        let reservation = File::open(&self.root)?;
        recover_group(
            self.parent,
            &self.fixture.group,
            &self.fixture.client,
            &self.receipt,
            &self.journal,
            Some((&self.root, &reservation)),
        )?;
        assert!(!self.root.exists());
        assert!(!self.journal.exists());

        fs::create_dir(&self.root)?;
        fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))?;
        fs::write(&self.marker, original)?;
        // A stale open handle cannot authorize deleting a reused short name.
        assert!(
            recover_group(
                self.parent,
                &self.fixture.group,
                &self.fixture.client,
                &self.receipt,
                &self.journal,
                Some((&self.root, &reservation))
            )
            .is_err()
        );
        assert_eq!(fs::read(&self.marker)?, original);
        drop(reservation);
        Ok(())
    }

    fn check_published_reservation(&self, inventory: &Inventory<'_>) -> Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        let parent = self.parent;
        let group = &self.fixture.group;
        let client = &self.fixture.client;
        let root = &self.root;
        let path = receipt_path(parent, group)?;
        let _guard = LockFile::at(&path.with_extension("lock")).lock()?;
        let journal = journal_path(&path, root)?;
        let saved = fs::read(&journal)?;
        let receipt = fs::read(&path)?;
        let record = root.join(gc::RECORD);
        let registration = fs::read(&record)?;
        let moved = parent.join("original");
        let retry = || recover_group(parent, group, client, &path, &journal, None);
        let registry = jdix_lib::nix::gc::Registry::open(&parent.join("store"))?;
        let assert_retained = || -> Result<()> {
            assert_eq!(fs::read(&journal)?, saved);
            assert_eq!(fs::read(&path)?, receipt);
            let plan = registry.plan(inventory, 1, 0)?;
            assert_eq!(plan.objects.len(), 2);
            assert!(plan.objects.iter().all(|d| !d.is_candidate()));
            Ok(())
        };

        fs::rename(root, &moved)?;
        fs::DirBuilder::new().mode(0o700).create(root)?;
        // Even copied ownership markers do not transfer the reservation.
        fs::copy(moved.join(".mise-package"), root.join(".mise-package"))?;
        fs::copy(moved.join(gc::RECORD), &record)?;
        assert!(retry().is_err(), "recycled published reservation");
        assert_eq!(fs::read(&record)?, registration);
        assert_retained()?;
        fs::remove_file(&record)?;
        fs::remove_file(root.join(".mise-package"))?;
        fs::remove_dir(root)?;
        std::os::unix::fs::symlink(&moved, root)?;
        assert!(retry().is_err());
        assert!(root.is_symlink());
        assert_retained()?;
        fs::remove_file(root)?;
        assert!(retry().is_err(), "the original directory still exists");
        assert_retained()?;
        fs::rename(&moved, root)?;
        fs::rename(&record, parent.join("saved-registration"))?;
        assert!(retry().is_err(), "only remaining owner record");
        assert_retained()?;
        fs::rename(parent.join("saved-registration"), &record)?;
        Ok(())
    }

    fn check_retired(&self, registry: &Registry, inventory: &Inventory<'_>) -> Result<()> {
        let mut pending = gc::GroupJournal::open(&self.journal, &self.fixture.client)?.unwrap();
        pending.retire()?;
        assert!(pending_name(&self.root)?);
        let retired = fs::read(&self.journal)?;
        assert!(
            gc::GroupJournal::open(&self.journal, &self.fixture.client)?
                .unwrap()
                .retired()
        );
        let marker = fs::read(&self.marker)?;
        fs::remove_file(&self.marker)?;
        assert!(self.retry().is_err());
        assert_eq!(fs::read(&self.journal)?, retired);
        assert!(self.record.is_file());
        fs::write(&self.marker, marker)?;
        let cleanup = self.receipt.with_extension("removing");
        fs::rename(&self.store, &self.unavailable)?;
        pending.detach(&cleanup, false)?;
        assert!(!pending_name(&self.root)?);
        let detached = fs::read(&self.journal)?;
        // Interruption after the last marker is unlinked.
        for entry in fs::read_dir(&cleanup)? {
            file::remove_all(entry?.path())?;
        }
        assert!(self.retry().is_err()); // Reinstall still needs the store.
        assert!(!cleanup.exists());
        assert!(!self.root.exists());
        assert!(!self.journal.exists());
        assert!(!self.store.exists());
        // Removal persisted before journal unlink. The short name now
        // belongs to another package and must never be inspected for cleanup.
        fs::create_dir(&self.root)?;
        fs::write(self.root.join("new"), "reused")?;
        fs::write(&self.journal, detached)?;
        fs::set_permissions(&self.journal, fs::Permissions::from_mode(0o600))?;
        assert!(self.retry().is_err());
        assert!(!self.journal.exists());
        assert!(!self.store.exists());
        assert_eq!(fs::read(self.root.join("new"))?, b"reused");
        fs::rename(&self.unavailable, &self.store)?;
        assert!(
            registry
                .plan(inventory, 1, 0)?
                .objects
                .iter()
                .all(|d| d.is_candidate())
        );
        Ok(())
    }
}

#[test]
fn damaged_journal_only_blocks_its_group_and_short_name() -> Result<()> {
    with_recovery(|case, registry, inventory| {
        interrupted(&case.root, &case.journal)?;
        let receipt = fs::read(&case.receipt)?;
        fs::write(&case.journal, b"{")?;
        file::remove_all(&case.root)?;
        assert!(case.retry().is_err());
        assert!(pending_name(&case.root)?);
        let alias = case.root.file_name().unwrap().to_ascii_uppercase();
        assert!(pending_name(&case.parent.join(alias))?);

        let fixture = case.fixture;
        let install_other = || {
            materialize(
                case.parent,
                &case.store,
                &fixture.single,
                // `single` keeps only the second output of the fixture.
                &fixture.outputs[1..],
                &fixture.client,
                |name| Ok(fixture.cache[name].as_slice()),
            )
        };
        install_other()?;
        let other = receipt_path(case.parent, &fixture.single)?;
        let first: Receipt = serde_json::from_reader(File::open(&other)?)?;
        assert!(!same_name(&first.root, &case.root));
        fs::remove_file(first.root.join(".mise-package"))?;
        install_other()?;
        let repaired: Receipt = serde_json::from_reader(File::open(&other)?)?;
        assert!(!same_name(&repaired.root, &first.root));
        assert!(!same_name(&repaired.root, &case.root));
        assert!(read(case.parent, &fixture.single)?.is_some());

        assert!(case.retry().is_err());
        assert_eq!(fs::read(&case.receipt)?, receipt);
        assert_eq!(fs::read(&case.journal)?, b"{");
        assert!(!case.root.exists());
        assert!(
            registry
                .plan(inventory, 1, 0)?
                .objects
                .iter()
                .all(|o| !o.is_candidate())
        );
        Ok(())
    })
}

#[test]
fn recovery_rejects_ambiguous_or_misnamed_journals() -> Result<()> {
    with_recovery(|case, _, _| {
        interrupted(&case.root, &case.journal)?;
        let other = case.parent.join(if case.root.ends_with("p123") {
            "p456"
        } else {
            "p123"
        });
        let wrong = journal_path(&case.receipt, &other)?;
        interrupted(&case.root, &wrong)?;
        assert!(pending_journal(&case.receipt).is_err());
        assert!(case.retry().is_err());
        assert!(case.journal.exists());
        fs::remove_file(&case.journal)?;
        assert!(case.retry().is_err());
        assert!(wrong.exists());
        assert!(case.root.exists());
        assert!(case.record.exists());
        Ok(())
    })
}

#[test]
fn another_group_cannot_allocate_a_pending_short_name() -> Result<()> {
    with_recovery(|case, _, _| {
        interrupted(&case.root, &case.journal)?;
        fs::remove_file(&case.receipt)?;
        file::remove_all(&case.root)?;
        let old = case.root.file_name().unwrap().to_str().unwrap();
        let alias = old.to_ascii_uppercase();
        let mut candidates = [old, &alias].into_iter();
        let fresh = reserve_group(None, || {
            if let Some(name) = candidates.next() {
                tempfile::Builder::new()
                    .prefix(name)
                    .rand_bytes(0)
                    .tempdir_in(case.parent)
            } else {
                tempfile::Builder::new()
                    .prefix("p")
                    .rand_bytes(GROUP_ID_LEN)
                    .tempdir_in(case.parent)
            }
        })?;
        assert!(!same_name(&case.root, fresh.path()));
        assert!(!case.root.exists());
        assert!(case.journal.is_file());
        assert!(candidates.next().is_none());
        Ok(())
    })
}

#[test]
fn reused_unpublished_prefix_does_not_block_reinstall() -> Result<()> {
    with_recovery(|case, registry, inventory| {
        interrupted(&case.root, &case.journal)?;
        fs::remove_file(&case.receipt)?;
        let saved = fs::read(&case.journal)?;
        let original = case.parent.join("moved-original");
        fs::rename(&case.root, &original)?;
        fs::create_dir(&case.root)?;
        fs::set_permissions(&case.root, fs::Permissions::from_mode(0o700))?;
        let other = File::open(&case.root)?;
        other.lock_shared()?;
        let marker = receipt_path(case.parent, &case.fixture.single)?;
        fs::write(&case.marker, marker.as_os_str().as_encoded_bytes())?;
        let foreign = case.root.join("payload");
        fs::write(&foreign, b"unrelated")?;
        let object = inventory.entries[0].object;
        let id = registry.record_installation(object)?;
        assert!(case.retry().is_err());
        assert_eq!(fs::read(&case.journal)?, saved);
        assert!(original.join(gc::RECORD).exists());
        assert!(
            registry
                .plan(inventory, 1, 0)?
                .objects
                .iter()
                .all(|d| !d.is_candidate())
        );

        file::remove_all(&original)?;
        fs::rename(&case.store, &case.unavailable)?;
        assert!(case.retry().is_err());
        assert_eq!(fs::read(&case.journal)?, saved);
        fs::rename(&case.unavailable, &case.store)?;
        assert!(case.retry().is_err()); // The new download fails after recovery.
        assert!(!case.journal.exists(), "old reservation was removed");
        assert_eq!(
            registry
                .plan(inventory, 1, 0)?
                .objects
                .iter()
                .filter(|d| d.is_candidate())
                .count(),
            1
        );
        registry.check_installation(object, &id)?;
        case.fixture.install(case.parent)?;
        assert!(read(case.parent, &case.fixture.group)?.is_some());
        assert_eq!(
            fs::read(&case.marker)?,
            marker.as_os_str().as_encoded_bytes()
        );
        assert_eq!(fs::read(&foreign)?, b"unrelated");
        assert_eq!(case.root.symlink_metadata()?.ino(), other.metadata()?.ino());
        Ok(())
    })
}

#[test]
fn next_install_retires_a_reservation_that_never_registered() -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    with_recovery(|case, _, _| {
        // A replacement install reserved a prefix and started relocating
        // payload, then stopped before writing its marker or any registration.
        let abandoned = case.parent.join("pzz1");
        fs::DirBuilder::new().mode(0o700).create(&abandoned)?;
        let journal = journal_path(&case.receipt, &abandoned)?;
        gc::reserve_group(&abandoned, &journal)?;
        fs::create_dir(abandoned.join("0"))?;
        fs::write(abandoned.join("0/partial"), b"payload")?;
        // The marker write itself was cut short.
        let receipt = case.receipt.as_os_str().as_encoded_bytes();
        fs::write(
            abandoned.join(".mise-package"),
            &receipt[..receipt.len() / 2],
        )?;
        // The journal keeps the name reserved and the group pending.
        assert!(pending_name(&abandoned)?);
        assert!(!ready(case.parent, &case.fixture.group)?);
        case.retry()?;
        assert!(!abandoned.exists());
        assert!(!journal.exists());
        assert!(case.root.join(".mise-package").is_file());
        assert!(ready(case.parent, &case.fixture.group)?);
        Ok(())
    })
}
