//! Asks the registries of Terraform and OpenTofu for versions, their dates, and
//! the hashes a lock file holds. The project names the registry, and its reply
//! names further hosts, so no request has credentials: each leaves out the ones
//! mise adds by host, and the planner runs them all without netrc logins.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::LazyLock;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use eyre::{Result, WrapErr, bail, ensure, eyre};
use futures_util::{StreamExt, TryStreamExt, stream};
use itertools::Itertools;
use jiff::Timestamp;
use reqwest::header::HeaderMap;
use semver::Version;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use url::Url;

use super::config::{Address, REGISTRIES};

use crate::http::HTTP;

const TERRAFORM: &str = REGISTRIES[0];
const OPENTOFU: &str = REGISTRIES[1];

/// A list of every release of one package.
const MAX_LISTING: usize = 64 << 20;
const MAX_CHECKSUMS: usize = 1 << 20;
const MAX_SIGNATURE: usize = 1 << 20;
const MAX_PACKAGE: u64 = 2 << 30;
/// What a package unpacks to.
const MAX_UNPACKED: u64 = 8 << 30;
const DOWNLOADS: usize = 4;

/// The platforms a lock file most likely covers, tried first.
const COMMON: [&str; 5] = [
    "linux_amd64",
    "darwin_arm64",
    "linux_arm64",
    "darwin_amd64",
    "windows_amd64",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Kind {
    Provider,
    Module,
}

impl Kind {
    fn path(self) -> &'static str {
        match self {
            Kind::Provider => "providers",
            Kind::Module => "modules",
        }
    }
}

/// A package at one registry.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Package {
    pub kind: Kind,
    pub host: String,
    pub path: String,
}

impl Package {
    pub(super) fn new(kind: Kind, address: &Address, default_host: &str) -> Self {
        let host = address.host.as_deref().unwrap_or(default_host);
        Self {
            kind,
            host: host.to_owned(),
            path: address.path.clone(),
        }
    }

    /// The page about one of its releases.
    pub(super) fn page(&self, version: &Version) -> Option<String> {
        let (path, one) = (&self.path, self.kind.path().trim_end_matches('s'));
        match self.host.as_str() {
            TERRAFORM => Some(format!("https://{TERRAFORM}/{one}s/{path}/{version}")),
            OPENTOFU => Some(format!(
                "https://search.opentofu.org/{one}/{path}/v{version}"
            )),
            _ => None,
        }
    }
}

/// A release, and the platforms a provider's has.
#[derive(Debug, Clone)]
pub(super) struct Release {
    pub version: Version,
    platforms: BTreeSet<String>,
}

#[derive(Deserialize)]
struct Listing {
    #[serde(default)]
    versions: Vec<ListedVersion>,
    #[serde(default)]
    modules: Vec<ListedModule>,
}

#[derive(Deserialize)]
struct ListedModule {
    versions: Vec<ListedVersion>,
}

#[derive(Deserialize)]
struct ListedVersion {
    version: String,
    #[serde(default)]
    platforms: Vec<Platform>,
}

#[derive(Deserialize)]
struct Platform {
    os: String,
    arch: String,
}

/// Where a provider's package for one platform is, and what vouches for it.
#[derive(Deserialize)]
struct Download {
    filename: String,
    download_url: String,
    shasums_url: String,
    shasums_signature_url: String,
    shasum: String,
    signing_keys: Option<SigningKeys>,
    /// OpenTofu's registry has the hashes of every platform's package.
    #[serde(default)]
    packages: BTreeMap<String, Hashed>,
    /// What the addresses above are relative to.
    #[serde(skip)]
    from: Option<Url>,
}

#[derive(Deserialize)]
struct Hashed {
    hashes: Vec<String>,
}

/// OpenTofu's registry has null for a provider without keys.
#[derive(Deserialize)]
struct SigningKeys {
    gpg_public_keys: Option<Vec<SigningKey>>,
}

#[derive(Deserialize)]
struct SigningKey {
    ascii_armor: String,
}

/// The registries, with what they have answered so far.
#[derive(Default)]
pub(super) struct Registry {
    bases: Mutex<HashMap<(Kind, String), Url>>,
    releases: Mutex<HashMap<Package, Vec<Release>>>,
    dates: Mutex<HashMap<(Package, Version), Option<Timestamp>>>,
}

async fn json<T: DeserializeOwned>(url: &Url) -> Result<T> {
    let text = HTTP
        .get_text_request(url.clone())
        .without_host_auth()
        .max_bytes(MAX_LISTING)
        .send()
        .await?;
    serde_json::from_str(&text).wrap_err_with(|| format!("reading {url}"))
}

/// `link` from the reply at `base`, which can be relative to it.
fn follow(base: &Url, link: &str) -> Result<Url> {
    let url = base.join(link)?;
    ensure!(url.scheme() == "https", "expected an https address: {url}");
    Ok(url)
}

impl Registry {
    /// Where `host` serves packages of `kind`, always with a slash at the end.
    async fn base(&self, kind: Kind, host: &str) -> Result<Url> {
        if REGISTRIES.contains(&host) {
            let path = kind.path();
            return Ok(Url::parse(&format!("https://{host}/v1/{path}/"))?);
        }
        let mut bases = self.bases.lock().await;
        let key = (kind, host.to_owned());
        if let Some(base) = bases.get(&key) {
            return Ok(base.clone());
        }
        let discovery = Url::parse(&format!("https://{host}/.well-known/terraform.json"))?;
        let services: BTreeMap<String, serde_json::Value> = json(&discovery).await?;
        let service = format!("{}.v1", kind.path());
        let link = services.get(&service).and_then(|link| link.as_str());
        let link = link.ok_or_else(|| eyre!("{host} has no {service} service"))?;
        let base = follow(&discovery, &format!("{}/", link.trim_end_matches('/')))?;
        bases.insert(key, base.clone());
        Ok(base)
    }

    async fn url(&self, package: &Package, rest: &str) -> Result<Url> {
        let base = self.base(package.kind, &package.host).await?;
        Ok(base.join(&format!("{}{rest}", package.path))?)
    }

    /// Every release of `package`, newest first, without prereleases, which
    /// Terraform only takes when a constraint names one.
    pub(super) async fn releases(&self, package: &Package) -> Result<Vec<Release>> {
        if let Some(releases) = self.releases.lock().await.get(package) {
            return Ok(releases.clone());
        }
        let list = async { json::<Listing>(&self.url(package, "/versions").await?).await };
        let listing = list.await.wrap_err_with(|| {
            format!(
                "listing the versions of {} at {}",
                package.path, package.host
            )
        })?;
        let modules = listing.modules.into_iter().take(1);
        let versions = modules.flat_map(|module| module.versions);
        let releases = listing.versions.into_iter().chain(versions);
        let releases = releases
            .filter_map(|listed| {
                // Some old modules have a version that is not one.
                let version = Version::parse(listed.version.trim_start_matches('v')).ok()?;
                let platforms = listed.platforms.into_iter();
                let platforms = platforms.map(|p| format!("{}_{}", p.os, p.arch));
                version.pre.is_empty().then(|| Release {
                    version,
                    platforms: platforms.collect(),
                })
            })
            .sorted_by(|a, b| b.version.cmp(&a.version))
            .collect_vec();
        let mut known = self.releases.lock().await;
        known.insert(package.clone(), releases.clone());
        Ok(releases)
    }

    /// When a release was published, or None when the registry does not say:
    /// its protocol has no dates, but both public registries give them.
    pub(super) async fn published(
        &self,
        package: &Package,
        version: &Version,
    ) -> Result<Option<Timestamp>> {
        #[derive(Deserialize)]
        struct Details {
            published_at: Option<Timestamp>,
        }
        #[derive(Deserialize)]
        struct Index {
            versions: Vec<Indexed>,
        }
        #[derive(Deserialize)]
        struct Indexed {
            id: String,
            published: Option<Timestamp>,
        }
        let key = (package.clone(), version.clone());
        if let Some(date) = self.dates.lock().await.get(&key) {
            return Ok(*date);
        }
        let mut found = HashMap::new();
        match package.host.as_str() {
            TERRAFORM => {
                let url = self.url(package, &format!("/{version}")).await?;
                let details: Details = json(&url).await?;
                found.insert(key.clone(), details.published_at);
            }
            OPENTOFU => {
                let (kind, path) = (package.kind.path(), &package.path);
                let url =
                    format!("https://api.opentofu.org/registry/docs/{kind}/{path}/index.json");
                let index: Index = json(&Url::parse(&url)?).await?;
                for release in index.versions {
                    let version = Version::parse(release.id.trim_start_matches('v'));
                    if let Ok(version) = version {
                        found.insert((package.clone(), version), release.published);
                    }
                }
            }
            _ => {}
        }
        let date = found.get(&key).copied().flatten();
        found.insert(key, date);
        self.dates.lock().await.extend(found);
        Ok(date)
    }

    /// The hashes of `new` for a lock file that has `hashes` for `old`: of the
    /// same kinds, and for the same platforms.
    pub(super) async fn hashes(
        &self,
        package: &Package,
        old: &Version,
        new: &Version,
        hashes: &[String],
    ) -> Result<Vec<String>> {
        // A group can plan more than once, and downloading takes a while.
        type Key = (Package, Version, Version, Vec<String>);
        static KNOWN: LazyLock<Mutex<HashMap<Key, Vec<String>>>> = LazyLock::new(Default::default);
        let key = (package.clone(), old.clone(), new.clone(), hashes.to_vec());
        if let Some(found) = KNOWN.lock().await.get(&key) {
            return Ok(found.clone());
        }
        let found = self.find_hashes(package, old, new, hashes).await;
        let found = found.wrap_err_with(|| {
            format!(
                "getting the hashes of {} {new} for the lock file",
                package.path
            )
        })?;
        KNOWN.lock().await.insert(key, found.clone());
        Ok(found)
    }

    async fn find_hashes(
        &self,
        package: &Package,
        old: &Version,
        new: &Version,
        hashes: &[String],
    ) -> Result<Vec<String>> {
        let releases = self.releases(package).await?;
        let platforms = |version: &Version| {
            let release = releases.iter().find(|release| release.version == *version);
            release.map(|release| &release.platforms)
        };
        let available = platforms(new)
            .filter(|platforms| !platforms.is_empty())
            .ok_or_else(|| eyre!("the registry has no packages for it"))?;
        let unpacked: BTreeSet<&str> = of_kind(hashes, "h1:").collect();
        let covered = match platforms(old) {
            _ if unpacked.is_empty() => BTreeSet::new(),
            // One for each: no need to ask which is which.
            Some(platforms) if platforms.len() == unpacked.len() => platforms.clone(),
            Some(platforms) => self.covered(package, old, platforms, &unpacked).await?,
            None => bail!(
                "the registry no longer lists {old}, so mise cannot tell which platforms the lock covers"
            ),
        };
        let gone = covered.difference(available).join(", ");
        if !gone.is_empty() {
            warn!("{} {new} has no package for {gone}", package.path);
        }
        // A lock for every platform there was is for the new ones too.
        let all =
            !covered.is_empty() && platforms(old).is_some_and(|platforms| covered == *platforms);
        let covered = match all {
            true => available.iter().cloned().collect_vec(),
            false => covered.intersection(available).cloned().collect_vec(),
        };
        ensure!(
            unpacked.is_empty() || !covered.is_empty(),
            "it has no package for a platform the lock covers"
        );

        let mut found = BTreeSet::new();
        // Any platform's reply has the checksums of all of them.
        let any = covered.first().or(available.first()).expect("not empty");
        let any = self.download(package, new, any).await?;
        if of_kind(hashes, "zh:").next().is_some() {
            found.extend(
                any.checksums()
                    .await?
                    .into_iter()
                    .map(|sum| format!("zh:{sum}")),
            );
            // Without a signed list, each platform's reply has its own only.
            let platforms = match covered.is_empty() {
                true => available.iter().collect_vec(),
                false => covered.iter().collect_vec(),
            };
            let others = platforms
                .into_iter()
                .filter(|platform| any.keys().is_empty() && !any.packages.contains_key(*platform));
            let sums: Vec<String> = stream::iter(others)
                .map(async |platform| {
                    let sum = self.download(package, new, platform).await?.shasum;
                    ensure!(is_sha256(&sum), "the registry sent {sum:?} as a checksum");
                    Ok(format!("zh:{sum}"))
                })
                .buffer_unordered(DOWNLOADS)
                .try_collect()
                .await?;
            found.extend(sums);
        }
        let known = |platform: &String| any.hash(platform);
        found.extend(covered.iter().filter_map(known));
        let unknown = covered.iter().filter(|platform| known(platform).is_none());
        let computed: Vec<String> = stream::iter(unknown)
            .map(async |platform| self.unpacked_hash(package, new, platform).await)
            .buffer_unordered(DOWNLOADS)
            .try_collect()
            .await?;
        found.extend(computed);
        Ok(found.into_iter().collect())
    }

    /// The platforms that the `h1:` hashes `wanted` of `version` are for.
    async fn covered(
        &self,
        package: &Package,
        version: &Version,
        platforms: &BTreeSet<String>,
        wanted: &BTreeSet<&str>,
    ) -> Result<BTreeSet<String>> {
        let common = COMMON.iter().map(|platform| platform.to_string());
        let common = common.filter(|platform| platforms.contains(platform));
        let order = common.chain(platforms.iter().cloned()).unique();
        let (mut found, mut left) = (BTreeSet::new(), wanted.clone());
        for platform in order {
            if left.is_empty() {
                break;
            }
            let hash = self.unpacked_hash(package, version, &platform).await?;
            if left.remove(hash.as_str()) {
                found.insert(platform);
            }
        }
        if !left.is_empty() {
            bail!(
                "the lock has {}, which is no package of {version} at {}; run `terraform providers lock` or `tofu providers lock` for it",
                left.iter().join(", "),
                package.host
            );
        }
        Ok(found)
    }

    async fn download(
        &self,
        package: &Package,
        version: &Version,
        platform: &str,
    ) -> Result<Download> {
        let (os, arch) = platform
            .split_once('_')
            .ok_or_else(|| eyre!("unexpected platform {platform}"))?;
        let url = self
            .url(package, &format!("/{version}/download/{os}/{arch}"))
            .await?;
        let mut download: Download = json(&url).await?;
        download.from = Some(url);
        Ok(download)
    }

    /// The `h1:` hash of a package, from the registry if it has it.
    async fn unpacked_hash(
        &self,
        package: &Package,
        version: &Version,
        platform: &str,
    ) -> Result<String> {
        let download = self.download(package, version, platform).await?;
        if let Some(hash) = download.hash(platform) {
            return Ok(hash);
        }
        let sums = download.checksums().await?;
        ensure!(
            sums.contains(&download.shasum),
            "the checksum of {} is not in its release's list",
            download.filename
        );
        let url = download.follow(&download.download_url)?;
        info!("downloading {url} for its hash");
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("package.zip");
        HTTP.download_file_with_headers_limited(url, &path, &HeaderMap::new(), MAX_PACKAGE, None)
            .await?;
        let sum = download.shasum.clone();
        tokio::task::spawn_blocking(move || {
            crate::hash::ensure_checksum(&path, &sum, None, "sha256")?;
            package_hash(&path)
        })
        .await?
        .wrap_err_with(|| format!("hashing {}", download.filename))
    }
}

fn of_kind<'a>(hashes: &'a [String], kind: &'a str) -> impl Iterator<Item = &'a str> {
    let hashes = hashes.iter().map(String::as_str);
    hashes.filter(move |hash| hash.starts_with(kind))
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Download {
    fn follow(&self, link: &str) -> Result<Url> {
        let from = self.from.as_ref().expect("set when it was read");
        follow(from, link)
    }

    /// The `h1:` hash the registry gives for `platform`.
    fn hash(&self, platform: &str) -> Option<String> {
        let hashes = &self.packages.get(platform)?.hashes;
        let valid = |hash: &&String| {
            let hash = hash.strip_prefix("h1:");
            let hash = hash.and_then(|hash| BASE64_STANDARD.decode(hash).ok());
            hash.is_some_and(|hash| hash.len() == 32)
        };
        hashes.iter().find(valid).cloned()
    }

    fn keys(&self) -> &[SigningKey] {
        let keys = self.signing_keys.as_ref();
        let keys = keys.and_then(|keys| keys.gpg_public_keys.as_deref());
        keys.unwrap_or_default()
    }

    /// The checksums of every file of the release, which its author signed. For
    /// a release without a key, only this package's, as Terraform has it.
    async fn checksums(&self) -> Result<Vec<String>> {
        ensure!(
            is_sha256(&self.shasum),
            "the registry sent {:?} as a checksum",
            self.shasum
        );
        let keys = self.keys();
        if keys.is_empty() {
            let all = self.packages.values().flat_map(|package| &package.hashes);
            let all = all.filter_map(|hash| hash.strip_prefix("zh:"));
            let all = all.filter(|sum| is_sha256(sum)).map(str::to_owned);
            return Ok(all.chain([self.shasum.clone()]).unique().collect());
        }
        let sums = HTTP
            .get_text_request(self.follow(&self.shasums_url)?)
            .without_host_auth()
            .max_bytes(MAX_CHECKSUMS)
            .send()
            .await?;
        let signature = self.follow(&self.shasums_signature_url)?;
        let signature = HTTP
            .get_async_with_headers(signature, &HeaderMap::new())
            .await?;
        let signature = crate::http::buffer_body_with_limit(signature, MAX_SIGNATURE).await?;
        let signature = signature.bytes().await?;
        let keys = keys.iter().map(|key| key.ascii_armor.as_str());
        mise_util::gpg::verify_with_armored_keys(keys, sums.as_bytes(), signature.as_ref())
            .wrap_err_with(|| format!("verifying {}", self.shasums_url))?;
        let sums = checksums(&sums);
        ensure!(
            sums.contains(&self.shasum),
            "the checksum the registry has for {} is not in its release's list",
            self.filename
        );
        Ok(sums)
    }
}

/// The checksums in a `SHA256SUMS` file.
fn checksums(text: &str) -> Vec<String> {
    let first = text
        .lines()
        .filter_map(|line| line.split_whitespace().next());
    first
        .filter(|sum| is_sha256(sum))
        .map(str::to_owned)
        .collect()
}

/// The `h1:` hash of a package, which is of its files rather than of the
/// archive: Go's `dirhash.Hash1`, over the SHA-256 of each file by name.
fn package_hash(path: &Path) -> Result<String> {
    let mut archive = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let mut left = MAX_UNPACKED;
    let mut files = BTreeMap::new();
    for index in 0..archive.len() {
        let mut file = archive.by_index(index)?;
        if file.is_dir() {
            continue;
        }
        let mut hash = Sha256::new();
        let size = {
            let mut limited = std::io::Read::take(&mut file, left + 1);
            std::io::copy(&mut limited, &mut HashWriter(&mut hash))?
        };
        left = left
            .checked_sub(size)
            .ok_or_else(|| eyre!("the package unpacks to too much"))?;
        let name = file.name()?.into_owned();
        files.insert(name, hex::encode(hash.finalize()));
    }
    let mut all = Sha256::new();
    for (name, hash) in files {
        ensure!(!name.contains('\n'), "a file name has a line break");
        all.update(format!("{hash}  {name}\n"));
    }
    Ok(format!("h1:{}", BASE64_STANDARD.encode(all.finalize())))
}

struct HashWriter<'a>(&'a mut Sha256);

impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.update(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_a_package_as_go_does() -> Result<()> {
        use std::io::Write;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("package.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path)?);
        for (name, text) in [("b", "two\n"), ("a", "one\n")] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())?;
            zip.write_all(text.as_bytes())?;
        }
        zip.finish()?;
        // printf 'one\n' >a; printf 'two\n' >b; sha256sum a b | sha256sum
        let sums = "2c8b08da5ce60398e1f19af0e5dccc744df274b826abe585eaba68c525434806  a\n\
                    27dd8ed44a83ff94d557f9fd0412ed5a8cbca69ea04922d88c01184a07300a5a  b\n";
        let expected = BASE64_STANDARD.encode(Sha256::digest(sums));
        assert_eq!(package_hash(&path)?, format!("h1:{expected}"));
        Ok(())
    }

    #[test]
    fn reads_checksums() {
        let sum = "a".repeat(64);
        let text = format!("{sum}  terraform-provider-x_1.0.0_linux_amd64.zip\nnot a sum\n");
        assert_eq!(checksums(&text), [sum]);
    }

    #[test]
    fn follows_only_https() {
        let base = Url::parse("https://registry.example/v1/providers/a/b").unwrap();
        let follow = |link| follow(&base, link).map(|url| url.to_string());
        assert_eq!(follow("/x").unwrap(), "https://registry.example/x");
        assert_eq!(
            follow("https://cdn.example/x").unwrap(),
            "https://cdn.example/x"
        );
        assert!(follow("http://cdn.example/x").is_err());
        assert!(follow("file:///etc/passwd").is_err());
    }
}
