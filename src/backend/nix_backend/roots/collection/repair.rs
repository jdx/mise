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
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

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
            // Read the inodes first: repair moves the tree out of the store.
            let inodes = inodes(&tree)?;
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
                    let installs = linked(&store.path, &inodes)?;
                    if installs.is_empty() {
                        info!("no install links it. Reinstall the tools that use it");
                    } else {
                        info!("reinstall these with `mise install --force <tool>@<version>`:");
                        for install in installs {
                            info!("  {}", install.display());
                        }
                    }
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

fn inodes(tree: &Path) -> Result<HashSet<Inode>> {
    let mut inodes = HashSet::new();
    for entry in walkdir::WalkDir::new(tree).same_file_system(true) {
        let meta = fs::symlink_metadata(entry?.path())?;
        if meta.is_file() {
            inodes.insert((meta.dev(), meta.ino()));
        }
    }
    Ok(inodes)
}

/// The installs whose prefixes share a file with `inodes`, by metadata only.
/// A prefix records the install that owns it in `.owner`.
fn linked(root: &Path, inodes: &HashSet<Inode>) -> Result<BTreeSet<PathBuf>> {
    let mut installs = BTreeSet::new();
    if inodes.is_empty() {
        return Ok(installs);
    }
    for prefix in fs::read_dir(root)? {
        let prefix = prefix?;
        if prefix.file_name() == "store" || !prefix.file_type()?.is_dir() {
            continue;
        }
        let shares = walkdir::WalkDir::new(prefix.path())
            .same_file_system(true)
            .into_iter()
            .filter_map(|entry| fs::symlink_metadata(entry.ok()?.path()).ok())
            .any(|meta| meta.is_file() && inodes.contains(&(meta.dev(), meta.ino())));
        if shares {
            installs.insert(match fs::read(prefix.path().join(".owner")) {
                Ok(owner) => PathBuf::from(String::from_utf8_lossy(&owner).into_owned()),
                Err(_) => prefix.path(),
            });
        }
    }
    Ok(installs)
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
        let installs = linked(root, &inodes(&object)?)?;
        assert_eq!(
            installs,
            BTreeSet::from([PathBuf::from("/installs/nix-tool/1.0"), bare])
        );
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
