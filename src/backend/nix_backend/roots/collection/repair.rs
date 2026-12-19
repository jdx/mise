//! Prefixes may hard-link unchanged files from their store. Editing one
//! through a prefix changes the store object too. Repair moves such an
//! object aside and names the installs that still share its files.
use super::{Purpose, Stores, short_root};
use crate::backend::nix_backend::{NixRoot, gc};
use crate::config::Settings;
use crate::dirs;
use eyre::{Result, bail, ensure, eyre};
use mise_pkg::nix::Client;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use walkdir::os::unix::MetadataExt as _;

impl NixRoot {
    /// Only for managed roots. Holds the same locks as cleanup, so no other
    /// mise command or flake workload can use the store meanwhile.
    pub fn repair_store_object(path: &str) -> Result<()> {
        Settings::get().ensure_experimental(mise_config::experimental::NIX.what)?;
        ensure!(
            std::env::var_os("MISE_NIX_ROOT").is_none(),
            "cannot repair a custom MISE_NIX_ROOT"
        );
        let name = object_name(path)?;
        let client = Client::default();
        let stores = Stores::lock(&dirs::DATA, &short_root()?, &client, Purpose::Repair)?;
        let mut found = false;
        // An older store may copy into prefixes while a newer one links the
        // same object, so a store that cannot repair does not end the search.
        let mut copying = Vec::new();
        let mut repairable = false;
        for store in &stores.managed {
            let objects = store.registry.objects(&client).map_err(gc::name_repair)?;
            let Some(object) = objects
                .iter()
                .find(|object| object.store_path.strip_prefix("/nix/store/") == Some(name))
            else {
                continue;
            };
            found = true;
            let tree = store.path.join("store").join(name);
            // Find what links it first: repair moves the tree out of the
            // store, and a retry would find nothing to match.
            let mut unreadable = Vec::new();
            let inodes = inodes(&tree, &mut unreadable);
            let affected = linked(&store.path, &inodes, &mut unreadable)?;
            let repaired = match store.registry.repair(object) {
                Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                    copying.push(store.path.display().to_string());
                    continue;
                }
                repaired => repaired,
            };
            repairable = true;
            match repaired {
                Ok(false) => info!("{} matches its signed hash", tree.display()),
                Ok(true) => {
                    info!("moved the damaged {} aside", tree.display());
                    report(&affected, &unreadable);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    bail!("cannot repair {} now: {e}", tree.display())
                }
                Err(e) => return Err(e.into()),
            }
        }
        ensure!(found, "{name} is not an object of a managed Nix store");
        ensure!(
            repairable,
            "{} does not link prefixes to its store. Reinstall the tools that use it",
            copying.join(" and ")
        );
        Ok(())
    }
}

/// Accept the logical path, the path in mise's store or the bare name.
fn object_name(path: &str) -> Result<&str> {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.starts_with('.'))
        .ok_or_else(|| eyre!("expected a Nix store path, not {path}"))
}

type Inode = (u64, u64);

/// What a prefix that links the object belongs to, from its marker.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Affected {
    /// A tool install, from `.owner`.
    Install(PathBuf),
    /// A project's package group, by its receipt, from `.mise-package`.
    Package(PathBuf),
    /// A prefix with neither marker.
    Prefix(PathBuf),
}

/// Every regular file's inode. Never fails: what cannot be read is added to
/// `unreadable`, so the report can say the list may be incomplete.
fn inodes(tree: &Path, unreadable: &mut Vec<PathBuf>) -> HashSet<Inode> {
    let mut inodes = HashSet::new();
    for entry in walkdir::WalkDir::new(tree).same_file_system(true) {
        match entry.and_then(|entry| entry.metadata()) {
            Ok(meta) if meta.is_file() => {
                inodes.insert((meta.dev(), meta.ino()));
            }
            Ok(_) => {}
            Err(err) => unreadable.push(err.path().unwrap_or(tree).to_owned()),
        }
    }
    inodes
}

/// The prefixes that share a file with `inodes`, by metadata only. A prefix
/// that cannot be read in full is added to `unreadable` as well.
fn linked(
    root: &Path,
    inodes: &HashSet<Inode>,
    unreadable: &mut Vec<PathBuf>,
) -> Result<BTreeSet<Affected>> {
    let mut affected = BTreeSet::new();
    if inodes.is_empty() {
        return Ok(affected);
    }
    for prefix in fs::read_dir(root)? {
        let prefix = prefix?;
        if prefix.file_name() == "store" || !prefix.file_type()?.is_dir() {
            continue;
        }
        let mut shares = false;
        for entry in walkdir::WalkDir::new(prefix.path()).same_file_system(true) {
            match entry.and_then(|entry| entry.metadata()) {
                Ok(meta) if meta.is_file() && inodes.contains(&(meta.dev(), meta.ino())) => {
                    shares = true;
                    break;
                }
                Ok(_) => {}
                Err(err) => unreadable.push(err.path().unwrap_or(&prefix.path()).to_owned()),
            }
        }
        if shares {
            let marker = |name| fs::read(prefix.path().join(name)).ok();
            let path = |bytes: Vec<u8>| PathBuf::from(String::from_utf8_lossy(&bytes).into_owned());
            affected.insert(if let Some(owner) = marker(".owner") {
                Affected::Install(path(owner))
            } else if let Some(receipt) = marker(".mise-package") {
                Affected::Package(path(receipt))
            } else {
                Affected::Prefix(prefix.path())
            });
        }
    }
    Ok(affected)
}

fn report(affected: &BTreeSet<Affected>, unreadable: &[PathBuf]) {
    let installs = affected.iter().filter_map(|a| match a {
        Affected::Install(path) | Affected::Prefix(path) => Some(path),
        Affected::Package(_) => None,
    });
    let packages = affected.iter().filter_map(|a| match a {
        Affected::Package(receipt) => Some(receipt),
        _ => None,
    });
    let (installs, packages): (Vec<_>, Vec<_>) = (installs.collect(), packages.collect());
    if !installs.is_empty() {
        info!("reinstall these with `mise install --force <tool>@<version>`:");
        for install in installs {
            info!("  {}", install.display());
        }
    }
    if !packages.is_empty() {
        info!("these project package groups link it. Run `mise install` in each project:");
        for receipt in packages {
            info!("  {}", receipt.display());
        }
    }
    if !unreadable.is_empty() {
        warn!("some files could not be read, so other installs may link it too:");
        for path in unreadable {
            warn!("  {}", path.display());
        }
    } else if affected.is_empty() {
        info!("no install links it. Reinstall the tools that use it");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_installs_that_link_an_object() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let object = root.join("store/aaaa-tool");
        fs::create_dir_all(object.join("bin"))?;
        fs::write(object.join("bin/tool"), "tool")?;
        fs::write(object.join("README"), "unlinked")?;
        let owned = root.join("prefix1");
        fs::create_dir_all(owned.join("r/bin"))?;
        fs::hard_link(object.join("bin/tool"), owned.join("r/bin/tool"))?;
        fs::write(owned.join(".owner"), "/installs/nix-tool/1.0")?;
        let bare = root.join("prefix2");
        fs::create_dir_all(bare.join("r"))?;
        fs::hard_link(object.join("bin/tool"), bare.join("r/tool"))?;
        let copied = root.join("prefix3");
        fs::create_dir_all(copied.join("r"))?;
        fs::copy(object.join("README"), copied.join("r/README"))?;
        let package = root.join("pabc");
        fs::create_dir_all(package.join("r"))?;
        fs::hard_link(object.join("bin/tool"), package.join("r/tool"))?;
        fs::write(package.join(".mise-package"), "/data/nix/package-abc.json")?;
        let mut unreadable = Vec::new();
        let inodes = inodes(&object, &mut unreadable);
        let installs = linked(root, &inodes, &mut unreadable)?;
        assert_eq!(
            installs,
            BTreeSet::from([
                Affected::Install(PathBuf::from("/installs/nix-tool/1.0")),
                Affected::Package(PathBuf::from("/data/nix/package-abc.json")),
                Affected::Prefix(bare),
            ])
        );
        assert!(unreadable.is_empty());
        Ok(())
    }

    #[test]
    fn unreadable_directories_are_reported_not_fatal() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let object = root.join("store/aaaa-tool");
        fs::create_dir_all(object.join("locked"))?;
        fs::write(object.join("tool"), "tool")?;
        let hidden = root.join("prefix1/r");
        fs::create_dir_all(&hidden)?;
        fs::hard_link(object.join("tool"), hidden.join("tool"))?;
        let mode = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode));
        mode(&object.join("locked"), 0o000)?;
        mode(&hidden, 0o000)?;
        let mut unreadable = Vec::new();
        let inodes = inodes(&object, &mut unreadable);
        let installs = linked(root, &inodes, &mut unreadable);
        mode(&object.join("locked"), 0o700)?;
        mode(&hidden, 0o700)?;
        // Root reads everything, so the check only holds for other users.
        if nix::unistd::geteuid().is_root() {
            return Ok(());
        }
        assert_eq!(inodes.len(), 1);
        assert!(installs?.is_empty());
        assert_eq!(unreadable, vec![object.join("locked"), hidden]);
        Ok(())
    }

    #[test]
    fn accepts_logical_local_or_bare_store_paths() {
        let name = "0123456789abcdfghijklmnpqrsvwxyz-jq-1.7";
        for path in [
            format!("/nix/store/{name}"),
            format!("/home/me/.local/share/mise/nix/store/{name}"),
            name.to_string(),
        ] {
            assert_eq!(object_name(&path).unwrap(), name);
        }
        assert!(object_name("/nix/store/.mise-pkg-roots-v1").is_err());
    }

    #[test]
    fn names_the_mise_command_for_a_damaged_linked_object() {
        // The text mise-pkg returns for a recorded object that fails to verify.
        let text_source = "/data/nix/store/aaaa-tool no longer matches its signed hash (bad). \
             Prefixes hard-link its files, so one of them may have been edited. Repair it \
             with Registry::repair, then reinstall it and the prefixes that link it";
        let error = io::Error::new(io::ErrorKind::InvalidData, text_source);
        let text = gc::name_repair(error).to_string();
        assert!(
            text.contains("Run `mise nix store repair /data/nix/store/aaaa-tool`"),
            "{text}"
        );
        assert!(!text.contains("Registry::repair"), "{text}");
        // A wrapping error keeps the path after its own prefix.
        let wrapped = io::Error::other(format!("cannot install: {text_source}"));
        assert!(
            gc::name_repair(wrapped)
                .to_string()
                .contains("Run `mise nix store repair /data/nix/store/aaaa-tool`")
        );
        let other = gc::name_repair(io::Error::other("unrelated")).to_string();
        assert_eq!(other, "unrelated");
    }
}
