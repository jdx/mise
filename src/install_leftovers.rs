//! Partial installations that a failed or killed install or removal leaves behind, for
//! `mise prune`.
//!
//! A removal deletes files one by one, and Windows refuses to delete the ones a
//! running program holds. What is left is no longer an installed version, so no
//! listing shows it and pruning by version never reaches it. Only the incomplete
//! marker, written before the first file is touched, still names it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use jdx_err::Result;

use crate::args::BackendArg;
use crate::backend::tool_directory_name;
use crate::config::Settings;
use crate::install_layout::{catalog, catalog::Catalog, resolver};
use crate::toolset::{RunningProcess, install_state, is_excluded_from_pruning};
use crate::{dirs, file, runtime_symlinks, tool_uninstall_hooks};

/// A partial installation.
#[derive(Debug)]
pub struct Leftover {
    pub path: PathBuf,
    /// The directory names of the tools whose incomplete marker names it.
    tools: Vec<String>,
}

#[derive(Debug, Default)]
pub struct Leftovers {
    pub found: Vec<Leftover>,
    /// Those that stay because processes still run from them.
    pub running: Vec<(PathBuf, Vec<RunningProcess>)>,
}

/// What became of a leftover [`remove`] was asked to delete.
#[derive(Debug)]
pub enum Removal {
    Removed,
    /// An install took it over since it was found.
    Taken,
    /// These processes have been started from it since it was found.
    Running(Vec<RunningProcess>),
    /// Some processes cannot be seen, so one may run from it.
    Unknown,
}

/// The partial installations in the user's own installs directory, of `tools` only
/// unless empty.
pub fn find(tools: &[&BackendArg]) -> Result<Leftovers> {
    // A failed install then stays for the user to look at.
    if Settings::get().always_keep_install {
        return Ok(Leftovers::default());
    }
    let catalog = Catalog::new(&**dirs::INSTALLS);
    let mut by_path = BTreeMap::<PathBuf, Vec<String>>::new();
    for (tool, version) in install_state::incomplete_markers()? {
        let path = path_of(&catalog, &tool, &version);
        by_path.entry(path).or_default().push(tool);
    }
    let mut leftovers = Leftovers::default();
    for (path, marked_by) in by_path {
        let named = tools.is_empty()
            || tools
                .iter()
                .any(|ba| marked_by.contains(&ba.tool_dir_name()));
        if !named || marked_by.iter().any(|tool| is_excluded(tool)) {
            continue;
        }
        let leftover = Leftover {
            path,
            tools: marked_by,
        };
        if is_partial(&leftover) && !is_locked(&leftover.path) {
            leftovers.found.push(leftover);
        }
    }
    keep_running(&mut leftovers);
    Ok(leftovers)
}

/// Deletes a partial installation and the links to it, unless it came into use since it
/// was found, for example while a confirmation was pending.
pub fn remove(leftover: &Leftover) -> Result<Removal> {
    let path = &leftover.path;
    let lock = install_state::try_lock_install_path(path)?;
    if lock.is_none() || !is_partial(leftover) {
        return Ok(Removal::Taken);
    }
    let mut running = crate::toolset::processes_running_in(vec![leftover.with_links_dirs()]);
    if let Some(processes) = running.processes.remove(path) {
        return Ok(Removal::Running(processes));
    }
    if running.incomplete {
        return Ok(Removal::Unknown);
    }
    let hooks = tool_uninstall_hooks::record_of(path);
    file::remove_all(path)?;
    if resolver::is_primary_install(path) {
        catalog::drop_receipt(path)?;
        resolver::unlink_installation(path);
    }
    tool_uninstall_hooks::forget_removed(&hooks, path);
    install_state::clear_incomplete_markers_of(&leftover.tools, path)?;
    for dir in leftover.tool_dirs() {
        runtime_symlinks::remove_missing_symlinks_in_dir_holding(&dir, &[path])?;
    }
    Ok(Removal::Removed)
}

impl Leftover {
    fn tool_dirs(&self) -> Vec<PathBuf> {
        self.tools
            .iter()
            .map(|tool| dirs::INSTALLS.join(tool))
            .collect()
    }

    /// With the directories whose links a process can have been started through: a script
    /// is run by an interpreter from elsewhere, and often through an alias such as `1`.
    fn with_links_dirs(&self) -> (PathBuf, Vec<PathBuf>) {
        (self.path.clone(), self.tool_dirs())
    }
}

/// The directory that the incomplete marker `version` of `tool` is about: in the identity
/// layout it is the name of the installation.
fn path_of(catalog: &Catalog, tool: &str, version: &str) -> PathBuf {
    if resolver::has_hash_suffix(version) && catalog.is_reserved(version) {
        catalog.store().join(version)
    } else {
        dirs::INSTALLS.join(tool).join(version)
    }
}

/// Whether the tool with the directory name `tool` is in `prune.exclude`, by its short or
/// its full name.
fn is_excluded(tool: &str) -> bool {
    let named = |name: &String| tool_directory_name(name) == tool;
    Settings::get().prune.exclude.iter().any(named)
        || is_excluded_from_pruning(&install_state::tool_of_dir(tool))
}

/// Whether `leftover` is a directory of mise's that is still marked and no complete
/// installation.
fn is_partial(leftover: &Leftover) -> bool {
    let path = &leftover.path;
    path.is_dir()
        && !file::is_symlink_or_junction(path)
        // A Nix installation owns files outside its directory, which only the Nix backend
        // can release.
        && !file::entry_exists(path.join(".mise-nix"))
        && install_state::is_marked_incomplete(&leftover.tools, path)
        && (!resolver::is_primary_install(path)
            || (catalog::read_receipt(path).is_none() && !catalog::receipt_hidden(path)))
}

/// Whether an install or removal of `path` is under way, or that cannot be told.
fn is_locked(path: &Path) -> bool {
    match install_state::try_lock_install_path(path) {
        Ok(lock) => lock.is_none(),
        Err(err) => {
            debug!("could not lock {}: {err:#}", path.display());
            true
        }
    }
}

/// Takes the directories that processes run from out of the found ones, or all of them
/// when some processes cannot be seen.
fn keep_running(leftovers: &mut Leftovers) {
    let Leftovers { found, running } = leftovers;
    let candidates = found.iter().map(Leftover::with_links_dirs).collect();
    let mut scanned = crate::toolset::processes_running_in(candidates);
    if scanned.incomplete && !found.is_empty() {
        warn!(
            "not removing partial installations: some of your running processes are hidden from mise"
        );
        found.clear();
    }
    found.retain(|leftover| match scanned.processes.remove(&leftover.path) {
        Some(processes) => {
            running.push((leftover.path.clone(), processes));
            false
        }
        None => true,
    });
}
