//! Only command-line approvals can authorize traffic. A flake, receipt,
//! proxy environment variable or fixed-output URL cannot add a destination.
use super::{Settings, SettingsExt};
use eyre::{Result, ensure, eyre};
use futures_util::TryStreamExt;
use mise_pkg_nix_build::PublicGoProxy;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Cursor, Read};
use std::sync::Arc;
use tokio_util::io::{StreamReader, SyncIoBridge};

const MAX_MODULES: usize = 128;
const MAX_ZIP: u64 = 32 << 20;
const MAX_TOTAL: u64 = 128 << 20;

#[cfg(test)]
type Fixture = fn(&str) -> io::Result<Vec<u8>>;

pub(super) struct Approvals {
    #[cfg(test)]
    pub(super) fixture: Option<Fixture>,
    pub(super) policy: PublicGoProxy,
    urls: BTreeSet<String>,
    pub(super) versions: BTreeSet<String>,
}

impl Approvals {
    pub(super) fn new(args: &[String]) -> Result<Option<Self>> {
        if args.is_empty() {
            return Ok(None);
        }
        ensure!(
            args.len() <= MAX_MODULES,
            "too many public Go module approvals"
        );
        let versions = args
            .iter()
            .map(|arg| {
                arg.split_once('@')
                    .ok_or_else(|| eyre!("expected public Go module@version"))
            })
            .collect::<Result<Vec<_>>>()?;
        let policy = PublicGoProxy::new(versions.iter().copied())?;
        let urls = versions
            .into_iter()
            .map(|(path, version)| {
                // Generate the only permitted wire spelling from validated argv.
                let mut url = String::from("https://proxy.golang.org/");
                for ch in format!("{path}/@v/{version}.zip").chars() {
                    if ch.is_ascii_uppercase() {
                        url.push('!');
                    }
                    url.push(ch.to_ascii_lowercase());
                }
                url
            })
            .collect();
        Ok(Some(Self {
            #[cfg(test)]
            fixture: None,
            policy,
            urls,
            versions: args.iter().cloned().collect(),
        }))
    }

    // Only the library's unstructured Go fetcher can qualify. A structured
    // fetchurl may carry identical environment fields but controls its own URL.
    pub(super) fn approves(&self, drv: &serde_json::Value) -> bool {
        let (Some(module), Some(version)) = (
            drv["env"]["goPackagePath"].as_str(),
            drv["env"]["version"].as_str(),
        ) else {
            return false;
        };
        drv["structuredAttrs"].is_null()
            && drv["outputs"]["out"]["method"] == "nar"
            && drv["outputs"]["out"].get("hash").is_some()
            && self.versions.contains(&format!("{module}@{version}"))
    }

    pub(super) fn downloads(&self) -> Downloads {
        Downloads {
            #[cfg(test)]
            fixture: self.fixture,
            remaining: MAX_TOTAL,
            urls: self.urls.clone(),
            archives: BTreeMap::new(),
        }
    }
}

pub(super) struct Downloads {
    #[cfg(test)]
    fixture: Option<Fixture>,
    remaining: u64,
    urls: BTreeSet<String>,
    archives: BTreeMap<String, Arc<[u8]>>,
}

impl Downloads {
    pub(super) fn fetch(&mut self, url: &str) -> io::Result<Cursor<Arc<[u8]>>> {
        #[cfg(test)]
        if let Some(get) = self.fixture {
            return self.request(url, |url| get(url).map(Cursor::new));
        }
        if Settings::get().offline() {
            return Err(io::Error::other(
                "public Go module downloads disabled offline",
            ));
        }
        if !public_proxy_allowed(|key| std::env::var_os(key)) {
            return Err(io::Error::other(
                "refusing public Go downloads under custom Go privacy or proxy settings",
            ));
        }
        self.request(url, get)
    }

    fn request<R: Read>(
        &mut self,
        url: &str,
        get: impl FnOnce(&str) -> io::Result<R>,
    ) -> io::Result<Cursor<Arc<[u8]>>> {
        // Different recursive hashes can pin the same module ZIP. Only
        // completed, bounded requests enter this execution's cache. Each
        // consumer gets a new reader and verifies its own fixed output.
        if let Some(zip) = self.archives.get(url) {
            return Ok(Cursor::new(Arc::clone(zip)));
        }
        if self.remaining == 0 || !self.urls.remove(url) {
            return Err(io::Error::other(
                "unapproved or unavailable public Go module download",
            ));
        }
        let limit = self.remaining.min(MAX_ZIP);
        let mut zip = Vec::new();
        get(url)?.take(limit + 1).read_to_end(&mut zip)?;
        if zip.len() as u64 > limit {
            return Err(io::Error::other(
                "public Go module download exceeds size limit",
            ));
        }
        self.remaining -= zip.len() as u64;
        let zip: Arc<[u8]> = zip.into();
        self.archives.insert(url.to_owned(), Arc::clone(&zip));
        Ok(Cursor::new(zip))
    }
}

// No Go command, per-user Go environment file or project configuration
// participates in approving a module. Honor explicit environment opt-outs.
fn public_proxy_allowed(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    ["GOPRIVATE", "GONOPROXY"]
        .iter()
        .all(|key| get(key).is_none_or(|v| v.is_empty()))
        && get("GOPROXY").is_none_or(|v| {
            v.is_empty()
                || v == "https://proxy.golang.org"
                || v == "https://proxy.golang.org,direct"
        })
}

fn get(url: &str) -> io::Result<impl Read + use<>> {
    let client = mise_tls::build_client(|| {
        reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .no_zstd()
            .timeout(Settings::get().http_download_timeout())
    })
    .map_err(io::Error::other)?;
    let response = tokio::runtime::Handle::current()
        .block_on(client.get(url).header("Accept-Encoding", "identity").send())
        .map_err(|_| io::Error::other("public Go proxy request failed"))?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(io::Error::other(format!(
            "public Go proxy returned {}",
            response.status()
        )));
    }
    let stream = response.bytes_stream().map_err(io::Error::other);
    Ok(SyncIoBridge::new(StreamReader::new(stream)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_privacy_or_proxy_settings_block_requests() {
        assert!(public_proxy_allowed(|_| None));
        for (name, value) in [
            ("GOPRIVATE", "example.com/*"),
            ("GONOPROXY", "github.com/private"),
            ("GOPROXY", "off"),
            ("GOPROXY", "https://private.invalid"),
        ] {
            assert!(!public_proxy_allowed(
                |key| (key == name).then(|| value.into())
            ));
        }
    }

    #[test]
    fn exact_cli_approvals_only() -> Result<()> {
        assert!(Approvals::new(&[])?.is_none());
        for invalid in [
            "*",
            "github.com/Org/Repo@*",
            "private.invalid/../secret@v1.0.0",
            "example.org/x@v1.2.3?token",
        ] {
            assert!(Approvals::new(&[invalid.to_owned()]).is_err());
        }
        let policy = Approvals::new(&[
            "github.com/Org/Repo@v1.0.0".into(),
            "example.org/other@v0.2.1".into(),
        ])?
        .unwrap();
        let mut drv = serde_json::json!({
            "env": {"goPackagePath":"github.com/Org/Repo", "version":"v1.0.0"},
            "outputs":{"out":{"method":"nar","hash":"pin"}}
        });
        assert!(policy.approves(&drv));
        drv["structuredAttrs"] = serde_json::json!({"urls":["https://example.org"]});
        assert!(!policy.approves(&drv));
        let mut downloads = policy.downloads();
        let forbidden = |_: &str| -> io::Result<io::Empty> { panic!("unauthorized request") };
        let approved = "https://proxy.golang.org/github.com/!org/!repo/@v/v1.0.0.zip";
        for wrong in [
            "https://proxy.golang.org/git.private.example/team/secret/@v/v1.0.0.zip",
            "https://proxy.golang.org/github.com/!org/!repo/@v/v1.0.1.zip",
            "https://proxy.golang.org@evil.invalid/github.com/!org/!repo/@v/v1.0.0.zip",
            "https://proxy.golang.org/github.com/!org/!repo/@v/v1.0.0.zip?extra",
            "file:///etc/passwd",
        ] {
            assert!(downloads.request(wrong, forbidden).is_err());
        }
        let first = downloads.request(approved, |_| Ok(&b"ZIP"[..]))?;
        assert_eq!(first.into_inner().as_ref(), b"ZIP");
        assert!(
            downloads
                .request(&format!("{approved}?extra"), forbidden)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn reuses_only_complete_archives_within_one_execution() -> Result<()> {
        let policy =
            Approvals::new(&["example.org/a@v1.0.0".into(), "example.org/b@v1.0.0".into()])?
                .unwrap();
        let url = "https://proxy.golang.org/example.org/a/@v/v1.0.0.zip";
        let other = "https://proxy.golang.org/example.org/b/@v/v1.0.0.zip";
        let forbidden =
            |url: &str| -> io::Result<io::Empty> { panic!("unexpected request for {url}") };
        let mut downloads = policy.downloads();
        downloads.remaining = 5;
        let mut first = downloads.request(url, |_| Ok(&b"ZIP"[..]))?;
        let mut bytes = Vec::new();
        first.read_to_end(&mut bytes)?;
        assert_eq!(bytes, b"ZIP");
        let repeated = downloads.request(url, forbidden)?;
        assert_eq!(repeated.position(), 0);
        assert_eq!(repeated.into_inner().as_ref(), b"ZIP");
        assert_eq!(downloads.remaining, 2);
        assert!(downloads.request(other, |_| Ok(&b"BIG"[..])).is_err());
        assert!(downloads.request(other, forbidden).is_err());

        // Exhaustion stops new traffic but never blocks an existing reader.
        let mut next = policy.downloads();
        next.remaining = 3;
        let fresh = next.request(url, |_| Ok(&b"NEW"[..]))?;
        assert_eq!(fresh.into_inner().as_ref(), b"NEW");
        assert_eq!(next.remaining, 0);
        assert!(next.request(other, forbidden).is_err());
        let repeated = next.request(url, forbidden)?;
        assert_eq!(repeated.into_inner().as_ref(), b"NEW");
        Ok(())
    }
}
