//! The preview is immutable for the lifetime of this mise binary. Its one-use
//! public key authenticates only the embedded manifest. No network metadata,
//! project configuration or local cache file can extend this catalog.
use super::CACHE;
use crate::lockfile::PlatformInfo;
use eyre::{Result, WrapErr, ensure, eyre};
use mise_pkg::nix::catalog::{self, Manifest, Shard};
use once_cell::sync::OnceCell;
use rust_embed::Embed;
use std::collections::BTreeMap;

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

pub(super) struct Output {
    pub(super) pin: catalog::Output<'static>,
    key: String,
    platform: &'static str,
}

impl Output {
    pub(super) fn lookup(name: &str, platform: &str) -> Result<Self> {
        static CATALOG: OnceCell<Catalog> = OnceCell::new();
        let catalog = CATALOG.get_or_try_init(Catalog::load)?;
        let unsupported = || {
            crate::errors::Error::UnsupportedTarget(format!(
                "no indexed Nix output for nix:{name} on {platform}"
            ))
        };
        let (platform, system) = match platform {
            "linux-x64" => ("linux-x64", "x86_64-linux"),
            "macos-arm64" => ("macos-arm64", "aarch64-darwin"),
            _ => return Err(unsupported().into()),
        };
        let digest = catalog
            .manifest
            .digest(name, system)
            .ok_or_else(unsupported)?;
        let shard = catalog
            .shards
            .get(digest)
            .ok_or_else(|| eyre!("missing signed Nix shard for {name} on {system}"))?;
        // This snapshot has one release per attribute. Storage order is not
        // version preference. A multi-release index will need explicit order.
        let mut versions = shard.versions(name);
        let version = versions.next().ok_or_else(unsupported)?;
        ensure!(
            versions.next().is_none(),
            "ambiguous Nix version preference for {name}"
        );
        let output = if shard.lookup(name, version, "bin").is_some() {
            "bin"
        } else {
            "out"
        };
        let pin = catalog::select(shard, name, system, name, [version], output)?;
        let key = mise_pkg::narinfo_path(&pin.record().resolution.store_path)
            .ok_or_else(|| eyre!("invalid Nix output path for {name}"))?;
        Ok(Self { pin, key, platform })
    }

    pub(super) fn version(&self) -> &str {
        &self.pin.record().resolution.version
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
            checksum: Some(format!("sha256:{}", self.pin.record().narinfo_sha256)),
            ..Default::default()
        }
    }

    pub(super) fn check_lock(&self, info: Option<&PlatformInfo>) -> Result<()> {
        let expected = self.lock();
        ensure!(
            // Untrusted lockfiles retain checksums but lose URLs. The installer
            // always derives its cache key from the signed catalog.
            info.is_some_and(|p| {
                p.checksum == expected.checksum && (p.url.is_none() || p.url == expected.url)
            }),
            "mise.lock must match the Nix catalog checksum and any supplied cache URL for nix:{}@{} on {}",
            self.pin.record().resolution.tool,
            self.version(),
            self.platform
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            let record = selected.pin.record();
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
