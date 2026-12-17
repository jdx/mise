use super::CACHE;
use crate::lockfile::PlatformInfo;
use eyre::{Result, WrapErr, ensure, eyre};
use mise_pkg::nix::catalog::{self, InstallRecord, Manifest, Shard};
use once_cell::sync::OnceCell;
use rust_embed::Embed;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

// The preview key authenticates only these embedded bytes. The hosted
// channel has an independent key, checkpoint and expiry policy.
const MANIFEST: &[u8] = include_bytes!("../../assets/nix/manifest");
const SIGNATURE: &[u8; 64] = include_bytes!("../../assets/nix/manifest.sig");
const PUBLIC_KEY: &[u8; 32] = include_bytes!("../../assets/nix/manifest.pub");

#[derive(Embed)]
#[folder = "src/assets/nix/shards/"]
struct Shards;

struct Catalog {
    manifest: Manifest,
    shards: BTreeMap<String, Shard>,
}

impl Catalog {
    fn load() -> Result<Self> {
        let manifest = Manifest::verify(MANIFEST, SIGNATURE, PUBLIC_KEY)
            .wrap_err("invalid embedded Nix catalog")?;
        let mut shards = BTreeMap::new();
        for path in Shards::iter() {
            let (system, tool) = path
                .strip_suffix(".shard")
                .and_then(|name| name.split_once('/'))
                .ok_or_else(|| eyre!("invalid embedded Nix shard name {path}"))?;
            let file = Shards::get(&path).ok_or_else(|| eyre!("missing Nix shard {path}"))?;
            let shard = manifest.open(tool, system, &file.data)?;
            let digest = manifest.digest(tool, system).expect("verified shard");
            shards.insert(digest.to_owned(), shard);
        }
        Ok(Self { manifest, shards })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Embedded,
    Hosted,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Nixpkgs,
}

impl Source {
    fn configured() -> Result<Self> {
        match std::env::var("MISE_NIX_INDEX").as_deref() {
            Ok("embedded") => Ok(Self::Embedded),
            Err(std::env::VarError::NotPresent) | Ok("hosted") => Ok(Self::Hosted),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Ok("nixpkgs") => Ok(Self::Nixpkgs),
            _ => eyre::bail!("MISE_NIX_INDEX must be embedded, hosted or nixpkgs"),
        }
    }

    fn read<T>(
        self,
        name: &str,
        system: &str,
        consume: impl FnOnce(&Shard) -> Result<T>,
    ) -> Result<T> {
        match self {
            Self::Embedded => {
                static CATALOG: OnceCell<Catalog> = OnceCell::new();
                let catalog = CATALOG.get_or_try_init(Catalog::load)?;
                let digest = catalog.manifest.digest(name, system).ok_or_else(|| {
                    crate::errors::Error::UnsupportedTarget(format!(
                        "no indexed Nix output for nix:{name} on {system}"
                    ))
                })?;
                consume(
                    catalog
                        .shards
                        .get(digest)
                        .ok_or_else(|| eyre!("missing signed Nix shard for {name} on {system}"))?,
                )
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Nixpkgs => {
                eyre::bail!("cannot replay a catalog lock with MISE_NIX_INDEX=nixpkgs")
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Hosted => super::hosted::with_cached(name, system, consume),
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            Self::Hosted => eyre::bail!("the hosted Nix index requires Linux or macOS"),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod native;

enum Record {
    Indexed(Box<InstallRecord>),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Native(mise_pkg::nix::nixpkgs::Tool),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) enum Pin<'a> {
    Indexed(catalog::Output<'a>),
    Native(&'a mise_pkg::nix::nixpkgs::Tool),
}

pub(super) struct Output {
    record: Record,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    source: Source,
    url: Option<String>,
    platform: &'static str,
    identity: String,
}

pub(super) struct CatalogVersions {
    pub(super) versions: Vec<String>,
    pub(super) preferred: Option<String>,
}

fn target(name: &str, platform: &str) -> Result<(&'static str, &'static str)> {
    match platform {
        "linux-x64" => Ok(("linux-x64", "x86_64-linux")),
        "macos-arm64" => Ok(("macos-arm64", "aarch64-darwin")),
        _ => Err(unsupported(name, platform)),
    }
}

pub(super) fn unsupported(name: &str, platform: &str) -> eyre::Report {
    crate::errors::Error::UnsupportedTarget(format!(
        "no indexed Nix output for nix:{name} on {platform}"
    ))
    .into()
}

// Latest is a publisher decision. A concrete version must select the same
// output on replay, including when a newer version has become preferred.
fn preferred<'a>(name: &str, record: Option<&'a InstallRecord>) -> Result<(&'a str, &'a str)> {
    let r = &record
        .ok_or_else(|| eyre!("ambiguous Nix version preference for {name}"))?
        .resolution;
    ensure!(
        r.tool == name && r.attr == name && matches!(r.output.as_str(), "bin" | "out"),
        "invalid preferred Nix output for {name}"
    );
    ensure!(
        r.version != "latest",
        "expected a concrete Nix version for {name}"
    );
    Ok((&r.version, &r.output))
}

fn identity(record: &InstallRecord) -> Result<String> {
    // Hash the v2 catalog row, including the flake, output and prefix budget.
    // Keep the narinfo checksum available for normal artifact verification.
    Ok(format!(
        "v1-sha256:{}",
        hex::encode(Sha256::digest(serde_json::to_vec(record)?))
    ))
}

/// `mise lock --check` runs offline, including on a fresh checkout. The
/// hosted catalog is authenticated during install preparation and the
/// selected record is checked again under the publication lock.
pub(super) fn check_entry(
    name: &str,
    platform: &str,
    version: &str,
    info: Option<&PlatformInfo>,
) -> Result<()> {
    let source = Source::configured()?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if info.is_some() && native::replay(source, info)? {
        target(name, platform)?;
        return Ok(());
    }
    match source {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Source::Nixpkgs => eyre::bail!("missing nixpkgs lock"),
        Source::Embedded => {
            Output::read(Source::Embedded, name, platform, Some(version))?.check_lock(info)
        }
        Source::Hosted => {
            target(name, platform)?;
            check_hosted_pin(info)
        }
    }
}

// The record digest covers the evaluated selection. Keep its independently
// checked source checksum alongside it, so switching both the configured
// source and the lock checksum cannot reuse an earlier installation.
pub(super) fn receipt(info: &PlatformInfo) -> Result<String> {
    let identity = info
        .nix_record
        .as_deref()
        .ok_or_else(|| eyre!("missing Nix record"))?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if identity.starts_with(native::PREFIX) {
        let checksum = info
            .checksum
            .as_deref()
            .ok_or_else(|| eyre!("missing nixpkgs checksum"))?;
        return Ok(format!("{identity}\n{checksum}"));
    }
    Ok(identity.to_owned())
}

fn check_hosted_pin(info: Option<&PlatformInfo>) -> Result<()> {
    check_pin(info, "v1-sha256:")?;
    if let Some(url) = info.and_then(|i| i.url.as_ref()) {
        let hash = url
            .strip_prefix(CACHE)
            .and_then(|s| s.strip_prefix('/'))
            .and_then(|s| s.strip_suffix(".narinfo"));
        ensure!(
            hash.is_some_and(|h| h.len() == 32
                && h.bytes()
                    .all(|b| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&b))),
            "invalid Nix cache URL in mise.lock"
        );
    }
    Ok(())
}

fn check_pin(info: Option<&PlatformInfo>, record_prefix: &str) -> Result<()> {
    fn digest(value: Option<&str>, prefix: &str) -> bool {
        value.and_then(|s| s.strip_prefix(prefix)).is_some_and(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
    }
    let info = info.ok_or_else(|| eyre::eyre!("missing Nix lock entry"))?;
    ensure!(
        digest(info.nix_record.as_deref(), record_prefix),
        "missing or invalid Nix record in mise.lock"
    );
    ensure!(
        digest(info.checksum.as_deref(), "sha256:"),
        "missing or invalid Nix catalog checksum in mise.lock"
    );
    Ok(())
}

impl Output {
    #[cfg(test)]
    pub(super) fn lookup(name: &str, platform: &str) -> Result<Self> {
        Self::read(Source::Embedded, name, platform, None)
    }
    pub(super) async fn fetch(
        name: &str,
        platform: &str,
        version: &str,
        locked: Option<&PlatformInfo>,
    ) -> Result<Self> {
        let source = Source::configured()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if native::replay(source, locked)? {
            return native::evaluate(name, platform, Some(version), locked).await;
        }
        let exact = version.to_owned();
        let result = Self::fetch_with(
            source,
            name,
            platform,
            locked.is_none(),
            move |source, name, platform, shard| {
                Self::select(source, name, platform, Some(&exact), shard)
            },
        )
        .await;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if locked.is_none() && native::fallback(&result) {
            return native::evaluate(name, platform, Some(version), None)
                .await
                .wrap_err(
                    "no hosted Nix index entry available and pinned nixpkgs selection failed",
                );
        }
        result
    }

    pub(super) async fn versions(name: &str, platform: &str) -> Result<CatalogVersions> {
        let source = Source::configured()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if source == Source::Nixpkgs {
            return native::versions(name, platform).await;
        }
        let result = Self::fetch_with(source, name, platform, true, Self::listing).await;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if native::fallback(&result) {
            return native::versions(name, platform).await.wrap_err(
                "no hosted Nix index entry available and pinned nixpkgs selection failed",
            );
        }
        result
    }

    // Refresh and read once so all candidates and the preference come from
    // the same authenticated shard, even if another process updates it.
    async fn fetch_with<T: Send + 'static>(
        source: Source,
        name: &str,
        platform: &str,
        _unlocked: bool,
        read: impl FnOnce(Source, &str, &'static str, &Shard) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (platform, system) = target(name, platform)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if source == Source::Hosted {
            let name = name.to_owned();
            return tokio::task::spawn_blocking(move || {
                super::hosted::refresh(&name, system, _unlocked)?;
                source.read(&name, system, |shard| read(source, &name, platform, shard))
            })
            .await?;
        }
        source.read(name, system, |shard| read(source, name, platform, shard))
    }

    // A shard can serve exact versions without authorizing a preference.
    // Keep the signed preference separate from the listing order.
    fn listing(
        source: Source,
        name: &str,
        platform: &'static str,
        shard: &Shard,
    ) -> Result<CatalogVersions> {
        let preferred = if shard.preferred_install()?.is_some() {
            Some(
                Self::select(source, name, platform, None, shard)?
                    .version()
                    .to_owned(),
            )
        } else {
            None
        };
        let versions = shard
            .versions(name)
            .filter(|&version| version != "latest" && Some(version) != preferred.as_deref())
            .filter(|version| {
                ["bin", "out"]
                    .iter()
                    .any(|output| shard.lookup(name, version, output).is_some())
            })
            .chain(preferred.as_deref())
            .map(str::to_owned)
            .collect();
        Ok(CatalogVersions {
            versions,
            preferred,
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn cached(
        name: &str,
        platform: &str,
        version: &str,
        locked: Option<&PlatformInfo>,
    ) -> Result<Self> {
        let source = Source::configured()?;
        let output = if native::replay(source, locked)? {
            native::evaluate(name, platform, Some(version), locked).await?
        } else {
            Self::read(source, name, platform, Some(version))?
        };
        output.check_lock(locked)?;
        Ok(output)
    }

    fn read(source: Source, name: &str, platform: &str, version: Option<&str>) -> Result<Self> {
        let (platform, system) = target(name, platform)?;
        source.read(name, system, |shard| {
            Self::select(source, name, platform, version, shard)
        })
    }

    fn select(
        _source: Source,
        name: &str,
        platform: &'static str,
        version: Option<&str>,
        shard: &Shard,
    ) -> Result<Self> {
        let (_, system) = target(name, platform)?;
        let (version, expected) = if let Some(version) = version {
            (version, None)
        } else {
            let (version, output) = preferred(name, shard.preferred_install()?)?;
            (version, Some(output))
        };
        let output = if shard.lookup(name, version, "bin").is_some() {
            "bin"
        } else {
            "out"
        };
        ensure!(
            expected.is_none_or(|expected| expected == output),
            "preferred Nix output for {name} disagrees with its concrete selection"
        );
        let pin =
            catalog::select(shard, name, system, name, [version], output).map_err(|e| match e {
                catalog::SelectError::NoMatch => unsupported(name, platform),
                _ => e.into(),
            })?;
        let record = pin.record().clone();
        let key = mise_pkg::narinfo_path(&record.resolution.store_path)
            .ok_or_else(|| eyre!("invalid Nix output path for {name}"))?;
        Ok(Self {
            identity: identity(&record)?,
            record: Record::Indexed(Box::new(record)),
            url: Some(format!("{CACHE}/{key}")),
            platform,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            source: _source,
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn with_pin<T>(&self, consume: impl FnOnce(Pin<'_>) -> Result<T>) -> Result<T> {
        let record = match &self.record {
            Record::Indexed(record) => record,
            Record::Native(tool) => return consume(Pin::Native(tool)),
        };
        let r = &record.resolution;
        self.source.read(&r.tool, &r.system, |shard| {
            consume(Pin::Indexed(catalog::select_locked(
                shard, &r.tool, &r.system, &r.attr, &r.version, &r.output, record,
            )?))
        })
    }

    pub(super) fn version(&self) -> &str {
        match &self.record {
            Record::Indexed(record) => &record.resolution.version,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Record::Native(tool) => &tool.output().record().version,
        }
    }

    pub(super) fn name(&self) -> &str {
        match &self.record {
            Record::Indexed(record) => &record.resolution.tool,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Record::Native(tool) => &tool.output().record().attr,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn max_prefix_bytes(&self) -> usize {
        match &self.record {
            Record::Indexed(record) => record.max_prefix_bytes,
            // Shortest store path minus room for '/' and a one-byte alias.
            // The relocator checks the actual closure before publication.
            Record::Native(_) => "/nix/store/".len() + 32 + "-x".len() - 2,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn metadata_key(&self) -> &str {
        match &self.record {
            Record::Indexed(record) => &record.narinfo_sha256,
            Record::Native(_) => self.identity.strip_prefix(native::PREFIX).unwrap(),
        }
    }

    pub(super) fn ensure_native(&self) -> Result<()> {
        ensure!(
            (self.platform == "linux-x64"
                && cfg!(all(target_os = "linux", target_arch = "x86_64")))
                || (self.platform == "macos-arm64"
                    && cfg!(all(target_os = "macos", target_arch = "aarch64"))),
            "Nix installation for {} requires a matching native host",
            self.platform
        );
        Ok(())
    }

    pub(super) fn lock(&self) -> PlatformInfo {
        PlatformInfo {
            url: self.url.clone(),
            checksum: Some(match &self.record {
                Record::Indexed(record) => format!("sha256:{}", record.narinfo_sha256),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                Record::Native(tool) => {
                    native::checksum(&tool.output().record().source_nar_hash).expect("verified SRI")
                }
            }),
            nix_record: Some(self.identity.clone()),
            ..Default::default()
        }
    }

    pub(super) fn check_lock(&self, info: Option<&PlatformInfo>) -> Result<()> {
        let expected = self.lock();
        ensure!(
            info.is_some_and(
                |p| p.checksum == expected.checksum && (p.url.is_none() || p.url == expected.url)
            ),
            "mise.lock must match the Nix catalog checksum and any supplied cache URL for nix:{}@{} on {}",
            self.name(),
            self.version(),
            self.platform
        );
        ensure!(
            info.and_then(|p| p.nix_record.as_deref()) == Some(self.identity.as_str()),
            "mise.lock Nix record is missing or differs from the verified selection"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests;
