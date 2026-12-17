use super::super::install;
use super::cache::Cache;
use crate::config::{Settings, SettingsExt};
use eyre::Result;
use mise_pkg_nix_build::{FetchedSources, LocalFlake};
use std::io::{self, Read};

pub(super) fn fetch(project: &LocalFlake, cache: &Cache) -> Result<FetchedSources> {
    Ok(project.fetch_cached(cache, transport())?)
}

pub(super) fn transport() -> impl FnMut(&str) -> io::Result<Box<dyn Read>> {
    // Don't initialize an HTTP client on an offline or input-free path.
    let mut client = None;
    move |url| {
        if Settings::get().offline() {
            return Err(io::Error::other(
                "missing locked flake input in offline mode",
            ));
        }
        let key = github_archive(url)?;
        let http = match client.as_ref() {
            Some(http) => http,
            None => client.insert(install::client().map_err(io::Error::other)?),
        };
        install::download(http, "https://codeload.github.com", &key)
    }
}

// Avoid following redirects and never pass a lock-supplied host, query,
// credentials, ref name or encoded path to the HTTP transport.
fn github_archive(url: &str) -> io::Result<String> {
    let invalid = || io::Error::other("expected a pinned public GitHub flake input");
    let path = url
        .strip_prefix("https://github.com/")
        .ok_or_else(invalid)?;
    let mut fields = path.split('/');
    let (Some(owner), Some(repo), Some("archive"), Some(file), None) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return Err(invalid());
    };
    let revision = file.strip_suffix(".tar.gz").ok_or_else(invalid)?;
    if [owner, repo].iter().any(|name| {
        matches!(*name, "" | "." | "..")
            || name.len() > 100
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    }) || revision.len() != 40
        || !revision.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(invalid());
    }
    Ok(format!("{owner}/{repo}/tar.gz/{revision}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pinned_public_github_inputs_use_the_transport() {
        let rev = "42f17a57f4f6e33b3de3dca0a2a5ea5233169d02";
        let url = format!("https://github.com/NixOS/nixpkgs/archive/{rev}.tar.gz");
        assert_eq!(
            github_archive(&url).unwrap(),
            format!("NixOS/nixpkgs/tar.gz/{rev}")
        );
        for bad in [
            url.replace("github.com", "github.com.evil.invalid"),
            url.replace("github.com", "github.com@127.0.0.1"),
            url.replace("NixOS", ".."),
            url.replace("NixOS", "%2E%2E"),
            url.replace("nixpkgs", "nested/repo"),
            url.replace("nixpkgs", "repo?key=something"),
            url.replace(rev, "main"),
            format!("{url}#fragment"),
        ] {
            assert!(github_archive(&bad).is_err(), "{bad}");
        }
    }
}
