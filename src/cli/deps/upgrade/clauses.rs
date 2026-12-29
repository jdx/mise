//! Version requirements written as a list of comparisons, as Python and Ruby
//! write them: what one has to give up to take a newer release, and how it
//! reads once it does. The package manager says which release that is, so
//! nothing here orders versions or picks one.
use std::ops::Range;

use itertools::Itertools;

/// One comparison, such as `>=1.2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Clause {
    pub op: String,
    pub version: String,
    /// Where the manifest has `version`.
    pub span: Range<usize>,
}

/// The release a requirement has to take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Target {
    pub text: String,
    numbers: Numbers,
}

/// The numbers a version starts with, after Python's epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Numbers {
    epoch: u64,
    release: Vec<u64>,
}

impl Numbers {
    /// None for a version with anything but numbers in it, except that a Python
    /// post-release counts as the release it follows.
    fn parse(version: &str) -> Option<Self> {
        let (epoch, release) = match version.split_once('!') {
            Some((epoch, release)) => (epoch.parse().ok()?, release),
            None => (0, version),
        };
        let release = match release.split_once(".post") {
            Some((release, post)) if post.bytes().all(|b| b.is_ascii_digit()) => release,
            _ => release,
        };
        let number = |part: &str| {
            let digits = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| part.parse().ok()).flatten()
        };
        let release = release.split('.').map(number).collect::<Option<_>>()?;
        Some(Self { epoch, release })
    }

    /// The first `len` numbers, or zeros where there are fewer.
    fn first(&self, len: usize) -> Vec<u64> {
        let release = self.release.iter().copied();
        release.chain(std::iter::repeat(0)).take(len).collect()
    }

    fn write(&self, release: &[u64]) -> String {
        let release = release.iter().join(".");
        match self.epoch {
            0 => release,
            epoch => format!("{epoch}!{release}"),
        }
    }
}

impl Target {
    /// None for a release that is not a stable one.
    pub(super) fn new(version: &str) -> Option<Self> {
        Some(Self {
            text: version.to_string(),
            numbers: Numbers::parse(version)?,
        })
    }
}

/// Whether mise can raise a requirement with these clauses.
pub(super) fn is_supported(clauses: &[Clause]) -> bool {
    clauses.iter().all(|clause| {
        let version = match clause.op.as_str() {
            "" | "=" | "==" | "!=" => clause.version.strip_suffix(".*"),
            "~=" | "~>" | "~" | "^" | ">=" | ">" | "<" | "<=" => None,
            _ => return false,
        };
        let version = version.unwrap_or(&clause.version);
        // Any version can stay excluded.
        clause.op == "!=" || Numbers::parse(version).is_some()
    })
}

/// Whether there can be a newer release these clauses refuse. One they only
/// exclude by name is not a reason to raise them.
pub(super) fn has_ceiling(clauses: &[Clause]) -> bool {
    clauses
        .iter()
        .any(|clause| !matches!(clause.op.as_str(), ">=" | ">" | "!="))
}

/// The clauses without the ones that refuse a newer release, as (operator,
/// version). They still refuse older releases than before.
pub(super) fn without_ceiling(clauses: &[Clause]) -> Vec<(&str, &str)> {
    clauses
        .iter()
        .filter_map(|clause| {
            let version = clause.version.as_str();
            match clause.op.as_str() {
                op @ (">=" | ">" | "!=") => Some((op, version)),
                "<" | "<=" => None,
                _ => Some((">=", version.strip_suffix(".*").unwrap_or(version))),
            }
        })
        .collect()
}

/// The version each of `clauses` names once they take `target`, each with as many
/// numbers as it had: `>=1.2,<2` becomes `>=3.4,<4` for 3.4.5, and `~=1.2`
/// `~=3.4`. None when one cannot be raised.
pub(super) fn raise(clauses: &[Clause], target: &Target) -> Option<Vec<String>> {
    let numbers = &target.numbers;
    let same_length = |version: &str| -> Option<String> {
        let len = Numbers::parse(version)?.release.len();
        Some(numbers.write(&numbers.first(len)))
    };
    let raised = clauses.iter().map(|clause| {
        let version = clause.version.as_str();
        match clause.op.as_str() {
            ">" | "!=" => Some(version.to_string()),
            "~=" | "~>" | "~" | "^" | ">=" => same_length(version),
            "" | "=" | "==" => match version.strip_suffix(".*") {
                Some(series) => Some(format!("{}.*", same_length(series)?)),
                None => Some(target.text.clone()),
            },
            "<=" => Some(target.text.clone()),
            "<" => {
                // The last number that is not zero is the one it stops at.
                let old = Numbers::parse(version)?.release;
                let at = old.iter().rposition(|number| *number != 0)?;
                let mut release = numbers.first(at + 1);
                release[at] += 1;
                release.resize(old.len(), 0);
                Some(numbers.write(&release))
            }
            _ => None,
        }
    });
    raised.collect()
}

/// The first version that Poetry's `^version` or `~version` no longer takes: the
/// next one of the first number that is not zero, or of the second number.
pub(super) fn poetry_end(op: &str, version: &str) -> Option<String> {
    let numbers = Numbers::parse(version)?;
    let last = numbers.release.len().checked_sub(1)?;
    let at = match op {
        "^" => (numbers.release.iter().position(|number| *number != 0)).unwrap_or(last),
        _ => last.min(1),
    };
    let mut end = numbers.first(at + 1);
    end[at] += 1;
    Some(numbers.write(&end))
}

/// Whether going from `old` to `target` changes the first number, or the first
/// one that is not zero, as `0.4` to `0.5` does. Neither Python nor Ruby
/// has a rule for what a new number means, so this is only the common reading.
/// A version it cannot read counts as breaking.
pub(super) fn is_breaking(old: &str, target: &Target) -> bool {
    let Some(old) = Numbers::parse(old) else {
        return true;
    };
    let first = old.release.iter().position(|number| *number != 0);
    let len = first.map_or(old.release.len(), |at| at + 1);
    old.epoch != target.numbers.epoch || old.first(len) != target.numbers.first(len)
}

/// Whether `clauses`, in RubyGems' terms, take `target`. Both are only numbers.
pub(super) fn gem_accepts(clauses: &[(&str, &str)], target: &Target) -> bool {
    clauses.iter().all(|(op, version)| {
        // `!=` can name a prerelease, which no target is.
        let Some(version) = Numbers::parse(version) else {
            return *op == "!=";
        };
        let len = version.release.len().max(target.numbers.release.len());
        let (own, other) = (version.first(len), target.numbers.first(len));
        match *op {
            "" | "=" => other == own,
            "!=" => other != own,
            ">" => other > own,
            ">=" => other >= own,
            "<" => other < own,
            "<=" => other <= own,
            "~>" => {
                // All but the last number stay.
                let kept = version.release.len().saturating_sub(1).max(1);
                other >= own && other[..kept] == own[..kept]
            }
            _ => false,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clauses(text: &str) -> Vec<Clause> {
        let clause = |text: &str| {
            let at = text.find(|c: char| c.is_ascii_digit()).unwrap();
            Clause {
                op: text[..at].trim().into(),
                version: text[at..].into(),
                span: 0..0,
            }
        };
        text.split(',').map(|text| clause(text.trim())).collect()
    }

    fn raised(text: &str, target: &str) -> Option<String> {
        let clauses = clauses(text);
        let versions = raise(&clauses, &Target::new(target).unwrap())?;
        let raised = clauses.iter().zip(versions);
        Some(raised.map(|(c, v)| format!("{}{v}", c.op)).join(","))
    }

    #[test]
    fn requirements_keep_their_shape() {
        for (from, target, to) in [
            (">=4.2,<5", "6.1.4", ">=6.1,<7"),
            (">=4.2,<5.0", "6.1.4", ">=6.1,<7.0"),
            (">=1.4.2,<1.5", "1.6.1", ">=1.6.1,<1.7"),
            (">=0.110,<0.111", "1.2.0", ">=1.2,<1.3"),
            ("~=7.0", "9.2.0", "~=9.2"),
            ("~>7.0.4", "8.1", "~>8.1.0"),
            ("~>7", "8.1.2", "~>8"),
            ("==23.0", "26.4", "==26.4"),
            ("==1.0.post1", "1.1.post2", "==1.1.post2"),
            ("==2.*", "3.1.0", "==3.*"),
            ("13.0.6", "13.4.2", "13.4.2"),
            (">=1,!=1.5,<=2.3", "3.0.1", ">=3,!=1.5,<=3.0.1"),
            ("<2", "3.1", "<4"),
            (">=1.0,<2", "1!3.0", ">=1!3.0,<1!4"),
        ] {
            assert_eq!(raised(from, target).as_deref(), Some(to), "{from}");
        }
        assert_eq!(raised("===1.0", "2.0"), None);
        assert_eq!(raised("<0", "2.0"), None);
    }

    #[test]
    fn poetry_stops_at_the_next_version() {
        for (op, version, end) in [
            ("^", "1.2.3", "2"),
            ("^", "0.2.3", "0.3"),
            ("^", "0.0.3", "0.0.4"),
            ("^", "0.0", "0.1"),
            ("^", "0", "1"),
            ("~", "1.2.3", "1.3"),
            ("~", "1.2", "1.3"),
            ("~", "1", "2"),
        ] {
            assert_eq!(
                poetry_end(op, version).as_deref(),
                Some(end),
                "{op}{version}"
            );
        }
        assert_eq!(poetry_end("^", "1.0rc1"), None);
    }

    #[test]
    fn only_plain_versions_are_supported() {
        for text in [">=1.2,<2", "==1.0.post1", "==1.*", "!=1.0rc1,<2", "~>1.0"] {
            assert!(is_supported(&clauses(text)), "{text}");
        }
        for text in ["===1.0", "==2.0rc1", "==2.1+cu118", "<2.dev0", ">=2.*"] {
            assert!(!is_supported(&clauses(text)), "{text}");
        }
        for version in ["2.0rc1", "2.0.0.pre", "2.0.dev1", ""] {
            assert_eq!(Target::new(version), None, "{version}");
        }
    }

    #[test]
    fn only_the_ceiling_goes() {
        let without = |text: &str| {
            let clauses = clauses(text);
            let left = without_ceiling(&clauses).into_iter();
            left.map(|(op, v)| format!("{op}{v}")).join(",")
        };
        assert_eq!(without(">=1.2,!=1.5,<2"), ">=1.2,!=1.5");
        assert_eq!(without("==1.2.*"), ">=1.2");
        assert_eq!(without("~>1.2"), ">=1.2");
        assert!(has_ceiling(&clauses("1.2")));
        assert!(!has_ceiling(&clauses(">=1.2,!=2.0")));
    }

    #[test]
    fn the_first_number_that_counts_is_breaking() {
        for (old, new, breaking) in [
            ("4.2.1", "4.3", false),
            ("4.2.1", "5.0", true),
            ("0.4.1", "0.4.9", false),
            ("0.4.1", "0.5", true),
            ("0.4.1", "1.0", true),
            ("0.0.3", "0.0.4", true),
            ("2024.1", "2025.1", true),
            ("1.0", "1!1.0", true),
            ("1.0rc1", "1.0", true),
        ] {
            let target = Target::new(new).unwrap();
            assert_eq!(is_breaking(old, &target), breaking, "{old} {new}");
        }
    }

    #[test]
    fn gem_requirements_compare_as_rubygems_does() {
        for (op, version, target, accepts) in [
            ("~>", "2.2", "2.9.1", true),
            ("~>", "2.2", "3.0", false),
            ("~>", "2.2.1", "2.3", false),
            ("~>", "2", "2.9", true),
            ("~>", "2", "3", false),
            ("=", "1.0", "1", true),
            ("", "1.0", "1.0.1", false),
            ("<", "2", "1.10", true),
            (">=", "1.9", "1.10", true),
            ("!=", "2.0.rc1", "2.0", true),
        ] {
            let target = Target::new(target).unwrap();
            assert_eq!(
                gem_accepts(&[(op, version)], &target),
                accepts,
                "{op} {version}"
            );
        }
    }
}
