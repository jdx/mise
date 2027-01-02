//! The packages a dependency update moved in its lockfiles, for the pull
//! request's description. A lockfile refresh changes no manifest requirement,
//! so this is the only place its versions are named.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use itertools::Itertools;
use jdx_err::{Result, err};
use serde::Deserialize;

use super::deps_upgrade::composer;
use super::deps_upgrade::group::go_unquote;
use super::links::{self, Source};
use crate::backend::pipx::normalize_package_name as normalize;

/// Rows beyond this are only counted.
const MAX_ROWS: usize = 100;
/// What `section` writes around its rows, at most.
const FRAME: usize = 300;
/// A longer section is folded away.
const FOLD_ROWS: usize = 20;

/// Each package name with the versions of it a lockfile holds, and the
/// registry each came from, where it is a public one with a page for it.
type Packages = BTreeMap<String, BTreeMap<String, Option<Source>>>;
/// The same, one version at a time.
type Locked = (String, String, Option<Source>);

pub(in crate::cli) struct LockChange {
    path: PathBuf,
    name: String,
    from: Vec<String>,
    to: Vec<String>,
    /// The pages of the versions in `to` that have one.
    pages: BTreeMap<String, String>,
    /// The public registry the versions in `to` came from.
    source: Option<Source>,
}

impl LockChange {
    /// The page to read about `version`, one of `to`.
    pub(super) fn page(&self, version: &str) -> Option<&str> {
        self.pages.get(version).map(String::as_str)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn to(&self) -> &[String] {
        &self.to
    }

    pub(super) fn from(&self) -> &[String] {
        &self.from
    }

    pub(super) fn source(&self) -> Option<Source> {
        self.source
    }
}

/// The lockfiles this can read, by file name.
pub(super) fn is_supported(path: &Path) -> bool {
    matches!(
        file_name(path),
        "Cargo.lock"
            | "uv.lock"
            | "poetry.lock"
            | "Gemfile.lock"
            | "go.mod"
            | "aube-lock.yaml"
            | "pnpm-lock.yaml"
            | "bun.lock"
            | "yarn.lock"
            | "npm-shrinkwrap.json"
            | "package-lock.json"
    )
}

/// Whether this can read the packages at `path`. The updates of a composer.lock
/// are listed as they were planned, so [`changes`] has none of it.
pub(super) fn has_packages(path: &Path) -> bool {
    is_supported(path) || file_name(path) == "composer.lock"
}

/// The directory of the lockfile among `lockfiles`, those the update reads, that
/// holds what the manifest at `manifest`, a Cargo or npm one, requires. That is
/// the nearest at or above it, whether or not it changed. A workspace can also
/// have members beside its directory, which only one lockfile leaves no doubt
/// about. All name their files from the repository's root.
pub(super) fn lock_dir<'a>(lockfiles: &'a BTreeSet<PathBuf>, manifest: &Path) -> Option<&'a Path> {
    let dirs: BTreeSet<&Path> = lockfiles
        .iter()
        .filter(|lockfile| locks(lockfile, manifest))
        .filter_map(|lockfile| lockfile.parent())
        .collect();
    dirs.iter()
        .copied()
        .filter(|dir| manifest.starts_with(dir))
        .max_by_key(|dir| dir.components().count())
        .or_else(|| dirs.iter().copied().exactly_one().ok())
}

/// Whether `requirement`, from the manifest at `manifest`, allows `version`.
pub(super) fn allows(manifest: &Path, requirement: &str, version: &str) -> bool {
    if file_name(manifest) == "package.json" {
        matches!(
            (nodejs_semver::Range::parse(requirement), nodejs_semver::Version::parse(version)),
            (Ok(requirement), Ok(version)) if requirement.satisfies(&version)
        )
    } else {
        matches!(
            (semver::VersionReq::parse(requirement), semver::Version::parse(version)),
            (Ok(requirement), Ok(version)) if requirement.matches(&version)
        )
    }
}

/// Whether a lockfile named like `lock` can hold what a manifest named like
/// `manifest`, a Cargo or npm one, requires.
pub(super) fn locks(lock: &Path, manifest: &Path) -> bool {
    match file_name(manifest) {
        "Cargo.toml" => file_name(lock) == "Cargo.lock",
        "package.json" => {
            is_supported(lock)
                && !matches!(
                    file_name(lock),
                    "Cargo.lock" | "uv.lock" | "poetry.lock" | "Gemfile.lock" | "go.mod"
                )
        }
        _ => false,
    }
}

fn file_name(path: &Path) -> &str {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
}

/// What moved between two versions of the lockfile at `path`. Versions are
/// opaque: a package's are listed, not ordered or paired up.
pub(super) fn changes(path: &Path, before: &str, after: &str) -> Result<Vec<LockChange>> {
    let name = file_name(path);
    let before = packages(name, before)?;
    let after = packages(name, after)?;
    let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let empty = BTreeMap::new();
    let missing = |from: &BTreeMap<String, Option<Source>>, of: &BTreeMap<_, _>| {
        let versions = from.keys().filter(|version| !of.contains_key(*version));
        versions.cloned().collect_vec()
    };
    Ok(names
        .into_iter()
        .filter_map(|name| {
            let old = before.get(name).unwrap_or(&empty);
            let new = after.get(name).unwrap_or(&empty);
            let (from, to) = (missing(old, new), missing(new, old));
            (!from.is_empty() || !to.is_empty()).then(|| LockChange {
                path: path.to_path_buf(),
                name: name.clone(),
                source: to.iter().find_map(|v| *new.get(v)?),
                pages: to
                    .iter()
                    .filter_map(|v| Some((v.clone(), links::page((*new.get(v)?)?, name, v)?)))
                    .collect(),
                from,
                to,
            })
        })
        .collect())
}

/// Whether two versions of the Cargo.lock at `path` differ only in the
/// dependencies its packages list. Everything else counts, including what
/// [`changes`] leaves out, such as the version of the project's own crates. No
/// other lockfile is compared, so a change to one never counts as only that.
pub(super) fn only_relists_dependencies(path: &Path, before: &str, after: &str) -> bool {
    let without_dependencies = |contents: &str| -> Result<toml::Table> {
        let mut lock: toml::Table = toml::from_str(contents)?;
        let packages = lock.get_mut("package").and_then(|p| p.as_array_mut());
        for package in packages.into_iter().flatten() {
            if let Some(package) = package.as_table_mut() {
                package.remove("dependencies");
            }
        }
        Ok(lock)
    };
    file_name(path) == "Cargo.lock"
        && matches!(
            (without_dependencies(before), without_dependencies(after)),
            (Ok(before), Ok(after)) if before == after
        )
}

/// Whether two versions of the lockfile at `path` hold the same versions, each in
/// as many places. [`changes`] alone does not see one of several copies, or one
/// dependent, move to a version that the lockfile had already. Only versions and
/// Git commits count: uv also writes the time of its release cutoff.
pub(super) fn moves_nothing(path: &Path, before: &str, after: &str) -> bool {
    fn words(text: &str) -> impl Iterator<Item = &str> {
        text.split(|c: char| !(c.is_ascii_alphanumeric() || "._+-".contains(c)))
            .filter(|word| !word.is_empty())
    }
    let same = || -> Result<bool> {
        if !changes(path, before, after)?.is_empty() {
            return Ok(false);
        }
        // Both hold these, as nothing was added or removed.
        let locked = all_packages(path, before)?;
        let locked: BTreeSet<&str> = locked.iter().flat_map(|(_, v)| words(v)).collect();
        let places = |text| words(text).filter(|word| locked.contains(word)).counts();
        Ok(places(before) == places(after))
    };
    same().unwrap_or(false)
}

/// `version` of a package that came from Git at `commit`: it can move to
/// another commit and keep its version. [`shown`] shortens it.
fn at_commit(version: &str, commit: &str) -> String {
    format!("{version} ({commit})")
}

/// `version` for a reader, with the commit [`at_commit`] gave it cut short.
fn shown(version: &str) -> String {
    let commit = version
        .strip_suffix(')')
        .and_then(|version| version.rsplit_once(" ("))
        .filter(|(_, commit)| commit.len() > 7 && commit.bytes().all(|b| b.is_ascii_hexdigit()));
    match commit {
        Some((version, commit)) => format!("{version} ({})", &commit[..7]),
        None => version.to_string(),
    }
}

/// The versions the lockfile at `path` holds of packages that came from a
/// public registry, with that registry.
pub(in crate::cli) fn public_packages(path: &Path, contents: &str) -> Result<Vec<PublicPackage>> {
    if !has_packages(path) {
        return Ok(vec![]);
    }
    let packages = packages(file_name(path), contents)?.into_iter();
    Ok(packages
        .flat_map(|(name, versions)| {
            let versions = versions.into_iter();
            versions.filter_map(move |(version, source)| Some((name.clone(), version, source?)))
        })
        .collect())
}

/// Every package the lockfile at `path` holds and each version of it, wherever
/// it came from.
pub(in crate::cli) fn all_packages(
    path: &Path,
    contents: &str,
) -> Result<BTreeSet<(String, String)>> {
    let packages = packages(file_name(path), contents)?.into_iter();
    Ok(packages
        .flat_map(|(name, versions)| {
            versions
                .into_keys()
                .map(move |version| (name.clone(), version))
        })
        .collect())
}

/// A package's name, a version of it and the registry it came from.
type PublicPackage = (String, String, Source);

fn packages(file: &str, contents: &str) -> Result<Packages> {
    let locked = match file {
        "Cargo.lock" | "uv.lock" | "poetry.lock" => toml_packages(file, contents)?,
        "Gemfile.lock" => gem_packages(contents),
        "go.mod" => go_packages(contents),
        "composer.lock" => composer::packages(contents)?,
        _ => js_packages(file, contents)?,
    };
    let mut packages = Packages::new();
    for (name, version, source) in locked {
        // Poetry can write a name as its package does.
        let name = match file {
            "poetry.lock" => normalize(&name),
            _ => name,
        };
        // One that is also from elsewhere does not count as public.
        let versions = packages.entry(name).or_default();
        let known = versions.get(&version).is_none_or(Option::is_some);
        versions.insert(version, source.filter(|_| known));
    }
    Ok(packages)
}

fn toml_packages(file: &str, contents: &str) -> Result<Vec<Locked>> {
    #[derive(Deserialize)]
    struct Lock {
        #[serde(default)]
        package: Vec<Package>,
    }
    #[derive(Deserialize)]
    struct Package {
        name: String,
        version: Option<String>,
        source: Option<toml::Value>,
    }
    let lock: Lock = toml::from_str(contents)?;
    Ok(lock
        .package
        .into_iter()
        // Cargo gives the project's own crates no source.
        .filter(|p| file != "Cargo.lock" || p.source.is_some())
        .filter_map(|p| {
            let text = |key: &str| p.source.as_ref()?.get(key)?.as_str();
            // Cargo names a source in one string, and uv in a table.
            let cargo = p.source.as_ref().and_then(|source| source.as_str());
            let source = match (cargo, text("registry")) {
                (Some("registry+https://github.com/rust-lang/crates.io-index"), _) => {
                    Some(Source::CratesIo)
                }
                (_, Some("https://pypi.org/simple")) => Some(Source::PyPi),
                // Poetry names only the others.
                _ if file == "poetry.lock" && p.source.is_none() => Some(Source::PyPi),
                _ => None,
            };
            // Cargo writes `git+<url>#<commit>`, and uv `{ git = "<url>#<commit>" }`.
            let git = match cargo {
                Some(source) => source.strip_prefix("git+"),
                None => text("git"),
            };
            let version = p.version?;
            let version = match git.and_then(|git| git.rsplit_once('#')) {
                Some((_, commit)) => at_commit(&version, commit),
                // Poetry has the commit in a key of its own.
                None => match text("resolved_reference") {
                    Some(commit) => at_commit(&version, commit),
                    None => version,
                },
            };
            Some((p.name, version, source))
        })
        .collect())
}

/// The `name (version)` lines of each `specs:` block. Deeper lines are a
/// gem's requirements.
fn gem_packages(contents: &str) -> Vec<Locked> {
    let (mut revision, mut source, mut remotes) = (None, None, 0);
    contents
        .lines()
        .filter_map(|line| {
            // A section starts at the margin, and names its commit or registry.
            if !line.starts_with(' ') {
                (revision, source, remotes) = (None, None, 0);
            } else if let Some(commit) = line.strip_prefix("  revision: ") {
                revision = Some(commit);
            } else if let Some(remote) = line.strip_prefix("  remote: ") {
                // An older Bundler lists several remotes in one section, which
                // does not say where each gem is from.
                source =
                    (remotes == 0 && remote == "https://rubygems.org/").then_some(Source::RubyGems);
                remotes += 1;
            }
            let line = line.strip_prefix("    ").filter(|l| !l.starts_with(' '))?;
            let (name, version) = line.strip_suffix(')')?.split_once(" (")?;
            let version = match revision {
                Some(commit) => at_commit(version, commit),
                None => version.to_string(),
            };
            Some((name.to_string(), version, source))
        })
        .collect()
}

/// The modules a `go.mod` requires. `go.sum` also keeps versions no longer
/// selected, so it is not read. One that is replaced builds from elsewhere, so
/// it has no page.
fn go_packages(contents: &str) -> Vec<Locked> {
    let mut required = false;
    let mut packages: Vec<Locked> = vec![];
    let mut replaced: Vec<(String, Option<String>)> = vec![];
    // A word Go would not read as a module or version names nothing.
    let read = |word: &str| go_unquote(word).filter(|w| !w.contains(char::is_whitespace));
    let locked = |name, version| Some((read(name)?, read(version)?, Some(Source::Go)));
    for line in contents.lines() {
        let words = line.split("//").next().unwrap_or_default();
        let words = words.split_whitespace().collect_vec();
        match words.as_slice() {
            // `replace` names the module on the line or opens a block of them,
            // with the one version it is for, if any.
            ["replace", name, "=>", ..] | [name, "=>", ..] => {
                replaced.extend(read(name).map(|name| (name, None)));
            }
            ["replace", name, version, "=>", ..] | [name, version, "=>", ..] => {
                replaced.extend(read(name).zip(read(version).map(Some)));
            }
            ["require", "("] => required = true,
            [")"] => required = false,
            ["require", name, version] => packages.extend(locked(name, version)),
            [name, version] if required => packages.extend(locked(name, version)),
            _ => {}
        }
    }
    for (name, version, source) in &mut packages {
        let replaces = |(module, only): &(String, Option<String>)| {
            module == name && only.as_ref().is_none_or(|only| only == version)
        };
        if replaced.iter().any(replaces) {
            *source = None;
        }
    }
    packages
}

/// The JavaScript formats, read by the parsers of the embedded aube.
fn js_packages(file: &str, contents: &str) -> Result<Vec<Locked>> {
    let kind = match file {
        "aube-lock.yaml" => aube_lockfile::LockfileKind::Aube,
        "pnpm-lock.yaml" => aube_lockfile::LockfileKind::Pnpm,
        "bun.lock" => aube_lockfile::LockfileKind::Bun,
        "yarn.lock" => aube_lockfile::LockfileKind::Yarn,
        "npm-shrinkwrap.json" => aube_lockfile::LockfileKind::NpmShrinkwrap,
        "package-lock.json" => aube_lockfile::LockfileKind::Npm,
        _ => return Err(err!("unsupported lockfile {file}")),
    };
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join(file), contents)?;
    let graph = aube_lockfile::parse_lockfile_selecting(
        dir.path(),
        &aube_manifest::PackageJson::default(),
        Some(kind),
    )?;
    Ok(graph
        .packages
        .into_values()
        // A linked or workspace package has no version that an update moves.
        .filter(|p| !matches!(p.local_source, Some(aube_lockfile::LocalSource::Link(_))))
        .map(|p| {
            // pnpm records no version for some packages from outside the
            // registry, and the parser marks its placeholder. Name the source.
            let unknown = p
                .extra_meta
                .contains_key(aube_lockfile::EXTRA_UNKNOWN_VERSION);
            let version = match &p.local_source {
                Some(source) if unknown => source.specifier(),
                Some(aube_lockfile::LocalSource::Git(git)) => at_commit(&p.version, &git.resolved),
                // A Git host's archive of a commit, as pnpm records it.
                Some(aube_lockfile::LocalSource::RemoteTarball(archive)) => {
                    let commit = archive.url.split(|c: char| !c.is_ascii_alphanumeric());
                    let is_commit = |word: &&str| {
                        word.len() == 40 && word.bytes().all(|b| b.is_ascii_hexdigit())
                    };
                    match commit.into_iter().find(is_commit) {
                        Some(commit) => at_commit(&p.version, commit),
                        None => p.version,
                    }
                }
                _ => p.version,
            };
            let npm = p.local_source.is_none()
                && p.alias_of.is_none()
                && p.tarball_url
                    .as_ref()
                    .is_none_or(|url| url.starts_with("https://registry.npmjs.org/"));
            (p.name, version, npm.then_some(Source::Npm))
        })
        .collect())
}

/// The "Lockfile changes" section, empty when nothing moved. It is at most
/// `budget` bytes: rows that do not fit are only counted.
pub(super) fn section(changes: &[LockChange], budget: usize) -> String {
    if changes.is_empty() || budget < FRAME {
        return String::new();
    }
    // A lockfile's text is shown literally, so it cannot add links or mentions,
    // and must not read as one of the description's markers.
    let code = |text: &str| {
        let text = super::cell(text).replace("<!--", "<! --");
        // A code span ends at a run of backticks as long as the one that
        // opened it, so open with a longer run than any in the text.
        let longest = text.split(|c| c != '`').map(str::len).max();
        let fence = "`".repeat(longest.unwrap_or_default() + 1);
        let pad = match text.starts_with('`') || text.ends_with('`') {
            true => " ",
            false => "",
        };
        format!("{fence}{pad}{text}{pad}{fence}")
    };
    let versions = |versions: &[String]| match versions.is_empty() {
        true => "-".to_string(),
        false => versions.iter().map(|v| code(&shown(v))).join(", "),
    };
    let linked = |change: &LockChange| match change.pages.is_empty() {
        true => versions(&change.to),
        false => change
            .to
            .iter()
            .map(|v| match change.page(v) {
                Some(page) => format!("[{}]({page})", code(v)),
                None => code(&shown(v)),
            })
            .join(", "),
    };
    let mut rows = String::new();
    let mut written = 0;
    for change in changes.iter().take(MAX_ROWS) {
        let row = format!(
            "| {} | {} | {} | {} |\n",
            code(&change.name),
            versions(&change.from),
            linked(change),
            code(&change.path.display().to_string())
        );
        if rows.len() + row.len() > budget - FRAME {
            break;
        }
        rows.push_str(&row);
        written += 1;
    }
    // Commits pushed on top of mise's, such as fixups, are not read.
    let mut body = "### Lockfile changes\n\nIn the commit mise made.\n\n".to_string();
    let fold = changes.len() > FOLD_ROWS;
    if fold {
        let _ = write!(
            body,
            "<details>\n<summary>{} packages changed</summary>\n\n",
            changes.len()
        );
    }
    if written > 0 {
        body.push_str("| Package | From | To | Lockfile |\n| --- | --- | --- | --- |\n");
        body.push_str(&rows);
    }
    if changes.len() > written {
        let _ = write!(body, "\nAnd {} more.\n", changes.len() - written);
    }
    if fold {
        body.push_str("\n</details>\n");
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(path: &str, before: &str, after: &str) -> String {
        section(&changes(Path::new(path), before, after).unwrap(), 60_000)
    }

    #[test]
    fn lists_cargo_versions_without_the_projects_own_crates() {
        let lock = |own: &str, dep: &str| {
            format!(
                "[[package]]\nname = \"app\"\nversion = \"{own}\"\n\n\
                 [[package]]\nname = \"dep\"\nversion = \"{dep}\"\nsource = \"registry+x\"\n"
            )
        };
        let table = table(
            "Cargo.lock",
            &lock("1.0.0", "7.6.0"),
            &lock("1.0.1", "7.6.1"),
        );
        assert!(table.contains("| `dep` | `7.6.0` | `7.6.1` | `Cargo.lock` |"));
        assert!(!table.contains("`app`"));
    }

    #[test]
    fn a_package_that_is_also_from_elsewhere_is_not_public() {
        let package = |registry: &str| {
            format!(
                "[[package]]\nname = \"dep\"\nversion = \"1.0\"\n\
                 source = {{ registry = \"{registry}\" }}\n"
            )
        };
        let public = package("https://pypi.org/simple");
        let private = package("https://example.com/simple");
        let count = |lock: String| {
            let packages = public_packages(Path::new("uv.lock"), &lock);
            packages.unwrap().len()
        };
        assert_eq!(count(format!("{public}{public}")), 1);
        assert_eq!(count(format!("{public}{private}")), 0);
        assert_eq!(count(format!("{private}{public}")), 0);
    }

    #[test]
    fn only_a_changed_dependency_list_is_relisting() {
        let lock = |own: &str, version: &str, dependencies: &str| {
            format!(
                "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"{own}\"\n\n\
                 [[package]]\nname = \"ahash\"\nversion = \"{version}\"\n\
                 source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
                 dependencies = [{dependencies}]\n"
            )
        };
        let path = Path::new("Cargo.lock");
        let before = lock("0.1.0", "0.8.17", r#""getrandom 0.4.4""#);
        let relisted = lock("0.1.0", "0.8.17", r#""getrandom 0.3.4", "getrandom 0.4.4""#);
        assert!(only_relists_dependencies(path, &before, &relisted));
        for after in [
            lock("0.1.0", "0.8.18", ""),
            // The project's own crate, which has no source.
            lock("0.2.0", "0.8.17", ""),
            before.replace("registry+", "sparse+"),
            before.replace("version = 4", "version = 5"),
            "not a lockfile".to_string(),
        ] {
            assert!(!only_relists_dependencies(path, &before, &after), "{after}");
        }
        let gems = Path::new("Gemfile.lock");
        assert!(!only_relists_dependencies(gems, &before, &relisted));
    }

    #[test]
    fn a_copy_that_joins_another_version_moves() {
        let path = Path::new("package-lock.json");
        let lock = |nested: &str, meta: &str| {
            format!(
                r#"{{"name": "app", "lockfileVersion": 3, "packages": {{
                    "": {{"dependencies": {{"a": "1", "b": "1", "foo": "1"}}}},
                    "node_modules/foo": {{"version": "1.0.1"}},
                    "node_modules/a": {{"version": "3.0.0", "dependencies": {{"foo": "1"}}}},
                    "node_modules/a/node_modules/foo": {{"version": "1.0.0"}},
                    "node_modules/b": {{"version": "3.0.0", "dependencies": {{"foo": "1"}},
                        "peerDependencies": {{"c": "*"}}, "peerDependenciesMeta": {{"c": {meta}}}}},
                    "node_modules/b/node_modules/foo": {{"version": "{nested}"}}
                }}}}"#
            )
        };
        let before = lock("1.0.0", r#"{"optional": false}"#);
        assert!(moves_nothing(path, &before, &lock("1.0.0", "{}")));
        let moved = lock("1.0.1", r#"{"optional": false}"#);
        assert!(changes(path, &before, &moved).unwrap().is_empty());
        assert!(!moves_nothing(path, &before, &moved));
        assert!(!moves_nothing(path, &before, &lock("1.0.2", "{}")));
        assert!(!moves_nothing(path, &before, "not a lockfile"));
    }

    #[test]
    fn a_copy_that_joins_another_commit_moves() {
        let path = Path::new("package-lock.json");
        let (old, new) = ("a".repeat(40), "b".repeat(40));
        let lock = |nested: &str| {
            let foo = |commit: &str| {
                format!(
                    r#"{{"version": "1.0.0", "resolved": "git+ssh://git@github.com/acme/foo.git#{commit}"}}"#
                )
            };
            format!(
                r#"{{"name": "app", "lockfileVersion": 3, "packages": {{
                    "": {{"dependencies": {{"a": "1", "b": "1", "foo": "github:acme/foo"}}}},
                    "node_modules/foo": {},
                    "node_modules/a": {{"version": "3.0.0", "dependencies": {{"foo": "github:acme/foo"}}}},
                    "node_modules/a/node_modules/foo": {},
                    "node_modules/b": {{"version": "3.0.0", "dependencies": {{"foo": "github:acme/foo"}}}},
                    "node_modules/b/node_modules/foo": {}
                }}}}"#,
                foo(&new),
                foo(&old),
                foo(nested)
            )
        };
        let (before, moved) = (lock(&old), lock(&new));
        assert!(changes(path, &before, &moved).unwrap().is_empty());
        assert!(moves_nothing(path, &before, &before));
        assert!(!moves_nothing(path, &before, &moved));
    }

    #[test]
    fn a_later_uv_cutoff_moves_nothing() {
        let path = Path::new("uv.lock");
        let lock = |seconds: &str, version: &str| {
            format!(
                "version = 1\n\n[options]\nexclude-newer = \"2026-12-26T11:28:{seconds}Z\"\n\n\
                 [[package]]\nname = \"demo\"\nversion = \"{version}\"\n\
                 source = {{ registry = \"https://pypi.org/simple\" }}\n"
            )
        };
        let before = lock("57.882943704", "1.0.0");
        assert!(moves_nothing(path, &before, &lock("58.123456789", "1.0.0")));
        assert!(!moves_nothing(
            path,
            &before,
            &lock("58.123456789", "1.0.1")
        ));
    }

    #[test]
    fn names_the_commit_of_a_package_from_git() {
        let (old, new) = ("1".repeat(40), "2".repeat(40));
        let cargo = |commit: &str| {
            format!(
                "[[package]]\nname = \"dep\"\nversion = \"1.0.0\"\n\
                 source = \"git+https://example.com/dep?branch=main#{commit}\"\n"
            )
        };
        let uv = |commit: &str| {
            format!(
                "[[package]]\nname = \"dep\"\nversion = \"1.0.0\"\n\
                 source = {{ git = \"https://example.com/dep?rev=main#{commit}\" }}\n"
            )
        };
        let poetry = |commit: &str| {
            format!(
                "[[package]]\nname = \"dep\"\nversion = \"1.0.0\"\n[package.source]\ntype = \"git\"\n\
                 url = \"https://example.com/dep\"\nresolved_reference = \"{commit}\"\n"
            )
        };
        let gems = |commit: &str| {
            format!(
                "GIT\n  remote: https://example.com/dep\n  revision: {commit}\n  specs:\n    dep (1.0.0)\n\n\
                 GEM\n  remote: https://rubygems.org/\n  specs:\n    rack (3.0.0)\n"
            )
        };
        for table in [
            table("Cargo.lock", &cargo(&old), &cargo(&new)),
            table("uv.lock", &uv(&old), &uv(&new)),
            table("poetry.lock", &poetry(&old), &poetry(&new)),
            table("Gemfile.lock", &gems(&old), &gems(&new)),
        ] {
            assert!(
                table.contains("| `dep` | `1.0.0 (1111111)` | `1.0.0 (2222222)` |"),
                "{table}"
            );
            assert!(!table.contains("rack"));
        }
        // What tells updates apart is the whole commit.
        let near = format!("{}3", &new[..39]);
        let change = &changes(Path::new("uv.lock"), &uv(&new), &uv(&near)).unwrap()[0];
        assert_eq!(change.to, [format!("1.0.0 ({near})")]);
    }

    #[test]
    fn links_only_versions_from_public_registries() {
        let cargo = |version: &str, source: &str| {
            format!("[[package]]\nname = \"dep\"\nversion = \"{version}\"\nsource = {source}\n")
        };
        for (file, source, page) in [
            (
                "Cargo.lock",
                "\"registry+https://github.com/rust-lang/crates.io-index\"",
                Some("https://crates.io/crates/dep/1.1.0"),
            ),
            ("Cargo.lock", "\"registry+https://example.com/index\"", None),
            (
                "uv.lock",
                "{ registry = \"https://pypi.org/simple\" }",
                Some("https://pypi.org/project/dep/1.1.0/"),
            ),
            (
                "uv.lock",
                "{ registry = \"https://example.com/simple\" }",
                None,
            ),
        ] {
            let table = table(file, &cargo("1.0.0", source), &cargo("1.1.0", source));
            let to = match page {
                Some(page) => format!("[`1.1.0`]({page})"),
                None => "`1.1.0`".to_string(),
            };
            assert!(table.contains(&format!("| `1.0.0` | {to} |")), "{table}");
        }
        // Poetry names a source only when it is another one.
        let poetry = |version: &str, source: &str| {
            format!("[[package]]\nname = \"dep\"\nversion = \"{version}\"\n{source}")
        };
        let private = "[package.source]\ntype = \"legacy\"\nurl = \"https://example.com/simple\"\n";
        for (source, to) in [
            ("", "[`1.1.0`](https://pypi.org/project/dep/1.1.0/)"),
            (private, "`1.1.0`"),
        ] {
            let table = table(
                "poetry.lock",
                &poetry("1.0.0", source),
                &poetry("1.1.0", source),
            );
            assert!(table.contains(&format!("| `1.0.0` | {to} |")), "{table}");
        }
    }

    #[test]
    fn lists_added_and_removed_gems_and_modules() {
        let gems = table(
            "Gemfile.lock",
            "GEM\n  specs:\n    rack (3.0.0)\n      webrick (>= 1)\n",
            "GEM\n  specs:\n    rake (13.0.0)\n",
        );
        assert!(gems.contains("| `rack` | `3.0.0` | - |"));
        assert!(gems.contains("| `rake` | - | `13.0.0` |"));
        assert!(!gems.contains("webrick"));
        // Which of several remotes a gem is from is not said.
        for remotes in [
            "https://gems.acme.dev/\n  remote: https://rubygems.org/",
            "https://rubygems.org/\n  remote: https://gems.acme.dev/",
        ] {
            let lock = format!("GEM\n  remote: {remotes}\n  specs:\n    rake (13.0.0)\n");
            assert!(
                public_packages(Path::new("Gemfile.lock"), &lock)
                    .unwrap()
                    .is_empty()
            );
        }
        let lock = "GEM\n  remote: https://rubygems.org/\n  specs:\n    rake (13.0.0)\n";
        assert_eq!(
            public_packages(Path::new("Gemfile.lock"), lock)
                .unwrap()
                .len(),
            1
        );
        let go = table(
            "go.mod",
            "module a\n\nrequire (\n\tx.dev/b v1.0.0 // indirect\n)\n",
            "module a\n\nrequire x.dev/b v1.1.0\n",
        );
        assert!(
            go.contains("| `x.dev/b` | `v1.0.0` | [`v1.1.0`](https://pkg.go.dev/x.dev/b@v1.1.0) |")
        );
        // A replaced module builds from elsewhere than the page shows.
        for replace in [
            "replace x.dev/b => ../b",
            "replace (\n\tx.dev/b v1.1.0 => y.dev/b v1.1.0\n)",
        ] {
            let lock =
                |version: &str| format!("module a\n\nrequire x.dev/b {version}\n\n{replace}\n");
            let go = table("go.mod", &lock("v1.0.0"), &lock("v1.1.0"));
            assert!(go.contains("| `x.dev/b` | `v1.0.0` | `v1.1.0` |"), "{go}");
        }
        // One for another version leaves this one as it is.
        let lock = |version: &str| {
            format!("module a\n\nrequire x.dev/b {version}\n\nreplace x.dev/b v1.0.0 => ../b\n")
        };
        let go = table("go.mod", &lock("v1.0.0"), &lock("v1.1.0"));
        assert!(
            go.contains("| [`v1.1.0`](https://pkg.go.dev/x.dev/b@v1.1.0) |"),
            "{go}"
        );
    }

    #[test]
    fn reads_quoted_modules_as_go_does() {
        let names = |go_mod: &str| {
            let packages = public_packages(Path::new("go.mod"), go_mod).unwrap();
            packages.into_iter().map(|(name, ..)| name).collect_vec()
        };
        for module in [
            r#""git.\x63orp.dev/b""#,
            "`git.corp.dev/b`",
            r#""git.corp.dev/b""#,
        ] {
            let required = format!("module a\n\nrequire {module} v1.0.0\n");
            assert_eq!(names(&required), ["git.corp.dev/b"]);
            let replaced = format!("{required}\nreplace git.corp.dev/b => ../b\n");
            assert!(names(&replaced).is_empty());
        }
        // Go reads no module from these.
        for module in [r#""git.\qcorp.dev/b""#, r#""git.corp.dev/b"#, r#""a\nb""#] {
            assert!(names(&format!("module a\n\nrequire {module} v1.0.0\n")).is_empty());
        }
    }

    #[test]
    fn reads_javascript_lockfiles() {
        let npm = |version: &str| {
            format!(
                r#"{{"name":"a","lockfileVersion":3,"packages":{{"":{{"name":"a","dependencies":{{"@s/b":"^1"}}}},"node_modules/@s/b":{{"version":"{version}"}}}}}}"#
            )
        };
        let table = table("package-lock.json", &npm("1.0.0"), &npm("1.2.0"));
        let page = "https://www.npmjs.com/package/@s/b/v/1.2.0";
        let row = format!("| `@s/b` | `1.0.0` | [`1.2.0`]({page}) |");
        assert!(table.contains(&row), "{table}");
    }

    #[test]
    fn names_the_commit_of_an_archive_from_a_git_host() {
        let pnpm = |commit: &str| {
            let url = format!("https://codeload.github.com/o/b/tar.gz/{commit}");
            format!(
                "lockfileVersion: '9.0'\n\
                 importers:\n  .:\n    dependencies:\n      b:\n        specifier: github:o/b\n        version: {url}\n\
                 packages:\n  b@{url}:\n    resolution: {{tarball: {url}}}\n    version: 1.0.0\n\
                 snapshots:\n  b@{url}: {{}}\n"
            )
        };
        let table = table(
            "pnpm-lock.yaml",
            &pnpm(&"1".repeat(40)),
            &pnpm(&"2".repeat(40)),
        );
        assert!(
            table.contains("| `b` | `1.0.0 (1111111)` | `1.0.0 (2222222)` |"),
            "{table}"
        );
    }

    #[test]
    fn names_the_source_of_a_package_without_a_version() {
        let pnpm = |dir: &str| {
            format!(
                "lockfileVersion: '9.0'\n\
                 importers:\n  .:\n    dependencies:\n      b:\n        specifier: file:{dir}\n        version: file:{dir}\n\
                 packages:\n  b@file:{dir}:\n    resolution: {{directory: {dir}, type: directory}}\n\
                 snapshots:\n  b@file:{dir}: {{}}\n"
            )
        };
        let table = table("pnpm-lock.yaml", &pnpm("one"), &pnpm("two"));
        assert!(
            table.contains("| `b` | `file:one` | `file:two` |"),
            "{table}"
        );
    }

    #[test]
    fn keeps_backticks_in_versions() {
        let gems = |version: &str| format!("    a ({version})\n");
        let table = table("Gemfile.lock", &gems("1`"), &gems("1"));
        assert!(table.contains("| `a` | `` 1` `` | `1` |"), "{table}");
    }

    #[test]
    fn folds_and_caps_long_lists() {
        let gems = |version: &str| {
            (0..MAX_ROWS + 5)
                .map(|i| format!("    g{i} ({version})\n"))
                .collect::<String>()
        };
        let table = table("Gemfile.lock", &gems("1"), &gems("2"));
        assert!(table.contains("<summary>105 packages changed</summary>"));
        assert!(table.contains("And 5 more."));
        assert!(table.ends_with("</details>\n"));
    }

    #[test]
    fn keeps_to_the_budget_and_keeps_markers_out() {
        let changes: Vec<_> = (0..10)
            .map(|i| LockChange {
                pages: BTreeMap::new(),
                source: None,
                path: PathBuf::from("Gemfile.lock"),
                name: format!("g{i}"),
                from: vec!["- [x] <!-- mise rebase -->".into()],
                to: vec!["2".into()],
            })
            .collect();
        let body = section(&changes, 400);
        assert!(body.len() <= 400, "{body}");
        assert!(body.contains(" more."));
        assert!(!body.contains("<!--"));
        assert_eq!(section(&changes, 0), "");
    }
}
