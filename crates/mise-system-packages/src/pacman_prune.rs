//! `mise bootstrap packages prune` for pacman and AUR packages.
//!
//! The removal set is computed from the local database without touching
//! install reasons: everything reachable from the packages to keep stays, and
//! what is left on the pruned side (repository or foreign packages) goes. That
//! makes `--dry-run` exact and an aborted prune leaves the system unchanged.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use jdx_err::{Result, WrapErr, bail};
use mise_ui::sudo;

/// Never removed, even when undeclared: the Arch base system, pacman, what mise
/// needs to run it, and mise itself.
const ALWAYS_KEEP: &[&str] = &["base", "pacman", "sudo", "mise", "yay", "paru"];

/// Which side of the local database prune removes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneScope {
    /// packages found in a configured sync database
    Pacman,
    /// foreign packages (`pacman -Qm`), such as AUR builds
    Aur,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct LocalPackage {
    name: String,
    version: String,
    provides: Vec<String>,
    /// hard and optional dependencies, without version constraints
    requires: Vec<String>,
    groups: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrunePackage {
    pub name: String,
    pub version: String,
}

/// What is left to remove of an approved plan, given what prune would remove
/// now. A name goes only if every version it would take now was approved,
/// since removal by name takes them all.
pub fn still_approved(approved: &[PrunePackage], current: &[PrunePackage]) -> Vec<PrunePackage> {
    let changed = current
        .iter()
        .filter(|package| !approved.contains(package))
        .map(|package| package.name.as_str())
        .collect::<HashSet<_>>();
    approved
        .iter()
        .filter(|package| current.contains(package) && !changed.contains(package.name.as_str()))
        .cloned()
        .collect()
}

/// Read package names from keep files: one per line, `#` starts a comment.
pub fn read_keep_files(paths: &[PathBuf]) -> Result<Vec<String>> {
    let mut names = vec![];
    for path in paths {
        let path = mise_util::file::replace_path(path);
        if !path.is_absolute() {
            bail!(
                "system_packages.pacman_keep_files: {} must be an absolute path or start with ~/",
                path.display()
            );
        }
        // a missing file must not silently turn its packages into removals
        let contents = std::fs::read_to_string(&path).wrap_err_with(|| {
            format!(
                "system_packages.pacman_keep_files: failed to read {}",
                path.display()
            )
        })?;
        names.extend(parse_keep_file(&contents));
    }
    Ok(names)
}

fn parse_keep_file(contents: &str) -> impl Iterator<Item = String> + '_ {
    contents.lines().flat_map(|line| {
        line.split('#')
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_string)
    })
}

/// The installed packages of `scope` that neither `keep` nor anything kept
/// needs, sorted by name. `keep` holds package, virtual package and group
/// names.
pub async fn prune_plan(scope: PruneScope, keep: &[String]) -> Result<Vec<PrunePackage>> {
    let packages = parse_local_packages(&super::pacman::pacman_info().await?);
    let (foreign, warnings) = super::aur::query_foreign_packages().await?;
    // packages of a repository without a usable database look like AUR builds
    let unusable = unusable_databases(&warnings);
    if !unusable.is_empty() {
        bail!(
            "pacman cannot read every sync database, so it may report repository packages as \
             foreign; run `sudo pacman -Sy` or fix /etc/pacman.conf first:\n{}",
            unusable.join("\n")
        );
    }
    let foreign = foreign
        .lines()
        .filter_map(|line| line.split_once(' ').map(|(name, _)| name.to_string()))
        .collect::<HashSet<_>>();
    let mut keep = keep.to_vec();
    keep.extend(ALWAYS_KEEP.iter().map(|name| name.to_string()));
    keep.extend(owners(&kernel_files(Path::new("/usr/lib/modules"))?).await?);
    Ok(plan(scope, &packages, &foreign, &keep))
}

/// The lines of pacman's stderr that report a sync database it could not use.
fn unusable_databases(stderr: &str) -> Vec<&str> {
    stderr
        .lines()
        .filter(|line| line.starts_with("error:") || line.contains("database file for"))
        .collect()
}

/// Remove the planned packages in one transaction. Without `-n`, pacman saves
/// modified configuration files as `.pacsave`.
pub fn apply_prune_plan(plan: &[PrunePackage]) -> Result<()> {
    if plan.is_empty() {
        return Ok(());
    }
    let names = plan.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
    sudo::run("pacman", &super::pacman::remove_args(&names), &[])
}

/// The `<modules>/<release>/pkgbase` file of each installed kernel. Anything
/// that cannot be read fails, so that a kernel is never missed.
fn kernel_files(modules: &Path) -> Result<Vec<PathBuf>> {
    let context = || format!("failed to read installed kernels in {}", modules.display());
    let entries = match std::fs::read_dir(modules) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(vec![]),
        Err(err) => return Err(err).wrap_err_with(context),
    };
    let mut files = vec![];
    for entry in entries {
        let file = entry.wrap_err_with(context)?.path().join("pkgbase");
        match std::fs::metadata(&file) {
            Ok(_) => files.push(file),
            // not a kernel's directory
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(err) => return Err(err).wrap_err_with(context),
        }
    }
    Ok(files)
}

/// The packages that own `files`. The name inside `pkgbase` is not enough: a
/// split package's kernel need not be named after it. A file no package owns
/// has no package to keep.
async fn owners(files: &[PathBuf]) -> Result<Vec<String>> {
    let mut names = vec![];
    for file in files {
        let output = tokio::process::Command::new("pacman")
            .args(["-Qqo", "--"])
            .arg(file)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()
            .await?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.success() {
            names.extend(
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .map(str::to_string),
            );
        } else if !stderr.starts_with("error: No package owns") {
            bail!(
                "failed to find the package of {}: {}",
                file.display(),
                stderr.trim()
            );
        }
    }
    Ok(names)
}

/// `foo>=1:2.0` -> `foo`
fn bare_name(dependency: &str) -> &str {
    dependency
        .split(['<', '>', '='])
        .next()
        .unwrap_or(dependency)
}

/// Parse `LC_ALL=C pacman -Qi`. Field names start a line; continuation lines
/// are indented, and may themselves contain `:` (optional dependencies and
/// epochs).
fn parse_local_packages(output: &str) -> Vec<LocalPackage> {
    let mut packages = vec![];
    let mut package = LocalPackage::default();
    let mut field = "";
    for line in output.lines().chain(std::iter::once("")) {
        if line.trim().is_empty() {
            let package = std::mem::take(&mut package);
            if !package.name.is_empty() {
                packages.push(package);
            }
            field = "";
            continue;
        }
        let value = match line.split_once(':') {
            Some((key, value)) if !line.starts_with(char::is_whitespace) => {
                field = key.trim_end();
                value
            }
            _ => line,
        };
        let value = value.trim();
        if value == "None" {
            continue;
        }
        let names = || value.split_whitespace().map(|v| bare_name(v).to_string());
        match field {
            "Name" => package.name = value.to_string(),
            "Version" => package.version = value.to_string(),
            "Provides" => package.provides.extend(names()),
            "Depends On" => package.requires.extend(names()),
            "Groups" => package.groups.extend(names()),
            // one per line: `name: why [installed]`
            "Optional Deps" => package.requires.extend(
                value
                    .split_whitespace()
                    .next()
                    .map(|name| bare_name(name.trim_end_matches(':')).to_string()),
            ),
            _ => {}
        }
    }
    packages
}

fn plan(
    scope: PruneScope,
    packages: &[LocalPackage],
    foreign: &HashSet<String>,
    keep: &[String],
) -> Vec<PrunePackage> {
    let mut by_name: HashMap<&str, usize> = HashMap::new();
    let mut by_provide: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut by_group: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, package) in packages.iter().enumerate() {
        by_name.insert(&package.name, i);
        for provide in &package.provides {
            by_provide.entry(provide).or_default().push(i);
        }
        for group in &package.groups {
            by_group.entry(group).or_default().push(i);
        }
    }
    let providers = |name: &str| by_provide.get(name).cloned().unwrap_or_default();
    let prunable = |package: &LocalPackage| {
        foreign.contains(&package.name) == matches!(scope, PruneScope::Aur)
    };

    // the other side is left alone, so whatever it depends on has to stay
    let mut queue = (0..packages.len())
        .filter(|i| !prunable(&packages[*i]))
        .collect::<Vec<_>>();
    for name in keep {
        // `pacman -S` also takes `repo/name`
        let name = name.rsplit('/').next().unwrap_or(name);
        match by_name.get(name) {
            Some(i) => queue.push(*i),
            None => {
                queue.extend(providers(name));
                queue.extend(by_group.get(name).into_iter().flatten());
            }
        }
    }
    let mut kept = HashSet::new();
    while let Some(i) = queue.pop() {
        if !kept.insert(i) {
            continue;
        }
        // as in pacman, every installed package satisfying a dependency is
        // required by it
        for dependency in &packages[i].requires {
            queue.extend(by_name.get(dependency.as_str()));
            queue.extend(providers(dependency));
        }
    }

    let mut remove = packages
        .iter()
        .enumerate()
        .filter(|(i, package)| !kept.contains(i) && prunable(package))
        .map(|(_, package)| PrunePackage {
            name: package.name.clone(),
            version: package.version.clone(),
        })
        .collect::<Vec<_>>();
    remove.sort_by(|a, b| a.name.cmp(&b.name));
    remove
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCAL: &str = "\
Name            : app
Version         : 1:2.0-1
Provides        : None
Depends On      : libfoo>=1:1.0  sh
                  libwrapped.so=1-64
Optional Deps   : extra: for more features [installed]
                  absent>=2: not installed
Groups          : None

Name            : libfoo
Version         : 1.0-1
Depends On      : None

Name            : wrapped
Version         : 1.0-1
Provides        : libwrapped.so=1-64

Name            : bash
Version         : 5.3-1
Provides        : sh

Name            : extra
Version         : 1.0-1

Name            : grouped
Version         : 1.0-1
Groups          : tools

Name            : stray
Version         : 1.0-1
Depends On      : stray-lib

Name            : stray-lib
Version         : 1.0-1

Name            : aur-app
Version         : 1.0-1
Depends On      : aur-lib  native-for-aur

Name            : aur-lib
Version         : 1.0-1

Name            : native-for-aur
Version         : 1.0-1

Name            : aur-stray
Version         : 1.0-1
";

    fn removed(scope: PruneScope, keep: &[&str]) -> Vec<String> {
        let foreign = ["aur-app", "aur-lib", "aur-stray"]
            .map(str::to_string)
            .into_iter()
            .collect();
        let keep = keep.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        plan(scope, &parse_local_packages(LOCAL), &foreign, &keep)
            .into_iter()
            .map(|package| package.name)
            .collect()
    }

    #[test]
    fn test_plan_keeps_dependencies_of_kept_packages() {
        assert_eq!(
            removed(PruneScope::Pacman, &["extra/app", "tools"]),
            ["stray", "stray-lib"]
        );
    }

    #[test]
    fn test_plan_pacman_keeps_what_foreign_packages_need() {
        assert_eq!(
            removed(PruneScope::Pacman, &[]),
            [
                "app",
                "bash",
                "extra",
                "grouped",
                "libfoo",
                "stray",
                "stray-lib",
                "wrapped"
            ]
        );
    }

    #[test]
    fn test_plan_aur_only_removes_foreign_packages() {
        assert_eq!(removed(PruneScope::Aur, &["aur-app"]), ["aur-stray"]);
        assert_eq!(
            removed(PruneScope::Aur, &[]),
            ["aur-app", "aur-lib", "aur-stray"]
        );
    }

    #[test]
    fn test_unusable_databases() {
        let stderr = "warning: database file for 'core' does not exist (use '-Sy' to download)\n\
                      error: could not open file core.db: Unrecognized archive format\n\
                      warning: config file /etc/pacman.conf, line 9: directive 'x' not recognized.\n";
        assert_eq!(unusable_databases(stderr).len(), 2);
    }

    #[test]
    fn test_still_approved() {
        let package = |name: &str, version: &str| PrunePackage {
            name: name.to_string(),
            version: version.to_string(),
        };
        let approved = [package("a", "1"), package("k", "1"), package("k", "2")];
        // one version of `k` was replaced, so removing `k` would take it too
        let current = [package("a", "1"), package("k", "2"), package("k", "3")];
        assert_eq!(still_approved(&approved, &current), [package("a", "1")]);
        // a version that went away leaves the rest approved
        assert_eq!(
            still_approved(&approved, &approved[..2]),
            [package("a", "1"), package("k", "1")]
        );
    }

    #[test]
    fn test_parse_keep_file() {
        assert_eq!(
            parse_keep_file("# header\nfirefox\n\n  git # trailing\n").collect::<Vec<_>>(),
            ["firefox", "git"]
        );
    }

    #[test]
    fn test_kernel_files() {
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("7.0.0-arch1-1");
        std::fs::create_dir(&release).unwrap();
        std::fs::write(release.join("pkgbase"), "linux\n").unwrap();
        std::fs::create_dir(dir.path().join("extramodules")).unwrap();
        std::fs::write(dir.path().join("a-file"), "").unwrap();
        assert_eq!(kernel_files(dir.path()).unwrap(), [release.join("pkgbase")]);
        assert!(kernel_files(&dir.path().join("none")).unwrap().is_empty());
        assert!(kernel_files(&release.join("pkgbase")).is_err());
    }
}
