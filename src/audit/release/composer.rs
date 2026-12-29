//! Versions as Composer reads them.
//! <https://getcomposer.org/doc/articles/versions.md>
use std::sync::LazyLock;

use regex::Regex;

/// A version as Composer orders them: up to four numbers, then a stability.
/// None stands for a branch.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub numbers: [u64; 4],
    pub stability: Stability,
    step: Vec<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stability {
    Alpha,
    Beta,
    Rc,
    Stable,
    Patch,
}

pub fn version(text: &str) -> Option<Version> {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^v?(\d+(?:\.\d+){0,3})(?:[._-]?(?:(stable|beta|b|rc|alpha|a|patch|pl|p)((?:[.-]?\d+)*))?)?(?:\+\S+)?$",
        )
        .unwrap()
    });
    let caps = VERSION.captures(text.trim())?;
    let mut numbers = [0; 4];
    for (number, part) in numbers.iter_mut().zip(caps[1].split('.')) {
        *number = part.parse().ok()?;
    }
    let stability = caps.get(2).map(|m| m.as_str().to_ascii_lowercase());
    let stability = match stability.as_deref() {
        Some("alpha" | "a") => Stability::Alpha,
        Some("beta" | "b") => Stability::Beta,
        Some("rc") => Stability::Rc,
        Some("patch" | "pl" | "p") => Stability::Patch,
        _ => Stability::Stable,
    };
    let step = caps.get(3).map_or("", |m| m.as_str());
    let step = step.split(['.', '-']).filter(|part| !part.is_empty());
    let step = step.map(|part| part.parse().ok());
    Some(Version {
        numbers,
        stability,
        step: step.collect::<Option<_>>()?,
    })
}

/// The first version of the series after the one `numbers` starts, where a
/// series shares the first `parts` of them.
pub fn next(numbers: [u64; 4], parts: usize) -> [u64; 4] {
    let mut next = [0; 4];
    next[..parts].copy_from_slice(&numbers[..parts]);
    next[parts - 1] = next[parts - 1].saturating_add(1);
    next
}

/// How many numbers `^` keeps of a version written with `written` of them.
pub fn caret_parts(numbers: [u64; 4], written: usize) -> usize {
    match numbers {
        [0, 0, ..] if written > 2 => 3,
        [0, ..] if written > 1 => 2,
        _ => 1,
    }
}

/// Whether Composer's `^` keeps a project on `old` from getting `new`.
pub fn breaking(old: &Version, new: &Version) -> bool {
    new.numbers >= next(old.numbers, caret_parts(old.numbers, 4))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        version(text).unwrap_or_else(|| panic!("{text}"))
    }

    #[test]
    fn versions_order_as_composer_has_them() {
        let ordered = [
            "0.9",
            "1.0.0-alpha1",
            "1.0.0-beta.2",
            "1.0.0-beta.10",
            "1.0.0RC1",
            "v1.0",
            "1.0.0-patch1",
            "1.0.0.1",
            "1.10",
            "20240101",
        ];
        for pair in ordered.windows(2) {
            assert!(v(pair[0]) < v(pair[1]), "{pair:?}");
        }
        assert_eq!(v("1.0"), v("v1.0.0.0"));
        for branch in ["dev-main", "1.x-dev", "1.0.0-dev", ""] {
            assert_eq!(version(branch), None, "{branch}");
        }
    }

    #[test]
    fn breaking_is_what_a_caret_keeps_out() {
        for (old, new, expected) in [
            ("1.2.0", "1.9.0", false),
            ("1.2.0", "2.0.0", true),
            ("0.2.1", "0.2.9", false),
            ("0.2.1", "0.3.0", true),
            ("0.0.1", "0.0.2", true),
        ] {
            assert_eq!(breaking(&v(old), &v(new)), expected, "{old} {new}");
        }
    }
}
