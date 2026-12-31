//! Private copies of tools without a receipt. An install writes that last, so mostly nobody
//! can use such a copy. But a receipt can also be lost while its tool is still installed.
//!
//! All this holds the store's exclusive lock, and an install holds that lock shared from before
//! it makes a copy until the receipt is there. So no running mise still fills one of these.
use super::Registry;
use crate::backend::nix_backend::install::MAN;
use crate::backend::previous_install;
use crate::dirs;
use crate::install_layout::catalog::Catalog;
use crate::toolset::install_state;
use jdix_lib::nix::Object;
use jdx_err::{Result, ensure, err};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// One that may be in use. It stays, with every object that it can be made of.
pub(super) struct Unclear {
    prefix: PathBuf,
    /// The tool that is installed with this copy, if that is known.
    tool: Option<String>,
}

/// The installation folder that owns the copy `prefix`, by the contents of its `.owner`.
pub(super) fn slot(prefix: &Path) -> io::Result<PathBuf> {
    let owner = std::fs::read(prefix.join(".owner"))?;
    Ok(PathBuf::from(OsStr::from_bytes(&owner)))
}

/// `prefix`, unless an install of `slot` began it and never completed it.
pub(super) fn check(prefix: &Path, slot: &Path) -> Option<Unclear> {
    let why = is_unfinished(prefix, slot).err()?;
    debug!("{} may be in use: {why:#}", prefix.display());
    let used = slot.join(".mise-nix").canonicalize();
    let is_used = used.is_ok_and(|used| prefix.canonicalize().is_ok_and(|real| used == real));
    // `mise install --force` refuses a folder that is behind a link by now.
    let is_used = is_used && slot.canonicalize().is_ok_and(|real| real == slot);
    Some(Unclear {
        prefix: prefix.to_owned(),
        tool: is_used.then(|| tool(slot)).flatten(),
    })
}

/// The same for one that has lost its `.owner`, as after an `rm -rf` that failed.
pub(super) fn without_owner(prefix: &Path) -> Result<Unclear> {
    for entry in prefix.read_dir()? {
        let name = entry?.file_name();
        ensure!(
            name == "r" || name == MAN || name.as_bytes().starts_with(b".mise-"),
            "unexpected {}",
            name.display()
        );
    }
    Ok(Unclear {
        prefix: prefix.to_owned(),
        tool: None,
    })
}

/// An error unless an install into `slot` began `prefix` and never completed it.
fn is_unfinished(prefix: &Path, slot: &Path) -> Result<()> {
    ensure!(slot.is_absolute(), "its owner is unknown");
    let waiting = previous_install::hidden_paths(slot);
    let [previous, failed] = waiting.ok_or_else(|| err!("its owner is unknown"))?;
    let real = prefix.canonicalize()?;
    let mut begun = false;
    for place in [slot, &previous, &failed] {
        let entries = match place.read_dir() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            // Whatever it is, an install makes this last.
            ensure!(
                *place == *previous || entry.file_name() != "bin",
                "the tool is installed"
            );
            if !entry.file_type()?.is_symlink() {
                continue;
            }
            // Also one that is relative, leads there through another link, or is broken.
            let target = place.join(entry.path().read_link()?);
            let through = place.join(".mise-nix");
            let inside = [prefix, &real, &through].map(|dir| target.starts_with(dir));
            let resolved = target.canonicalize();
            if !inside.contains(&true) && !resolved.is_ok_and(|to| to.starts_with(&real)) {
                continue;
            }
            // An install makes this link first, and all others after the receipt.
            ensure!(
                entry.file_name() == ".mise-nix" && *place != *previous,
                "the tool is installed"
            );
            begun = true;
            // This is written once the copy is complete, just before the receipt.
            let is_complete = place == slot && super::present(&slot.join(".mise-nix-record"))?;
            ensure!(
                !is_complete || is_marked_incomplete(slot)?,
                "the tool may be installed"
            );
        }
    }
    ensure!(begun, "{} does not use it", slot.display());
    Ok(())
}

fn is_marked_incomplete(slot: &Path) -> Result<bool> {
    let markers = install_state::incomplete_markers()?;
    let mut paths = markers.into_iter().filter_map(|marker| marker.path);
    // The owner is recorded without links in its path.
    Ok(paths.any(|path| path.canonicalize().is_ok_and(|path| path == slot)))
}

/// Every object of the store that the copy `prefix` can be made of. In a copy the hash of a
/// package is another one, so these are all with the same name and version. It is an error if
/// one of its packages is in the store under no such name, unless `is_partial`: then a part of
/// the copy can be gone, and its packages too.
pub(super) fn objects(prefix: &Path, registry: &Registry, is_partial: bool) -> Result<Vec<Object>> {
    let mut packages = BTreeMap::new();
    for payload in ["r", MAN] {
        let entries = match prefix.join(payload).read_dir() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            entries => entries?,
        };
        for entry in entries {
            let name = entry?.file_name();
            match package(&name) {
                Err(_) if is_partial => continue,
                name => packages.insert(name?.to_owned(), false),
            };
        }
    }
    let mut objects = Vec::new();
    for entry in registry.store().read_dir()? {
        let name = entry?.file_name();
        // The registry's own files.
        if name.as_bytes().starts_with(b".") {
            continue;
        }
        let Some(found) = packages.get_mut(package(&name)?) else {
            continue;
        };
        *found = true;
        let path = format!("/nix/store/{}", name.to_string_lossy());
        // Cleanup keeps what has neither record.
        let object = match registry.signed(&path)? {
            None => registry.local(&path)?,
            signed => signed,
        };
        objects.extend(object);
    }
    let missing = packages.iter().find(|(_, found)| !**found);
    if let Some((name, _)) = missing.filter(|_| !is_partial) {
        jdx_err::bail!("its package {name} is not in the store");
    }
    Ok(objects)
}

/// The name of a package without its hash.
fn package(name: &OsStr) -> Result<&str> {
    (name.to_str())
        .and_then(|name| name.split_once('-'))
        .map(|(_, name)| name)
        .ok_or_else(|| err!("unexpected package {}", name.display()))
}

/// The tool of the installation folder `slot` as a user writes it, if that is known. The folder
/// is recorded without links in its path.
fn tool(slot: &Path) -> Option<String> {
    let parent = slot.parent()?;
    let catalog = Catalog::new(&**dirs::INSTALLS);
    let store = catalog.store();
    if parent == store || store.canonicalize().is_ok_and(|store| parent == store) {
        let records = catalog.records();
        let found = (records.iter()).find(|r| slot.file_name() == Some(OsStr::new(&r.dir)))?;
        return Some(format!(
            "{}@{}",
            found.identity.backend, found.identity.version
        ));
    }
    let dir = parent.file_name()?.to_str()?;
    let by_name = || Some(format!("nix:{}", dir.strip_prefix("nix-")?));
    let tool = install_state::recorded_full(dir).or_else(by_name)?;
    Some(format!("{tool}@{}", slot.file_name()?.to_str()?))
}

/// The same, or else the folder itself.
pub(super) fn tool_or_folder(slot: &Path) -> String {
    tool(slot).unwrap_or_else(|| slot.display().to_string())
}

/// What to say about copies that were not completed.
pub(super) fn unfinished_text(slots: &[PathBuf]) -> Option<String> {
    let names: Vec<_> = slots.iter().map(|slot| tool_or_folder(slot)).collect();
    let tools: Vec<_> = slots.iter().filter_map(|slot| tool(slot)).collect();
    let mut text = format!("The installation of {} was interrupted", names.join(", "));
    if !tools.is_empty() {
        text += &format!(
            ". `mise install` completes it, and `mise uninstall {}` frees its space",
            tools.join(" ")
        );
    }
    (!slots.is_empty()).then_some(text)
}

impl Unclear {
    pub(super) fn text(&self) -> String {
        let prefix = self.prefix.display();
        match &self.tool {
            Some(tool) => format!(
                "{tool} stays with every package that it may need, as its copy {prefix} has no receipt. Run `mise install --force {tool}`"
            ),
            None => format!(
                "mise doesn't know whether something uses {prefix}. It stays with every package that it may need"
            ),
        }
    }
}
