//! What failed or killed installs and removals leave behind, for `mise prune`.
//!
//! A removal deletes files one by one, and Windows refuses to delete the ones a
//! running program holds. What is left is no longer an installed version, so no
//! listing shows it and pruning by version never reaches it. The same goes for an
//! install that was killed, for the directory it was unpacking into, and for links
//! that name a version which is gone.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use jdx_err::Result;

use crate::args::BackendArg;
use crate::config::Settings;
use crate::install_layout::{catalog, catalog::Catalog, resolver};
use crate::toolset::{RunningProcess, install_state};
use crate::{dirs, file, runtime_symlinks, tool_uninstall_hooks};

/// How old an unpacking directory has to be before it counts as abandoned. Its name
/// does not say which install it belongs to, so no lock tells whether that one is
/// still running.
const STAGING_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LeftoverKind {
    /// An installation directory whose install or removal did not finish.
    Installation,
    /// A temporary directory an install was unpacking into.
    Staging,
    /// A version link whose installation is gone.
    Link,
}

impl LeftoverKind {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Installation => "an install or uninstall that did not finish",
            Self::Staging => "a temporary directory of an install that did not finish",
            Self::Link => "a link to a version that is gone",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leftover {
    pub path: PathBuf,
    pub kind: LeftoverKind,
}

#[derive(Debug, Default)]
pub struct Leftovers {
    pub found: Vec<Leftover>,
    /// Directories that stay because processes still run from them.
    pub running: Vec<(PathBuf, Vec<RunningProcess>)>,
    /// The tool directories that were looked at.
    tool_dirs: Vec<PathBuf>,
}

/// Which tools' leftovers to look for.
struct Scope {
    /// The tools named on the command line; empty for all.
    tools: Vec<ToolPlaces>,
    /// The tools in `prune.exclude`.
    excluded: Vec<ToolPlaces>,
}

/// Where the leftovers of one tool can be.
struct ToolPlaces {
    dir: PathBuf,
    backends: Vec<String>,
}

impl ToolPlaces {
    fn of(ba: &BackendArg) -> Self {
        Self {
            dir: ba.installs_path().to_path_buf(),
            backends: resolver::backends_of(ba),
        }
    }
}

impl Scope {
    fn new(tools: &[&BackendArg]) -> Self {
        Self {
            tools: tools.iter().map(|ba| ToolPlaces::of(ba)).collect(),
            excluded: Settings::get()
                .prune
                .exclude
                .iter()
                .map(|name| ToolPlaces::of(&BackendArg::from(name.as_str())))
                .collect(),
        }
    }

    fn has_dir(&self, dir: &Path) -> bool {
        let names = |tool: &ToolPlaces| tool.dir == dir;
        (self.tools.is_empty() || self.tools.iter().any(names)) && !self.excluded.iter().any(names)
    }

    /// Whether an installation of `backend` is in scope. One whose record is lost
    /// belongs to no tool that could be named.
    fn has_backend(&self, backend: Option<&String>) -> bool {
        let names =
            |tool: &ToolPlaces| backend.is_some_and(|backend| tool.backends.contains(backend));
        (self.tools.is_empty() || self.tools.iter().any(names)) && !self.excluded.iter().any(names)
    }
}

/// The leftovers in the user's own installs directory, of `tools` only unless empty.
pub fn find(tools: &[&BackendArg]) -> Result<Leftovers> {
    let scope = Scope::new(tools);
    let installs: &Path = &dirs::INSTALLS;
    let tool_dirs = real_subdirs(installs)?
        .into_iter()
        .filter(|name| !resolver::is_reserved_dir(installs, name))
        .map(|name| installs.join(name))
        .filter(|dir| scope.has_dir(dir))
        .collect::<Vec<_>>();

    let mut found = vec![];
    // With `always_keep_install` a failed install stays for the user to look at.
    if !Settings::get().always_keep_install {
        found.extend(unfinished_in_store(&Catalog::new(installs), &scope)?);
        for dir in &tool_dirs {
            found.extend(
                install_state::unfinished_version_dirs(dir)?
                    .into_iter()
                    .filter(|path| !is_nix_slot(path)),
            );
        }
        found.retain(|path| !is_locked(path));
    }
    let mut found = found
        .into_iter()
        .map(|path| Leftover {
            path,
            kind: LeftoverKind::Installation,
        })
        .collect::<Vec<_>>();

    let mut staging_parents = tool_dirs.iter().cloned().collect::<BTreeSet<_>>();
    if tools.is_empty() {
        staging_parents.extend([installs.to_path_buf(), dirs::INSTALL_STORE.to_path_buf()]);
    }
    for parent in staging_parents {
        found.extend(
            abandoned_staging(&parent)?
                .into_iter()
                .map(|path| Leftover {
                    path,
                    kind: LeftoverKind::Staging,
                }),
        );
    }

    let running = keep_running(&mut found);
    for dir in &tool_dirs {
        found.extend(
            runtime_symlinks::missing_symlinks_in_dir(dir)?
                .into_iter()
                .map(|path| Leftover {
                    path,
                    kind: LeftoverKind::Link,
                }),
        );
    }
    Ok(Leftovers {
        found,
        running,
        tool_dirs,
    })
}

impl Leftovers {
    /// Removes the links in the tool directories that lead nowhere, which includes
    /// those to installations [`remove`] deleted since.
    pub fn remove_links(&self) -> Result<()> {
        for dir in &self.tool_dirs {
            // It also deletes a directory that is empty, which may not be mise's.
            if !runtime_symlinks::missing_symlinks_in_dir(dir)?.is_empty() {
                runtime_symlinks::remove_missing_symlinks_in_dir(dir)?;
            }
        }
        Ok(())
    }
}

/// Deletes a leftover directory. Returns false when an install took it over since it
/// was found.
pub fn remove(leftover: &Leftover) -> Result<bool> {
    let path = &leftover.path;
    match leftover.kind {
        LeftoverKind::Link => Ok(true),
        LeftoverKind::Staging => {
            file::remove_all(path)?;
            Ok(true)
        }
        LeftoverKind::Installation => {
            let Some(_lock) = install_state::try_lock_install_path(path)? else {
                return Ok(false);
            };
            if !is_unfinished(path) {
                return Ok(false);
            }
            let hooks = tool_uninstall_hooks::record_of(path);
            file::remove_all(path)?;
            if resolver::is_primary_install(path) {
                catalog::drop_receipt(path)?;
                resolver::unlink_installation(path);
            }
            tool_uninstall_hooks::forget_removed(&hooks, path);
            install_state::clear_incomplete_markers_of(path)?;
            Ok(true)
        }
    }
}

/// The directories in the install store that mise assigned to an installation and that
/// hold none: without a receipt, or with the marker of a removal that began.
fn unfinished_in_store(catalog: &Catalog, scope: &Scope) -> Result<Vec<PathBuf>> {
    let mut dirs = real_subdirs(catalog.store())?
        .into_iter()
        // A name mise never assigned is not its directory to delete.
        .filter(|name| resolver::has_hash_suffix(name) && catalog.is_reserved(name))
        .map(|name| catalog.store().join(name))
        .filter(|dir| lacks_receipt(dir) && !is_nix_slot(dir))
        .collect::<Vec<_>>();
    if !dirs.is_empty() {
        let backends = catalog
            .records()
            .into_iter()
            .map(|record| (catalog.install_dir(&record), record.identity.backend))
            .collect::<HashMap<_, _>>();
        dirs.retain(|dir| scope.has_backend(backends.get(dir)));
    }
    Ok(dirs)
}

fn lacks_receipt(dir: &Path) -> bool {
    catalog::removal_began(dir) || (!catalog::has_receipt(dir) && !catalog::receipt_hidden(dir))
}

fn is_unfinished(path: &Path) -> bool {
    if resolver::is_primary_install(path) {
        lacks_receipt(path)
    } else {
        install_state::is_unfinished_version_dir(path)
    }
}

/// A Nix installation owns files outside its directory, which only the Nix backend can
/// release.
fn is_nix_slot(dir: &Path) -> bool {
    file::entry_exists(dir.join(".mise-nix"))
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

/// The temporary directories in `parent` that nothing can still be unpacking into.
fn abandoned_staging(parent: &Path) -> Result<Vec<PathBuf>> {
    Ok(real_subdirs(parent)?
        .into_iter()
        .filter(|name| is_staging_name(name))
        .map(|name| parent.join(name))
        .filter(|dir| is_older_than(dir, STAGING_MAX_AGE))
        .collect())
}

/// Whether `name` is one the `tempfile` crate gives a directory by default.
fn is_staging_name(name: &str) -> bool {
    name.strip_prefix(".tmp").is_some_and(|random| {
        random.len() == 6 && random.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

/// Goes by the later of when `dir` was created and changed: unpacking an archive can
/// set the modification time to the one it recorded.
fn is_older_than(dir: &Path, age: Duration) -> bool {
    let Ok(meta) = dir.symlink_metadata() else {
        return false;
    };
    [meta.modified(), meta.created()]
        .into_iter()
        .flatten()
        .max()
        .and_then(|latest| SystemTime::now().duration_since(latest).ok())
        .is_some_and(|elapsed| elapsed > age)
}

/// Takes the directories that processes run from out of `found`, or all of them when
/// some processes cannot be seen.
fn keep_running(found: &mut Vec<Leftover>) -> Vec<(PathBuf, Vec<RunningProcess>)> {
    let paths = found.iter().map(|l| l.path.clone()).collect::<Vec<_>>();
    let mut running = crate::toolset::processes_running_in(&paths);
    if running.incomplete && !found.is_empty() {
        warn!(
            "not removing what unfinished installs and uninstalls left behind: some of your running processes are hidden from mise"
        );
        found.clear();
    }
    let mut kept = vec![];
    found.retain(|leftover| match running.processes.remove(&leftover.path) {
        Some(processes) => {
            kept.push((leftover.path.clone(), processes));
            false
        }
        None => true,
    });
    kept
}

/// The names of the directories in `dir`, without links to directories.
fn real_subdirs(dir: &Path) -> Result<Vec<String>> {
    Ok(file::dir_subdirs(dir)?
        .into_iter()
        .filter(|name| !file::is_symlink_or_junction(&dir.join(name)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install_layout::{identity::InstallIdentity, record::Receipt};

    fn everything() -> Scope {
        Scope {
            tools: vec![],
            excluded: vec![],
        }
    }

    fn places(dir: &str, backend: &str) -> ToolPlaces {
        ToolPlaces {
            dir: dir.into(),
            backends: vec![backend.into()],
        }
    }

    #[test]
    fn only_assigned_directories_without_a_receipt_are_unfinished() {
        let tmp = tempfile::tempdir().unwrap();
        let catalog = Catalog::with_store(tmp.path().join("installs"), tmp.path().join("i"));
        let allocate = |version: &str| {
            let record = catalog
                .allocate(&InstallIdentity {
                    backend: "aqua:test/leftover".into(),
                    version: version.into(),
                    platform: "linux-x64".into(),
                    ..Default::default()
                })
                .unwrap();
            let dir = catalog.install_dir(&record);
            std::fs::create_dir_all(&dir).unwrap();
            (dir, record)
        };
        let (left, _) = allocate("1.0.0");
        let (complete, record) = allocate("2.0.0");
        let receipt = Receipt {
            record,
            requested_as: None,
            mise_version: None,
        };
        catalog::write_receipt(&complete, &receipt).unwrap();
        // Looks like an installation, but mise never assigned the name.
        std::fs::create_dir(catalog.store().join("mine-abcdefgh")).unwrap();

        let find = |scope: &Scope| unfinished_in_store(&catalog, scope).unwrap();
        assert_eq!(find(&everything()), std::slice::from_ref(&left));

        let named = |backend| Scope {
            tools: vec![places("/installs/x", backend)],
            excluded: vec![],
        };
        assert_eq!(
            find(&named("aqua:test/leftover")),
            std::slice::from_ref(&left)
        );
        assert!(find(&named("aqua:test/other")).is_empty());
        let excluded = Scope {
            tools: vec![],
            excluded: vec![places("/installs/x", "aqua:test/leftover")],
        };
        assert!(find(&excluded).is_empty());

        // A removal that began left its marker in place of the receipt.
        catalog::void_receipt(&complete).unwrap();
        assert_eq!(find(&everything()).len(), 2);
        // Its files outside the directory are for the Nix backend to release.
        std::fs::create_dir(left.join(".mise-nix")).unwrap();
        assert_eq!(find(&everything()), [complete]);
    }

    #[test]
    fn staging_directories_are_told_by_name_and_age() {
        for name in [".tmpAb3dE9", ".tmp000000"] {
            assert!(is_staging_name(name), "{name}");
        }
        for name in [".tmp", ".tmp-abcde", "tmpAb3dE9", ".tmpAb3dE9x", ".mise"] {
            assert!(!is_staging_name(name), "{name}");
        }

        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join(".tmpAb3dE9");
        std::fs::create_dir(&staging).unwrap();
        assert!(abandoned_staging(tmp.path()).unwrap().is_empty());
        assert!(!is_older_than(&staging, Duration::from_secs(3600)));
        std::thread::sleep(Duration::from_millis(20));
        assert!(is_older_than(&staging, Duration::from_millis(1)));
        assert!(!is_older_than(&tmp.path().join("gone"), Duration::ZERO));
    }
}
