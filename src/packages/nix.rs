//! Library groups use an independently pinned source and the signed public
//! cache. They never consult tool slots, a tool catalog or system Nix.
use super::fingerprint::{Verification, digest};
use super::provider::NixGroup;
use crate::backend::{
    NixCache, NixRoot,
    nix_backend::{nixpkgs as inputs, private},
};
use crate::{file, hash, lock_file::LockFile};
use eyre::{Result, WrapErr, ensure, eyre};
use mise_pkg::nix::nixpkgs::{self, LargeSource, Output};
use mise_pkg_core::{PackageEnvironment, PackageRequest};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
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

fn locked_source(group: &NixGroup) -> Result<inputs::Source> {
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
    inputs::locked_source(&first.source_nar_hash)
}

pub(super) fn same_source(group: &NixGroup) -> Result<bool> {
    locked_source(group)?;
    Ok(true)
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
            Some(group) => locked_source(group)?.with_source(select_group),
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
    pkg_config_dirs: Vec<PathBuf>,
    cmake_prefixes: Vec<PathBuf>,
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

fn read(parent: &Path, group: &NixGroup) -> Result<Option<PackageEnvironment>> {
    let path = receipt_path(parent, group)?;
    if !path.try_exists()? {
        return Ok(None);
    }
    let file = File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(&path)?;
    ensure!(file.metadata()?.is_file(), "invalid Nix package receipt");
    let receipt: Receipt = serde_json::from_reader(file)?;
    ensure!(&receipt.group == group, "wrong Nix package receipt");
    let root = receipt.root;
    ensure!(group_id(&root, parent), "invalid Nix group root");
    private(&root)?;
    let marker = root.join(".mise-package");
    ensure!(
        marker.symlink_metadata()?.is_file()
            && fs::read(&marker)? == path.as_os_str().as_encoded_bytes(),
        "Nix prefix belongs to another package group"
    );
    ensure!(
        digest(&root, Verification::Contents)? == receipt.digest,
        "modified Nix package group"
    );
    for path in receipt
        .pkg_config_dirs
        .iter()
        .chain(&receipt.cmake_prefixes)
    {
        ensure!(
            path.starts_with(&root) && path.is_dir() && path.canonicalize()?.starts_with(&root),
            "invalid Nix discovery path"
        );
    }
    Ok(Some(PackageEnvironment {
        pkg_config_dirs: receipt.pkg_config_dirs,
        cmake_prefixes: receipt.cmake_prefixes,
        ..Default::default()
    }))
}

fn existing(group: &NixGroup) -> Result<Option<PackageEnvironment>> {
    let Some(root) = NixRoot::existing()? else {
        return Ok(None);
    };
    read(root.path(), group)
}

pub(super) fn installed(group: &NixGroup) -> Result<bool> {
    file::run_blocking(|| Ok(existing(group)?.is_some()))
}

// Activation has no evaluator or cache client. Match the active requests
// against the lock first. Only an exact receipt from a verified install can
// authenticate the selected identities, including whether dev was present.
fn check_requests(group: &NixGroup, requests: &[PackageRequest]) -> Result<()> {
    ensure!(!requests.is_empty(), "empty Nix package group");
    ensure!(same_source(group)?, "Nix package source pin changed");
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
        let _guard = LockFile::at(&receipt_path(parent, group)?.with_extension("lock")).lock()?;
        if read(parent, group)?.is_some() {
            return Ok(());
        }
        let cache = NixCache::new()?;
        materialize(
            parent,
            &root.store(),
            group,
            outputs,
            &mise_pkg::nix::Client::default(),
            |key| cache.fetch(key),
        )
    })
}

fn materialize<R: Read>(
    parent: &Path,
    store: &Path,
    group: &NixGroup,
    outputs: &[Output],
    client: &mise_pkg::nix::Client,
    fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<()> {
    let root = tempfile::Builder::new()
        .prefix("p")
        .rand_bytes(GROUP_ID_LEN)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let receipt_path = receipt_path(parent, group)?;
    let publish = || -> Result<()> {
        let installed = nixpkgs::install_group(outputs, client, store, root.path(), fetch)?;
        fs::write(
            root.path().join(".mise-package"),
            receipt_path.as_os_str().as_encoded_bytes(),
        )?;
        // Find modules such as FindZLIB search include and lib relative to
        // each prefix even when the package ships no CMake config. Only the
        // first object of each verified report is a requested output.
        let mise_pkg::group::Local::Nix(reports) = installed.local else {
            eyre::bail!("expected Nix installation reports");
        };
        let mut cmake_prefixes = Vec::new();
        for report in reports {
            let output = report
                .objects
                .first()
                .ok_or_else(|| eyre!("empty Nix closure"))?;
            let path = &output.path;
            if installed.environment.cmake_prefixes.contains(path)
                || ["include", "lib", "lib64"]
                    .iter()
                    .any(|dir| path.join(dir).is_dir())
            {
                cmake_prefixes.push(path.clone());
            }
        }
        let receipt = Receipt {
            group: group.clone(),
            root: root.path().to_owned(),
            digest: digest(root.path(), Verification::Contents)?,
            pkg_config_dirs: installed.environment.pkg_config_dirs,
            cmake_prefixes,
        };
        let pending = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&pending, &receipt)?;
        pending.persist_noclobber(receipt_path)?;
        Ok(())
    };
    if let Err(error) = publish() {
        // A later output can fail after read-only objects were published.
        // Only clean the fresh reservation, never a path from a receipt.
        file::remove_all(root.keep())?;
        return Err(error);
    }
    let _ = root.keep();
    Ok(())
}

#[cfg(test)]
mod tests;
