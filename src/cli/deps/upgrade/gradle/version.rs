//! Versions as Gradle orders them, which is not how Maven does.
//! <https://docs.gradle.org/current/userguide/dependency_versions.html#sec:version-ordering>
use std::cmp::Ordering;

use itertools::{EitherOrBoth, Itertools};

/// Words with a place of their own, in order. `dev` comes before all other words.
const LATE: [&str; 6] = ["rc", "snapshot", "final", "ga", "release", "sp"];

fn is_number(part: &str) -> bool {
    part.bytes().all(|b| b.is_ascii_digit())
}

/// The numbers and words of a version. A change between the two parts them, as
/// `.`, `-`, `_` and `+` do.
fn parts(version: &str) -> Vec<&str> {
    let parts = version.split(['.', '-', '_', '+']).flat_map(|part| {
        let mut runs = vec![];
        let mut start = 0;
        for (at, _) in part.char_indices().skip(1) {
            let digit = |at: usize| part.as_bytes()[at].is_ascii_digit();
            if digit(at) != digit(start) {
                runs.push(&part[start..at]);
                start = at;
            }
        }
        runs.push(&part[start..]);
        runs
    });
    parts.collect()
}

fn compare_parts(a: &str, b: &str) -> Ordering {
    match (is_number(a), is_number(b)) {
        (true, true) => {
            let [a, b] = [a, b].map(|n| n.trim_start_matches('0'));
            a.len().cmp(&b.len()).then_with(|| a.cmp(b))
        }
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            let rank = |word: &str| {
                let lower = word.to_ascii_lowercase();
                match LATE.iter().position(|late| *late == lower) {
                    Some(rank) => rank + 2,
                    None if lower == "dev" => 0,
                    None => 1,
                }
            };
            let (first, second) = (rank(a), rank(b));
            first.cmp(&second).then_with(|| match first {
                1 => a.cmp(b),
                _ => Ordering::Equal,
            })
        }
    }
}

pub(super) fn order(a: &str, b: &str) -> Ordering {
    let pairs = parts(a).into_iter().zip_longest(parts(b));
    let mut orders = pairs.map(|pair| match pair {
        EitherOrBoth::Both(a, b) => compare_parts(a, b),
        // 1.0.1 is newer than 1.0, and 1.0-alpha is older.
        EitherOrBoth::Left(a) if is_number(a) => Ordering::Greater,
        EitherOrBoth::Left(_) => Ordering::Less,
        EitherOrBoth::Right(b) if is_number(b) => Ordering::Less,
        EitherOrBoth::Right(_) => Ordering::Greater,
    });
    orders
        .find(|order| order.is_ne())
        .unwrap_or(Ordering::Equal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_order_as_gradle_has_them() {
        // From Gradle's documentation of the order.
        for ordered in [
            &[
                "1.0-dev",
                "1.0-ALPHA",
                "1.0-alpha",
                "1.0-rc",
                "1.0-snapshot",
                "1.0-final",
            ][..],
            &["1.0-final", "1.0-ga", "1.0-release", "1.0-sp", "1.0"],
            &["1.0-alpha", "1.0", "1.0.0", "1.1.a", "1.1", "1.2", "1.10"],
            &["1.0-rc-1", "1.0-rc-2", "1.0-rc-10", "1.0"],
        ] {
            for pair in ordered.windows(2) {
                assert_eq!(order(pair[0], pair[1]), Ordering::Less, "{pair:?}");
                assert_eq!(order(pair[1], pair[0]), Ordering::Greater, "{pair:?}");
            }
        }
        for (a, b) in [
            ("1.0-RC1", "1.0-rc-1"),
            ("1.0a1", "1.0.a.1"),
            ("1.01", "1.1"),
        ] {
            assert_eq!(order(a, b), Ordering::Equal, "{a} {b}");
        }
    }
}
