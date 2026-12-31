//! Library groups use an independently pinned source and the signed public
//! cache. They never consult tool slots, a tool catalog or system Nix.
mod publication;

use super::fingerprint::{Verification, digest, digest_until};
use super::provider::NixGroup;
use crate::backend::{
    NixRoot,
    nix_backend::{admission::admit, cache_transport, nixpkgs as inputs, private},
    nix_status,
};
use crate::{file, hash};
use jdix_core::{PackageEnvironment, PackageRequest};
use jdix_lib::nix::nixpkgs::{self, LargeSource, Output};
use jdx_err::{Result, WrapErr, ensure, err};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn system() -> Result<&'static str> {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => Ok("x86_64-linux"),
        ("aarch64", "linux") => Ok("aarch64-linux"),
        ("x86_64", "macos") => Ok("x86_64-darwin"),
        ("aarch64", "macos") => Ok("aarch64-darwin"),
        _ => jdx_err::bail!("unsupported Nix package system"),
    }
}

fn locked_hash(group: &NixGroup) -> Result<&str> {
    let first = group
        .outputs
        .first()
        .ok_or_else(|| err!("empty locked Nix group"))?;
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

/// Run `work` where it may block. mise waits for Ctrl-C in the same task that runs the command, so
/// work that blocks this task would hold up the interrupt. mise then only waits for work that has
/// a [mise_util::wind_down::Guard].
async fn detached<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work).await?
}

/// [select_from_source], which an interrupt can leave at any time: it only fills caches.
pub(super) async fn resolve(
    requests: Vec<PackageRequest>,
    locked: Option<NixGroup>,
    before_date: Option<jiff::Timestamp>,
) -> Result<(NixGroup, Vec<Output>)> {
    detached(move || select_from_source(&requests, locked.as_ref(), before_date)).await
}

fn select_from_source(
    requests: &[PackageRequest],
    locked: Option<&NixGroup>,
    before_date: Option<jiff::Timestamp>,
) -> Result<(NixGroup, Vec<Output>)> {
    ensure!(
        locked.is_some() || before_date.is_none(),
        "cannot apply a release cutoff to a pinned nixpkgs source"
    );
    let select_group = |source: &LargeSource<'_>| select(source, requests, locked);
    nix_status::lookup(|| match locked {
        Some(group) => inputs::locked_source(locked_hash(group)?)?.with_source(select_group),
        None => inputs::with_source(select_group),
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
        let permit = admit();
        let evaluating = nix_status::phase("evaluating nixpkgs");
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
        evaluating.finish();
        drop(permit);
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
    let Some((receipt, meta)) = read_receipt_at(parent, &receipt_path(parent, group)?)? else {
        return Ok(None);
    };
    ensure!(&receipt.group == group, "wrong Nix package receipt");
    Ok(Some((receipt, meta)))
}

// Read only under the exclusive Nix root lock. Validate the active group's
// immutable selection independently of any older, repaired prefixes.
// Automatic cleanup passes its scan deadline so a large group cannot keep
// an install or uninstall waiting on content hashing.
pub(crate) fn collection_receipt(
    parent: &Path,
    path: &Path,
    deadline: Option<std::time::Instant>,
) -> Result<(PathBuf, BTreeSet<String>)> {
    let (receipt, _) =
        read_receipt_at(parent, path)?.ok_or_else(|| err!("missing Nix package receipt"))?;
    ensure!(
        receipt_path(parent, &receipt.group)? == path
            && has_group_marker(&receipt.root, path)?
            && digest_until(&receipt.root, deadline)? == receipt.digest,
        "damaged Nix package receipt at {}",
        path.display()
    );
    let outputs: BTreeSet<_> = receipt
        .group
        .outputs
        .iter()
        .map(|o| o.store_path.clone())
        .collect();
    ensure!(
        !outputs.is_empty() && outputs.len() == receipt.group.outputs.len(),
        "invalid Nix group selection"
    );
    Ok((receipt.root, outputs))
}

fn read_receipt_at(parent: &Path, path: &Path) -> Result<Option<(Receipt, fs::Metadata)>> {
    let file = match File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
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
    let receipt: Receipt = serde_json::from_reader(io::BufReader::new(file))?;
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
    inspect_receipt(parent, receipt, meta)
}

fn inspect_receipt(parent: &Path, receipt: Receipt, meta: fs::Metadata) -> Result<Installation> {
    let group = &receipt.group;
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
    let env = jdix_env::from_closure_roots(&selected, closure)?;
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
    let overlay = root.join(jdix_lib::group::NIX_PKG_CONFIG_DIR);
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
            jdx_err::bail!("modified Nix package group. Run `mise install` to repair it")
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
        ready(root.path(), group)
    })
}

// A registration journal left after the receipt was published keeps the
// group usable but blocks store cleanup. Report it as not installed so the
// next install runs the writer, which finishes that recovery.
fn ready(parent: &Path, group: &NixGroup) -> Result<bool> {
    if publication::pending_journal(&receipt_path(parent, group)?)?.is_some() {
        return Ok(false);
    }
    Ok(matches!(inspect(parent, group)?, Installation::Ready(_)))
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
            .ok_or_else(|| err!("missing nix:{attr} output"))?;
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
                    && jdix_lib::narinfo_path(&record.drv_path).is_some()
                    && jdix_lib::narinfo_path(&record.store_path).is_some()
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

#[cfg(target_os = "linux")]
pub(super) fn develop(
    parent: &Path,
    group: &NixGroup,
    requests: &[PackageRequest],
    client: &jdix_lib::nix::Client,
) -> Result<jdix_nix_build::DevShellLibraries> {
    check_requests(group, requests)?;
    let (receipt, meta) = read_receipt(parent, group)?
        .ok_or_else(|| err!("missing installed Nix packages. Run `mise install`"))?;
    // The caller holds NixRoot. Lease the exact generation before hashing.
    // Repair publishes a new generation and preserves existing readers.
    let prefix = receipt.root.clone();
    let lease = match File::options()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(&prefix)
    {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            jdx_err::bail!("missing Nix package group. Run `mise install` to repair it")
        }
        lease => lease?,
    };
    lease.try_lock_shared()?;
    let Installation::Ready(_) = inspect_receipt(parent, receipt, meta)? else {
        jdx_err::bail!("modified Nix package group. Run `mise install` to repair it");
    };
    let leased = lease.metadata()?;
    let current = prefix.symlink_metadata()?;
    ensure!(
        leased.mode() & 0o077 == 0
            && leased.uid() == nix::unistd::geteuid().as_raw()
            && leased.dev() == current.dev()
            && leased.ino() == current.ino(),
        "changed or non-private Nix package group"
    );
    let roots: Vec<_> = group
        .outputs
        .iter()
        .map(|out| out.store_path.as_str())
        .collect();
    let verified = crate::backend::nix_backend::gc::replay_group(&prefix, &roots, client)?;
    Ok(jdix_nix_build::DevShellLibraries::from_store(
        verified, lease,
    )?)
}

pub(super) fn environment(
    group: &NixGroup,
    requests: &[PackageRequest],
) -> Result<PackageEnvironment> {
    check_requests(group, requests)?;
    file::run_blocking(|| {
        existing(group)?.ok_or_else(|| err!("native Nix packages are not installed"))
    })
}

pub(super) async fn install(group: NixGroup, outputs: Arc<Vec<Output>>) -> Result<()> {
    detached(move || {
        let root = NixRoot::prepare()?;
        let parent = root.path();
        nix_status::shown(|| {
            let _all = nix_status::phase("installing packages");
            publication::materialize(
                parent,
                &root.store(),
                &group,
                &outputs,
                &jdix_lib::nix::Client::default(),
                cache_transport(),
            )
        })
        .map_err(|err| crate::backend::nix_backend::hint_short_root(err, parent))?;
        root.after_install();
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests;
#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
pub(crate) use tests::install_shell_group;
