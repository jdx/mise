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
    Damaged(fs::Metadata),
}

fn inspect(parent: &Path, group: &NixGroup) -> Result<Installation> {
    let path = receipt_path(parent, group)?;
    let file = match File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(&path)
    {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Installation::Absent),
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
    let root = receipt.root;
    ensure!(group_id(&root, parent), "invalid Nix group root");
    if root
        .symlink_metadata()
        .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
    {
        return Ok(Installation::Damaged(meta));
    }
    private(&root)?;
    let marker = root.join(".mise-package");
    let marker_meta = match marker.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(Installation::Damaged(meta));
        }
        result => result?,
    };
    ensure!(
        marker_meta.is_file() && fs::read(&marker)? == path.as_os_str().as_encoded_bytes(),
        "Nix prefix belongs to another package group"
    );
    if !digest(&root, Verification::Contents).is_ok_and(|actual| actual == receipt.digest) {
        return Ok(Installation::Damaged(meta));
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
        Installation::Damaged(_) => {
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
    let replace = match inspect(parent, group)? {
        Installation::Ready(_) => return Ok(()),
        Installation::Absent => None,
        Installation::Damaged(meta) => Some(meta),
    };
    let root = tempfile::Builder::new()
        .prefix("p")
        .rand_bytes(GROUP_ID_LEN)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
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
        gc::publish(&registry, &guards, &infos, root.path(), || {
            let receipt = Receipt {
                group: group.clone(),
                root: root.path().to_owned(),
                digest: digest(root.path(), Verification::Contents)?,
            };
            let pending = tempfile::NamedTempFile::new_in(parent)?;
            serde_json::to_writer(&pending, &receipt)?;
            pending.as_file().sync_all()?;
            if let Some(before) = replace {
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
                pending.persist(receipt_path)?;
            } else {
                pending.persist_noclobber(receipt_path)?;
            }
            Ok(())
        })
    };
    if let Err(error) = publish() {
        // A later output can fail after read-only objects were published.
        // Only clean the fresh reservation, never a path from a receipt.
        file::remove_all(root.keep())?;
        return Err(error);
    }
    let _ = root.keep();
    // A sync failure after rename is ambiguous. Keep all receipts and data.
    gc::sync_dir(parent)
}

#[cfg(test)]
mod tests;
