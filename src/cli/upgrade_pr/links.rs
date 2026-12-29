//! Where to read about a version: the page of its registry or release. The
//! addresses are written from the name and version alone, without asking the
//! registry, and only for ones that cannot change where the address leads.

/// The registry's page for `version` of `name`, where `source` names one.
pub(in crate::cli) fn page(source: Source, name: &str, version: &str) -> Option<String> {
    let name_ok = is_plain(name, "@/~") && !name.starts_with('/') && !name.contains("//");
    if !name_ok || !is_plain(version, "+!") {
        return None;
    }
    Some(match source {
        Source::CratesIo => format!("https://crates.io/crates/{name}/{version}"),
        Source::Npm => format!("https://www.npmjs.com/package/{name}/v/{version}"),
        Source::PyPi => format!("https://pypi.org/project/{name}/{version}/"),
        Source::RubyGems => format!("https://rubygems.org/gems/{name}/versions/{version}"),
        Source::Packagist => format!("https://packagist.org/packages/{name}#{version}"),
        Source::Go => format!("https://pkg.go.dev/{name}@{version}"),
        // The owner and the repository; an action can be in a directory of it.
        Source::GitHub => {
            let mut parts = name.split('/');
            let (owner, repo) = (parts.next()?, parts.next()?);
            format!("https://github.com/{owner}/{repo}/releases/tag/{version}")
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::cli) enum Source {
    CratesIo,
    Npm,
    PyPi,
    RubyGems,
    Packagist,
    Go,
    GitHub,
}

/// Whether `text` has only letters, digits, `.`, `_`, `-` and `extra`, and no
/// `..` to climb a path with.
fn is_plain(text: &str, extra: &str) -> bool {
    !text.is_empty()
        && !text.contains("..")
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') || extra.contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_name_the_package_and_version() {
        for (source, name, version, expected) in [
            (
                Source::CratesIo,
                "toml",
                "1.1.2+spec-1.1.0",
                "https://crates.io/crates/toml/1.1.2+spec-1.1.0",
            ),
            (
                Source::Npm,
                "@types/node",
                "24.1.0",
                "https://www.npmjs.com/package/@types/node/v/24.1.0",
            ),
            (
                Source::PyPi,
                "ruff",
                "0.14.0",
                "https://pypi.org/project/ruff/0.14.0/",
            ),
            (
                Source::RubyGems,
                "rack",
                "3.2.0",
                "https://rubygems.org/gems/rack/versions/3.2.0",
            ),
            (
                Source::Packagist,
                "monolog/monolog",
                "3.9.0",
                "https://packagist.org/packages/monolog/monolog#3.9.0",
            ),
            (
                Source::Go,
                "golang.org/x/net",
                "v0.40.0",
                "https://pkg.go.dev/golang.org/x/net@v0.40.0",
            ),
            (
                Source::GitHub,
                "actions/cache/save",
                "v5.0.1",
                "https://github.com/actions/cache/releases/tag/v5.0.1",
            ),
        ] {
            assert_eq!(page(source, name, version).as_deref(), Some(expected));
        }
    }

    #[test]
    fn no_page_for_what_could_lead_elsewhere() {
        for (name, version) in [
            ("a/../b", "1"),
            ("a", "1)](https://example.com"),
            ("a?b", "1"),
            ("a", "1 2"),
            ("", "1"),
            ("//example.com", "1"),
        ] {
            assert_eq!(
                page(Source::CratesIo, name, version),
                None,
                "{name} {version}"
            );
        }
        assert_eq!(page(Source::GitHub, "owner", "v1"), None);
    }
}
