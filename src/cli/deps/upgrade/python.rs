//! What Python's own specifications say, for the providers that edit a
//! `pyproject.toml`: requirements (PEP 508), versions (PEP 440) and names (PEP
//! 503).
use std::ops::Range;
use std::str::FromStr;
use std::sync::LazyLock;

use pep440_rs::{Version, VersionSpecifiers};
use regex::Regex;

use super::clauses::{Clause, Target};
pub(super) use crate::backend::pipx::normalize_package_name as normalize;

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
        clauses(&text[self.specifier.clone()], self.specifier.start)
    }
}

fn trim(text: &str, range: Range<usize>) -> Range<usize> {
    let part = &text[range.clone()];
    let start = range.start + part.len() - part.trim_start().len();
    start..(start + part.trim().len())
}

/// The comparisons of a version specifier that starts `offset` bytes into its
/// file.
pub(super) fn clauses(specifier: &str, offset: usize) -> Option<Vec<Clause>> {
    static CLAUSE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*(===|~=|==|!=|<=|>=|<|>)\s*([^\s,;()]+)\s*$").unwrap());
    if specifier.trim().is_empty() {
        return Some(vec![]);
    }
    let mut at = offset;
    let mut clauses = vec![];
    for part in specifier.split(',') {
        // A comma can come last.
        if !part.trim().is_empty() {
            let captures = CLAUSE.captures(part)?;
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

/// Whether `specifier` takes `target`.
pub(super) fn accepts(specifier: &str, target: &Target) -> bool {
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

/// The `target` of those of `versions` that are not older than `floor` allows.
pub(super) fn target_from(floor: &str, versions: &[&str]) -> Option<Target> {
    let is_older = |version: &str| {
        let Ok(version) = Version::from_str(version) else {
            return false;
        };
        // A specifier takes no prerelease that it does not name.
        let version = match version.any_prerelease() {
            true => version.only_release(),
            false => version.without_local(),
        };
        Target::new(&version.to_string()).is_some_and(|version| !accepts(floor, &version))
    };
    let versions = versions.iter().copied();
    target(versions.filter(|version| !is_older(version)))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_older_than_the_floor_do_not_count() {
        let target = |versions: &[&str]| target_from(">=5", versions).map(|t| t.text);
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
