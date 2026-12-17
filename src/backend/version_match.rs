//! Matching version requests against version lists, and pre-release filtering.

use super::version_info::VersionInfo;
use crate::plugins::{VERSION_REGEX, is_python_prerelease};

pub(super) fn find_match_in_list(list: &[String], query: &str) -> Option<String> {
    match list.contains(&query.to_string()) {
        true => Some(query.to_string()),
        false => list.last().map(|s| s.to_string()),
    }
}

pub(crate) fn filter_cached_prereleases(
    versions: Vec<VersionInfo>,
    want_prereleases: bool,
) -> Vec<VersionInfo> {
    if want_prereleases {
        versions
    } else {
        versions
            .into_iter()
            .filter(|v| v.prerelease != Some(true))
            .collect()
    }
}

pub(crate) fn mark_prerelease(mut version: VersionInfo) -> VersionInfo {
    // Only fill in unknowns: an authoritative Some(false) from the source
    // (e.g. a GitHub release explicitly published as a full release) must not
    // be overridden by pattern detection.
    if version.prerelease.is_none() && VERSION_REGEX.is_match(&version.version) {
        version.prerelease = Some(true);
    }
    version
}

pub(super) fn tool_option_bool(value: &toml::Value) -> bool {
    crate::backend::options::bool_value_or_default("prerelease", value, false)
}

/// Fuzzy-match `versions` against `query` with Python pre-release detection
/// ([`is_python_prerelease`]) in place of the shared filter. Used by
/// Python-flavored backends (`pipx`, the `python` core plugin) so
/// `3.15.0a8`-style versions are dropped from `latest` resolution and
/// partial-prefix queries when the user hasn't opted in to prereleases, while
/// a local label such as `1.1+gpu.dev0` does not make a release a prerelease.
pub(crate) fn fuzzy_match_versions_pep440(
    versions: Vec<String>,
    query: &str,
    filter_prereleases: bool,
) -> Vec<String> {
    fuzzy_match_versions_by(versions, query, |v| {
        filter_prereleases && is_python_prerelease(v)
    })
}

/// Fuzzy-match `versions` against `query`. When `filter_prereleases` is true,
/// drop strings matching [`VERSION_REGEX`] (e.g. `1.0.0-rc1`, `1.0.0-dev`) —
/// the historical behavior. Backends opting into pre-releases call this with
/// `false` to keep those tags in the match set.
pub(crate) fn fuzzy_match_versions(
    versions: Vec<String>,
    query: &str,
    filter_prereleases: bool,
) -> Vec<String> {
    fuzzy_match_versions_by(versions, query, |v| {
        filter_prereleases && VERSION_REGEX.is_match(v)
    })
}

/// Fuzzy-match `versions` against `query`, dropping versions for which
/// `is_filtered_prerelease` returns true unless they equal `query` exactly, so
/// an explicit prerelease request (`python@3.14.0a1`) still resolves.
fn fuzzy_match_versions_by(
    versions: Vec<String>,
    query: &str,
    is_filtered_prerelease: impl Fn(&str) -> bool,
) -> Vec<String> {
    versions
        .into_iter()
        .filter(|v| {
            if query == v {
                return true;
            }
            if is_filtered_prerelease(v) {
                return false;
            }
            fuzzy_version_matches(query, v)
        })
        .collect()
}

/// Whether `version` belongs to the fuzzy `query`. Resolution runs this for
/// every tool, so these rules are written as string comparisons; they match the
/// regexes they replaced, which cost more to compile than resolving the tool:
///
/// - `latest` matches a version starting with a digit, after an optional `v`.
/// - A query ending in `-` (a vendor prefix like `temurin-`) matches any version
///   it prefixes.
/// - Otherwise the version must equal the query or continue it with a
///   separator and at least one more character. For numeric queries like `1.2`
///   the separators are `+`, `-` and `.`, so `1.2` matches `1.2.3` and
///   `1.2+build` but not `1.20`. For names they are `-` and `.`, so
///   `truffleruby` does not select `truffleruby+graalvm`.
///
/// A query starting with a digit also matches a `v`-prefixed version, and a
/// query starting with `v` or `V` also matches the version without it. None of
/// the text matched after the query may contain a newline.
pub(crate) fn fuzzy_version_matches(query: &str, version: &str) -> bool {
    let starts_with_digit = |s: &str| s.starts_with(|c: char| c.is_ascii_digit());
    if query == "latest" {
        let version = version.strip_prefix('v').unwrap_or(version);
        return starts_with_digit(version) && !version.contains('\n');
    }
    let without_v = query.strip_prefix(['v', 'V']);
    let separators: &[char] = if starts_with_digit(without_v.unwrap_or(query)) {
        &['+', '-', '.']
    } else {
        &['-', '.']
    };
    let continues = |literal: &str, version: &str| {
        let Some(rest) = version.strip_prefix(literal) else {
            return false;
        };
        if query.ends_with('-') {
            return !rest.contains('\n');
        }
        rest.is_empty()
            || rest
                .strip_prefix(separators)
                .is_some_and(|tail| !tail.is_empty() && !tail.contains('\n'))
    };
    if continues(query, version) {
        return true;
    }
    if starts_with_digit(query)
        && let Some(version) = version.strip_prefix('v')
        && continues(query, version)
    {
        return true;
    }
    without_v.is_some_and(|without_v| continues(without_v, version))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::version_info::VersionInfo;

    use regex::Regex;

    /// The regex-based matcher [`fuzzy_version_matches`] replaced, kept to show
    /// the two agree. Returns a matcher for `query` so each regex compiles once.
    fn fuzzy_version_matcher_by_regex(query: &str) -> impl Fn(&str) -> bool {
        let escaped_query = regex::escape(query);
        let query_pattern = if query == "latest" {
            "v?[0-9].*".to_string()
        } else if query.starts_with(|c: char| c.is_ascii_digit()) {
            format!("v?{escaped_query}")
        } else {
            escaped_query
        };
        let numeric_query = query
            .strip_prefix(['v', 'V'])
            .unwrap_or(query)
            .starts_with(|c: char| c.is_ascii_digit());
        let sep = if query == "latest" || numeric_query {
            "[+\\-.]"
        } else {
            "[\\-.]"
        };
        let query_regex = if query != "latest" && query.ends_with('-') {
            Regex::new(&format!("^{query_pattern}.*$")).unwrap()
        } else {
            Regex::new(&format!("^{query_pattern}({sep}.+)?$")).unwrap()
        };
        let without_v_regex = (query.starts_with('v') || query.starts_with('V')).then(|| {
            let without_v = regex::escape(&query[1..]);
            if query.ends_with('-') {
                Regex::new(&format!("^{without_v}.*$")).unwrap()
            } else {
                Regex::new(&format!("^{without_v}({sep}.+)?$")).unwrap()
            }
        });
        move |version| {
            query_regex.is_match(version)
                || without_v_regex
                    .as_ref()
                    .is_some_and(|re| re.is_match(version))
        }
    }

    #[test]
    fn test_fuzzy_version_matches_agrees_with_the_regexes_it_replaced() {
        let queries = [
            "latest",
            "1",
            "1.2",
            "1.2.3",
            "10",
            "v1",
            "v1.2",
            "V1.2",
            "vv1",
            "v",
            "V",
            "",
            "temurin",
            "temurin-",
            "temurin-21",
            "v-",
            "1-",
            "lts",
            "lts-iron",
            "truffleruby",
            "truffleruby+graalvm",
            "ref:main",
            "3.14.0a1",
            "1.2.",
            "1.2+",
            "a.b",
            "é",
            "1\n",
        ];
        let versions = [
            "",
            "1",
            "1.2",
            "1.2.3",
            "1.20",
            "1.2-rc1",
            "1.2+build",
            "1.2.",
            "1.2-",
            "1.2+",
            "1.2.\n",
            "1.2.x\ny",
            "v1.2",
            "v1.2.3",
            "V1.2",
            "vv1.2",
            "10",
            "10.0",
            "v10.1",
            "1\n",
            "1\nx",
            "temurin-21.0.1",
            "temurin",
            "temurin21",
            "temurin.1",
            "temurin+x",
            "lts",
            "lts-iron",
            "truffleruby-34.0.1",
            "truffleruby+graalvm-34.0.1",
            "latest",
            "x1.2",
            "v",
            "-",
            "1-rc",
            "1-",
            "v-1",
            "é-1",
            "3.14.0a1",
            "a.b.c",
            "v1\n",
            "1.2+b.4",
        ];
        for query in queries {
            let by_regex = fuzzy_version_matcher_by_regex(query);
            for version in versions {
                assert_eq!(
                    fuzzy_version_matches(query, version),
                    by_regex(version),
                    "query {query:?} version {version:?}"
                );
            }
        }
    }

    #[test]
    fn test_fuzzy_match_versions_filters_prereleases_by_default() {
        let versions = vec![
            "1.0.0".to_string(),
            "1.1.0-rc1".to_string(),
            "1.1.0".to_string(),
            "1.2.0-dev.5".to_string(),
        ];
        let got = fuzzy_match_versions(versions, "latest", true);
        assert_eq!(got, vec!["1.0.0".to_string(), "1.1.0".to_string()]);
    }

    #[test]
    fn test_fuzzy_match_versions_includes_prereleases_when_opted_in() {
        let versions = vec![
            "1.0.0".to_string(),
            "1.1.0-rc1".to_string(),
            "1.1.0".to_string(),
            "1.2.0-dev.5".to_string(),
            "0.1.2-dev.86".to_string(),
        ];
        let got = fuzzy_match_versions(versions.clone(), "latest", false);
        assert_eq!(got, versions);
    }

    #[test]
    fn test_fuzzy_match_versions_partial_query_respects_prerelease_flag() {
        let versions = vec![
            "1.2.0".to_string(),
            "1.2.1-rc1".to_string(),
            "1.2.1".to_string(),
        ];
        assert_eq!(
            fuzzy_match_versions(versions.clone(), "1.2", true),
            vec!["1.2.0".to_string(), "1.2.1".to_string()]
        );
        assert_eq!(
            fuzzy_match_versions(versions.clone(), "1.2", false),
            versions
        );
    }

    #[test]
    fn test_fuzzy_match_versions_numeric_query_accepts_v_prefix() {
        let versions = ["v10.34.5", "v10.99.0", "v11.11.0"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            fuzzy_match_versions(versions, "10", true),
            ["v10.34.5".to_string(), "v10.99.0".to_string()]
        );
    }

    #[test]
    fn test_fuzzy_match_versions_flavour_query_does_not_cross_a_plus() {
        // "truffleruby" and "truffleruby+graalvm" are distinct flavours, so a
        // bare flavour name must not select the other one.
        let versions = ["truffleruby-34.0.1", "truffleruby+graalvm-34.0.1"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            fuzzy_match_versions(versions.clone(), "truffleruby", true),
            ["truffleruby-34.0.1".to_string()]
        );
        assert_eq!(
            fuzzy_match_versions(versions, "truffleruby+graalvm", true),
            ["truffleruby+graalvm-34.0.1".to_string()]
        );
    }

    #[test]
    fn test_fuzzy_match_versions_numeric_query_still_matches_build_metadata() {
        // `+` remains a separator for numeric queries, where it introduces
        // semver build metadata rather than a different flavour.
        let versions = ["1.9.1", "v1.9.1+hotfix.2", "1.9.10"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            fuzzy_match_versions(versions, "1.9.1", true),
            ["1.9.1".to_string(), "v1.9.1+hotfix.2".to_string()]
        );
    }

    #[test]
    fn test_fuzzy_match_versions_pep440_drops_alphas_but_honors_exact_match() {
        let versions = vec![
            "3.13.0".to_string(),
            "3.14.0a1".to_string(),
            "3.14.0".to_string(),
            "3.15.0a8".to_string(),
        ];
        // `latest` resolution skips PEP 440 prereleases.
        assert_eq!(
            fuzzy_match_versions_pep440(versions.clone(), "latest", true),
            vec!["3.13.0".to_string(), "3.14.0".to_string()]
        );
        // Explicit prerelease request still resolves — preserves the
        // exact-match bypass that `fuzzy_match_versions` already provides for
        // generic prereleases like `1.0.0-rc1`.
        assert_eq!(
            fuzzy_match_versions_pep440(versions.clone(), "3.14.0a1", true),
            vec!["3.14.0a1".to_string()]
        );
        // Opting in to prereleases keeps the full list.
        assert_eq!(
            fuzzy_match_versions_pep440(versions.clone(), "latest", false),
            versions
        );
    }

    #[test]
    fn test_fuzzy_match_versions_pep440_ignores_local_label() {
        let versions = vec![
            "1.0".to_string(),
            "1.1+gpu.dev0".to_string(),
            "1.2.dev0".to_string(),
            "1.2-rc1+gpu".to_string(),
        ];
        // `.dev` in a local label does not make `1.1+gpu.dev0` a prerelease,
        // but the channel tags still apply to the public version.
        assert_eq!(
            fuzzy_match_versions_pep440(versions.clone(), "latest", true),
            vec!["1.0".to_string(), "1.1+gpu.dev0".to_string()]
        );
        assert_eq!(
            fuzzy_match_versions_pep440(versions.clone(), "1.1", true),
            vec!["1.1+gpu.dev0".to_string()]
        );
        // Other backends keep the shared filter on the full string.
        assert_eq!(
            fuzzy_match_versions(versions, "latest", true),
            vec!["1.0".to_string()]
        );
    }

    #[test]
    fn test_filter_cached_prereleases_drops_flagged_entries_by_default() {
        // The cache stores the pre-release superset; `prerelease = false` (the
        // default) must filter out entries flagged by the upstream so the user
        // sees the same list whether or not pre-releases were ever fetched.
        let cached = vec![
            VersionInfo {
                version: "1.0.0".into(),
                ..Default::default()
            },
            VersionInfo {
                version: "1.1.0-rc1".into(),
                prerelease: Some(true),
                ..Default::default()
            },
            VersionInfo {
                version: "1.1.0".into(),
                ..Default::default()
            },
        ];

        // Default opt: pre-releases dropped.
        let stable = filter_cached_prereleases(cached.clone(), false);
        let stable_versions: Vec<_> = stable.iter().map(|v| v.version.as_str()).collect();
        assert_eq!(stable_versions, vec!["1.0.0", "1.1.0"]);

        // Opted in: same cache, full list returned without refetch.
        let all = filter_cached_prereleases(cached, true);
        let all_versions: Vec<_> = all.iter().map(|v| v.version.as_str()).collect();
        assert_eq!(all_versions, vec!["1.0.0", "1.1.0-rc1", "1.1.0"]);
    }

    #[test]
    fn test_filter_cached_prereleases_leaves_unflagged_backends_alone() {
        // The cache-layer filter only trusts the metadata bit. Regex-shaped
        // versions are stamped before they enter the cache.
        let cached = vec![
            VersionInfo {
                version: "1.0.0".into(),
                ..Default::default()
            },
            VersionInfo {
                version: "1.1.0-rc1".into(),
                ..Default::default()
            },
        ];
        let filtered = filter_cached_prereleases(cached.clone(), false);
        let versions: Vec<_> = filtered.iter().map(|v| v.version.as_str()).collect();
        assert_eq!(versions, vec!["1.0.0", "1.1.0-rc1"]);
    }

    #[test]
    fn test_mark_prerelease_flags_regex_matches() {
        let stable = mark_prerelease(VersionInfo {
            version: "1.0.0".into(),
            ..Default::default()
        });
        assert_eq!(stable.prerelease, None);

        let rc = mark_prerelease(VersionInfo {
            version: "1.1.0-rc1".into(),
            ..Default::default()
        });
        assert_eq!(rc.prerelease, Some(true));

        let php_rc = mark_prerelease(VersionInfo {
            version: "8.5.9RC1".into(),
            ..Default::default()
        });
        assert_eq!(php_rc.prerelease, Some(true));

        let php_unnumbered_rc = mark_prerelease(VersionInfo {
            version: "4.0.1RC".into(),
            ..Default::default()
        });
        assert_eq!(php_unnumbered_rc.prerelease, Some(true));

        let php_qualified_rc = mark_prerelease(VersionInfo {
            version: "8.3.1RC1-clean".into(),
            ..Default::default()
        });
        assert_eq!(php_qualified_rc.prerelease, Some(true));

        let already_flagged = mark_prerelease(VersionInfo {
            version: "2.0.0".into(),
            prerelease: Some(true),
            ..Default::default()
        });
        assert_eq!(already_flagged.prerelease, Some(true));

        // An authoritative "stable" from the source survives a regex match.
        let confirmed_stable = mark_prerelease(VersionInfo {
            version: "1.1.0-rc1".into(),
            prerelease: Some(false),
            ..Default::default()
        });
        assert_eq!(confirmed_stable.prerelease, Some(false));

        // Go pseudo-version (`-DATE-HASH`) must not false-positive on the
        // `[abc][0-9]+` alternative — that pattern lives in
        // PEP440_PRERELEASE_REGEX (pipx-only), not the general regex.
        let go_pseudo = mark_prerelease(VersionInfo {
            version: "2.0.0-20260404020628-f149714c1d54".into(),
            ..Default::default()
        });
        assert_eq!(
            go_pseudo.prerelease, None,
            "Go pseudo-version must not be flagged by the general regex"
        );

        // PEP 440 separator-less alpha is similarly not the general regex's
        // concern — pipx applies that rule itself.
        let py_alpha = mark_prerelease(VersionInfo {
            version: "3.12.0a1".into(),
            ..Default::default()
        });
        assert_eq!(py_alpha.prerelease, None);
    }
}
