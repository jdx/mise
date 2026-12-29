//! Native package names are independent of tool names and backend URLs.
use jdx_err::{Result, bail, ensure};

/// Parse `[provider:]name[@version]` without interpreting a provider's version syntax.
/// A numeric suffix in `brew:openssl@3` belongs to the formula name. Use
/// `brew:openssl@3@>=3.1` to constrain it or `brew:openssl@@3` for version 3 of openssl.
pub fn parse_spec(raw: &str) -> Result<(String, String)> {
    let (key, version) = match raw.rsplit_once('@') {
        None => (raw, "*"),
        Some((key, version)) if key.starts_with("brew:") => {
            if let Some(key) = key.strip_suffix('@') {
                (key, version)
            } else if !key.contains('@') && formula_suffix(version) {
                (raw, "*")
            } else {
                (key, version)
            }
        }
        Some(pair) => pair,
    };
    validate_name(key)?;
    ensure!(
        !version.trim().is_empty()
            && !version.chars().any(char::is_control)
            && !version.contains(['/', '\\', ':', '@']),
        "invalid package version for {key}"
    );
    Ok((key.to_owned(), version.to_owned()))
}

fn formula_suffix(suffix: &str) -> bool {
    suffix
        .split('.')
        .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

/// Check a declaration key separately from its opaque version requirement.
pub(super) fn validate_name(key: &str) -> Result<()> {
    let name = match key.split_once(':') {
        None => key,
        Some(("conda" | "nix", name)) => name,
        Some(("brew", name)) => match name.split_once('@') {
            Some((name, suffix)) if formula_suffix(suffix) => name,
            _ => name,
        },
        Some(_) => bail!("invalid package provider, expected conda, brew or nix"),
    };
    ensure!(
        name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            && !name.contains("..")
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b)),
        "invalid package name, expected [provider:]name"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_requests_keep_provider_specific_versions() {
        for (spec, key, version) in [
            ("sqlite", "sqlite", "*"),
            ("conda:openssl@>=3,<4", "conda:openssl", ">=3,<4"),
            ("nix:libxml2@stable", "nix:libxml2", "stable"),
            ("brew:python@3.13", "brew:python@3.13", "*"),
            ("brew:openssl@3@>=3.1", "brew:openssl@3", ">=3.1"),
            ("brew:openssl@@3", "brew:openssl", "3"),
        ] {
            assert_eq!(parse_spec(spec).unwrap(), (key.into(), version.into()));
        }
    }

    #[test]
    fn rejects_unsafe_or_incomplete_package_requests() {
        for spec in [
            "",
            "@3",
            "sqlite@",
            "sqlite@ ",
            "conda:",
            ":foo",
            "-f",
            "a..b",
            "a/b",
            "a\\b",
            "other:sqlite",
            "conda:forge::sqlite",
            "conda:https://example.org/x",
            "conda:../foo",
            "foo@1@2",
            "brew:foo@3@4@5",
            "foo@../bar",
            "foo@one\ntwo",
            "foo@https://example.org",
        ] {
            assert!(parse_spec(spec).is_err(), "{spec:?}");
        }
    }
}
