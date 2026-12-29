//! What Python's own specifications say, for the providers that edit a
//! `pyproject.toml`: requirements (PEP 508), versions (PEP 440) and names (PEP
//! 503).
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::LazyLock;

use itertools::Itertools;
use jdx_err::{Result, bail};
use pep440_rs::{Version, VersionSpecifiers};
use regex::Regex;
use toml_edit::{Array, Item, TableLike, Value};

use super::ProjectLock;
use super::bump;
pub(super) use super::clauses::Target;
use super::clauses::{self, Clause};
use super::limits::Limits;
pub(super) use crate::backend::pipx::normalize_package_name as normalize;

/// Whether `provider` locks Python packages, whose names it normalizes.
pub(super) fn names(provider: &str) -> bool {
    matches!(provider, "uv" | "poetry" | "pip")
}

/// A requirement such as `django[argon2] >=4.2,<5 ; python_version >= "3.10"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Requirement {
    pub name: String,
    /// Where the versions are in the text.
    pub specifier: Range<usize>,
    pub has_marker: bool,
    /// Whether it says where to get the package, which has no versions then.
    pub is_url: bool,
}

impl Requirement {
    pub(super) fn parse(text: &str) -> Option<Self> {
        static START: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^\s*([A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?)\s*(?:\[[^\]]*\])?\s*")
                .unwrap()
        });
        let start = START.captures(text)?;
        let at = start.get(0)?.end();
        let name = normalize(&start[1]);
        let is_url = text[at..].starts_with('@');
        // A URL can have a semicolon in it.
        let marker = match is_url {
            true => text[at..].find(" ;"),
            false => text[at..].find(';'),
        };
        let end = marker.map_or(text.len(), |marker| at + marker);
        let mut specifier = trim(text, at..end);
        if text[specifier.clone()].starts_with('(') && text[specifier.clone()].ends_with(')') {
            specifier = trim(text, specifier.start + 1..specifier.end - 1);
        }
        let rest = &text[specifier.clone()];
        let starts = rest.is_empty() || rest.starts_with(['=', '<', '>', '~', '!']);
        (is_url || starts).then_some(Self {
            name,
            specifier,
            has_marker: marker.is_some(),
            is_url,
        })
    }

    /// The comparisons in `text`, which this was read from.
    pub(super) fn clauses(&self, text: &str) -> Option<Vec<Clause>> {
        clauses_in(
            &text[self.specifier.clone()],
            self.specifier.start,
            Syntax::Python,
        )
    }
}

fn trim(text: &str, range: Range<usize>) -> Range<usize> {
    let part = &text[range.clone()];
    let start = range.start + part.len() - part.trim_start().len();
    start..(start + part.trim().len())
}

/// How a requirement's versions are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Syntax {
    /// A version specifier, as PEP 440 has it.
    Python,
    /// One of Poetry's constraints in `[tool.poetry]`, which adds `^1.2`,
    /// `~1.2`, `1.2.*` and `*` to that.
    Poetry,
}

impl Syntax {
    /// Whether `specifier` takes `target`.
    pub(super) fn accepts(self, specifier: &str, target: &Target) -> bool {
        match self {
            Self::Python => accepts(specifier, target),
            Self::Poetry => {
                let clauses = clauses_in(specifier, 0, self);
                let mut clauses = clauses.iter().flatten().map(as_python);
                clauses.all(|clause| clause.is_some_and(|clause| accepts(&clause, target)))
            }
        }
    }
}

/// A clause of a Poetry constraint as a version specifier.
fn as_python(clause: &Clause) -> Option<String> {
    let Clause { op, version, .. } = clause;
    Some(match op.as_str() {
        "" | "=" => format!("=={version}"),
        "^" | "~" => format!(">={version},<{}", clauses::poetry_end(op, version)?),
        op => format!("{op}{version}"),
    })
}

/// The comparisons of a version specifier that starts `offset` bytes into its
/// file. None for one mise cannot read, as Poetry's `^1.0 || ^2.0`.
pub(super) fn clauses_in(specifier: &str, offset: usize, syntax: Syntax) -> Option<Vec<Clause>> {
    static PYTHON: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*(===|~=|==|!=|<=|>=|<|>)\s*([^\s,;()]+)\s*$").unwrap());
    static POETRY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\s*(===|~=|==|!=|<=|>=|<|>|=|\^|~|)\s*([0-9][^\s,;()|]*)\s*$").unwrap()
    });
    let clause: &Regex = match syntax {
        Syntax::Python => &PYTHON,
        Syntax::Poetry => &POETRY,
    };
    if syntax == Syntax::Poetry && specifier.trim() == "*" {
        return Some(vec![]);
    }
    if specifier.trim().is_empty() {
        return Some(vec![]);
    }
    let mut at = offset;
    let mut clauses = vec![];
    for part in specifier.split(',') {
        // A comma can come last.
        if !part.trim().is_empty() {
            let captures = clause.captures(part)?;
            let version = captures.get(2)?;
            clauses.push(Clause {
                op: captures[1].to_string(),
                version: version.as_str().to_string(),
                span: at + version.start()..at + version.end(),
            });
        }
        at += part.len() + 1;
    }
    Some(clauses)
}

/// Whether `specifier`, as PEP 440 has it, takes `target`.
fn accepts(specifier: &str, target: &Target) -> bool {
    match (
        VersionSpecifiers::from_str(specifier.trim().trim_end_matches(',')),
        Version::from_str(&target.text),
    ) {
        (Ok(specifier), Ok(version)) => specifier.contains(&version),
        _ => false,
    }
}

/// The release a requirement has to take when a resolver locked `versions` of
/// the package. It can lock several, each for some of the Python versions the
/// project supports, and only the oldest is for all of them. A local version, as
/// PyTorch's `2.6.0+cu124`, is a build of the release a requirement names.
pub(super) fn target<'a>(versions: impl IntoIterator<Item = &'a str>) -> Option<Target> {
    let versions: Option<Vec<Version>> = versions
        .into_iter()
        .map(|version| Version::from_str(version).ok())
        .collect();
    let oldest = versions?.into_iter().min()?.without_local();
    match oldest.any_prerelease() {
        true => None,
        false => Target::new(&oldest.to_string()),
    }
}

/// The release that `version` is a prerelease or a local build of.
fn release_of(version: &Version) -> Version {
    version.only_release().with_epoch(version.epoch())
}

/// Those of `versions` that are not older than `floor` allows.
fn not_older<'a>(floor: &str, syntax: Syntax, versions: &[&'a str]) -> Vec<&'a str> {
    let is_older = |version: &str| {
        let Ok(version) = Version::from_str(version) else {
            return false;
        };
        // A specifier takes no prerelease that it does not name.
        let version = match version.any_prerelease() {
            true => release_of(&version),
            false => version.without_local(),
        };
        Target::new(&version.to_string()).is_some_and(|version| !syntax.accepts(floor, &version))
    };
    let versions = versions.iter().copied();
    versions.filter(|version| !is_older(version)).collect()
}

/// The `target` of those of `versions` that are not older than `floor` allows.
pub(super) fn target_from(floor: &str, syntax: Syntax, versions: &[&str]) -> Option<Target> {
    target(not_older(floor, syntax, versions))
}

/// A glob of package names, as a lockfile has the names.
pub(super) fn normalize_glob(glob: &str) -> String {
    static CLASS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[[!^]?\]?[^\]]*\]").unwrap());
    static SEPARATORS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\[(?:-[._]*|[._]+-?)\]").unwrap());
    // Next to another separator, it is one with that in a name.
    let glob = &SEPARATORS.replace_all(glob, "-");
    let mut normalized = String::new();
    let mut at = 0;
    for class in CLASS.find_iter(glob) {
        let end = class.end();
        normalized += &normalize(&glob[at..class.start()]);
        // Each character in it is one that a name can have there. A lockfile has
        // a hyphen for the other separators.
        let class = class.as_str().to_lowercase();
        let class = class.strip_suffix(']').expect("the end of a class");
        normalized += class;
        // One at the end is a hyphen already, and two would be a range.
        if class.contains(['_', '.']) && !class.ends_with('-') {
            normalized.push('-');
        }
        normalized.push(']');
        at = end;
    }
    normalized + &normalize(&glob[at..])
}

/// Why mise leaves a package with a requirement for each of several
/// environments alone.
pub(super) const SEVERAL: &str = "it has several requirements for different environments";

/// One requirement in a manifest that mise can read.
pub(super) struct Found {
    pub path: PathBuf,
    pub name: String,
    pub clauses: Vec<Clause>,
    /// Where the manifest has all of `clauses`.
    pub specifier: Range<usize>,
    pub has_marker: bool,
    pub syntax: Syntax,
}

impl Found {
    /// The versions it takes when it does not refuse newer ones.
    pub(super) fn without_ceiling(&self) -> String {
        let left = clauses::without_ceiling(&self.clauses).into_iter();
        let left = left.map(|(op, version)| format!("{op}{version}")).join(",");
        match self.syntax {
            Syntax::Poetry if left.is_empty() => "*".into(),
            _ => left,
        }
    }

    /// The release it has to take of those a resolver locked. An older one than
    /// it takes now is for an environment that it is not for.
    pub(super) fn target(&self, versions: &[&str]) -> Option<Target> {
        target_from(&self.without_ceiling(), self.syntax, versions)
    }

    /// Each release that `target` chooses from, the oldest first. None when one is
    /// not a stable release.
    fn targets(&self, versions: &[&str]) -> Option<Vec<Target>> {
        let versions = not_older(&self.without_ceiling(), self.syntax, versions);
        let versions = versions.iter().map(|version| Version::from_str(version));
        let versions: Vec<_> = versions.try_collect().ok()?;
        let versions = versions.into_iter().map(Version::without_local).sorted();
        let targets = versions.map(|version| match version.any_prerelease() {
            true => None,
            false => Target::new(&version.to_string()),
        });
        targets.collect()
    }

    /// Whether going from the releases in `old` to those in `new` is a breaking update
    /// for some environment. A lockfile does not say which release took the place of
    /// which, so each needs one in the other that is no breaking update away.
    fn is_any_breaking(&self, old: &[&str], new: &[&str]) -> bool {
        // As in `targets`, an older one is for an environment that this is not for.
        let old = not_older(&self.without_ceiling(), self.syntax, old);
        // A prerelease counts as the release it is for.
        let old = old.iter().filter_map(|version| {
            let version = release_of(&Version::from_str(version).ok()?);
            Target::new(&version.to_string())
        });
        let old = old.collect_vec();
        let new = self.targets(new).unwrap_or_default();
        let is_near = |old: &Target, new: &Target| !clauses::is_breaking(&old.text, new);
        old.is_empty()
            || !new
                .iter()
                .all(|new| old.iter().any(|old| is_near(old, new)))
            || !old
                .iter()
                .all(|old| new.iter().any(|new| is_near(old, new)))
    }

    /// The versions its clauses in `text` name once it takes `target`, and the
    /// specifier with those. The specifier need not take it.
    fn raised(&self, text: &str, target: &Target) -> (Vec<(&Clause, String)>, String) {
        let raised = clauses::raise(&self.clauses, target);
        let raised = raised.into_iter().flatten();
        let changed = self.clauses.iter().zip(raised);
        let changed = changed.filter(|(clause, version)| clause.version != *version);
        let changed = changed.collect_vec();
        let to = bump::edited(text, &self.specifier, &changed);
        (changed, to)
    }
}

/// Those of `names` to raise. A lockfile of another tool next to the one in `lock`
/// would no longer match any of them, and one next to a member's manifest would not
/// match what that member limits. Says so.
pub(super) fn without_other_locks<'a>(
    lock: &ProjectLock,
    manifests: &Manifests,
    mut names: BTreeSet<&'a str>,
) -> BTreeSet<&'a str> {
    let other = match lock.provider {
        "uv" => "poetry.lock",
        _ => "uv.lock",
    };
    if !names.is_empty() && lock.lockfile.with_file_name(other).exists() {
        warn!(
            "not raising requirements for {}: {other} would no longer match pyproject.toml",
            lock.provider
        );
        return BTreeSet::new();
    }
    for found in &manifests.found {
        let path = found.path.with_file_name(other);
        if clauses::has_ceiling(&found.clauses)
            && path.exists()
            && names.remove(found.name.as_str())
        {
            warn!(
                "not raising requirements of {}: {} would no longer match",
                found.name,
                crate::file::display_path(path)
            );
        }
    }
    names
}

/// The requirements of a project, as its manifests have them.
#[derive(Default)]
pub(super) struct Manifests {
    /// Each manifest by canonical path, the project's own one first.
    pub texts: Vec<(PathBuf, String)>,
    pub found: Vec<Found>,
    /// Packages from the project, a path, a URL or Git, which no index has.
    pub local: BTreeSet<String>,
    /// Packages mise cannot raise, with why.
    pub skipped: BTreeMap<String, &'static str>,
}

/// The arrays of a manifest's `[project]` that hold requirements.
pub(super) fn project_lists(root: &dyn TableLike) -> Vec<&Array> {
    let Some(project) = root.get("project").and_then(Item::as_table_like) else {
        return vec![];
    };
    let own = project.get("dependencies").and_then(Item::as_array);
    let extras = arrays(project.get("optional-dependencies"));
    own.into_iter().chain(extras).collect()
}

/// The arrays of a manifest that hold requirements in the way Python's own
/// specifications have them.
pub(super) fn requirement_lists(root: &dyn TableLike) -> Vec<&Array> {
    let mut lists = project_lists(root);
    lists.extend(arrays(root.get("dependency-groups")));
    lists
}

fn arrays(tables: Option<&Item>) -> impl Iterator<Item = &Array> {
    let tables = tables.and_then(Item::as_table_like).into_iter();
    let lists = tables.flat_map(|tables| tables.iter());
    lists.filter_map(|(_, list)| list.as_array())
}

/// How far into the file the text of a string starts, if it is written there as
/// it reads.
fn literal(text: &str, span: Range<usize>, value: &str) -> Option<usize> {
    let start = span.start + 1;
    (text.get(start..start + value.len()) == Some(value) && span.len() == value.len() + 2)
        .then_some(start)
}

impl Manifests {
    /// The directory of the project.
    pub(super) fn root(&self) -> &Path {
        self.texts[0].0.parent().expect("absolute manifest path")
    }

    /// The packages a bump could raise.
    pub(super) fn names(&self) -> BTreeSet<String> {
        self.found.iter().map(|found| found.name.clone()).collect()
    }

    /// Adds the requirements in `list`, from the manifest at `path`.
    pub(super) fn add_list(&mut self, path: &Path, text: &str, list: &Array) {
        for value in list {
            let Some(requirement) = value.as_str() else {
                continue; // A group that includes another.
            };
            let Some(parsed) = Requirement::parse(requirement) else {
                continue;
            };
            if parsed.is_url {
                self.local.insert(parsed.name);
                continue;
            }
            let clauses = parsed.clauses(requirement);
            let specifier = parsed.specifier;
            self.add(path, text, value, clauses, |clauses| Found {
                path: path.to_owned(),
                name: parsed.name,
                clauses,
                specifier,
                has_marker: parsed.has_marker,
                syntax: Syntax::Python,
            });
        }
    }

    /// Adds the requirement of `name`, whose Poetry constraint is `version`.
    pub(super) fn add_version(
        &mut self,
        path: &Path,
        text: &str,
        name: String,
        version: &Value,
        has_marker: bool,
    ) {
        let constraint = version.as_str().unwrap_or_default();
        let clauses = clauses_in(constraint, 0, Syntax::Poetry);
        self.add(path, text, version, clauses, |clauses| Found {
            path: path.to_owned(),
            name,
            clauses,
            specifier: 0..constraint.len(),
            has_marker,
            syntax: Syntax::Poetry,
        });
    }

    /// Adds what `found` makes of `clauses`, both read from the string `value`,
    /// or that mise cannot raise it.
    fn add(
        &mut self,
        path: &Path,
        text: &str,
        value: &Value,
        clauses: Option<Vec<Clause>>,
        found: impl FnOnce(Vec<Clause>) -> Found,
    ) {
        debug_assert!(path.is_absolute());
        let supported = clauses
            .as_ref()
            .is_some_and(|clauses| clauses::is_supported(clauses));
        let mut found = found(clauses.unwrap_or_default());
        let start = value.span().zip(value.as_str());
        let start = start.and_then(|(span, value)| literal(text, span, value));
        let Some(start) = start.filter(|_| supported) else {
            let why = "mise cannot raise the way its requirement is written";
            self.skipped.insert(found.name, why);
            return;
        };
        let moved = |span: &Range<usize>| span.start + start..span.end + start;
        for clause in &mut found.clauses {
            clause.span = moved(&clause.span);
        }
        found.specifier = moved(&found.specifier);
        self.found.push(found);
    }

    /// Leaves out what a bump cannot raise, once every manifest is read. With
    /// `conflicts`, the project can lock a version for each of its extras.
    pub(super) fn settle(&mut self, conflicts: bool) {
        // One release cannot stand for a version for each environment.
        let by_name = self.found.iter().into_group_map_by(|found| &found.name);
        let several = by_name.into_iter().filter(|(_, found)| {
            found.len() > 1 && (conflicts || found.iter().any(|found| found.has_marker))
        });
        let several: Vec<_> = several.map(|(name, _)| name.clone()).collect();
        let several = several.into_iter().map(|name| (name, SEVERAL));
        self.skipped.extend(several);
        let (local, skipped) = (&self.local, &mut self.skipped);
        self.found
            .retain(|found| !local.contains(&found.name) && !skipped.contains_key(&found.name));
        skipped.retain(|name, _| !local.contains(name));
    }

    /// The packages of `selected`, or of all but the excluded ones, with a
    /// requirement that can refuse a newer release.
    pub(super) fn with_ceiling(
        &self,
        selected: &[String],
        limits: &Limits,
    ) -> Result<BTreeSet<&str>> {
        for name in selected {
            if let Some(why) = self.skipped.get(name) {
                bail!("cannot raise the requirement of {name}: {why}");
            }
            if !self.found.iter().any(|found| found.name == *name) {
                bail!("no supported requirement for {name}");
            }
        }
        if selected.is_empty() {
            for (name, why) in &self.skipped {
                info!("leaving the requirement of {name} as it is: {why}");
            }
        }
        let wanted = self.found.iter().filter(|found| {
            (selected.is_empty() || selected.contains(&found.name))
                && !limits.excludes(&found.name)
                && clauses::has_ceiling(&found.clauses)
        });
        Ok(wanted.map(|found| found.name.as_str()).collect())
    }

    /// Whether every requirement of `name` can take the newest of `versions` and still
    /// the ones for older Python versions, as one without a floor can. They all have to
    /// move to the same release.
    fn takes_all(&self, name: &str, versions: &[&str]) -> bool {
        let mut same = self.found.iter().filter(|found| found.name == name);
        same.all(|found| {
            let Some(all) = found.targets(versions) else {
                return false;
            };
            let Some(last) = all.last() else { return false };
            let text = self.texts.iter().find(|(path, _)| *path == found.path);
            let (_, text) = text.expect("the manifest it is from");
            let takes = |specifier: &str| {
                let mut all = all.iter();
                all.all(|target| found.syntax.accepts(specifier, target))
            };
            takes(&text[found.specifier.clone()]) || takes(&found.raised(text, last).1)
        })
    }

    /// Plans raising the requirements of `names` that refuse the release they
    /// have to take of the ones in `newest`. `locked` has those of the project.
    /// Changes name files relative to `root`.
    pub(super) fn raise<'a>(
        &self,
        root: &Path,
        names: &BTreeSet<&str>,
        locked: impl Fn(&str) -> Vec<&'a str>,
        newest: impl Fn(&str) -> Vec<&'a str>,
    ) -> Result<bump::Plan> {
        let mut plan = bump::Plan::default();
        for (path, text) in &self.texts {
            let mut edits = vec![];
            for found in self.found.iter().filter(|found| found.path == *path) {
                let specifier = &text[found.specifier.clone()];
                if !names.contains(found.name.as_str()) {
                    continue;
                }
                let versions = newest(&found.name);
                let last = match self.takes_all(&found.name, &versions) {
                    true => found.targets(&versions).and_then(|mut all| all.pop()),
                    false => None,
                };
                let Some(target) = &last.clone().or_else(|| found.target(&versions)) else {
                    continue;
                };
                if found.syntax.accepts(specifier, target) {
                    continue;
                }
                let (raised, to) = found.raised(text, target);
                if !found.syntax.accepts(&to, target) {
                    info!(
                        "leaving {} {specifier} as it is: mise cannot raise it to {}",
                        found.name, target.text
                    );
                    continue;
                }
                let locked = locked(&found.name);
                let breaking = match last {
                    Some(_) => found.is_any_breaking(&locked, &versions),
                    None => (found.target(&locked))
                        .is_none_or(|old| clauses::is_breaking(&old.text, target)),
                };
                plan.changes.push(bump::Change {
                    path: path.strip_prefix(root)?.into(),
                    name: found.name.clone(),
                    from: specifier.to_string(),
                    to,
                    to_name: None,
                    breaking,
                });
                edits.extend(raised.into_iter().map(|(c, v)| (c.span.clone(), v)));
            }
            plan.edit(path, text, edits);
        }
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_older_than_the_floor_do_not_count() {
        let target =
            |versions: &[&str]| target_from(">=5", Syntax::Python, versions).map(|t| t.text);
        assert_eq!(target(&["4.2", "6.1"]).as_deref(), Some("6.1"));
        assert_eq!(target(&["4.2rc1", "6.1"]).as_deref(), Some("6.1"));
        assert_eq!(target(&["6.0rc1", "6.1"]), None);
        assert_eq!(target(&["4.2"]), None);
    }

    #[test]
    fn globs_keep_their_classes() {
        for (glob, normalized) in [
            ("Acme_*", "acme-*"),
            ("lib[0_9]*", "lib[0_9-]*"),
            ("foo[._]bar", "foo-bar"),
            ("foo[._-]bar", "foo-bar"),
            ("Acme[._]_*", "acme-*"),
            ("foo[.-_]bar", "foo[.-_-]bar"),
            ("foo[a-z_]bar", "foo[a-z_-]bar"),
            ("[Dd]jango_[!_]x.y", "[dd]jango-[!_-]x-y"),
        ] {
            assert_eq!(normalize_glob(glob), normalized);
            globset::Glob::new(normalized).unwrap();
        }
    }

    #[test]
    fn requirements_say_where_their_versions_are() {
        for (text, name, specifier, has_marker) in [
            ("django>=4.2,<5", "django", ">=4.2,<5", false),
            (
                "Flask_Login ( >=0.6 , <1 )",
                "flask-login",
                ">=0.6 , <1",
                false,
            ),
            (
                "uvicorn[standard] ~=0.30 ; python_version >= '3.10'",
                "uvicorn",
                "~=0.30",
                true,
            ),
            ("requests", "requests", "", false),
            ("zope.interface==7.*", "zope-interface", "==7.*", false),
        ] {
            let requirement = Requirement::parse(text).unwrap();
            assert_eq!(requirement.name, name);
            assert_eq!(&text[requirement.specifier.clone()], specifier);
            assert_eq!(requirement.has_marker, has_marker);
            assert!(!requirement.is_url);
            for clause in requirement.clauses(text).unwrap() {
                assert_eq!(text[clause.span], clause.version);
            }
        }
        let url = Requirement::parse("demo @ https://example.com/a;b.whl").unwrap();
        assert!(url.is_url && !url.has_marker);
        assert_eq!(Requirement::parse("-e ."), None);
        assert_eq!(Requirement::parse("./local"), None);
        assert_eq!(Requirement::parse("a b"), None);
    }

    #[test]
    fn poetry_constraints_take_what_poetry_does() {
        for (constraint, version, takes) in [
            ("^1.2", "1.9", true),
            ("^1.2", "2.0", false),
            ("^0.2.3", "0.3", false),
            ("~1.2", "1.2.9", true),
            ("~1.2", "1.3", false),
            ("1.2", "1.2.0", true),
            ("1.2", "1.2.1", false),
            ("1.2.*", "1.2.1", true),
            (">=1,<2", "1.5", true),
            ("*", "7", true),
        ] {
            let target = Target::new(version).unwrap();
            let accepts = Syntax::Poetry.accepts(constraint, &target);
            assert_eq!(accepts, takes, "{constraint} {version}");
        }
        for constraint in ["^1.0 || ^2.0", "^1.0|^2.0", ">=1 <2", "@^1"] {
            assert_eq!(clauses_in(constraint, 0, Syntax::Poetry), None);
        }
    }

    #[test]
    fn versions_compare_as_python_does() {
        let new = |version| Target::new(version).unwrap();
        assert!(accepts(">=1.2,<2", &new("1.10")));
        assert!(!accepts("==1.0", &new("1.0.post1")));
        assert!(accepts("==1.0", &new("1.0.0")));
        assert!(accepts("", &new("3")));
        let target = |versions: &[&str]| target(versions.iter().copied()).map(|t| t.text);
        assert_eq!(target(&["6.1.4", "5.2.20"]).unwrap(), "5.2.20");
        assert_eq!(target(&["1.10", "1.9"]).unwrap(), "1.9");
        assert_eq!(target(&["2.6.0+cu124"]).unwrap(), "2.6.0");
        assert_eq!(target(&["2.0rc1"]), None);
        assert_eq!(target(&[]), None);
    }
}
