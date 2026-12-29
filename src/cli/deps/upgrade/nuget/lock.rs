//! Refreshes packages.lock.json files. Only NuGet can work out which packages
//! the others need, so the project's own `dotnet restore` does that, in a copy.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail, ensure};
use serde::Deserialize;

use super::super::DepsUpgrade;
use super::super::ci::walk;
use super::super::tools::{self, Tools};
use super::config;
use super::project::{self, Project};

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

    /// The packages that `new` no longer has for a framework both have.
    fn lost(&self, new: &Self) -> Vec<String> {
        let frameworks = self.dependencies.iter();
        let lost = frameworks.filter_map(|(framework, packages)| {
            let after = new.dependencies.get(framework)?;
            Some(packages.keys().filter(|name| !after.contains_key(*name)))
        });
        lost.flatten().cloned().collect()
    }

    /// What `new` has that this one does not.
    pub(super) fn moved(&self, new: &Self) -> Vec<Moved> {
        let mut moved = vec![];
        for (framework, packages) in &new.dependencies {
            let old = self.dependencies.get(framework);
            let mut needs: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (name, locked) in packages {
                for need in locked.dependencies.keys() {
                    let by = needs.entry(need.to_ascii_lowercase()).or_default();
                    by.push(name.to_ascii_lowercase());
                }
            }
            for (package, locked) in packages {
                let Some(version) = &locked.resolved else {
                    continue;
                };
                let before = old.and_then(|old| old.get(package)?.resolved.as_ref());
                if before == Some(version) {
                    continue;
                }
                let mut needed_by = BTreeSet::new();
                let mut next = vec![package.to_ascii_lowercase()];
                while let Some(name) = next.pop() {
                    if !needed_by.contains(&name) {
                        next.extend(needs.get(&name).into_iter().flatten().cloned());
                        needed_by.insert(name);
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
    let inside = dunce::canonicalize(root)?;
    let mut links = vec![];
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
        } else if kind.is_symlink() {
            // As it is, it could lead a write back into the project.
            let Ok(target) = dunce::canonicalize(entry.path()) else {
                continue;
            };
            if target.is_file() {
                std::fs::copy(target, dest)?;
            } else if let Ok(target) = target.strip_prefix(&inside) {
                links.push((to.join(target), dest));
            }
        }
    }
    for (target, link) in links {
        crate::file::make_symlink(&target, &link)?;
    }
    Ok(())
}

/// The lock files of `project` as they are.
pub(super) fn read(root: &Path, project: &Project) -> Result<BTreeMap<PathBuf, String>> {
    let read = |path: &PathBuf| Ok((path.clone(), std::fs::read_to_string(root.join(path))?));
    project.locks.iter().map(read).collect()
}

/// The lock files as they are in `before` and with `edits`, which change
/// `packages`, or none if the edits do not concern them.
pub(super) fn refresh(
    root: &Path,
    project: &Project,
    before: &BTreeMap<PathBuf, String>,
    tools: &Tools,
    edits: &BTreeMap<PathBuf, String>,
    packages: &BTreeSet<String>,
    opts: &DepsUpgrade,
) -> Result<BTreeMap<PathBuf, (String, String)>> {
    let mut stale = vec![];
    for (path, text) in before {
        let lock = Lock::parse(text).wrap_err_with(|| format!("reading {}", path.display()))?;
        // A project that is left out has a part in this only through what it shares.
        let shares = |edited: &PathBuf| {
            let name = edited.file_stem();
            project.touches(edited, path)
                || name.is_some_and(|name| {
                    lock.has(&BTreeSet::from([name
                        .to_string_lossy()
                        .to_ascii_lowercase()]))
                })
        };
        // An SDK is in no lock, and can add packages to any. A project next to it
        // can use a package under a condition that was not met.
        let dir = path.parent().unwrap_or(Path::new(""));
        let is_used = !packages.is_disjoint(&project.sdks)
            || packages.iter().any(|p| project.dirs(p).contains(dir));
        let is_touched = lock.has(packages) || is_used && !project.locked_by(path).is_empty();
        if is_touched && (!super::is_excluded(path, opts) || edits.keys().any(shares)) {
            stale.push(path);
        }
    }
    if stale.is_empty() {
        return Ok(BTreeMap::new());
    }
    // The copy is elsewhere, where NuGet and MSBuild would not find these.
    let above = root.ancestors().skip(1).find_map(|dir| {
        let imported = project::IMPORTED.map(|name| dir.join(name));
        let imported = imported.into_iter().find(|file| file.is_file());
        config::file_in(dir).or(imported)
    });
    if let Some(file) = above {
        bail!(
            "{} has to change too, and mise cannot refresh it with {} outside the project",
            stale[0].display(),
            file.display()
        );
    }
    let temp = super::super::private_tempdir()?;
    let copied = dunce::canonicalize(temp.path())?;
    copy(root, &copied)?;
    // The sources mise asked are the ones to restore from, also when Git ignores
    // the file that names them, which can have a login. The same goes for the SDKs
    // that a global.json names.
    let dirs = project
        .files
        .keys()
        .chain(&project.projects)
        .flat_map(|file| file.ancestors().skip(1));
    for dir in dirs.collect::<BTreeSet<_>>() {
        let dir = root.join(dir);
        let sdk = Some(dir.join("global.json")).filter(|file| file.is_file());
        for file in config::file_in(&dir).into_iter().chain(sdk) {
            let dest = copied.join(file.strip_prefix(root)?);
            if !dest.exists() {
                std::fs::copy(file, dest)?;
            }
        }
    }
    for path in &project.ignored {
        let dest = copied.join(path);
        if !dest.exists() {
            std::fs::copy(root.join(path), dest)?;
        }
    }
    // One above the project counts as well.
    let mut sdks = root.ancestors().map(|dir| dir.join("global.json"));
    let sdk = copied.join("global.json");
    if let Some(file) = sdks.find(|file| file.is_file())
        && !sdk.exists()
    {
        std::fs::copy(file, sdk)?;
    }
    for (path, text) in before {
        std::fs::write(copied.join(path), text)?;
    }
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
            ensure!(
                !project.excluded_sources.iter().any(|path| path == file),
                "{} has to change too, and {} sets where packages come from, which mise reads only from nuget.config",
                path.display(),
                file.display()
            );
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
                    // It would write next to those that are not in the copy.
                    "--no-dependencies",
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
    for (path, before) in before {
        let after = std::fs::read_to_string(copied.join(path))?;
        refreshed.insert(path.clone(), (before.clone(), after));
    }
    Ok(refreshed)
}

/// What a refresh did to one lock file.
pub(super) struct Changed<'a> {
    pub path: &'a Path,
    pub moved: Vec<Moved>,
    /// The packages it no longer has.
    pub lost: Vec<String>,
}

/// What changed in each file of `refreshed`.
pub(super) fn moved(refreshed: &BTreeMap<PathBuf, (String, String)>) -> Result<Vec<Changed<'_>>> {
    let mut all = vec![];
    for (path, (before, after)) in refreshed {
        let (before, after) = (Lock::parse(before)?, Lock::parse(after)?);
        let moved = before.moved(&after).into_iter().sorted().dedup();
        all.push(Changed {
            path,
            moved: moved.collect(),
            lost: before.lost(&after),
        });
    }
    Ok(all)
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
        // Climbs to the root of the file system from anywhere.
        let up = format!("{}{}", "../".repeat(40), root.join("a").display());
        std::os::unix::fs::symlink(up, root.join("dir")).unwrap();
        std::os::unix::fs::symlink("/", root.join("outside")).unwrap();
        copy(root, to.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(to.path().join("near")).unwrap(),
            "1"
        );
        assert!(!to.path().join("far").is_symlink());
        std::fs::write(to.path().join("dir/x"), "2").unwrap();
        assert_eq!(std::fs::read_to_string(root.join("a/x")).unwrap(), "1");
        assert!(!to.path().join("outside").exists());
    }

    #[test]
    fn a_package_can_be_lost() {
        let lock = |names: &[&str]| {
            let packages = names.iter().map(|name| (*name, serde_json::json!({})));
            let packages: BTreeMap<_, _> = packages.collect();
            let lock = serde_json::json!({"dependencies": {"net8.0": packages}});
            Lock::parse(&lock.to_string()).unwrap()
        };
        assert_eq!(lock(&["A", "B"]).lost(&lock(&["A", "C"])), ["B"]);
    }
}
