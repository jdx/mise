//! Versions as Maven orders them, and what makes one an update of another.
//! <https://maven.apache.org/pom.html#version-order-specification>
use std::cmp::Ordering;

use itertools::Itertools;

/// What a version is made of. A hyphen, and a change between digits and
/// letters, start a list in the list before.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
    /// Without zeros in front: any length can be compared.
    Number(String),
    Word(String),
    List(Vec<Item>),
}

const RELEASE: &str = "";
/// In their order. Other words come after all of these.
const QUALIFIERS: [&str; 7] = [
    "alpha",
    "beta",
    "milestone",
    "rc",
    "snapshot",
    RELEASE,
    "sp",
];

fn number(text: &str) -> Item {
    Item::Number(text.trim_start_matches('0').to_string())
}

fn word(text: &str, before_digit: bool) -> Item {
    let word = match text {
        "a" if before_digit => "alpha",
        "b" if before_digit => "beta",
        "m" if before_digit => "milestone",
        "ga" | "final" | "release" => RELEASE,
        "cr" => "rc",
        other => other,
    };
    Item::Word(word.to_string())
}

fn rank(word: &str) -> (usize, &str) {
    match QUALIFIERS.iter().position(|known| *known == word) {
        Some(rank) => (rank, ""),
        None => (QUALIFIERS.len(), word),
    }
}

impl Item {
    fn is_null(&self) -> bool {
        match self {
            Self::Number(number) => number.is_empty(),
            Self::Word(word) => word == RELEASE,
            Self::List(items) => items.is_empty(),
        }
    }

    /// Against a version that ends here.
    fn cmp_end(&self) -> Ordering {
        match self {
            Self::Number(number) if number.is_empty() => Ordering::Equal,
            Self::Number(_) => Ordering::Greater,
            Self::Word(word) => rank(word).cmp(&rank(RELEASE)),
            Self::List(items) => {
                let mut orders = items.iter().map(Self::cmp_end);
                orders
                    .find(|order| order.is_ne())
                    .unwrap_or(Ordering::Equal)
            }
        }
    }

    fn compare(&self, other: &Self) -> Ordering {
        // The kind decides between two that differ in it.
        let kind = |item: &Self| match item {
            Self::Word(_) => 0,
            Self::List(_) => 1,
            Self::Number(_) => 2,
        };
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
            (Self::Word(a), Self::Word(b)) => rank(a).cmp(&rank(b)),
            (Self::List(a), Self::List(b)) => compare(a, b),
            _ => kind(self).cmp(&kind(other)),
        }
    }
}

fn compare(a: &[Item], b: &[Item]) -> Ordering {
    let mut orders = a.iter().zip_longest(b).map(|pair| match pair {
        itertools::EitherOrBoth::Both(a, b) => a.compare(b),
        itertools::EitherOrBoth::Left(a) => a.cmp_end(),
        itertools::EitherOrBoth::Right(b) => b.cmp_end().reverse(),
    });
    orders
        .find(|order| order.is_ne())
        .unwrap_or(Ordering::Equal)
}

/// Drops the zeros and releases that mean nothing: at the end, and before a list.
fn normalized(mut items: Vec<Item>) -> Vec<Item> {
    for at in (0..items.len()).rev() {
        if items[at].is_null() {
            items.remove(at);
        } else if !matches!(items[at], Item::List(_)) {
            break;
        }
    }
    items
}

fn parse(text: &str) -> Vec<Item> {
    let text = text.to_ascii_lowercase();
    let mut stack: Vec<Vec<Item>> = vec![vec![]];
    let add = |stack: &mut Vec<Vec<Item>>, item| {
        if let Some(list) = stack.last_mut() {
            list.push(item);
        }
    };
    let deeper = |stack: &mut Vec<Vec<Item>>| {
        if stack.last().is_some_and(|list| !list.is_empty()) {
            stack.push(vec![]);
        }
    };
    let mut token = String::new();
    let mut digits = false;
    let item = |token: &str, digits: bool| match digits || token.is_empty() {
        true => number(token),
        false => word(token, false),
    };
    for char in text.chars() {
        match char {
            '.' | '-' => {
                add(&mut stack, item(&token, digits));
                token.clear();
                if char == '-' {
                    deeper(&mut stack);
                }
                continue;
            }
            _ if char.is_ascii_digit() == digits || token.is_empty() => {}
            _ => {
                // A word after a dot counts as one after a hyphen.
                if !digits {
                    deeper(&mut stack);
                }
                let item = match digits {
                    true => number(&token),
                    false => word(&token, true),
                };
                add(&mut stack, item);
                token.clear();
                deeper(&mut stack);
            }
        }
        digits = char.is_ascii_digit();
        token.push(char);
    }
    if !token.is_empty() {
        if !digits {
            deeper(&mut stack);
        }
        add(&mut stack, item(&token, digits));
    }
    let mut inner: Option<Vec<Item>> = None;
    while let Some(mut list) = stack.pop() {
        list.extend(inner.take().map(Item::List));
        inner = Some(normalized(list));
    }
    inner.unwrap_or_default()
}

pub(in super::super) fn order(a: &str, b: &str) -> Ordering {
    compare(&parse(a), &parse(b))
}

/// The numbers a version starts with.
fn numbers(text: &str) -> Vec<u64> {
    let text = text.strip_prefix(['v', 'V']).unwrap_or(text);
    let mut numbers = vec![];
    for part in text.split('.') {
        let digits = part.split(|c: char| !c.is_ascii_digit()).next();
        let Some(number) = digits.and_then(|digits| digits.parse().ok()) else {
            break;
        };
        numbers.push(number);
        if !part.bytes().all(|b| b.is_ascii_digit()) {
            break;
        }
    }
    numbers
}

/// Words that lead to a release.
const EARLY: [&str; 13] = [
    "alpha",
    "beta",
    "milestone",
    "m",
    "rc",
    "cr",
    "snapshot",
    "pre",
    "preview",
    "ea",
    "dev",
    "eap",
    "nightly",
];

/// The parts of a version that are words, with whether each is for one that is
/// not released yet.
fn words(text: &str) -> impl Iterator<Item = (bool, String)> {
    let parts = text.split(['.', '-', '_', '+']);
    let parts = parts.map(str::to_ascii_lowercase);
    // 1.0b2 has its word after the number.
    let parts = parts.map(|part| {
        let word = part.trim_start_matches(|c: char| c.is_ascii_digit());
        word.to_string()
    });
    parts.filter(|part| !part.is_empty()).map(|part| {
        let word = part.trim_end_matches(|c: char| c.is_ascii_digit());
        let short = part.len() > word.len() && matches!(word, "a" | "b");
        (EARLY.contains(&word) || short, part)
    })
}

fn is_early(text: &str) -> bool {
    words(text).any(|(early, _)| early)
}

/// What a release is for, such as `jre` or `android`: another of these is
/// another package that shares the name.
fn flavor(text: &str) -> Vec<String> {
    let words = words(text).filter(|(early, word)| {
        let bare = word.trim_end_matches(|c: char| c.is_ascii_digit());
        // The clients of Google's APIs have the date of the API.
        !early && !matches!(bare, "final" | "ga" | "release" | "sp" | "rev")
    });
    words.map(|(_, word)| word).sorted().collect()
}

/// Whether `to` is an update of `from`.
pub(in super::super) fn follows(from: &str, to: &str) -> bool {
    order(to, from).is_gt() && suits(from, to)
}

/// Whether `to` can replace `from` if it is newer: it is of the same flavor, and a
/// release unless `from` is not one either.
pub(in super::super) fn suits(from: &str, to: &str) -> bool {
    let (old, new) = (numbers(from), numbers(to));
    // Some projects had the date for a version once, which is above any other.
    let dated = |numbers: &[u64]| numbers.first().is_some_and(|n| *n >= 10_000_000);
    !new.is_empty()
        && (!dated(&new) || dated(&old))
        && flavor(from) == flavor(to)
        && (!is_early(to) || is_early(from) && old == new)
}

/// Whether going from `from` to `to` can break what uses the package.
pub(in super::super) fn breaking(from: &str, to: &str) -> bool {
    let part = |numbers: &[u64], at: usize| numbers.get(at).copied().unwrap_or(0);
    let (old, new) = (numbers(from), numbers(to));
    part(&old, 0) != part(&new, 0) || part(&old, 0) == 0 && part(&old, 1) != part(&new, 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_order_as_maven_has_them() {
        // From the tests and the specification of Maven.
        for ordered in [
            &[
                "1-alpha2snapshot",
                "1-alpha2",
                "1-alpha-123",
                "1-beta-2",
                "1-beta123",
                "1-m2",
                "1-m11",
                "1-rc",
                "1-cr2",
                "1-rc123",
                "1-SNAPSHOT",
                "1",
                "1-sp",
                "1-sp2",
                "1-sp123",
                "1-abc",
                "1-def",
                "1-pom-1",
                "1-1-snapshot",
                "1-1",
                "1-2",
                "1-123",
            ][..],
            &[
                "2.0", "2.0.a", "2-1", "2.0.2", "2.0.123", "2.1.0", "2.1-a", "2.1b", "2.1-c",
                "2.1-1", "2.1.0.1", "2.2", "2.123", "11.a2", "11.a11", "11.b2", "11.b11", "11.m2",
                "11.m11", "11", "11.a", "11b", "11c", "11m",
            ],
            &["1.9", "1.10", "20030203"],
        ] {
            for pair in ordered.windows(2) {
                assert_eq!(order(pair[0], pair[1]), Ordering::Less, "{pair:?}");
                assert_eq!(order(pair[1], pair[0]), Ordering::Greater, "{pair:?}");
            }
        }
        for (a, b) in [
            ("1", "1.0.0"),
            ("1-ga", "1.0"),
            ("1.0.Final", "1"),
            ("1x", "1.0.0-x"),
            ("1.0x", "1-x"),
            ("1cr", "1rc"),
            ("1a1", "1-alpha-1"),
            ("1.0.0-RC1", "1-rc1"),
            ("0.0-1", "0-1"),
        ] {
            assert_eq!(order(a, b), Ordering::Equal, "{a} {b}");
        }
    }

    #[test]
    fn an_update_keeps_the_flavor() {
        for (from, to) in [
            ("32.0-jre", "33.0-jre"),
            ("5.0.0.Final", "5.1.0.Final"),
            ("2.0-rc1", "2.0-rc2"),
            ("2.0-rc1", "2.0"),
            ("2.0-rc1", "2.1"),
            ("1.0.RELEASE", "1.1"),
            ("12.8.0.jre11", "12.8.1.jre11"),
            ("v3-rev20230101-2.0.0", "v3-rev20240101-2.0.0"),
            ("20030203", "20040203"),
            ("1.0", "1.0.1-SP2"),
        ] {
            assert!(follows(from, to), "{from} {to}");
        }
        for (from, to) in [
            ("32.0-jre", "33.0-android"),
            ("12.8.0.jre8", "12.8.1.jre11"),
            ("1.0", "1.1-beta-1"),
            ("1.0", "1.1b2"),
            ("1.0-rc1", "1.1-rc1"),
            ("1.0", "1.1-20240101.abcdef"),
            ("2.11.0", "20030203.000550"),
            ("1.0", "1.0.0"),
            ("1.0", "1.0-SNAPSHOT"),
            ("1.0", "latest"),
        ] {
            assert!(!follows(from, to), "{from} {to}");
        }
    }

    #[test]
    fn another_first_number_can_break() {
        assert!(breaking("1.9", "2.0"));
        assert!(breaking("0.1.0", "0.2.0"));
        assert!(!breaking("1.9", "1.10-jre"));
        assert!(!breaking("0.1.0", "0.1.5"));
        assert!(breaking("2-rc1", "3"));
    }
}
