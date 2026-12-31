//! Inspect only the managed prefix namespace under the exclusive parent
//! lock. Do not follow ownership markers into slots, projects or symlinks.
use super::super::super::gc;
use super::{Registry, present, private, unregistered};
use jdix_lib::nix::{Client, Object};
use jdx_err::{Result, WrapErr, ensure, err};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn marker_file(path: &Path) -> Result<std::fs::Metadata> {
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.uid() == nix::unistd::geteuid().as_raw(),
        "unsafe Nix marker at {}",
        path.display()
    );
    Ok(meta)
}

fn marker(path: &Path) -> Result<()> {
    ensure!(
        marker_file(path)?.len() > 0,
        "empty Nix marker at {}",
        path.display()
    );
    Ok(())
}

/// Whether the directory `path` has the entry `name` and no other.
fn is_alone(path: &Path, name: &str) -> Result<bool> {
    let mut entries = path.read_dir()?;
    let first = entries.next().transpose()?;
    Ok(first.is_some_and(|entry| entry.file_name() == name) && entries.next().is_none())
}

pub(super) fn id(name: &str, len: usize) -> bool {
    name.len() == len && name.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// What the private copies in a store say.
#[derive(Default)]
pub(super) struct Receipts {
    /// What they use.
    pub(super) objects: Vec<Object>,
    /// The installation folders whose install was interrupted. Nothing uses their copies.
    pub(super) unfinished: Vec<PathBuf>,
    /// Copies, with their installation folders, whose tools use other ones.
    pub(super) replaced: Vec<(PathBuf, PathBuf)>,
    /// Copies without a receipt or an owner that may be in use.
    pub(super) unclear: Vec<unregistered::Unclear>,
}

/// Whether `path` is a file that a killed mise was about to rename.
fn is_staged(name: &str) -> bool {
    name.strip_prefix(".tmp").is_some_and(|s| id(s, 6))
}

pub(super) fn scan(
    parent: &Path,
    registry: &Registry,
    client: &Client,
    deadline: Option<Instant>,
) -> Result<Receipts> {
    let mut found = Receipts::default();
    let mut prefixes = BTreeMap::new();
    let mut groups = BTreeMap::new();
    for entry in parent.read_dir()? {
        ensure!(
            deadline.is_none_or(|limit| Instant::now() < limit),
            "Nix receipt scan exceeded automatic cleanup budget"
        );
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| err!("unknown Nix entry"))?;
        match name {
            super::automatic::MARKER => {
                // Enrollment can stop after create_new. Only automatic cleanup
                // needs the identity bytes and validates them before scanning.
                marker_file(&path)?;
                continue;
            }
            ".mise-data" | ".mise-gc.lock" | ".mise-gc-v1" | "store" | "runtime" => continue,
            _ if name.ends_with(".registering") => {
                jdx_err::bail!("finish Nix package recovery before cleanup")
            }
            _ if name.starts_with("package-") && name.ends_with(".json") => {
                let (root, paths) = crate::packages::collection_receipt(parent, &path, deadline)?;
                ensure!(
                    groups.insert(root, paths).is_none(),
                    "conflicting Nix groups"
                );
                continue;
            }
            _ if is_staged(name) && entry.file_type()?.is_file() => {
                marker_file(&path)?;
                continue;
            }
            _ if entry.file_type()?.is_file()
                && (name.strip_suffix(".json").is_some_and(|s| id(s, 64))
                    || (name.starts_with("package-") && name.ends_with(".lock"))) =>
            {
                continue;
            }
            _ => {}
        }

        private(&path)?;
        let tool = id(name, super::super::ID_LEN);
        ensure!(
            tool || name.strip_prefix('p').is_some_and(|s| id(s, 3)),
            "unrecognized Nix reservation at {}",
            path.display()
        );
        // An interrupted uninstall (after removing the owner proof) or package
        // publication (before its first journal) can leave an empty private
        // directory. It has no payload, owner or receipt, so it counts the
        // same as no prefix. A receipt naming it still fails below.
        if path.read_dir()?.next().is_none() {
            continue;
        }
        if tool {
            let build = path.join(".mise-flake-build");
            if present(&build)? {
                marker(&build)?;
                ensure!(
                    !present(&path.join(".owner"))? && !present(&path.join(gc::RECORD))?,
                    "ambiguous Nix build prefix"
                );
                continue;
            }
            let owner = path.join(".owner");
            // Nothing else is there yet, or an uninstall has removed all of it. After a power
            // loss, this file can be empty then.
            if is_alone(&path, ".owner")? {
                marker_file(&owner)?;
                continue;
            }
            if !present(&owner)? {
                let context = || format!("cannot find out what uses the copy {}", path.display());
                let unclear = unregistered::without_owner(&path).wrap_err_with(context)?;
                let objects = match gc::Retirement::load(&path, client) {
                    Ok(Some(receipt)) => receipt.objects().collect(),
                    _ => unregistered::objects(&path, registry, unclear.is_unused())
                        .wrap_err_with(context)?,
                };
                found.objects.extend(objects);
                found.unclear.push(unclear);
                continue;
            }
            marker(&owner)?;
        } else {
            marker(&path.join(".mise-package"))?;
        }
        let whose = || {
            let slot = unregistered::slot(&path).ok().filter(|_| tool);
            let tool = slot.map_or("a package group".into(), |slot| unregistered::tool(&slot));
            format!("{tool} at {}", path.display())
        };
        let receipt = gc::Retirement::load(&path, client)
            .wrap_err_with(|| format!("cannot use the Nix GC receipt of {}", whose()))?;
        if let Some(receipt) = receipt {
            prefixes.insert(path, receipt.objects().collect::<Vec<_>>());
            continue;
        }
        ensure!(tool, "missing Nix GC receipt of {}", whose());
        let slot = unregistered::slot(&path)?;
        let unclear = match unregistered::check(&path, &slot) {
            unregistered::Copy::Unfinished(slot) => {
                found.unfinished.push(slot);
                continue;
            }
            unregistered::Copy::Replaced { prefix, slot } => {
                found.replaced.push((prefix, slot));
                continue;
            }
            unregistered::Copy::Unclear(unclear) => unclear,
        };
        let objects = unregistered::objects(&path, registry, false)
            .wrap_err_with(|| format!("missing Nix GC receipt of {}", whose()))?;
        found.objects.extend(objects);
        found.unclear.push(unclear);
    }
    for (root, paths) in groups {
        let objects = prefixes
            .get(&root)
            .ok_or_else(|| err!("missing Nix package prefix"))?;
        ensure!(
            objects
                .iter()
                .map(|o| o.store_path.clone())
                .collect::<BTreeSet<_>>()
                == paths,
            "Nix package selection disagrees with GC receipt"
        );
    }
    // Repaired groups can leave an older prefix with independent readers.
    // Never retire it or omit its owners just because the group now moved.
    found.objects.extend(prefixes.into_values().flatten());
    Ok(found)
}
