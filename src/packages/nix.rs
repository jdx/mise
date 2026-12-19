//! Library groups use an independently pinned source and the signed public
//! cache. They never consult tool slots, a tool catalog or system Nix.
use super::fingerprint::{Verification, digest};
use super::provider::NixGroup;
use crate::backend::{
    NixCache, NixRoot,
    nix_backend::{gc, nixpkgs as inputs, private},
};
use crate::{file, hash, lock_file::LockFile};
use eyre::{Result, WrapErr, ensure, eyre};
use mise_pkg::nix::nixpkgs::{self, LargeSource, Output};
use mise_pkg_core::{PackageEnvironment, PackageRequest};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

fn system() -> Result<&'static str> {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => Ok("x86_64-linux"),
        ("aarch64", "linux") => Ok("aarch64-linux"),
        ("x86_64", "macos") => Ok("x86_64-darwin"),
        ("aarch64", "macos") => Ok("aarch64-darwin"),
        _ => eyre::bail!("unsupported Nix package system"),
    }
}

fn locked_hash(group: &NixGroup) -> Result<&str> {
    let first = group
        .outputs
        .first()
        .ok_or_else(|| eyre!("empty locked Nix group"))?;
    ensure!(
        group
            .outputs
            .iter()
            .all(|o| o.source_nar_hash == first.source_nar_hash),
        "multiple nixpkgs sources in one locked group"
    );
    Ok(&first.source_nar_hash)
}

pub(super) fn same_source(group: &NixGroup) -> Result<bool> {
    inputs::can_replay(locked_hash(group)?)
}

pub(super) fn resolve(
    requests: &[PackageRequest],
    locked: Option<&NixGroup>,
    before_date: Option<jiff::Timestamp>,
) -> Result<(NixGroup, Vec<Output>)> {
    ensure!(
        locked.is_some() || before_date.is_none(),
        "cannot apply a release cutoff to a pinned nixpkgs source"
    );
    file::run_blocking(|| {
        let select_group = |source: &LargeSource<'_>| select(source, requests, locked);
        match locked {
            Some(group) => inputs::locked_source(locked_hash(group)?)?.with_source(select_group),
            None => inputs::with_source(select_group),
        }
    })
}

fn select(
    source: &LargeSource<'_>,
    requests: &[PackageRequest],
    locked: Option<&NixGroup>,
) -> Result<(NixGroup, Vec<Output>)> {
    let system = system()?;
    ensure!(!requests.is_empty(), "empty Nix package group");
    let mut remaining = locked.map(|group| group.outputs.as_slice());
    let mut paths = BTreeSet::new();
    let mut outputs = Vec::new();
    for request in requests {
        let attr = &request.name;
        let library = match &mut remaining {
            Some(records) => {
                // The lock supplies only the expected identities. The evaluator
                // determines whether dev exists and verifies the entire slice.
                let count = records.iter().take_while(|r| r.attr == *attr).count();
                let (expected, rest) = records.split_at(count);
                *records = rest;
                nixpkgs::select_library_locked(source, system, attr, expected)
            }
            None => nixpkgs::select_library(source, system, attr),
        }
        .wrap_err_with(|| format!("cannot select nix:{attr} library outputs"))?;
        for selected in library {
            let record = selected.record();
            ensure!(
                request.version == "*" || request.version == record.version,
                "nix:{attr} is {} in the pinned source, expected {} (use * or the exact version)",
                record.version,
                request.version
            );
            ensure!(
                paths.insert(record.store_path.clone()),
                "duplicate Nix output for nix:{attr}"
            );
            outputs.push(selected);
        }
    }
    ensure!(
        remaining.is_none_or(|records| records.is_empty()),
        "unexpected trailing locked Nix outputs"
    );
    let group = NixGroup {
        outputs: outputs.iter().map(|o| o.record().clone()).collect(),
    };
    Ok((group, outputs))
}

// Only the local receipt can authorize discovery paths. The full selection,
// including source hash, system and output order, determines its identity.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    group: NixGroup,
    root: PathBuf,
    digest: String,
}

// Tool slots own two-character IDs and bare hash metadata. Keep both
// namespaces disjoint even when tools and libraries use the same store.
const GROUP_ID_LEN: usize = 3;

fn group_id(root: &Path, parent: &Path) -> bool {
    root.parent() == Some(parent)
        && root
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix('p'))
            .is_some_and(|id| {
                id.len() == GROUP_ID_LEN && id.bytes().all(|b| b.is_ascii_alphanumeric())
            })
}

fn receipt_path(parent: &Path, group: &NixGroup) -> Result<PathBuf> {
    Ok(parent.join(format!(
        "package-{}.json",
        hash::hash_sha256_to_str(&serde_json::to_string(group)?)
    )))
}

// Only a verified, owned receipt with missing or damaged contents may be
// replaced. Malformed metadata and ownership conflicts always fail closed.
enum Installation {
    Absent,
    Ready(PackageEnvironment),
    Damaged(fs::Metadata, PathBuf),
}

fn read_receipt(parent: &Path, group: &NixGroup) -> Result<Option<(Receipt, fs::Metadata)>> {
    let path = receipt_path(parent, group)?;
    let file = match File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(&path)
    {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.uid() == nix::unistd::geteuid().as_raw()
            && meta.mode() & 0o077 == 0,
        "invalid Nix package receipt"
    );
    let receipt: Receipt = serde_json::from_reader(file)?;
    ensure!(&receipt.group == group, "wrong Nix package receipt");
    ensure!(
        receipt.digest.len() == 64 && receipt.digest.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid Nix package digest"
    );
    ensure!(group_id(&receipt.root, parent), "invalid Nix group root");
    Ok(Some((receipt, meta)))
}

fn has_group_marker(root: &Path, receipt: &Path) -> Result<bool> {
    private(root)?;
    let marker = root.join(".mise-package");
    let meta = match marker.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.uid() == nix::unistd::geteuid().as_raw()
            && meta.len() == receipt.as_os_str().len() as u64
            && fs::read(marker)? == receipt.as_os_str().as_encoded_bytes(),
        "Nix prefix belongs to another package group"
    );
    Ok(true)
}

fn inspect(parent: &Path, group: &NixGroup) -> Result<Installation> {
    let Some((receipt, meta)) = read_receipt(parent, group)? else {
        return Ok(Installation::Absent);
    };
    let path = receipt_path(parent, group)?;
    let root = receipt.root;
    if root
        .symlink_metadata()
        .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
    {
        return Ok(Installation::Damaged(meta, root));
    }
    if !has_group_marker(&root, &path)? {
        return Ok(Installation::Damaged(meta, root));
    }
    if !digest(&root, Verification::Contents).is_ok_and(|actual| actual == receipt.digest) {
        return Ok(Installation::Damaged(meta, root));
    }
    Ok(Installation::Ready(discover(&root, group.outputs.len())?))
}

// The index is part of the content digest. Each numbered output records
// its selected object first, then the dependencies that can satisfy links.
// Only the selected objects contribute search paths.
const OBJECTS: &str = ".mise-objects";

fn discover(root: &Path, count: usize) -> Result<PackageEnvironment> {
    let reports: Vec<Vec<PathBuf>> = serde_json::from_slice(&fs::read(root.join(OBJECTS))?)?;
    ensure!(
        reports.len() == count,
        "wrong number of installed Nix outputs"
    );
    let mut selected = Vec::new();
    let mut closure = Vec::new();
    for (i, objects) in reports.iter().enumerate() {
        let prefix = root.join(i.to_string());
        ensure!(!objects.is_empty(), "empty Nix closure");
        for object in objects {
            ensure!(
                object.parent() == Some(prefix.as_path()) && object.canonicalize()? == *object,
                "invalid installed Nix object"
            );
            closure.push(object);
        }
        if objects[0].is_dir() {
            selected.push(&objects[0]);
        }
    }
    let env = mise_pkg_env::from_closure_roots(&selected, closure)?;
    // Find modules such as FindZLIB also need split headers and library
    // outputs without a CMake config. Discovery above checked directory links.
    let cmake_prefixes = selected
        .into_iter()
        .filter(|path| {
            env.cmake_prefixes.contains(path)
                || ["include", "lib", "lib64"]
                    .iter()
                    .any(|dir| path.join(dir).is_dir())
        })
        .cloned()
        .collect();
    // Group installs write .pc files with runtime library paths here. It
    // exists only when the group has .pc files. Groups installed before
    // the overlay keep the outputs' own directories until reinstalled.
    let overlay = root.join(mise_pkg::group::NIX_PKG_CONFIG_DIR);
    let pkg_config_dirs = if overlay.is_dir() {
        vec![overlay]
    } else {
        env.pkg_config_dirs
    };
    Ok(PackageEnvironment {
        pkg_config_dirs,
        cmake_prefixes,
        ..Default::default()
    })
}

fn read(parent: &Path, group: &NixGroup) -> Result<Option<PackageEnvironment>> {
    match inspect(parent, group)? {
        Installation::Ready(env) => Ok(Some(env)),
        Installation::Absent => Ok(None),
        Installation::Damaged(..) => {
            eyre::bail!("modified Nix package group. Run `mise install` to repair it")
        }
    }
}

fn existing(group: &NixGroup) -> Result<Option<PackageEnvironment>> {
    let Some(root) = NixRoot::existing()? else {
        return Ok(None);
    };
    read(root.path(), group)
}

pub(super) fn installed(group: &NixGroup) -> Result<bool> {
    file::run_blocking(|| {
        let Some(root) = NixRoot::existing()? else {
            return Ok(false);
        };
        Ok(matches!(
            inspect(root.path(), group)?,
            Installation::Ready(_)
        ))
    })
}

// Activation has no evaluator or cache client. Match the active requests
// against the lock first. Only an exact receipt from a verified install can
// authenticate the selected identities, including whether dev was present.
fn check_requests(group: &NixGroup, requests: &[PackageRequest]) -> Result<()> {
    ensure!(!requests.is_empty(), "empty Nix package group");
    inputs::locked_source(locked_hash(group)?)?;
    let system = system()?;
    let mut records = group.outputs.iter().peekable();
    let mut paths = BTreeSet::new();
    for request in requests {
        let attr = &request.name;
        let dev = records.next_if(|record| record.output == "dev");
        let out = records
            .next()
            .ok_or_else(|| eyre!("missing nix:{attr} output"))?;
        ensure!(
            out.output == "out"
                && !out.version.is_empty()
                && !out.version.chars().any(char::is_control)
                && (request.version == "*" || request.version == out.version),
            "invalid output or version for nix:{attr}"
        );
        for record in dev.into_iter().chain([out]) {
            ensure!(
                record.attr == *attr
                    && record.system == system
                    && record.version == out.version
                    && record.drv_path == out.drv_path
                    && record.drv_path.ends_with(".drv")
                    && mise_pkg::narinfo_path(&record.drv_path).is_some()
                    && mise_pkg::narinfo_path(&record.store_path).is_some()
                    && paths.insert(&record.store_path),
                "invalid locked output for nix:{attr}"
            );
        }
    }
    ensure!(
        records.next().is_none(),
        "unexpected trailing locked Nix outputs"
    );
    Ok(())
}

pub(super) fn environment(
    group: &NixGroup,
    requests: &[PackageRequest],
) -> Result<PackageEnvironment> {
    check_requests(group, requests)?;
    file::run_blocking(|| {
        existing(group)?.ok_or_else(|| eyre!("native Nix packages are not installed"))
    })
}

pub(super) fn install(group: &NixGroup, outputs: &[Output]) -> Result<()> {
    file::run_blocking(|| {
        let root = NixRoot::prepare()?;
        let parent = root.path();
        let mut cache = None;
        materialize(
            parent,
            &root.store(),
            group,
            outputs,
            &mise_pkg::nix::Client::default(),
            |key| {
                let client = match cache.as_ref() {
                    Some(client) => client,
                    None => cache.insert(NixCache::new().map_err(io::Error::other)?),
                };
                client.fetch(key)
            },
        )
    })
}

// Only under the group writer lock. Publication may have won even when
// the prefix has since been damaged. Preserve surviving owners and let
// inspect decide whether a fresh installation is needed.
fn recover_group(
    parent: &Path,
    group: &NixGroup,
    client: &mise_pkg::nix::Client,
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
            eyre::bail!("ambiguous Nix package root");
        }
        _ => remove_abandoned(pending, receipt)?,
    }
    gc::sync_dir(parent)?;
    gc::clear_journal(journal)
}

fn same_name(left: &Path, right: &Path) -> bool {
    left.as_os_str()
        .as_encoded_bytes()
        .eq_ignore_ascii_case(right.as_os_str().as_encoded_bytes())
}

// Publish both keys in the same atomic rename. An interrupted write cannot
// leave a group journal without its short-name reservation (or vice versa).
fn journal_path(receipt: &Path, root: &Path) -> Result<PathBuf> {
    let name = root
        .file_name()
        .ok_or_else(|| eyre!("missing Nix group name"))?;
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
        .ok_or_else(|| eyre!("missing Nix group reservation"))?;
    let root = path.with_file_name(name);
    ensure!(
        path.parent().is_some_and(|parent| group_id(&root, parent)),
        "invalid Nix group reservation"
    );
    Ok(Some((keyed.with_extension("json"), root)))
}

// Called under this group's writer lock. Never guess between two records.
fn pending_journal(receipt: &Path) -> Result<Option<PathBuf>> {
    let mut found = None;
    let parent = receipt
        .parent()
        .ok_or_else(|| eyre!("missing Nix group parent"))?;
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
fn pending_name(candidate: &Path) -> Result<bool> {
    let parent = candidate
        .parent()
        .ok_or_else(|| eyre!("missing Nix group parent"))?;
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
fn reserve_group(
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
    eyre::bail!("could not reserve a distinct Nix package prefix")
}

fn remove_abandoned(mut pending: gc::GroupJournal, receipt: &Path) -> Result<()> {
    let parent = receipt
        .parent()
        .ok_or_else(|| eyre!("missing Nix group parent"))?;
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
    let marked = has_group_marker(root, receipt)?;
    ensure!(
        marked || (pending.detached() && root.read_dir()?.next().is_none()),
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
    }
    fs::remove_dir(root)?;
    Ok(())
}

fn materialize<R: Read>(
    parent: &Path,
    store: &Path,
    group: &NixGroup,
    outputs: &[Output],
    client: &mise_pkg::nix::Client,
    mut fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<()> {
    ensure!(
        outputs.iter().map(Output::record).eq(group.outputs.iter()),
        "Nix group selection changed"
    );
    let receipt_path = receipt_path(parent, group)?;
    let _guard = LockFile::at(&receipt_path.with_extension("lock")).lock()?;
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
    let mut infos = gc::Infos::new();
    let mut guards = Vec::new();
    for output in outputs {
        guards.push(gc::install(
            &registry,
            client,
            &output.record().store_path,
            None,
            &mut infos,
            &mut fetch,
        )?);
    }
    let journal = journal_path(&receipt_path, root.path())?;
    let reservation = File::open(root.path())?;
    let publish = || -> Result<()> {
        let installed = nixpkgs::install_group(outputs, client, store, root.path(), |key| {
            gc::replay(&infos, key)
        })?;
        fs::write(
            root.path().join(".mise-package"),
            receipt_path.as_os_str().as_encoded_bytes(),
        )?;
        let mise_pkg::group::Local::Nix(reports) = installed.local else {
            eyre::bail!("expected Nix installation reports");
        };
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

#[cfg(test)]
mod tests;
