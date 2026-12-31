//! Publish and recover private library groups under the receipt writer lock.

use super::super::fingerprint::{Verification, digest};
use super::{
    GROUP_ID_LEN, Installation, NixGroup, OBJECTS, Receipt, discover, group_id, has_group_marker,
    inspect, read_receipt, receipt_path,
};
use crate::config::settings::SettingsExt;
use crate::{backend::nix_backend::gc, file, lock_file::LockFile};
use jdix_lib::nix::nixpkgs::{self, Output};
use jdx_err::{Result, WrapErr, ensure, err};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

// Only under the group writer lock. Publication may have won even when
// the prefix has since been damaged. Preserve surviving owners and let
// inspect decide whether a fresh installation is needed.
pub(super) fn recover_group(
    parent: &Path,
    group: &NixGroup,
    client: &jdix_lib::nix::Client,
    receipt: &Path,
    journal: &Path,
    rollback: Option<(&Path, &File)>,
) -> Result<()> {
    let Some(pending) = gc::GroupJournal::open(journal, client)? else {
        if let Some((fresh, reservation)) = rollback {
            // No registration ever became visible. Only this invocation
            // still has authority to discard its original reservation.
            reservation.try_lock()?;
            let held = reservation.metadata()?;
            let current = fresh.symlink_metadata()?;
            ensure!(
                group_id(fresh, parent)
                    && current.is_dir()
                    && (held.dev(), held.ino()) == (current.dev(), current.ino()),
                "Nix rollback reservation changed"
            );
            file::remove_all(fresh)?;
        }
        return Ok(());
    };
    let root = pending.prefix();
    ensure!(
        group_id(root, parent) && journal_path(receipt, root)? == journal,
        "invalid pending group prefix"
    );
    if let Some((fresh, reservation)) = rollback {
        ensure!(fresh == root, "unexpected Nix rollback prefix");
        pending.check_directory(&reservation.metadata()?)?;
    }
    if pending.absent() {
        // Retirement and absence were recorded before the name was reused.
        gc::sync_dir(parent)?;
        return gc::clear_journal(journal);
    }
    match read_receipt(parent, group)? {
        Some((current, _)) if current.root == root => {
            pending
                .recover_published(parent, group.outputs.iter().map(|o| o.store_path.as_str()))?;
        }
        // On case-insensitive filesystems two spellings can name the same directory.
        Some((current, _)) if same_name(&current.root, root) => {
            jdx_err::bail!("ambiguous Nix package root");
        }
        _ => remove_abandoned(pending, receipt)?,
    }
    gc::sync_dir(parent)?;
    gc::clear_journal(journal)
}

pub(super) fn same_name(left: &Path, right: &Path) -> bool {
    left.as_os_str()
        .as_encoded_bytes()
        .eq_ignore_ascii_case(right.as_os_str().as_encoded_bytes())
}

// Publish both keys in the same atomic rename. An interrupted write cannot
// leave a group journal without its short-name reservation (or vice versa).
pub(super) fn journal_path(receipt: &Path, root: &Path) -> Result<PathBuf> {
    let name = root
        .file_name()
        .ok_or_else(|| err!("missing Nix group name"))?;
    Ok(receipt
        .with_extension(name)
        .with_added_extension("registering"))
}

fn journal_keys(path: &Path) -> Result<Option<(PathBuf, PathBuf)>> {
    if !path
        .file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"package-"))
        || !path.extension().is_some_and(|ext| ext == "registering")
    {
        return Ok(None);
    }
    let keyed = path.with_extension("");
    let name = keyed
        .extension()
        .ok_or_else(|| err!("missing Nix group reservation"))?;
    let root = path.with_file_name(name);
    ensure!(
        path.parent().is_some_and(|parent| group_id(&root, parent)),
        "invalid Nix group reservation"
    );
    Ok(Some((keyed.with_extension("json"), root)))
}

// Called under this group's writer lock. Never guess between two records.
pub(super) fn pending_journal(receipt: &Path) -> Result<Option<PathBuf>> {
    let mut found = None;
    let parent = receipt
        .parent()
        .ok_or_else(|| err!("missing Nix group parent"))?;
    for entry in parent.read_dir()? {
        let path = entry?.path();
        if let Some((owner, _)) = journal_keys(&path)?
            && same_name(receipt, &owner)
        {
            ensure!(found.is_none(), "multiple pending Nix group registrations");
            found = Some(path);
        }
    }
    Ok(found)
}

// Check after exclusive mkdir. External removal can leave a journal as
// the only reservation. Only a matching name needs a read, and a damaged
// record cannot prove that its reservation has been released.
pub(super) fn pending_name(candidate: &Path) -> Result<bool> {
    let parent = candidate
        .parent()
        .ok_or_else(|| err!("missing Nix group parent"))?;
    for entry in parent.read_dir()? {
        let path = entry?.path();
        if let Some((_, prefix)) = journal_keys(&path)?
            && same_name(candidate, &prefix)
            && !matches!(gc::GroupJournal::pending_prefix(&path), Ok(None))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

// An old receipt must never appear to publish a replacement just because
// its missing directory's short name became available again.
pub(super) fn reserve_group(
    previous: Option<&Path>,
    mut allocate: impl FnMut() -> io::Result<tempfile::TempDir>,
) -> Result<tempfile::TempDir> {
    for _ in 0..8 {
        let fresh = allocate()?;
        if previous.is_none_or(|old| !same_name(old, fresh.path())) && !pending_name(fresh.path())?
        {
            return Ok(fresh);
        }
        fresh.close()?;
    }
    jdx_err::bail!("could not reserve a distinct Nix package prefix")
}

fn remove_abandoned(mut pending: gc::GroupJournal, receipt: &Path) -> Result<()> {
    let parent = receipt
        .parent()
        .ok_or_else(|| err!("missing Nix group parent"))?;
    let cleanup = receipt.with_extension("removing");
    // A crash between rename and the next journal sync can expose the
    // private cleanup name while the journal still says Retired.
    let renamed = pending.detached()
        || (pending.retired()
            && match cleanup.symlink_metadata() {
                Ok(_) => true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => return Err(e.into()),
            });
    let root = if renamed {
        cleanup.as_path()
    } else {
        pending.prefix()
    };
    let directory = match File::options()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(root)
    {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return pending.retire_missing(parent),
        result => result?,
    };
    // A replacement may be in active use. Never lock, inspect its
    // contents or remove it. The private cleanup name must still match.
    if !renamed && !pending.reserved(&directory.metadata()?) {
        return pending.retire_missing(parent);
    }
    directory.try_lock()?;
    pending.check_directory(&directory.metadata()?)?;
    pending.check_directory(&root.symlink_metadata()?)?;
    // A reservation that never registered anything may hold a partial
    // payload and a missing or half-written marker. Its journal pins the
    // directory, so the marker is not needed as evidence. A registered
    // reservation's marker was synced before the first registration.
    let unregistered = pending.unregistered();
    let marked = !unregistered && has_group_marker(root, receipt)?;
    ensure!(
        marked || unregistered || (pending.detached() && root.read_dir()?.next().is_none()),
        "missing pending Nix package group marker"
    );
    pending.detach(&cleanup, renamed)?;
    let root = cleanup;
    if marked {
        // Keep the marker until all payload (including sealed copies) is gone.
        let entries = root.read_dir()?.collect::<io::Result<Vec<_>>>()?;
        for entry in entries {
            if entry.file_name() != ".mise-package" {
                file::remove_all(entry.path())?;
            }
        }
        for entry in root.read_dir()? {
            ensure!(
                entry?.file_name() == ".mise-package",
                "incomplete Nix prefix cleanup"
            );
        }
        gc::sync_dir(&root)?;
        fs::remove_file(root.join(".mise-package"))?;
    } else if unregistered {
        file::remove_all(&root)?;
        return Ok(());
    }
    fs::remove_dir(root)?;
    Ok(())
}

pub(super) fn materialize<R: Read>(
    parent: &Path,
    store: &Path,
    group: &NixGroup,
    outputs: &[Output],
    client: &jdix_lib::nix::Client,
    fetch: impl Fn(&str) -> io::Result<R> + Sync,
) -> Result<()> {
    ensure!(
        outputs.iter().map(Output::record).eq(group.outputs.iter()),
        "Nix group selection changed"
    );
    let receipt_path = receipt_path(parent, group)?;
    let _lock = LockFile::at(&receipt_path.with_extension("lock")).lock()?;
    // From now on an interrupt stops the downloads, and mise exits once the rest is removed.
    let _guard = mise_util::wind_down::installation();
    ensure!(!mise_util::wind_down::requested(), "interrupted");
    if let Some(journal) = pending_journal(&receipt_path)? {
        recover_group(parent, group, client, &receipt_path, &journal, None)?;
    }
    let replace = match inspect(parent, group)? {
        // Retry a failed post-rename sync before allowing lock publication.
        Installation::Ready(_) => return gc::sync_dir(parent),
        Installation::Absent => None,
        Installation::Damaged(meta, root) => Some((meta, root)),
    };
    let root = reserve_group(replace.as_ref().map(|(_, root)| root.as_path()), || {
        tempfile::Builder::new()
            .prefix("p")
            .rand_bytes(GROUP_ID_LEN)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)
    })?;
    let registry = gc::registry(store)?;
    // Offline, reuse the signed narinfos saved by an earlier install of this
    // group, so a repair works when the store still has every object. Online,
    // fetch them again. The client checks their signatures either way.
    let metadata = infos_path(&receipt_path)?;
    let mut infos = if crate::config::Settings::get().offline() {
        gc::load_infos(&metadata)?
    } else {
        gc::Infos::new()
    };
    let mut guards = Vec::new();
    for output in outputs {
        guards.push(gc::install(
            &registry,
            client,
            &output.record().store_path,
            None,
            &mut infos,
            &fetch,
        )?);
    }
    // Save before publishing: a retry of a ready group returns early and
    // would never write them. Without a receipt the file is only ignored.
    gc::save_infos(&metadata, &infos)?;
    let journal = journal_path(&receipt_path, root.path())?;
    let reservation = File::open(root.path())?;
    gc::reserve_group(root.path(), &journal)?;
    let publish = || -> Result<()> {
        let installed = nixpkgs::install_group(outputs, client, store, root.path(), |key| {
            gc::replay(&infos, key)
        })?;
        fs::write(
            root.path().join(".mise-package"),
            receipt_path.as_os_str().as_encoded_bytes(),
        )?;
        // The only kind, as mise leaves out jdix-lib's Homebrew and Conda support.
        let jdix_lib::group::Local::Nix(reports) = installed.local;
        let objects = reports
            .iter()
            .map(|report| {
                report
                    .objects
                    .iter()
                    .map(|object| &object.path)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        fs::write(root.path().join(OBJECTS), serde_json::to_vec(&objects)?)?;
        discover(root.path(), group.outputs.len())?;
        // Bind discovery and GC records to the same digest. Repair preserves
        // the old prefix and its independent receipts for any remaining users.
        File::open(root.path().join(".mise-package"))?.sync_all()?;
        gc::publish(
            &registry,
            &guards,
            &infos,
            root.path(),
            Some(&journal),
            || {
                let receipt = Receipt {
                    group: group.clone(),
                    root: root.path().to_owned(),
                    digest: digest(root.path(), Verification::Contents)?,
                };
                let pending = tempfile::NamedTempFile::new_in(parent)?;
                serde_json::to_writer(&pending, &receipt)?;
                pending.as_file().sync_all()?;
                if let Some((before, _)) = replace {
                    // The writer lock spans inspection and publication. Never replace
                    // a different receipt or remove a path named by the old one.
                    let after = receipt_path.symlink_metadata()?;
                    ensure!(
                        before.dev() == after.dev()
                            && before.ino() == after.ino()
                            && before.ctime() == after.ctime()
                            && before.ctime_nsec() == after.ctime_nsec(),
                        "Nix package receipt changed during repair"
                    );
                    pending.persist(&receipt_path)?;
                } else {
                    gc::publish_new(pending, &receipt_path)?;
                }
                Ok(())
            },
        )
    };
    if let Err(error) = publish() {
        // A later output can fail after read-only objects were published.
        // Only clean the fresh reservation, never a path from a receipt.
        let prefix = root.keep();
        recover_group(
            parent,
            group,
            client,
            &receipt_path,
            &journal,
            Some((&prefix, &reservation)),
        )
        .wrap_err_with(|| format!("failed to recover Nix group after {error}"))?;
        return Err(error);
    }
    let _ = root.keep();
    // A sync failure after rename is ambiguous. Keep all receipts and data.
    gc::sync_dir(parent)?;
    gc::clear_journal(&journal)
}

// Named like a tool's narinfo sidecar (64 hex digits) so cleanup keeps it
// without treating it as a receipt.
fn infos_path(receipt: &Path) -> Result<PathBuf> {
    let name = receipt
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| err!("invalid Nix package receipt path"))?;
    let parent = receipt
        .parent()
        .ok_or_else(|| err!("invalid Nix package receipt path"))?;
    Ok(parent.join(format!(
        "{}.json",
        crate::hash::hash_sha256_to_str(&format!("narinfos:{name}"))
    )))
}
