//! Private copies of tools without a receipt. An install writes that last, so mostly nobody
//! can use such a copy. But a receipt can also be lost while its tool is still installed.
//!
//! All this holds the store's exclusive lock, and an install holds that lock shared from before
//! it makes a copy until the receipt is there. So no running mise still fills one of these.
use super::Registry;
use crate::backend::nix_backend::install::MAN;
use crate::backend::previous_install;
use crate::dirs;
use crate::install_layout::{catalog::Catalog, resolver};
use crate::toolset::install_state;
use jdix_lib::nix::Object;
use jdx_err::{Result, ensure, err};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// What a copy without a receipt is.
pub(super) enum Copy {
    /// An install into this folder began it and never completed it.
    Unfinished(PathBuf),
    /// Its tool uses another copy.
    Replaced { prefix: PathBuf, slot: PathBuf },
    /// It may be in use. It stays, with every object that it can be made of.
    Unclear(Unclear),
}

pub(super) struct Unclear {
    prefix: PathBuf,
    /// The installation folder of its tool, if that is known.
    slot: Option<PathBuf>,
    why: String,
}

/// The installation folder that owns the copy `prefix`, by the contents of its `.owner`.
pub(super) fn slot(prefix: &Path) -> io::Result<PathBuf> {
    let owner = std::fs::read(prefix.join(".owner"))?;
    Ok(PathBuf::from(OsStr::from_bytes(&owner)))
}

/// What `prefix` is, whose owner is `slot`.
pub(super) fn check(prefix: &Path, slot: &Path) -> Copy {
    look(prefix, slot).unwrap_or_else(|why| {
        Copy::Unclear(Unclear {
            prefix: prefix.to_owned(),
            slot: Some(slot.to_owned()),
            why: format!("its receipt is missing, and {why:#}"),
        })
    })
}

/// The same for one that has lost its `.owner`, as after an `rm -rf` that failed. A tool that is
/// installed can still lead to it.
pub(super) fn without_owner(prefix: &Path) -> Result<Unclear> {
    for entry in prefix.read_dir()? {
        let name = entry?.file_name();
        ensure!(
            name == "r" || name == MAN || name.as_bytes().starts_with(b".mise-"),
            "unexpected {}",
            name.display()
        );
    }
    let slot = user_of(prefix)?;
    Ok(Unclear {
        prefix: prefix.to_owned(),
        why: match slot {
            Some(_) => "the name of its owner is missing".into(),
            None => "no installed tool leads to it".into(),
        },
        slot,
    })
}

/// The installation folder whose first link leads to `prefix`.
fn user_of(prefix: &Path) -> Result<Option<PathBuf>> {
    let real = prefix.canonicalize()?;
    let folders = |path: &Path| -> io::Result<Vec<PathBuf>> {
        let entries = match path.read_dir() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            entries => entries?.collect::<io::Result<Vec<_>>>()?,
        };
        let paths = entries.into_iter().map(|entry| entry.path());
        Ok(paths.filter(|path| path.is_dir()).collect())
    };
    for root in [*dirs::INSTALLS, *dirs::INSTALL_STORE] {
        for tool in folders(root)? {
            for slot in folders(&tool)?.into_iter().chain([tool]) {
                let target = match slot.join(".mise-nix").read_link() {
                    Ok(target) => slot.join(target),
                    // Not a tool of this backend.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                };
                if target == prefix || target == real {
                    // Not by a link such as `latest`.
                    return Ok(Some(slot.canonicalize()?));
                }
            }
        }
    }
    Ok(None)
}

/// An error if `prefix` can be in use.
fn look(prefix: &Path, slot: &Path) -> Result<Copy> {
    ensure!(slot.is_absolute(), "its owner is unknown");
    let waiting = previous_install::hidden_paths(slot);
    let [previous, failed] = waiting.ok_or_else(|| err!("its owner is unknown"))?;
    let real = prefix.canonicalize()?;
    let (mut begun, mut has_programs) = (false, false);
    for place in [slot, &previous, &failed] {
        let entries = match place.read_dir() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            let is_bin = *place != *previous && entry.file_name() == "bin";
            has_programs |= is_bin;
            if !entry.file_type()?.is_symlink() {
                ensure!(!is_bin, "the tool is installed");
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
    if begun {
        // Whatever it leads to, an install makes this last.
        ensure!(!has_programs, "the tool is installed");
        return Ok(Copy::Unfinished(slot.to_owned()));
    }
    ensure!(has_another(slot), "{} does not use it", slot.display());
    let (prefix, slot) = (prefix.to_owned(), slot.to_owned());
    Ok(Copy::Replaced { prefix, slot })
}

/// Whether `slot` leads to a copy that it owns. Its links are known not to lead to the one in
/// question.
fn has_another(slot: &Path) -> bool {
    let target = slot.join(".mise-nix").read_link();
    target.is_ok_and(|target| self::slot(&slot.join(target)).is_ok_and(|owner| owner == slot))
}

fn is_marked_incomplete(slot: &Path) -> Result<bool> {
    let markers = install_state::incomplete_markers()?;
    let mut paths = markers.into_iter().filter_map(|marker| marker.path);
    // The owner is recorded without links in its path.
    Ok(paths.any(|path| path.canonicalize().is_ok_and(|path| path == slot)))
}

/// Every object of the store that the copy `prefix` can be made of. In a copy the hash of a
/// package is another one, so these are all with the same name and version. It is an error if
/// one of its packages is in the store under no such name, unless `unused`: then no installed tool
/// leads to the copy, and a part of it can be gone.
pub(super) fn objects(prefix: &Path, registry: &Registry, unused: bool) -> Result<Vec<Object>> {
    let mut packages = BTreeMap::new();
    for payload in ["r", MAN] {
        let entries = match prefix.join(payload).read_dir() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            entries => entries?,
        };
        for entry in entries {
            let name = entry?.file_name();
            match package(&name) {
                Err(_) if unused => continue,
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
    if let Some((name, _)) = missing.filter(|_| !unused) {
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

/// The tool of the installation folder `slot` as a user writes it.
pub(super) fn tool(slot: &Path) -> String {
    let name = |path: Option<&Path>| {
        let name = path.and_then(Path::file_name).unwrap_or_default();
        name.to_string_lossy().into_owned()
    };
    if resolver::is_primary_install(slot) {
        let catalog = Catalog::new(&**dirs::INSTALLS);
        let records = catalog.records();
        let record = records.iter().find(|r| catalog.install_dir(r) == slot);
        return record.map_or_else(
            || name(Some(slot)),
            |r| format!("{}@{}", r.identity.backend, r.identity.version),
        );
    }
    let dir = name(slot.parent());
    let tool =
        install_state::recorded_full(&dir).unwrap_or_else(|| dir.replacen("nix-", "nix:", 1));
    format!("{tool}@{}", name(Some(slot)))
}

/// What to say about copies that were not completed.
pub(super) fn unfinished_text(slots: &[PathBuf]) -> Option<String> {
    let tools: Vec<_> = slots.iter().map(|slot| tool(slot)).collect();
    (!tools.is_empty()).then(|| {
        format!(
            "The installation of {} was interrupted. `mise install` completes it, and `mise uninstall {}` frees its space",
            tools.join(", "),
            tools.join(" ")
        )
    })
}

/// What to say about a copy whose tool has another one.
pub(super) fn replaced_text(prefix: &Path, slot: &Path) -> String {
    let (tool, place) = (tool(slot), prefix.display());
    let text = format!("{tool} no longer uses its old copy {place}");
    match removal(prefix) {
        Some(command) => format!("{text}. This frees its space: `{command}`"),
        None => text,
    }
}

/// A command that deletes the copy `prefix`, for a shell. The folders of packages are read-only.
/// Their files must stay so, as they can be hard links to those in the store.
fn removal(prefix: &Path) -> Option<String> {
    let path = shell_words::quote(prefix.to_str()?);
    Some(format!(
        "find {path} -type d -exec chmod u+w {{}} + && rm -rf {path}"
    ))
}

impl Unclear {
    /// Whether no installed tool leads to it.
    pub(super) fn is_unused(&self) -> bool {
        self.slot.is_none()
    }

    pub(super) fn text(&self) -> String {
        let (prefix, why) = (self.prefix.display(), &self.why);
        let removal = removal(&self.prefix);
        let Some(slot) = &self.slot else {
            let text = format!(
                "the copy of a tool in {prefix} stays with every package that it may need: it has lost the name of its owner, and {why}"
            );
            return match removal {
                Some(command) => format!("{text}. To delete it, run `{command}`"),
                None => text,
            };
        };
        let tool = tool(slot);
        let text = format!(
            "{tool} stays with every package that it may need: for its copy {prefix}, {why}. Run `mise install --force {tool}`"
        );
        // It can also be on a disk that is not there now.
        let is_gone = slot.symlink_metadata();
        let is_gone = is_gone.is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
        match removal.filter(|_| is_gone) {
            Some(command) => format!(
                "{text}, or if you deleted the tool's folder and don't want the tool any more, `{command}`"
            ),
            None => text,
        }
    }
}
