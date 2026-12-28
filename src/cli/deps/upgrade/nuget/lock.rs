//! Refreshes packages.lock.json files. Only NuGet can work out which packages
//! the others need, so the project's own `dotnet restore` does that, in a copy.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use eyre::{Result, WrapErr, bail, ensure};
use itertools::Itertools;
use serde::Deserialize;

use super::super::DepsUpgrade;
use super::super::ci::walk;
use super::super::tools::{self, Tools};
use super::config;
use super::project::Project;

/// A packages.lock.json: the packages of each target framework, by id.
#[derive(Debug, Default, Deserialize)]
pub(super) struct Lock {
    #[serde(default)]
    dependencies: BTreeMap<String, BTreeMap<String, Locked>>,
}

#[derive(Debug, Deserialize)]
struct Locked {
    resolved: Option<String>,
    #[serde(default)]
    dependencies: BTreeMap<String, String>,
}

/// A package that a refreshed lock has at another version.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Moved {
    pub package: String,
    pub version: String,
    /// The packages that need it, and it, in lowercase.
    pub needed_by: BTreeSet<String>,
}

impl Lock {
    pub(super) fn parse(text: &str) -> Result<Self> {
        Ok(serde_json::from_str(text.trim_start_matches('\u{feff}'))?)
    }

    fn has(&self, packages: &BTreeSet<String>) -> bool {
        let mut names = self.dependencies.values().flat_map(BTreeMap::keys);
        names.any(|name| packages.contains(&name.to_ascii_lowercase()))
    }

    /// What `new` has that this one does not.
    pub(super) fn moved(&self, new: &Self) -> Vec<Moved> {
        let mut moved = vec![];
        for (framework, packages) in &new.dependencies {
            let old = self.dependencies.get(framework);
            for (package, locked) in packages {
                let Some(version) = &locked.resolved else {
                    continue;
                };
                let before = old.and_then(|old| old.get(package)?.resolved.as_ref());
                if before == Some(version) {
                    continue;
                }
                let mut needed_by = BTreeSet::from([package.to_ascii_lowercase()]);
                loop {
                    let known = needed_by.len();
                    for (name, locked) in packages {
                        let mut needs = locked.dependencies.keys();
                        if needs.any(|need| needed_by.contains(&need.to_ascii_lowercase())) {
                            needed_by.insert(name.to_ascii_lowercase());
                        }
                    }
                    if needed_by.len() == known {
                        break;
                    }
                }
                moved.push(Moved {
                    package: package.clone(),
                    version: version.clone(),
                    needed_by,
                });
            }
        }
        moved
    }
}

/// Copies the project at `root` to `to`, without what Git ignores.
fn copy(root: &Path, to: &Path) -> Result<()> {
    for entry in walk(root) {
        let entry = entry?;
        let Some(kind) = entry.file_type() else {
            continue;
        };
        let dest = to.join(entry.path().strip_prefix(root)?);
        if kind.is_dir() {
            std::fs::create_dir_all(dest)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), dest)?;
        } else if kind.is_symlink() && std::fs::read_link(entry.path())?.is_relative() {
            // An absolute one would lead a write back into the project.
            crate::file::SavedLink::read(entry.path())?.write(&dest)?;
        }
    }
    Ok(())
}

/// The lock files that change with `edits`, which change `packages`, with what
/// becomes of each.
pub(super) fn refresh(
    root: &Path,
    project: &Project,
    tools: &Tools,
    edits: &BTreeMap<PathBuf, String>,
    packages: &BTreeSet<String>,
    opts: &DepsUpgrade,
) -> Result<BTreeMap<PathBuf, (String, String)>> {
    let mut stale = vec![];
    for path in &project.locks {
        let text = std::fs::read_to_string(root.join(path))?;
        let lock = Lock::parse(&text).wrap_err_with(|| format!("reading {}", path.display()))?;
        // A project that is left out has a part in this only through what it shares.
        let shares = |edited: &PathBuf| {
            let (dir, name) = (edited.parent(), edited.file_stem());
            dir.is_some_and(|dir| path.starts_with(dir))
                || name.is_some_and(|name| {
                    lock.has(&BTreeSet::from([name
                        .to_string_lossy()
                        .to_ascii_lowercase()]))
                })
        };
        if lock.has(packages) && (!super::is_excluded(path, opts) || edits.keys().any(shares)) {
            stale.push(path);
        }
    }
    if stale.is_empty() {
        return Ok(BTreeMap::new());
    }
    // The copy is elsewhere, where NuGet would not find it.
    if let Some(file) = root.ancestors().skip(1).find_map(config::file_in) {
        bail!(
            "{} has to change too, and mise cannot refresh it with {} outside the project",
            stale[0].display(),
            file.display()
        );
    }
    let temp = super::super::private_tempdir()?;
    let copied = dunce::canonicalize(temp.path())?;
    copy(root, &copied)?;
    for (path, text) in edits {
        std::fs::write(copied.join(path), text)?;
    }
    for path in &stale {
        let projects = project.locked_by(path);
        ensure!(
            !projects.is_empty(),
            "{} has to change too, and there is no project next to it",
            path.display()
        );
        for file in projects {
            let dir = file.parent().unwrap_or(Path::new(""));
            let Some(mut cmd) = tools.command("dotnet", &copied.join(dir)) else {
                bail!(
                    "{} has to change too, which takes the .NET SDK; add it with `mise use dotnet`",
                    path.display()
                );
            };
            cmd.arg("restore")
                .arg(copied.join(file))
                .args([
                    "--force-evaluate",
                    "-p:RestoreLockedMode=false",
                    "-nodeReuse:false",
                ])
                .env("DOTNET_NOLOGO", "1")
                .env("DOTNET_CLI_UI_LANGUAGE", "en");
            let what = format!("dotnet restore {}", file.display());
            tools::run(&mut cmd, &what)?;
        }
    }
    // A restore writes the locks of the projects that one refers to as well.
    let mut refreshed = BTreeMap::new();
    for path in &project.locks {
        let before = std::fs::read_to_string(root.join(path))?;
        let after = std::fs::read_to_string(copied.join(path))?;
        if before != after {
            refreshed.insert(path.clone(), (before, after));
        }
    }
    Ok(refreshed)
}

/// Every package that moved in `refreshed`.
pub(super) fn moved(refreshed: &BTreeMap<PathBuf, (String, String)>) -> Result<Vec<Moved>> {
    let mut moved = vec![];
    for (before, after) in refreshed.values() {
        moved.extend(Lock::parse(before)?.moved(&Lock::parse(after)?));
    }
    Ok(moved.into_iter().sorted().dedup().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_moved_names_what_needs_it() {
        let lock = |a: &str, c: &str| {
            Lock::parse(&format!(
                r#"{{"version": 1, "dependencies": {{"net8.0": {{
                    "A": {{"type": "Direct", "resolved": "{a}", "dependencies": {{"b": "1.0.0"}}}},
                    "B": {{"type": "Transitive", "resolved": "1.0.0", "dependencies": {{"C": "1.0.0"}}}},
                    "C": {{"type": "Transitive", "resolved": "{c}"}},
                    "D": {{"type": "Direct", "resolved": "1.0.0"}},
                    "lib": {{"type": "Project"}}
                }}}}}}"#
            ))
            .unwrap()
        };
        let moved = lock("1.0.0", "1.0.0").moved(&lock("1.0.0", "2.0.0"));
        assert_eq!(moved.len(), 1);
        assert_eq!(
            (moved[0].package.as_str(), moved[0].version.as_str()),
            ("C", "2.0.0")
        );
        assert_eq!(moved[0].needed_by, ["a", "b", "c"].map(String::from).into());
        assert!(
            lock("1.0.0", "1.0.0")
                .moved(&lock("1.0.0", "1.0.0"))
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_has_no_way_back() {
        let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let root = from.path();
        std::fs::create_dir(root.join("a")).unwrap();
        std::fs::write(root.join("a/x"), "1").unwrap();
        std::os::unix::fs::symlink("a/x", root.join("near")).unwrap();
        std::os::unix::fs::symlink(root.join("a/x"), root.join("far")).unwrap();
        copy(root, to.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(to.path().join("near")).unwrap(),
            "1"
        );
        assert!(!to.path().join("far").is_symlink());
    }
}
