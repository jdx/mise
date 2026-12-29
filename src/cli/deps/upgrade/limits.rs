//! What an update may not do to some packages: move one that is excluded, or
//! take a release of one outside the range its project allows.
//!
//! A package manager can move a package because another one's update needs it
//! to, so asking for less is not enough: the lockfile it wrote is checked too,
//! and one that breaks a limit is not kept.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use globset::{Glob, GlobMatcher, GlobSet, GlobSetBuilder};
use indexmap::IndexMap;
use jdx_err::{Result, WrapErr, bail, err};
use semver::{Prerelease, Version, VersionReq};

use super::{
    DepsCommand, ProjectLock, bump, group, install_instead_of_update, poetry, probe, python, uv,
};
use crate::audit::Release;
use crate::cli::upgrade_pr::lock_changes::all_packages;

/// The packages an update leaves as they are, and the releases it may take of
/// others.
#[derive(Debug, Clone, Default)]
pub(in crate::cli) struct Limits {
    excluded: Option<GlobSet>,
    /// Packages that `check` does not look at.
    ignored: BTreeSet<String>,
    allowed: Vec<(GlobMatcher, Range)>,
    /// The releases of a package that an update for advisories must not take, as
    /// they have one themselves.
    refused: BTreeSet<(String, String)>,
}

/// A version range, as written and as its ecosystem reads it.
#[derive(Debug, Clone)]
struct Range {
    text: String,
    parsed: Parsed,
}

#[derive(Debug, Clone)]
enum Parsed {
    Cargo(VersionReq),
    Npm(nodejs_semver::Range),
}

impl Range {
    /// Whether the range takes `version`. A prerelease counts as the release
    /// it leads to: `<7` takes no `7.0.0-beta`. A range that names a prerelease
    /// of that release, such as `<7.0.0-beta.2`, says itself which it takes.
    fn takes(&self, version: &str) -> bool {
        let Ok(mut version) = Version::parse(version) else {
            return false;
        };
        if !self.names_prerelease_of(&version) {
            version = Version::new(version.major, version.minor, version.patch);
        }
        match &self.parsed {
            Parsed::Cargo(range) => range.matches(&version),
            Parsed::Npm(range) => npm_satisfies(range, &version),
        }
    }

    /// Versions that tell which part of the order the range takes: each one it is
    /// written with, and the ones it can start with after that.
    fn starts(&self) -> Vec<Version> {
        let words = self.text.split(|c: char| !(c.is_ascii_digit() || c == '.'));
        let numbers = words.filter_map(|word| {
            let mut parts = word.trim_matches('.').split('.').map(str::parse::<u64>);
            let major = parts.next()?.ok()?;
            let mut next = || parts.next().and_then(|part| part.ok()).unwrap_or(0);
            Some((major, next(), next()))
        });
        let starts = numbers.flat_map(|(major, minor, patch)| {
            [
                Version::new(major, minor, patch),
                Version::new(major, minor, patch.saturating_add(1)),
                Version::new(major, minor.saturating_add(1), 0),
                Version::new(major.saturating_add(1), 0, 0),
            ]
        });
        // A prerelease, and the first one after it.
        let written = self.text.split([' ', ',', '|']);
        let written = written.filter_map(|word| {
            Version::parse(word.trim_start_matches(['<', '>', '=', '~', '^', 'v'])).ok()
        });
        let prereleases = written.filter(|v| !v.pre.is_empty()).flat_map(|version| {
            let mut next = version.clone();
            next.pre = Prerelease::new(&format!("{}.0", version.pre)).unwrap_or_default();
            [version, next]
        });
        starts.chain(prereleases).collect()
    }

    /// Read from the text: npm's parser adds prereleases of its own to the
    /// ranges it prints.
    fn names_prerelease_of(&self, version: &Version) -> bool {
        let prerelease = format!("{}.{}.{}-", version.major, version.minor, version.patch);
        self.text
            .match_indices(&prerelease)
            .any(|(at, _)| !self.text[..at].ends_with(|c: char| c.is_ascii_digit() || c == '.'))
    }
}

fn npm_satisfies(range: &nodejs_semver::Range, version: &Version) -> bool {
    nodejs_semver::Version::parse(version.to_string()).is_ok_and(|v| range.satisfies(&v))
}

impl Limits {
    /// `exclude` are globs of package names. `allowed` are version ranges by
    /// such a glob, which only an ecosystem with an order of versions has.
    pub(in crate::cli) fn new(
        provider: &str,
        exclude: &[String],
        allowed: &IndexMap<String, String>,
    ) -> Result<Self> {
        let mut limits = Self::default();
        if !exclude.is_empty() {
            let mut set = GlobSetBuilder::new();
            for pattern in exclude {
                // As the lockfile has the names.
                let pattern = match python::names(provider) {
                    true => python::normalize_glob(pattern),
                    false => pattern.clone(),
                };
                set.add(Glob::new(&pattern)?);
            }
            limits.excluded = Some(set.build()?);
        }
        for (pattern, range) in allowed {
            let parsed = match provider {
                "cargo" => VersionReq::parse(range)
                    .map(Parsed::Cargo)
                    .map_err(|err| err!("{err}")),
                "npm" => nodejs_semver::Range::parse(range)
                    .map(Parsed::Npm)
                    .map_err(|err| err!("{err}")),
                _ => bail!(
                    "only the cargo and npm providers can keep a package within a version range, not {provider}"
                ),
            };
            let parsed = parsed.wrap_err_with(|| {
                format!("{range:?}, the allowed versions of {pattern}, is not a {provider} range")
            })?;
            let range = Range {
                text: range.clone(),
                parsed,
            };
            limits
                .allowed
                .push((Glob::new(pattern)?.compile_matcher(), range));
        }
        Ok(limits)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.excluded.is_none() && self.allowed.is_empty() && self.refused.is_empty()
    }

    pub(in crate::cli) fn excludes(&self, name: &str) -> bool {
        self.excluded.as_ref().is_some_and(|set| set.is_match(name))
    }

    /// Has an update not take `releases`, by package, as they have an advisory.
    pub(super) fn refuse(&mut self, releases: impl IntoIterator<Item = (String, String)>) {
        self.refused.extend(releases);
    }

    fn refuses(&self, name: &str, version: &str) -> bool {
        let mut refused = self.refused.iter();
        refused.any(|(n, v)| n == name && v == version)
    }

    /// Whether a range is set for `name`, or a release of it is refused.
    fn caps(&self, name: &str) -> bool {
        self.allowed.iter().any(|(glob, _)| glob.is_match(name))
            || self.refused.iter().any(|(n, _)| n == name)
    }

    /// Whether the ranges set for `name` take `version`, and it is not refused.
    pub(super) fn allows(&self, name: &str, version: &str) -> bool {
        self.in_ranges(name, version) && !self.refuses(name, version)
    }

    fn in_ranges(&self, name: &str, version: &str) -> bool {
        self.allowed
            .iter()
            .filter(|(glob, _)| glob.is_match(name))
            .all(|(_, range)| range.takes(version))
    }

    /// The same limits, but `check` lets the packages in `names` move.
    pub(super) fn ignoring(&self, names: &BTreeSet<String>) -> Self {
        Self {
            ignored: names.clone(),
            ..self.clone()
        }
    }

    /// Why an update that takes a release that is not allowed does not go through.
    pub(super) fn disallowed(&self, name: &str, version: &str) -> String {
        if self.in_ranges(name, version) {
            return format!(
                "{name} {version} has an advisory of its own, but another package's update needs it"
            );
        }
        format!(
            "{version} is not an allowed version of {name}, but another package's update needs it; exclude that package, or allow the version"
        )
    }

    /// Whether the ranges set for `name` take `fix` or a release after it, which
    /// has the fix too.
    pub(super) fn allows_from(&self, name: &str, fix: &Release) -> bool {
        if self.allows(name, &fix.to_string()) {
            return true;
        }
        let ranges = self.allowed.iter().filter(|(glob, _)| glob.is_match(name));
        let mut starts = ranges.flat_map(|(_, range)| range.starts());
        // Cargo and npm, which have ranges, order versions alike.
        starts.any(|start| {
            let start = start.to_string();
            Release::parse("crates.io", &start).is_some_and(|start| start > *fix)
                && self.allows(name, &start)
        })
    }

    /// Fails when the lockfile at `path` went from `before` to `after` with a
    /// version of a package that these limits do not let in. A version that was
    /// there already is fine, and so is an excluded package that was not.
    pub(super) fn check(&self, path: &Path, before: &str, after: &str) -> Result<()> {
        if self.is_empty() {
            return Ok(());
        }
        // An empty lockfile holds nothing.
        let before = all_packages(path, before).unwrap_or_default();
        let had: BTreeSet<_> = before.iter().map(|(name, _)| name).collect();
        for package in all_packages(path, after)?.difference(&before) {
            let (name, version) = package;
            if self.ignored.contains(name) {
                continue;
            }
            if self.excludes(name) && had.contains(name) {
                bail!("{}", excluded_moved(name, version));
            }
            if !self.in_ranges(name, version) {
                bail!("{}", self.disallowed(name, version));
            }
            // aube cannot be told which release of a package that another one
            // requires to take. The other fixes need not wait for that.
            if self.refuses(name, version) {
                warn!("the update moves {name} to {version}, which has an advisory of its own");
            }
        }
        Ok(())
    }
}

/// Why an update that moves an excluded package does not go through.
pub(super) fn excluded_moved(name: &str, version: &str) -> String {
    format!(
        "{name} is excluded, but another package's update moves it to {version}; exclude that package too, or stop excluding {name}"
    )
}

/// The variables and the setting aube reads the packages `update` skips from:
/// the current one, then the older one, which it reads only without the other
/// and together with package.json's.
const IGNORE_SETTINGS: [([&str; 3], [&str; 2]); 2] = [
    (
        [
            "AUBE_UPDATE_IGNORE_DEPS",
            "NPM_CONFIG_UPDATE_IGNORE_DEPS",
            "npm_config_update_ignore_deps",
        ],
        ["update", "ignoreDeps"],
    ),
    (
        [
            "AUBE_UPDATE_CONFIG_IGNORE_DEPENDENCIES",
            "NPM_CONFIG_UPDATE_CONFIG_IGNORE_DEPENDENCIES",
            "npm_config_update_config_ignore_dependencies",
        ],
        ["updateConfig", "ignoreDependencies"],
    ),
];

/// A list as aube reads one from a variable or .npmrc: comma-separated, or
/// `["a","b"]`.
fn string_list(raw: &str) -> Vec<String> {
    let raw = raw.trim();
    let inner = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']'));
    inner
        .unwrap_or(raw)
        .split(',')
        .map(|s| s.trim().trim_matches(['"', '\'']).to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Has embedded aube start from what the lockfile holds. With
/// `--no-frozen-lockfile` it resolves everything afresh, and a package it was
/// told to skip moves all the same.
fn keep_locked(cmd: &mut DepsCommand) {
    // `update` starts from the lockfile itself, and has no `--fix-lockfile`.
    let flag = match cmd.args.get(1).map(String::as_str) {
        Some("update") => "--prefer-frozen-lockfile",
        _ => "--fix-lockfile",
    };
    for arg in &mut cmd.args {
        if arg == "--no-frozen-lockfile" || arg == "--prefer-frozen-lockfile" {
            *arg = flag.into();
        }
    }
    cmd.description = cmd
        .description
        .replace("--no-frozen-lockfile", flag)
        .replace("--prefer-frozen-lockfile", flag);
}

/// The release to pin a requirement to: the `newest` allowed one, or what is locked
/// for it. That never goes back, allowed or not, unless it is one of `refused` and
/// there is something else to take.
fn pin(
    newest: Option<Version>,
    current: Option<Version>,
    refused: Vec<Version>,
) -> Option<Version> {
    newest.max(current).or(refused.into_iter().max())
}

impl ProjectLock {
    /// Whether Cargo resolves into a lockfile of its own, whose packages are
    /// checked before the project gets it.
    pub(super) fn verifies_cargo(&self) -> bool {
        self.provider == "cargo" && (self.cutoff.is_some() || !self.limits.is_empty())
    }

    /// Has a manager that would update every package update each but the
    /// excluded ones. False when that leaves it nothing to do. Embedded aube
    /// is told what to skip when it runs.
    pub(super) fn leave_out_excluded(&mut self) -> Result<bool> {
        let read = |path: &Path| {
            std::fs::read_to_string(path).wrap_err_with(|| format!("reading {}", path.display()))
        };
        let (packages, text) = match self.provider {
            "cargo" | "bundler" => {
                let text = read(&self.lockfile)?;
                (all_packages(&self.lockfile, &text)?, text)
            }
            "uv" | "poetry" => {
                let text = read(&self.lockfile)?;
                let names = match self.provider {
                    "uv" => uv::locked_names(&text)?,
                    _ => poetry::locked_names(&text)?,
                };
                let names = names.into_iter();
                (names.map(|name| (name, String::new())).collect(), text)
            }
            "go" => {
                let text = read(&self.manifest)?;
                (all_packages(&self.manifest, &text)?, text)
            }
            _ => return Ok(true),
        };
        let names: BTreeSet<_> = packages.into_iter().map(|(name, _)| name).collect();
        let kept: Vec<_> = names
            .iter()
            .filter(|name| !self.limits.excludes(name))
            .cloned()
            .collect();
        if kept.len() == names.len() {
            return Ok(true);
        }
        if kept.is_empty() {
            return Ok(false);
        }
        let specs = match self.provider {
            "cargo" => group::all_cargo_specs(&text, &kept)?,
            _ => kept,
        };
        self.select(specs)?;
        Ok(true)
    }

    /// Runs `execute`, which updates the lockfile or fails without writing it, and
    /// puts that back when the update breaks a limit.
    pub(super) fn update_within_limits(&self, execute: impl FnOnce() -> Result<()>) -> Result<()> {
        let before = std::fs::read_to_string(&self.lockfile)?;
        execute()?;
        let after = std::fs::read_to_string(&self.lockfile)?;
        let result = self.limits.check(&self.lockfile, &before, &after);
        if result.is_err() && after != before {
            self.check_files()?;
            // What something else wrote by now stays.
            if std::fs::read_to_string(&self.lockfile)? == after {
                crate::file::write_atomic(&self.lockfile, &before)?;
            }
        }
        result
    }

    /// Runs `cmd`, embedded aube, within the limits, and puts the lockfile back
    /// when what it wrote breaks one.
    pub(super) async fn update_npm(
        &self,
        mut cmd: DepsCommand,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
        execute: impl Fn(&DepsCommand) -> Result<()>,
    ) -> Result<()> {
        let before = std::fs::read_to_string(&self.lockfile)?;
        // An install, as a bump runs, moves only what new requirements need.
        let updates = |cmd: &DepsCommand| cmd.args.get(1).is_some_and(|op| op == "update");
        let refresh = updates(&self.command);
        // A project with a lockfile of its own in a workspace is updated by an
        // install that starts afresh, which has no setting to skip a package.
        let afresh = refresh && !updates(&cmd);
        if !afresh {
            keep_locked(&mut cmd);
        }
        if refresh && !afresh {
            self.ignore_excluded(&mut cmd, env, remove)?;
        }
        let pinned = self
            .pinned_manifests(&before, refresh, afresh, env, remove)
            .await?;
        // What aube last wrote, to undo that and nothing a different process did.
        let wrote = std::cell::RefCell::new(None);
        let execute = |cmd: &DepsCommand| -> Result<()> {
            // It can write the lockfile and then fail.
            let result = execute(cmd);
            match std::fs::read(&self.lockfile) {
                Ok(bytes) => {
                    *wrote.borrow_mut() = Some(bytes);
                    result
                }
                // Unread, it is unchecked. What was read before still counts.
                Err(err) => result.and(Err(err).wrap_err_with(|| {
                    format!(
                        "cannot check what aube wrote to {}, so restore it if it changed",
                        self.lockfile.display()
                    )
                })),
            }
        };
        let run = || -> Result<()> {
            if pinned.is_empty() {
                execute(&cmd)?;
            } else {
                bump::with_edits(&pinned, || execute(&cmd))?;
                // The lockfile records the requirements too. They take the
                // release it now has, so this moves nothing.
                let mut relock = cmd.clone();
                install_instead_of_update(&mut relock);
                keep_locked(&mut relock);
                execute(&relock)?;
            }
            let after = wrote.borrow();
            let after = std::str::from_utf8(after.as_deref().unwrap_or(before.as_bytes()))
                .wrap_err_with(|| format!("reading {}", self.lockfile.display()))?;
            self.limits.check(&self.lockfile, &before, after)
        };
        let result = run();
        if result.is_err() {
            self.check_files()?;
            let wrote = wrote
                .into_inner()
                .filter(|bytes| bytes != before.as_bytes());
            if wrote.is_some() && std::fs::read(&self.lockfile).ok() == wrote {
                crate::file::write_atomic(&self.lockfile, &before)?;
            }
        }
        result
    }

    /// Tells `aube update` to skip the excluded packages the manifests require,
    /// next to the ones the project's own settings skip: the variable takes
    /// their place.
    fn ignore_excluded(
        &self,
        cmd: &mut DepsCommand,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
    ) -> Result<()> {
        let mut names: Vec<_> = self
            .dependency_names()?
            .into_iter()
            .filter(|name| self.limits.excludes(name))
            .collect();
        if names.is_empty() {
            return Ok(());
        }
        let root = self.manifest.parent().expect("absolute manifest path");
        let workspace = root
            .ancestors()
            .find(|dir| aube::embed::is_workspace_project_root(dir))
            .unwrap_or(root);
        let yaml = aube_manifest::workspace::load_raw(workspace)
            .map_err(|err| err!("reading the workspace settings: {err}"))?;
        let own = |vars: &[&str], [table, key]: [&str; 2]| -> Result<Option<Vec<String>>> {
            let var = vars.iter().find_map(|&var| {
                env.get(var)
                    .cloned()
                    .or_else(|| std::env::var(var).ok().filter(|_| !remove.contains(var)))
            });
            if let Some(value) = var {
                return Ok(Some(string_list(&value)));
            }
            let setting = format!("{table}.{key}");
            let args = [
                aube::embed::CLI_TRAMPOLINE_ARG,
                "config",
                "get",
                setting.as_str(),
            ];
            let output = probe(cmd, env, remove, workspace, &args)?;
            if !output.status.success() {
                bail!(
                    "reading {setting}: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            let value = String::from_utf8(output.stdout)?;
            if !matches!(value.trim(), "" | "undefined") {
                return Ok(Some(string_list(&value)));
            }
            // `config get` leaves nested tables of the workspace file out.
            let Some(value) = yaml.get(table) else {
                return Ok(None);
            };
            let value = serde_json::to_value(value)?;
            Ok(value.get(key).and_then(|list| list.as_array()).map(|list| {
                list.iter()
                    .filter_map(|name| name.as_str().map(str::to_string))
                    .collect()
            }))
        };
        let [(vars, setting), (old_vars, old_setting)] = IGNORE_SETTINGS;
        let (var, own) = match own(&vars, setting)? {
            Some(own) => (vars[0], Some(own)),
            None => (old_vars[0], own(&old_vars, old_setting)?),
        };
        names.extend(own.into_iter().flatten());
        cmd.env.insert(var.into(), names.join(","));
        Ok(())
    }

    /// The manifests with each package whose requirement takes a release that
    /// is not allowed pinned to the newest one that is, as (before, after) by
    /// path. aube has no other way to choose a release within a requirement.
    /// With `hold_excluded`, the excluded ones are pinned to what is locked.
    async fn pinned_manifests(
        &self,
        lockfile: &str,
        refresh: bool,
        hold_excluded: bool,
        env: &BTreeMap<String, String>,
        remove: &BTreeSet<String>,
    ) -> Result<BTreeMap<PathBuf, (String, String)>> {
        let mut pinned = BTreeMap::new();
        let is_unlimited = self.limits.allowed.is_empty() && self.limits.refused.is_empty();
        if is_unlimited && !hold_excluded {
            return Ok(pinned);
        }
        let locked = all_packages(&self.lockfile, lockfile).unwrap_or_default();
        let required = self.dependencies()?;
        let mut releases: BTreeMap<String, Vec<Version>> = BTreeMap::new();
        for (path, text, requirements) in &required.inputs {
            let mut edits = vec![];
            for dep in requirements {
                let name = &dep.name;
                let excluded = self.limits.excludes(name);
                if !(self.limits.caps(name) && !excluded || excluded && hold_excluded) {
                    continue;
                }
                let Ok(range) = nodejs_semver::Range::parse(&dep.current) else {
                    continue;
                };
                // Another package can have locked a refused one, which is no reason
                // to take it here.
                let (refused, kept): (Vec<_>, Vec<_>) = locked
                    .iter()
                    .filter(|(locked, _)| locked == name)
                    .filter_map(|(_, version)| Version::parse(version).ok())
                    .filter(|version| npm_satisfies(&range, version))
                    .partition(|version| self.limits.refuses(name, &version.to_string()));
                let current = kept.into_iter().max();
                if excluded {
                    if let Some(current) = current {
                        edits.push((dep.span.clone(), format!("\"{current}\"")));
                    }
                    continue;
                }
                if !refresh && current.is_some() && refused.is_empty() {
                    continue;
                }
                if !releases.contains_key(name) {
                    let found = self
                        .eligible_versions(name, env, remove, &required.registry_root)
                        .await?;
                    // Whether a prerelease counts is up to the requirement.
                    let found = found.iter().filter_map(|v| Version::parse(v).ok());
                    releases.insert(name.clone(), found.collect());
                }
                let allowed = |v: &Version| self.limits.allows(name, &v.to_string());
                let in_range = || releases[name].iter().filter(|v| npm_satisfies(&range, v));
                if refused.is_empty() && in_range().max().is_none_or(allowed) {
                    continue;
                }
                let newest = in_range().filter(|v| allowed(v)).max().cloned();
                let Some(target) = pin(newest, current, refused) else {
                    bail!(
                        "{} requires {name} {}, and no allowed version of it is in that range",
                        path.display(),
                        dep.current
                    );
                };
                edits.push((dep.span.clone(), format!("\"{target}\"")));
            }
            if edits.is_empty() {
                continue;
            }
            edits.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
            let mut result = text.clone();
            for (span, pin) in edits {
                result.replace_range(span, &pin);
            }
            pinned.insert(path.clone(), (text.clone(), result));
        }
        Ok(pinned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(provider: &str, exclude: &[&str], allowed: &[(&str, &str)]) -> Result<Limits> {
        let exclude: Vec<_> = exclude.iter().map(|s| s.to_string()).collect();
        let allowed = allowed
            .iter()
            .map(|(name, range)| (name.to_string(), range.to_string()))
            .collect();
        Limits::new(provider, &exclude, &allowed)
    }

    #[test]
    fn a_range_can_leave_out_a_fix_but_not_what_follows_it() {
        let takes = |provider: &str, range: &str| {
            let allowed = IndexMap::from([("a".to_string(), range.to_string())]);
            let limits = Limits::new(provider, &[], &allowed).unwrap();
            limits.allows_from("a", &Release::parse("npm", "1.0.1").unwrap())
        };
        for range in [
            ">=1.0.0", ">=1.0.2", ">1.0.1", ">1.0", ">1", "^2", "1.1.*", "3",
        ] {
            assert!(takes("cargo", range), "{range}");
            assert!(takes("npm", range), "{range}");
        }
        assert!(takes("npm", "<1 || >=2.3"));
        for range in ["<1", "<=1.0.0", "=1.0.0", "0.9", "<1.0.1"] {
            assert!(!takes("cargo", range), "{range}");
            assert!(!takes("npm", range), "{range}");
        }
        // A range can name the prereleases it takes.
        for (range, expected) in [
            ("=1.0.2-beta.3", true),
            (">1.0.2-beta.2, <1.0.2-beta.3", true),
            ("=1.0.2-beta.1", false),
            ("<1.0.2-beta.2", false),
        ] {
            for provider in ["cargo", "npm"] {
                let range = match provider {
                    "npm" => range.replace(',', ""),
                    _ => range.to_string(),
                };
                let limits = limits(provider, &[], &[("a", &range)]).unwrap();
                let fix = Release::parse("npm", "1.0.2-beta.2").unwrap();
                assert_eq!(
                    limits.allows_from("a", &fix),
                    expected,
                    "{provider} {range}"
                );
            }
        }
    }

    #[test]
    fn ranges_are_read_as_their_ecosystem_reads_them() {
        let npm = limits("npm", &[], &[("typescript", "<5.0 || 6")]).unwrap();
        assert!(npm.allows("typescript", "4.9.5"));
        assert!(!npm.allows("typescript", "5.0.2"));
        assert!(npm.allows("typescript", "6.1.0"));
        assert!(npm.allows("vite", "9.0.0"));
        let cargo = limits("cargo", &[], &[("toml*", ">=0.8, <1")]).unwrap();
        assert!(cargo.allows("toml_edit", "0.22.0"));
        assert!(!cargo.allows("toml", "1.1.2+spec-1.1.0"));
        // npm reads this one, and Cargo does not.
        let err = limits("cargo", &[], &[("toml", "0.8 || 1")]).unwrap_err();
        assert!(
            format!("{err:#}").contains("is not a cargo range"),
            "{err:#}"
        );
    }

    #[test]
    fn a_prerelease_counts_as_its_release() {
        for provider in ["cargo", "npm"] {
            let limits = limits(provider, &[], &[("a", "<7")]).unwrap();
            assert!(!limits.allows("a", "7.0.0-beta.1"), "{provider}");
            assert!(limits.allows("a", "6.1.0-beta.1"), "{provider}");
        }
        // But not for a range that names a prerelease of it.
        let moves_to = |limits: &Limits, version: &str| {
            let before = "[[package]]\nname='a'\nversion='5.0.0'\nsource='registry+x'\n";
            let after = before.replace("5.0.0", version);
            limits
                .check(Path::new("Cargo.lock"), before, &after)
                .is_ok()
        };
        for (provider, range) in [
            ("cargo", ">=6.0.0-beta.3, <7"),
            ("npm", ">=6.0.0-beta.3 <7"),
        ] {
            let limits = limits(provider, &[], &[("a", range)]).unwrap();
            for (version, allowed) in [
                ("6.0.0-beta.2", false),
                ("6.0.0-beta.3", true),
                ("6.0.0", true),
                ("6.1.0-beta.1", true),
                ("7.0.0-beta.1", false),
                ("16.0.0-beta.4", false),
            ] {
                assert_eq!(limits.allows("a", version), allowed, "{provider} {version}");
            }
            assert!(!moves_to(&limits, "6.0.0-beta.2"), "{provider}");
            assert!(moves_to(&limits, "6.0.0-beta.3"), "{provider}");
        }
        for provider in ["cargo", "npm"] {
            let limits = limits(provider, &[], &[("a", "<6.0.0-beta.2")]).unwrap();
            assert!(limits.allows("a", "6.0.0-beta.1"), "{provider}");
            assert!(!limits.allows("a", "6.0.0-beta.2"), "{provider}");
            assert!(!limits.allows("a", "6.0.0"), "{provider}");
            assert!(moves_to(&limits, "6.0.0-beta.1"), "{provider}");
            assert!(!moves_to(&limits, "6.0.0-beta.2"), "{provider}");
        }
    }

    #[test]
    fn providers_that_cannot_keep_a_limit_refuse_it() {
        assert!(
            limits("uv", &["Flask_*"], &[])
                .unwrap()
                .excludes("flask-login")
        );
        for provider in ["go", "bundler", "docker", "hex"] {
            assert!(limits(provider, &["a"], &[]).is_ok());
            assert!(limits(provider, &[], &[("a", "<2")]).is_err(), "{provider}");
        }
    }

    #[test]
    fn a_release_with_an_advisory_is_refused() {
        let mut limits = limits("npm", &[], &[("a", "<3")]).unwrap();
        assert!(limits.allows("a", "2.3.0"));
        limits.refuse([("a".into(), "2.3.0".into()), ("b".into(), "1.0.0".into())]);
        assert!(!limits.allows("a", "2.3.0"));
        assert!(limits.allows("a", "2.0.1") && !limits.allows("a", "3.0.0"));
        assert!(limits.caps("b") && !limits.caps("c"));
        assert!(limits.disallowed("a", "2.3.0").contains("an advisory"));
        assert!(limits.disallowed("a", "3.0.0").contains("not an allowed"));
        let refused = Limits {
            refused: limits.refused,
            ..Default::default()
        };
        assert!(!refused.is_empty());
    }

    #[test]
    fn a_refused_release_is_not_pinned_because_it_is_locked() {
        let version = |text: &str| Version::parse(text).unwrap();
        let some = |text: &str| Some(version(text));
        assert_eq!(pin(some("2.1.0"), some("2.3.0"), vec![]), some("2.3.0"));
        // Another package has it.
        let refused = || vec![version("2.3.0")];
        assert_eq!(pin(some("2.1.0"), None, refused()), some("2.1.0"));
        assert_eq!(pin(some("2.1.0"), some("2.0.1"), refused()), some("2.1.0"));
        // Nothing else is in the range.
        assert_eq!(pin(None, None, refused()), some("2.3.0"));
        assert_eq!(pin(None, None, vec![]), None);
    }

    #[test]
    fn a_lockfile_is_checked_for_what_moved() {
        let lock = |packages: &[(&str, &str)]| {
            packages
                .iter()
                .map(|(name, version)| {
                    format!(
                        "[[package]]\nname='{name}'\nversion='{version}'\nsource='registry+x'\n"
                    )
                })
                .collect::<String>()
        };
        let limits = limits("cargo", &["aws-*"], &[("rand", "<0.9")]).unwrap();
        let check = |before: &[_], after: &[_]| {
            limits.check(Path::new("Cargo.lock"), &lock(before), &lock(after))
        };
        // Leaving, staying, and arriving where there was none are all fine.
        let before = [("aws-config", "1.0.0"), ("rand", "0.9.0")];
        check(&before, &[("rand", "0.9.0"), ("serde", "1.0.0")]).unwrap();
        check(&[], &[("aws-config", "1.1.0")]).unwrap();
        let err = check(&before, &[("aws-config", "1.1.0")]).unwrap_err();
        assert!(err.to_string().contains("aws-config is excluded"), "{err}");
        let err = check(&before, &[("rand", "0.9.1")]).unwrap_err();
        assert!(err.to_string().contains("0.9.1 is not an allowed"), "{err}");
        // Poetry can write a name as its package does.
        let lock = |version: &str| {
            format!("[[package]]\nname = \"Flask_Login\"\nversion = \"{version}\"\n")
        };
        let limits = self::limits("poetry", &["flask-*"], &[]).unwrap();
        let path = Path::new("poetry.lock");
        assert!(limits.check(path, &lock("0.6"), &lock("0.6")).is_ok());
        assert!(limits.check(path, &lock("0.6"), &lock("0.7")).is_err());
    }

    #[test]
    fn aube_lists_are_commas_or_json() {
        assert_eq!(string_list(" a, b ,"), ["a", "b"]);
        assert_eq!(string_list(r#"["a", '@b/c']"#), ["a", "@b/c"]);
    }
}
