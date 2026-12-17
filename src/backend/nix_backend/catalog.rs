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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Hosted,
}

impl Source {
    fn configured() -> Result<Self> {
        match std::env::var("MISE_NIX_INDEX").as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("embedded") => Ok(Self::Embedded),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Ok("hosted") => Ok(Self::Hosted),
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            Ok("hosted") => eyre::bail!("the hosted Nix index requires Linux or macOS"),
            _ => eyre::bail!("MISE_NIX_INDEX must be embedded or hosted"),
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
            Self::Hosted => super::hosted::with_cached(name, system, consume),
        }
    }
}

pub(super) struct Output {
    pub(super) record: InstallRecord,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    source: Source,
    key: String,
    platform: &'static str,
    pub(super) identity: String,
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
    match Source::configured()? {
        Source::Embedded => {
            Output::select(Source::Embedded, name, platform, Some(version))?.check_lock(info)
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Source::Hosted => {
            target(name, platform)?;
            super::hosted::check_entry(info)
        }
    }
}

impl Output {
    #[cfg(test)]
    pub(super) fn lookup(name: &str, platform: &str) -> Result<Self> {
        Self::select(Source::Embedded, name, platform, None)
    }
    pub(super) async fn fetch(name: &str, platform: &str, version: Option<&str>) -> Result<Self> {
        let source = Source::configured()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if source == Source::Hosted {
            let (platform, system) = target(name, platform)?;
            let name = name.to_owned();
            let version = version.map(str::to_owned);
            return tokio::task::spawn_blocking(move || {
                super::hosted::refresh(&name, system)?;
                Self::select(source, &name, platform, version.as_deref())
            })
            .await?;
        }
        Self::select(source, name, platform, version)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn cached(name: &str, platform: &str, version: &str) -> Result<Self> {
        Self::select(Source::configured()?, name, platform, Some(version))
    }

    fn select(source: Source, name: &str, platform: &str, version: Option<&str>) -> Result<Self> {
        let (platform, system) = target(name, platform)?;
        source.read(name, system, |shard| {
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
            let pin = catalog::select(shard, name, system, name, [version], output).map_err(
                |e| match e {
                    catalog::SelectError::NoMatch => unsupported(name, platform),
                    _ => e.into(),
                },
            )?;
            let record = pin.record().clone();
            let key = mise_pkg::narinfo_path(&record.resolution.store_path)
                .ok_or_else(|| eyre!("invalid Nix output path for {name}"))?;
            Ok(Self {
                identity: identity(&record)?,
                record,
                key,
                platform,
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                source,
            })
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn with_pin<T>(
        &self,
        consume: impl FnOnce(catalog::Output<'_>) -> Result<T>,
    ) -> Result<T> {
        let r = &self.record.resolution;
        self.source.read(&r.tool, &r.system, |shard| {
            consume(catalog::select_locked(
                shard,
                &r.tool,
                &r.system,
                &r.attr,
                &r.version,
                &r.output,
                &self.record,
            )?)
        })
    }

    pub(super) fn version(&self) -> &str {
        &self.record.resolution.version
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
            url: Some(format!("{CACHE}/{}", self.key)),
            checksum: Some(format!("sha256:{}", self.record.narinfo_sha256)),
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
            self.record.resolution.tool,
            self.version(),
            self.platform
        );
        ensure!(
            info.and_then(|p| p.nix_record.as_deref()) == Some(self.identity.as_str()),
            "mise.lock Nix record is missing or differs from the signed catalog"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_requires_a_preferred_tool_output() -> Result<()> {
        let mut row = Output::lookup("jq", "linux-x64")?.record;
        row.resolution.version = "2026-edition".into();
        assert_eq!(preferred("jq", Some(&row))?, ("2026-edition", "bin"));
        assert!(preferred("jq", None).is_err());
        assert!(preferred("other", Some(&row)).is_err());
        row.resolution.version = "latest".into();
        assert!(preferred("jq", Some(&row)).is_err());
        row.resolution.version = "1.2".into();
        row.resolution.output = "dev".into();
        assert!(preferred("jq", Some(&row)).is_err());
        Ok(())
    }

    #[test]
    fn preview_matches_the_verified_platform_matrix() -> Result<()> {
        for (tool, version, platform, output, limit) in [
            ("jq", "1.8.2", "linux-x64", "bin", 50),
            ("jq", "1.8.2", "macos-arm64", "bin", 50),
            ("gum", "2.0.2", "linux-x64", "out", 51),
            ("miller", "6.22.0", "linux-x64", "out", 54),
            ("shfmt", "3.14.1", "linux-x64", "out", 54),
            ("yq-go", "4.54.1", "linux-x64", "out", 54),
        ] {
            let selected = Output::lookup(tool, platform)?;
            let record = &selected.record;
            assert_eq!(selected.version(), version);
            assert_eq!(record.resolution.output, output);
            assert_eq!(record.max_prefix_bytes, limit);
        }
        for (name, platform) in [
            ("jq", "linux-arm64"),
            ("jq", "macos-x64"),
            ("gum", "macos-arm64"),
            ("../jq", "linux-x64"),
        ] {
            assert!(Output::lookup(name, platform).is_err());
        }
        Ok(())
    }

    #[test]
    fn platform_locks_are_not_interchangeable() -> Result<()> {
        let linux = Output::lookup("jq", "linux-x64")?;
        let darwin = Output::lookup("jq", "macos-arm64")?;
        assert!(linux.check_lock(Some(&darwin.lock())).is_err());
        assert!(darwin.check_lock(Some(&linux.lock())).is_err());
        assert!(linux.ensure_native().is_err() || darwin.ensure_native().is_err());
        Ok(())
    }

    #[test]
    fn record_digest_binds_the_source_and_prefix_budget() -> Result<()> {
        let mut selected = Output::lookup("jq", "linux-x64")?;
        let mut lock = selected.lock();
        selected.check_lock(Some(&lock))?;
        lock.url = None;
        selected.check_lock(Some(&lock))?;
        let original = lock.nix_record.take().unwrap();
        assert!(selected.check_lock(Some(&lock)).is_err());
        lock.nix_record = Some(original.clone());
        let mut changed = serde_json::to_value(&selected.record)?;
        changed["resolution"]["flake"]["rev"] = "0123456789012345678901234567890123456789".into();
        assert_ne!(identity(&serde_json::from_value(changed)?)?, original);
        selected.record.max_prefix_bytes -= 1;
        selected.identity = identity(&selected.record)?;
        assert_ne!(selected.identity, original);
        assert!(selected.check_lock(Some(&lock)).is_err());
        Ok(())
    }

    #[test]
    fn rejects_changed_manifest_or_substituted_shard() -> Result<()> {
        let mut changed = MANIFEST.to_vec();
        changed.push(b' ');
        assert!(Manifest::verify(&changed, SIGNATURE, PUBLIC_KEY).is_err());
        let manifest = Manifest::verify(MANIFEST, SIGNATURE, PUBLIC_KEY)?;
        let bytes = Shards::get("aarch64-darwin/jq.shard").unwrap().data;
        assert!(manifest.open("jq", "x86_64-linux", &bytes).is_err());
        Ok(())
    }
}
