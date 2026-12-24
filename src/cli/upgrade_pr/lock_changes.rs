//! The packages a dependency update moved in its lockfiles, for the pull
//! request's description. A lockfile refresh changes no manifest requirement,
//! so this is the only place its versions are named.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use eyre::{Result, eyre};
use itertools::Itertools;
use serde::Deserialize;

/// Rows beyond this are only counted.
const MAX_ROWS: usize = 100;
/// What `section` writes around its rows, at most.
const FRAME: usize = 300;
/// A longer section is folded away.
const FOLD_ROWS: usize = 20;

/// Each package name with the versions of it a lockfile holds.
type Packages = BTreeMap<String, BTreeSet<String>>;

pub(in crate::cli) struct LockChange {
    path: PathBuf,
    name: String,
    from: Vec<String>,
    to: Vec<String>,
}

impl LockChange {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn to(&self) -> &[String] {
        &self.to
    }
}

/// The lockfiles this can read, by file name.
pub(super) fn is_supported(path: &Path) -> bool {
    matches!(
        file_name(path),
        "Cargo.lock"
            | "uv.lock"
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
    let empty = BTreeSet::new();
    Ok(names
        .into_iter()
        .filter_map(|name| {
            let old = before.get(name).unwrap_or(&empty);
            let new = after.get(name).unwrap_or(&empty);
            (old != new).then(|| LockChange {
                path: path.to_path_buf(),
                name: name.clone(),
                from: old.difference(new).cloned().collect(),
                to: new.difference(old).cloned().collect(),
            })
        })
        .collect())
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

fn packages(file: &str, contents: &str) -> Result<Packages> {
    let pairs = match file {
        "Cargo.lock" | "uv.lock" => toml_packages(file, contents)?,
        "Gemfile.lock" => gem_packages(contents),
        "go.mod" => go_packages(contents),
        _ => js_packages(file, contents)?,
    };
    let mut packages = Packages::new();
    for (name, version) in pairs {
        packages.entry(name).or_default().insert(version);
    }
    Ok(packages)
}

fn toml_packages(file: &str, contents: &str) -> Result<Vec<(String, String)>> {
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
            let version = p.version?;
            // Cargo writes `git+<url>#<commit>`, and uv `{ git = "<url>#<commit>" }`.
            let git = match &p.source {
                Some(toml::Value::String(source)) => source.strip_prefix("git+"),
                Some(source) => source.get("git").and_then(|git| git.as_str()),
                None => None,
            };
            let version = match git.and_then(|git| git.rsplit_once('#')) {
                Some((_, commit)) => at_commit(&version, commit),
                None => version,
            };
            Some((p.name, version))
        })
        .collect())
}

/// The `name (version)` lines of each `specs:` block. Deeper lines are a
/// gem's requirements.
fn gem_packages(contents: &str) -> Vec<(String, String)> {
    let mut revision = None;
    contents
        .lines()
        .filter_map(|line| {
            // A section starts at the margin, and a GIT one names its commit.
            if !line.starts_with(' ') {
                revision = None;
            } else if let Some(commit) = line.strip_prefix("  revision: ") {
                revision = Some(commit);
            }
            let line = line.strip_prefix("    ").filter(|l| !l.starts_with(' '))?;
            let (name, version) = line.strip_suffix(')')?.split_once(" (")?;
            let version = match revision {
                Some(commit) => at_commit(version, commit),
                None => version.to_string(),
            };
            Some((name.to_string(), version))
        })
        .collect()
}

/// The modules a `go.mod` requires. `go.sum` also keeps versions no longer
/// selected, so it is not read.
fn go_packages(contents: &str) -> Vec<(String, String)> {
    let mut required = false;
    let mut packages = vec![];
    for line in contents.lines() {
        let words = line.split("//").next().unwrap_or_default();
        let words = words.split_whitespace().collect_vec();
        match words.as_slice() {
            ["require", "("] => required = true,
            [")"] => required = false,
            ["require", name, version] => packages.push((unquote(name), unquote(version))),
            [name, version] if required => packages.push((unquote(name), unquote(version))),
            _ => {}
        }
    }
    packages
}

fn unquote(word: &str) -> String {
    word.trim_matches('"').to_string()
}

/// The JavaScript formats, read by the parsers of the embedded aube.
fn js_packages(file: &str, contents: &str) -> Result<Vec<(String, String)>> {
    let kind = match file {
        "aube-lock.yaml" => aube_lockfile::LockfileKind::Aube,
        "pnpm-lock.yaml" => aube_lockfile::LockfileKind::Pnpm,
        "bun.lock" => aube_lockfile::LockfileKind::Bun,
        "yarn.lock" => aube_lockfile::LockfileKind::Yarn,
        "npm-shrinkwrap.json" => aube_lockfile::LockfileKind::NpmShrinkwrap,
        "package-lock.json" => aube_lockfile::LockfileKind::Npm,
        _ => return Err(eyre!("unsupported lockfile {file}")),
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
            (p.name, version)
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
    let mut rows = String::new();
    let mut written = 0;
    for change in changes.iter().take(MAX_ROWS) {
        let row = format!(
            "| {} | {} | {} | {} |\n",
            code(&change.name),
            versions(&change.from),
            versions(&change.to),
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
        let gems = |commit: &str| {
            format!(
                "GIT\n  remote: https://example.com/dep\n  revision: {commit}\n  specs:\n    dep (1.0.0)\n\n\
                 GEM\n  remote: https://rubygems.org/\n  specs:\n    rack (3.0.0)\n"
            )
        };
        for table in [
            table("Cargo.lock", &cargo(&old), &cargo(&new)),
            table("uv.lock", &uv(&old), &uv(&new)),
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
    fn lists_added_and_removed_gems_and_modules() {
        let gems = table(
            "Gemfile.lock",
            "GEM\n  specs:\n    rack (3.0.0)\n      webrick (>= 1)\n",
            "GEM\n  specs:\n    rake (13.0.0)\n",
        );
        assert!(gems.contains("| `rack` | `3.0.0` | - |"));
        assert!(gems.contains("| `rake` | - | `13.0.0` |"));
        assert!(!gems.contains("webrick"));
        let go = table(
            "go.mod",
            "module a\n\nrequire (\n\tx.dev/b v1.0.0 // indirect\n)\n",
            "module a\n\nrequire x.dev/b v1.1.0\n",
        );
        assert!(go.contains("| `x.dev/b` | `v1.0.0` | `v1.1.0` |"));
    }

    #[test]
    fn reads_javascript_lockfiles() {
        let npm = |version: &str| {
            format!(
                r#"{{"name":"a","lockfileVersion":3,"packages":{{"":{{"name":"a","dependencies":{{"@s/b":"^1"}}}},"node_modules/@s/b":{{"version":"{version}"}}}}}}"#
            )
        };
        let table = table("package-lock.json", &npm("1.0.0"), &npm("1.2.0"));
        assert!(table.contains("| `@s/b` | `1.0.0` | `1.2.0` |"), "{table}");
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
