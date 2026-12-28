//! Terraform's version constraints, such as `~> 5.0, != 5.3.1`.
use std::cmp::Ordering;

use eyre::{Result, eyre};
use itertools::Itertools;
use semver::Version;

/// The operators, in the order a lock file lists them for one version. `~>`
/// has two meanings: `~> 5.1` allows any 5.x from there, `~> 5.1.2` any 5.1.x.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Op {
    Greater,
    AtLeast,
    Equal,
    Patch,
    Minor,
    AtMost,
    Less,
    Not,
}

/// One comparison of a constraint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Part {
    op: Op,
    version: Version,
    /// How many numbers the version is written with.
    numbers: usize,
}

/// A version as Terraform reads it: one to three numbers, with the ones left
/// out as zero.
pub(super) fn version(text: &str) -> Option<(Version, usize)> {
    let end = text.find(['-', '+']).unwrap_or(text.len());
    let (core, rest) = text.split_at(end);
    let numbers = core.split('.').count();
    if numbers > 3 {
        return None;
    }
    let zeros = ".0".repeat(3 - numbers);
    let version = Version::parse(&format!("{core}{zeros}{rest}")).ok()?;
    Some((version, numbers))
}

impl Part {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let symbols = ["~>", ">=", "<=", "!=", ">", "<", "="];
        let symbol = symbols.into_iter().find(|symbol| text.starts_with(symbol));
        let symbol = symbol.unwrap_or_default();
        let (version, numbers) = version(text[symbol.len()..].trim())?;
        let op = match symbol {
            "~>" if numbers == 3 => Op::Patch,
            "~>" => Op::Minor,
            ">=" => Op::AtLeast,
            "<=" => Op::AtMost,
            "!=" => Op::Not,
            ">" => Op::Greater,
            "<" => Op::Less,
            _ => Op::Equal,
        };
        Some(Self {
            op,
            version,
            numbers,
        })
    }

    pub(super) fn accepts(&self, version: &Version) -> bool {
        let order = version.cmp_precedence(&self.version);
        // Terraform takes a prerelease only where a constraint names it.
        if !version.pre.is_empty() {
            return self.op == Op::Equal && order == Ordering::Equal;
        }
        let same_major = version.major == self.version.major;
        match self.op {
            Op::Greater => order == Ordering::Greater,
            Op::AtLeast => order != Ordering::Less,
            Op::Equal => order == Ordering::Equal,
            Op::Patch => {
                order != Ordering::Less && same_major && version.minor == self.version.minor
            }
            Op::Minor => order != Ordering::Less && same_major,
            Op::AtMost => order != Ordering::Greater,
            Op::Less => order == Ordering::Less,
            Op::Not => order != Ordering::Equal,
        }
    }

    /// Whether raising a constraint leaves this part as it is: it is no upper
    /// limit, so a version it does not accept is not for this project.
    fn stays(&self) -> bool {
        matches!(self.op, Op::Greater | Op::AtLeast | Op::Not)
    }

    /// The version this part has instead of its own to accept `target`, with
    /// as many numbers as it is written with.
    fn raised(&self, target: &Version) -> String {
        let Version { major, minor, .. } = target;
        let write = |major: u64, minor: u64, patch: u64| {
            [major, minor, patch].iter().take(self.numbers).join(".")
        };
        match self.op {
            Op::Minor => write(*major, *minor, 0),
            // The limit it had was the next major version, minor or patch.
            Op::Less if self.version.minor == 0 && self.version.patch == 0 => {
                write(major + 1, 0, 0)
            }
            Op::Less if self.version.patch == 0 => write(*major, minor + 1, 0),
            Op::Less => write(*major, *minor, target.patch + 1),
            _ => target.to_string(),
        }
    }

    /// The part as a lock file writes it.
    fn normal(&self) -> String {
        let symbol = match self.op {
            Op::Greater => "> ",
            Op::AtLeast => ">= ",
            Op::Equal => "",
            Op::Patch | Op::Minor => "~> ",
            Op::AtMost => "<= ",
            Op::Less => "< ",
            Op::Not => "!= ",
        };
        match self.op {
            Op::Minor => format!("{symbol}{}.{}", self.version.major, self.version.minor),
            _ => format!("{symbol}{}", self.version),
        }
    }
}

/// The parts of `text`. A lock file has all of a provider's in one line.
pub(super) fn parse(text: &str) -> Result<Vec<Part>> {
    text.split(',')
        .map(|part| {
            Part::parse(part).ok_or_else(|| eyre!("cannot read the version constraint {text:?}"))
        })
        .collect()
}

pub(super) fn accepts(parts: &[Part], version: &Version) -> bool {
    parts.iter().all(|part| part.accepts(version))
}

/// Whether `parts` can be raised to accept `version`.
pub(super) fn reaches(parts: &[Part], version: &Version) -> bool {
    let mut limits = parts.iter().filter(|part| !part.stays());
    // Never lowered: each limit starts below the version, or right at it when it
    // leaves that one out.
    let below = limits.all(|part| {
        let starts_at = part.op == Op::Less && part.version == *version;
        part.accepts(version) || part.version < *version || starts_at
    });
    below
        && accepts(
            &parts.iter().filter(|p| p.stays()).cloned().collect_vec(),
            version,
        )
}

/// `text` with the parts that do not accept `target` raised so they do, and
/// everything else as it was.
pub(super) fn raise(text: &str, target: &Version) -> Result<String> {
    let raised = text.split(',').map(|piece| {
        let part = Part::parse(piece)
            .ok_or_else(|| eyre!("cannot read the version constraint {text:?}"))?;
        if part.stays() || part.accepts(target) {
            return Ok(piece.to_owned());
        }
        let start = piece.find(|c: char| c.is_ascii_digit()).unwrap_or_default();
        let end = piece.trim_end().len();
        let (head, tail) = (&piece[..start], &piece[end..]);
        Ok(format!("{head}{}{tail}", part.raised(target)))
    });
    let raised = raised.collect::<Result<Vec<_>>>()?.join(",");
    if !accepts(&parse(&raised)?, target) {
        return Err(eyre!("cannot raise {text:?} to accept {target}"));
    }
    Ok(raised)
}

/// The version a constraint starts from, to tell how far it was raised.
pub(super) fn base(parts: &[Part]) -> Option<&Version> {
    let from = parts
        .iter()
        .filter(|part| !matches!(part.op, Op::Less | Op::Not));
    from.map(|part| &part.version).max()
}

/// `parts` as a lock file writes them: sorted, and each one once.
pub(super) fn normal<'a>(parts: impl IntoIterator<Item = &'a Part>) -> String {
    let parts = parts.into_iter().sorted_by(|a, b| {
        let order = a.version.cmp(&b.version);
        order.then_with(|| a.op.cmp(&b.op))
    });
    parts.map(Part::normal).dedup().join(", ")
}

/// The parts of `lock` that none of `known` accounts for.
pub(super) fn without(lock: &[Part], known: &[Part]) -> Vec<Part> {
    let known = known.iter().map(Part::normal).collect_vec();
    let others = lock.iter().filter(|part| !known.contains(&part.normal()));
    others.cloned().collect()
}

/// Whether a move between two versions can break what uses them.
pub(super) fn is_breaking(from: &Version, to: &Version) -> bool {
    from.major != to.major || (to.major == 0 && from.minor != to.minor)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        version(text).unwrap().0
    }

    #[test]
    fn accepts_what_terraform_does() {
        let accepted = |constraint: &str, versions: &str| {
            let parts = parse(constraint).unwrap();
            let mut versions = versions.split(' ').filter(|text| accepts(&parts, &v(text)));
            versions.join(" ")
        };
        let versions = "4.9.0 5.0.0 5.1.0 5.1.9 5.2.0 6.0.0 6.0.0-beta1";
        assert_eq!(accepted("~> 5.1", versions), "5.1.0 5.1.9 5.2.0");
        assert_eq!(accepted("~>5.1.0", versions), "5.1.0 5.1.9");
        assert_eq!(accepted("~> 5", versions), "5.0.0 5.1.0 5.1.9 5.2.0");
        assert_eq!(accepted("5.0", versions), "5.0.0");
        assert_eq!(accepted("= 6.0.0-beta1", versions), "6.0.0-beta1");
        assert_eq!(
            accepted(">= 5.0, < 6.0, != 5.1.0", versions),
            "5.0.0 5.1.9 5.2.0"
        );
        assert_eq!(accepted("> 5.0, <= 5.2", versions), "5.1.0 5.1.9 5.2.0");
        for wrong in ["", "latest", "~> 1.2.3.4", ">= 1.0,", "1.x"] {
            assert!(parse(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn raises_only_what_is_in_the_way() {
        let raised = |text: &str, to: &str| raise(text, &v(to)).unwrap();
        assert_eq!(raised("~> 5.0", "6.2.3"), "~> 6.2");
        assert_eq!(raised("~> 5", "6.2.3"), "~> 6");
        assert_eq!(raised("~>5.0.1", "6.2.3"), "~>6.2.3");
        assert_eq!(raised("5.0.0", "6.2.3"), "6.2.3");
        assert_eq!(raised("= 5.0", "6.2.3"), "= 6.2.3");
        assert_eq!(raised(">= 5.0,  < 6.0", "6.2.3"), ">= 5.0,  < 7.0");
        assert_eq!(raised(">= 5.0, < 6", "6.2.3"), ">= 5.0, < 7");
        assert_eq!(raised("< 5.3.0", "6.2.3"), "< 6.3.0");
        assert_eq!(raised("< 5.3.1", "6.2.3"), "< 6.2.4");
        assert_eq!(raised("<= 5.9", "6.2.3"), "<= 6.2.3");
        assert_eq!(raised(">= 5.0, < 6.0", "6.0.0"), ">= 5.0, < 7.0");
        assert_eq!(raised("< 5.3.1", "5.3.1"), "< 5.3.2");
        assert_eq!(raised(" ~> 6.0 ", "6.2.3"), " ~> 6.0 ");
        let reaches = |text: &str, to: &str| reaches(&parse(text).unwrap(), &v(to));
        assert!(reaches("~> 5.0, != 6.2.2", "6.2.3"));
        assert!(!reaches("~> 5.0, != 6.2.3", "6.2.3"));
        assert!(!reaches("~> 7.0", "6.2.3"));
        assert!(reaches(">= 5.0, < 6.0", "6.0.0"));
        assert!(!reaches("< 7.0, != 6.0.0", "6.0.0"));
        assert!(!reaches(">= 7.0", "6.2.3"));
    }

    #[test]
    fn writes_constraints_as_a_lock_file_does() {
        let normal = |text: &str| normal(&parse(text).unwrap());
        assert_eq!(normal(">= 2.5, ~> 2.0"), "~> 2.0, >= 2.5.0");
        assert_eq!(
            normal("~> 2, ~> 2.0, = 2.0.1, < 3"),
            "~> 2.0, 2.0.1, < 3.0.0"
        );
        assert_eq!(normal(">=1.0.0-rc1,!=1.0"), ">= 1.0.0-rc1, != 1.0.0");
        // What Terraform and OpenTofu wrote for these.
        assert_eq!(
            normal("~> 3.0, >= 3.0, < 4.0, != 3.0.1, > 3.0, >= 3.0.0"),
            "> 3.0.0, >= 3.0.0, ~> 3.0, != 3.0.1, < 4.0.0"
        );
        let parts = |text: &str| parse(text).unwrap();
        assert_eq!(
            without(&parts("~> 2.0, >= 2.5.0"), &parts("~> 2")),
            parts(">= 2.5.0")
        );
    }

    #[test]
    fn a_major_version_is_breaking() {
        assert!(is_breaking(&v("5.0.0"), &v("6.0.0")));
        assert!(!is_breaking(&v("5.0.0"), &v("5.1.0")));
        assert!(is_breaking(&v("0.1.0"), &v("0.2.0")));
        assert!(!is_breaking(&v("0.1.0"), &v("0.1.1")));
        assert_eq!(base(&parse(">= 5.1, < 6").unwrap()), Some(&v("5.1.0")));
        assert_eq!(base(&parse("< 6").unwrap()), None);
    }
}
