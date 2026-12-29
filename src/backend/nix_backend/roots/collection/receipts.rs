//! Inspect only the managed prefix namespace under the exclusive parent
//! lock. Do not follow ownership markers into slots, projects or symlinks.
use super::super::super::gc;
use super::{present, private};
use jdix_lib::nix::{Client, Object};
use jdx_err::{Result, ensure, err};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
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

pub(super) fn id(name: &str, len: usize) -> bool {
    name.len() == len && name.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub(super) fn scan(
    parent: &Path,
    client: &Client,
    deadline: Option<Instant>,
) -> Result<Vec<Object>> {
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
            marker(&path.join(".owner"))?;
        } else {
            marker(&path.join(".mise-package"))?;
        }
        let receipt = gc::Retirement::load(&path, client)?
            .ok_or_else(|| err!("missing Nix GC receipt at {}", path.display()))?;
        prefixes.insert(path, receipt.objects().collect::<Vec<_>>());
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
    Ok(prefixes.into_values().flatten().collect())
}
