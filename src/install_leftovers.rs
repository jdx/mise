//! Partial installations that a failed or killed install or removal leaves behind, for
//! `mise prune`.
//!
//! A removal deletes files one by one, and Windows refuses to delete the ones a
//! running program holds. What is left is no longer an installed version, so no
//! listing shows it and pruning by version never reaches it. Only the incomplete
//! marker, written before the first file is touched, still names it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use jdx_err::Result;

use crate::args::BackendArg;
use crate::backend::tool_directory_name;
use crate::config::Settings;
use crate::install_layout::{catalog, catalog::Catalog, resolver};
use crate::toolset::install_state::{self, IncompleteMarker};
use crate::toolset::{RunningProcess, is_excluded_from_pruning};
use crate::{dirs, env, file, runtime_symlinks, tool_uninstall_hooks};

/// A partial installation.
#[derive(Debug)]
pub struct Leftover {
    pub path: PathBuf,
    /// The directory names of the tools whose incomplete marker names it.
    tools: Vec<String>,
    /// The tool directories that link to it, or did. A script is run by an interpreter from
    /// elsewhere, and often through one of those links.
    links_dirs: Vec<PathBuf>,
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
    let mut by_path = BTreeMap::<PathBuf, (Vec<String>, BTreeSet<String>)>::new();
    for marker in install_state::incomplete_markers()? {
        if let Some(path) = path_of(&catalog, &marker) {
            let (marked_by, linked_by) = by_path.entry(path).or_default();
            marked_by.push(marker.tool);
            linked_by.extend(marker.linked_by);
        }
    }
    let mut leftovers = Leftovers::default();
    for (path, (marked_by, linked_by)) in by_path {
        let named = tools.is_empty()
            || tools
                .iter()
                .any(|ba| marked_by.contains(&ba.tool_dir_name()));
        if !named {
            continue;
        }
        if !is_partial(&path, &marked_by) || is_locked(&path) {
            continue;
        }
        let backends = installed_from(&catalog, &path, &marked_by);
        if is_excluded(&marked_by, &backends) {
            continue;
        }
        leftovers.found.push(Leftover {
            links_dirs: links_dirs_of(&path, marked_by.iter().chain(&linked_by), &backends)?,
            path,
            tools: marked_by,
        });
    }
    keep_running(&mut leftovers);
    Ok(leftovers)
}

/// Deletes a partial installation and the links to it, unless it came into use since it
/// was found, for example while a confirmation was pending.
pub fn remove(leftover: &Leftover) -> Result<Removal> {
    let path = &leftover.path;
    let lock = install_state::try_lock_install_path(path)?;
    if lock.is_none() || !is_partial(path, &leftover.tools) {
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
    for dir in &leftover.links_dirs {
        runtime_symlinks::remove_missing_symlinks_in_dir_holding(dir, &[path])?;
    }
    Ok(Removal::Removed)
}

/// Whether `mise prune` can delete what a failed removal left of the installation `path` of
/// `ba`, once nothing uses it.
pub fn is_prunable(ba: &BackendArg, path: &Path) -> bool {
    let tools = [ba.tool_dir_name()];
    !Settings::get().always_keep_install
        && env::install_path_category(path) == env::InstallPathCategory::Local
        && is_partial(path, &tools)
        && !is_excluded(
            &tools,
            &installed_from(&Catalog::new(&**dirs::INSTALLS), path, &tools),
        )
}

impl Leftover {
    fn with_links_dirs(&self) -> (PathBuf, Vec<PathBuf>) {
        (self.path.clone(), self.links_dirs.clone())
    }
}

/// The directory in the user's own installs directory that `marker` is about, if any. In the
/// identity layout its version is the name of the installation.
fn path_of(catalog: &Catalog, marker: &IncompleteMarker) -> Option<PathBuf> {
    let version = &marker.version;
    let installation = (resolver::has_hash_suffix(version) && catalog.is_reserved(version))
        .then(|| catalog.store().join(version));
    let legacy = catalog.root().join(&marker.tool).join(version);
    match &marker.path {
        Some(path) if resolver::same_path(path, &legacy) => Some(legacy),
        Some(path) => installation.filter(|dir| resolver::same_path(path, dir)),
        // One of an older mise, which can be about a copy elsewhere, or about a version of
        // the legacy layout that has the name of an installation.
        None => installation.filter(|_| !legacy.is_dir()),
    }
}

/// The canonical backends that the installation `path`, marked by `tools`, can be from: the
/// recorded ones, since a tool can have another backend now.
fn installed_from(catalog: &Catalog, path: &Path, tools: &[String]) -> Vec<String> {
    let mut backends = tools
        .iter()
        .filter_map(|tool| install_state::recorded_full(tool))
        .map(|full| resolver::canonical_backend(&full))
        .collect::<Vec<_>>();
    if resolver::is_primary_install(path) {
        backends.extend(
            catalog
                .records()
                .into_iter()
                .filter(|record| catalog.install_dir(record) == path)
                .map(|record| record.identity.backend),
        );
    }
    backends
}

/// The tool directories whose links can lead to the installation `path`: those of `tools`,
/// which its markers name. In the identity layout every spelling of a tool links the same
/// one, so the links there are and the `backends` count too, for a marker of an older mise.
fn links_dirs_of<'a>(
    path: &Path,
    tools: impl Iterator<Item = &'a String>,
    backends: &[String],
) -> Result<Vec<PathBuf>> {
    let mut found = tools
        .map(|tool| dirs::INSTALLS.join(tool))
        .collect::<BTreeSet<_>>();
    if resolver::is_primary_install(path) {
        found.extend(
            resolver::version_links(path)
                .into_iter()
                .filter_map(|(link, _)| Some(link.parent()?.to_path_buf())),
        );
        found.extend(
            file::dir_subdirs(&dirs::INSTALLS)?
                .into_iter()
                .filter(|tool| {
                    install_state::recorded_full(tool)
                        .is_some_and(|full| backends.contains(&resolver::canonical_backend(&full)))
                })
                .map(|tool| dirs::INSTALLS.join(tool)),
        );
    }
    Ok(found.into_iter().collect())
}

/// Whether `prune.exclude` names one of `tools`, by its short or its full name, or one of
/// the `backends` it was installed from.
fn is_excluded(tools: &[String], backends: &[String]) -> bool {
    Settings::get().prune.exclude.iter().any(|name| {
        let full = resolver::canonical_backend(&BackendArg::from(name.as_str()).full());
        tools.contains(&tool_directory_name(name)) || backends.contains(&full)
    }) || tools
        .iter()
        .any(|tool| is_excluded_from_pruning(&install_state::tool_of_dir(tool)))
}

/// Whether `path` is a directory that is still marked by one of `tools` and no complete
/// installation.
fn is_partial(path: &Path, tools: &[String]) -> bool {
    path.is_dir()
        && !file::is_symlink_or_junction(path)
        // A Nix installation owns files outside its directory, which only the Nix backend
        // can release.
        && !file::entry_exists(path.join(".mise-nix"))
        && install_state::is_marked_incomplete(tools, path)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install_layout::identity::InstallIdentity;

    #[test]
    fn a_marker_is_about_the_directory_it_names() {
        let tmp = tempfile::tempdir().unwrap();
        let catalog = Catalog::with_store(tmp.path().join("installs"), tmp.path().join("i"));
        let record = catalog
            .allocate(&InstallIdentity {
                backend: "aqua:test/leftover".into(),
                version: "1.0.0".into(),
                platform: "linux-x64".into(),
                ..Default::default()
            })
            .unwrap();
        let path = |version: &str, path: Option<PathBuf>| {
            let marker = IncompleteMarker {
                tool: "leftover".into(),
                version: version.into(),
                path,
                linked_by: BTreeSet::new(),
            };
            path_of(&catalog, &marker)
        };
        let legacy = |version: &str| catalog.root().join("leftover").join(version);
        let installation = catalog.install_dir(&record);

        assert_eq!(path("1.0.0", Some(legacy("1.0.0"))), Some(legacy("1.0.0")));
        assert_eq!(
            path(&record.dir, Some(installation.clone())),
            Some(installation.clone())
        );
        // A shared copy of the same version.
        let shared = tmp.path().join("shared").join("leftover").join("1.0.0");
        assert_eq!(path("1.0.0", Some(shared)), None);

        // Those of an older mise do not say which copy of a version they are about.
        assert_eq!(path("1.0.0", None), None);
        assert_eq!(path("other-abcdefgh", None), None);
        assert_eq!(path(&record.dir, None), Some(installation));
        std::fs::create_dir_all(legacy(&record.dir)).unwrap();
        assert_eq!(path(&record.dir, None), None);
    }
}
