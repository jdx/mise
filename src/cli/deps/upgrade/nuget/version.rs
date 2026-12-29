//! Versions as NuGet reads them: up to four numbers and a prerelease, without
//! regard to case. <https://learn.microsoft.com/nuget/concepts/package-versioning>
use std::cmp::Ordering;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Version {
    pub numbers: [u64; 4],
    pre: Vec<Label>,
}

/// A number comes before a word.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Label {
    Number(u64),
    Word(String),
}

impl Version {
    pub(super) fn parse(text: &str) -> Option<Self> {
        let text = text.split_once('+').map_or(text, |(version, _)| version);
        let (release, pre) = match text.split_once('-') {
            Some((release, pre)) => (release, Some(pre)),
            None => (text, None),
        };
        let mut numbers = [0; 4];
        for (at, part) in release.split('.').enumerate() {
            if !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            *numbers.get_mut(at)? = part.parse().ok()?;
        }
        let label = |label: &str| {
            let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-';
            if label.is_empty() || !label.bytes().all(plain) {
                return None;
            }
            Some(match label.parse() {
                Ok(number) => Label::Number(number),
                Err(_) => Label::Word(label.to_ascii_lowercase()),
            })
        };
        let pre = match pre {
            Some(pre) => pre.split('.').map(label).collect::<Option<_>>()?,
            None => vec![],
        };
        Some(Self { numbers, pre })
    }

    pub(super) fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }

    /// Whether going to `new` can break what uses the package.
    pub(super) fn breaks(&self, new: &Self) -> bool {
        let ([major, minor, ..], [new_major, new_minor, ..]) = (self.numbers, new.numbers);
        major != new_major || major == 0 && minor != new_minor
    }

    /// Whether `new` is an update: newer, and a release unless this is a
    /// prerelease of the same one.
    pub(super) fn leads_to(&self, new: &Self) -> bool {
        new > self && (!new.is_prerelease() || self.is_prerelease() && self.numbers == new.numbers)
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.numbers
            .cmp(&other.numbers)
            .then_with(|| other.is_prerelease().cmp(&self.is_prerelease()))
            .then_with(|| self.pre.cmp(&other.pre))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap_or_else(|| panic!("{text}"))
    }

    #[test]
    fn versions_order_as_nuget_has_them() {
        let ordered = [
            "0.9",
            "1.0.0-1",
            "1.0.0-alpha",
            "1.0.0-alpha.2",
            "1.0.0-alpha.10",
            "1.0.0-Beta",
            "1.0.0-rc.1",
            "1.0",
            "1.0.0.1",
            "1.0.1",
            "1.10",
        ];
        for pair in ordered.windows(2) {
            assert!(v(pair[0]) < v(pair[1]), "{pair:?}");
        }
        assert_eq!(v("1.0.0-RC+abc"), v("1.0-rc"));
        for other in ["", "1.*", "[1.0,2.0)", "1.0.0.0.0", "$(V)", "1.0-", "1..2"] {
            assert_eq!(Version::parse(other), None, "{other}");
        }
    }

    #[test]
    fn a_prerelease_is_offered_only_to_one_of_the_same_release() {
        assert!(v("1.0.0-rc.1").leads_to(&v("1.0.0-rc.2")));
        assert!(v("1.0.0-rc.1").leads_to(&v("1.1.0")));
        assert!(!v("1.0.0-rc.1").leads_to(&v("1.1.0-rc.1")));
        assert!(!v("1.0.0").leads_to(&v("1.1.0-rc.1")));
        assert!(!v("1.0.0").leads_to(&v("1.0")));
    }
}
