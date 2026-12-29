//! Versions in the order their ecosystem gives releases, to tell which range of
//! an advisory one is in.

use std::cmp::Ordering;
use std::fmt::{self, Display};

use crate::backend::gem::gem_version_cmp;

pub mod composer;
pub mod nuget;

/// A version of a package. Only versions of the same ecosystem compare.
#[derive(Debug, Clone)]
pub struct Release {
    text: String,
    order: Order,
}

#[derive(Debug, Clone)]
enum Order {
    Semver(semver::Version),
    Pep440(pep440_rs::Version),
    Gem,
    Composer(composer::Version),
    NuGet(nuget::Version),
}

impl Release {
    /// `version` as `ecosystem` reads it, if it can.
    pub fn parse(ecosystem: &str, version: &str) -> Option<Self> {
        let semver = |version: &str| {
            let mut version = semver::Version::parse(version).ok()?;
            // Build metadata does not order releases, and advisories leave it out.
            version.build = semver::BuildMetadata::EMPTY;
            Some((version.to_string(), Order::Semver(version)))
        };
        let (text, order) = match ecosystem {
            "PyPI" => (
                version.to_string(),
                Order::Pep440(version.parse::<pep440_rs::Version>().ok()?),
            ),
            "RubyGems" if version.starts_with(|c: char| c.is_ascii_digit()) => {
                (version.to_string(), Order::Gem)
            }
            "RubyGems" => return None,
            "Packagist" => (
                version.to_string(),
                Order::Composer(composer::version(version)?),
            ),
            "NuGet" => (
                version.to_string(),
                Order::NuGet(nuget::Version::parse(version)?),
            ),
            "GitHub Actions" => semver(&padded(version))?,
            // An advisory starts at `0` when every version has it.
            _ if version == "0" => semver("0.0.0")?,
            _ => semver(version)?,
        };
        Some(Self { text, order })
    }

    /// The patch release after this one, for semver.
    pub(super) fn next_patch(&self) -> Option<Self> {
        let Order::Semver(version) = &self.order else {
            return None;
        };
        let mut next = semver::Version::new(version.major, version.minor, version.patch);
        if version.pre.is_empty() {
            next.patch = next.patch.checked_add(1)?;
        }
        Some(Self {
            text: next.to_string(),
            order: Order::Semver(next),
        })
    }

    /// Whether a requirement for one of two versions usually accepts the other:
    /// they have the same major version, or the same minor version before 1.0.
    /// Python and Ruby requirements often have no upper bound, so there any does.
    pub fn is_same_line(&self, other: &Self) -> bool {
        match (&self.order, &other.order) {
            (Order::Semver(a), Order::Semver(b)) => {
                a.major == b.major && (a.major > 0 || a.minor == b.minor)
            }
            (Order::Composer(a), Order::Composer(b)) => !composer::breaking(a.min(b), a.max(b)),
            (Order::NuGet(a), Order::NuGet(b)) => !a.breaks(b),
            _ => true,
        }
    }
}

/// A version of an action in full: tags and advisories shorten `41.0.0` to `v41`
/// or `41`.
fn padded(version: &str) -> String {
    let version = version.strip_prefix('v').unwrap_or(version);
    let end = version.find(['-', '+']).unwrap_or(version.len());
    let (numbers, rest) = version.split_at(end);
    let missing = 2usize.saturating_sub(numbers.matches('.').count());
    format!("{numbers}{}{rest}", ".0".repeat(missing))
}

impl Display for Release {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl Ord for Release {
    fn cmp(&self, other: &Self) -> Ordering {
        match (&self.order, &other.order) {
            (Order::Semver(a), Order::Semver(b)) => a.cmp(b),
            (Order::Pep440(a), Order::Pep440(b)) => a.cmp(b),
            (Order::Composer(a), Order::Composer(b)) => a.cmp(b),
            (Order::NuGet(a), Order::NuGet(b)) => a.cmp(b),
            _ => gem_version_cmp(&self.text, &other.text),
        }
    }
}

impl PartialOrd for Release {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Release {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Release {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_as_their_ecosystem_does() {
        let cmp = |ecosystem: &str, a: &str, b: &str| {
            let parse = |v| Release::parse(ecosystem, v).unwrap();
            parse(a).cmp(&parse(b))
        };
        for (ecosystem, less, more) in [
            ("npm", "1.0.0-rc.1", "1.0.0"),
            ("crates.io", "0.9.10", "0.10.0"),
            ("PyPI", "1.0rc1", "1.0"),
            ("PyPI", "1.0", "1.0.post1"),
            ("PyPI", "2024.12", "1!1.0"),
            ("RubyGems", "3.0.9", "3.0.9.1"),
            ("RubyGems", "3.0.9.1", "3.0.10"),
            ("RubyGems", "4.0.0.beta2", "4.0.0"),
            ("GitHub Actions", "v45.0.7", "46"),
            ("Packagist", "v1.0.0-RC1", "1.0.0"),
            ("Packagist", "1.0.0", "1.0.0-p1"),
            ("Packagist", "1.0.0", "1.0.0.1"),
            ("NuGet", "1.0.0-rc.1", "1.0.0"),
            ("NuGet", "1.0.0", "1.0.0.1"),
        ] {
            assert_eq!(cmp(ecosystem, less, more), Ordering::Less, "{less} {more}");
        }
        for (ecosystem, a, b) in [
            ("npm", "1.0.0+build", "1.0.0"),
            ("PyPI", "1.0", "1.0.0"),
            ("RubyGems", "1.0", "1.0.0"),
            ("GitHub Actions", "v4", "4.0.0"),
            ("Packagist", "v1.0", "1.0.0.0"),
            ("NuGet", "1.0-RC", "1.0.0.0-rc+build"),
        ] {
            assert_eq!(cmp(ecosystem, a, b), Ordering::Equal, "{a} {b}");
        }
        for (ecosystem, version) in [
            ("npm", "1.0"),
            ("PyPI", "main"),
            ("RubyGems", "main"),
            ("GitHub Actions", "main"),
            ("Packagist", "dev-main"),
            ("NuGet", "1.*"),
        ] {
            assert!(Release::parse(ecosystem, version).is_none(), "{version}");
        }
    }
    #[test]
    fn a_line_ends_where_a_requirement_usually_does() {
        for (ecosystem, a, b, expected) in [
            ("Packagist", "v1.2.0", "1.9.0", true),
            ("Packagist", "2.0.0", "1.9.0", false),
            ("Packagist", "0.2.0", "0.3.0", false),
            ("NuGet", "1.2", "1.9.0", true),
            ("NuGet", "2.0.0", "1.9.0", false),
        ] {
            let parse = |v| Release::parse(ecosystem, v).unwrap();
            assert_eq!(parse(a).is_same_line(&parse(b)), expected, "{a} {b}");
        }
    }
}
