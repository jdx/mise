//! The source SRI is the artifact checksum. The record also binds the
//! attribute, system, derivation, output, version and predicted main program.
use super::super::{admission::admit, hosted, nixpkgs};
use super::{CatalogVersions, Output, PlatformInfo, Record, Source, check_pin, target};
use base64::{Engine, prelude::BASE64_STANDARD};
use eyre::{Result, ensure, eyre};
use jdix_lib::nix::nixpkgs::{LargeSource, Tool, select_tool};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

pub(super) const PREFIX: &str = "nixpkgs-v1-sha256:";

pub(super) fn checksum(hash: &str) -> Result<String> {
    Ok(format!("sha256:{}", hex::encode(nixpkgs::digest(hash)?)))
}

#[derive(Debug, thiserror::Error)]
#[error("verified hosted Nix shard has no matching version")]
pub(super) struct MissingVersion;

pub(super) fn fallback<T>(lookup: &Result<T>) -> bool {
    lookup.as_ref().is_err_and(|e| {
        e.is::<hosted::Absent>() || e.is::<hosted::Unavailable>() || e.is::<MissingVersion>()
    })
}

fn locked_source(info: &PlatformInfo) -> Result<nixpkgs::Source> {
    let hex = info
        .checksum
        .as_deref()
        .and_then(|s| s.strip_prefix("sha256:"))
        .ok_or_else(|| eyre!("missing nixpkgs checksum"))?;
    let hash = format!("sha256-{}", BASE64_STANDARD.encode(hex::decode(hex)?));
    let source = nixpkgs::locked_source(&hash)?;
    ensure!(
        info.url == source.url(),
        "mise.lock differs from the pinned nixpkgs revision or origin"
    );
    Ok(source)
}

// A lock chooses the lookup path before any refresh. An explicit source
// conflict or a malformed lock is never an invitation to try another one.
pub(super) fn replay(source: Source, info: Option<&PlatformInfo>) -> Result<bool> {
    let Some(info) = info else {
        return Ok(source == Source::Nixpkgs);
    };
    if info
        .nix_record
        .as_deref()
        .is_some_and(|s| s.starts_with(PREFIX))
    {
        check_pin(Some(info), PREFIX)?;
        locked_source(info)?;
        Ok(true)
    } else {
        ensure!(
            source != Source::Nixpkgs,
            "cannot replay a catalog lock with MISE_NIX_INDEX=nixpkgs"
        );
        Ok(false)
    }
}

pub(super) async fn versions(name: &str, platform: &str) -> Result<CatalogVersions> {
    let version = evaluate(name, platform, None, None)
        .await?
        .version()
        .to_owned();
    Ok(CatalogVersions {
        versions: vec![version.clone()],
        preferred: Some(version),
    })
}

// Only memoize the evaluator result. Source::with_source returns verified
// bytes for every lookup, including a cache hit.
// Rebuild the origin, version check and lock identity outside the memo.
const MAX_TOOLS: usize = 32;
const MAX_RETAINED_VERSION_BYTES: usize = 4096;

#[derive(Clone, PartialEq, Eq)]
struct Key {
    source: String,
    system: String,
    attr: String,
}

/// The result for one key, locked while a lookup evaluates it.
type Slot = Arc<Mutex<Option<Arc<Tool>>>>;

/// Lookups of different tools run at the same time. Lookups of the same tool
/// wait for one evaluation and share it.
struct Tools(Mutex<VecDeque<(Key, Slot)>>);

impl Tools {
    const fn new() -> Self {
        Self(Mutex::new(VecDeque::new()))
    }

    fn slots(&self) -> MutexGuard<'_, VecDeque<(Key, Slot)>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn slot(&self, key: &Key) -> Slot {
        let mut slots = self.slots();
        if let Some((_, slot)) = slots.iter().find(|(k, _)| k == key) {
            return Arc::clone(slot);
        }
        let slot = Slot::default();
        slots.push_front((key.clone(), Arc::clone(&slot)));
        slots.truncate(MAX_TOOLS);
        slot
    }

    fn select(&self, source: &LargeSource<'_>, system: &str, attr: &str) -> Result<Arc<Tool>> {
        let slot = self.slot(&Key {
            source: source.nar_hash().into(),
            system: system.into(),
            attr: attr.into(),
        });
        let mut selected = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tool) = &*selected {
            return Ok(Arc::clone(tool));
        }
        let result = {
            let _permit = admit();
            select_tool(source, system, attr)
        };
        // Unlike store paths and program names, versions are arbitrary strings.
        // Still accept unusually large values, but don't retain them.
        match result {
            Ok(tool) if tool.output().record().version.len() <= MAX_RETAINED_VERSION_BYTES => {
                Ok(Arc::clone(selected.insert(Arc::new(tool))))
            }
            result => {
                self.slots().retain(|(_, other)| !Arc::ptr_eq(other, &slot));
                Ok(Arc::new(result?))
            }
        }
    }
}

pub(super) async fn evaluate(
    name: &str,
    platform: &str,
    version: Option<&str>,
    locked: Option<&PlatformInfo>,
) -> Result<Output> {
    let (platform, system) = target(name, platform)?;
    let attr = name.to_owned();
    let source = locked.map(locked_source).transpose()?;
    let (tool, url) = tokio::task::spawn_blocking(move || -> Result<_> {
        let lookup = |source: &LargeSource<'_>| {
            static TOOLS: Tools = Tools::new();
            TOOLS.select(source, system, &attr)
        };
        if let Some(source) = source {
            Ok((source.with_source(lookup)?, source.url()))
        } else {
            let tool = nixpkgs::with_source(lookup)?;
            let pin = &tool.output().record().source_nar_hash;
            ensure!(
                pin == &nixpkgs::source_hash()?,
                "nixpkgs source changed during selection"
            );
            let url = nixpkgs::locked_source(pin)?.url();
            Ok((tool, url))
        }
    })
    .await??;
    from_tool(tool, platform, version, url)
}

fn from_tool(
    tool: Arc<Tool>,
    platform: &'static str,
    version: Option<&str>,
    url: Option<String>,
) -> Result<Output> {
    let record = tool.record();
    let selected = &record.selection;
    ensure!(
        selected.version != "latest" && version.is_none_or(|v| v == selected.version),
        "pinned nixpkgs provides nix:{}@{} on {platform}",
        selected.attr,
        selected.version
    );
    let hash = Sha256::digest(serde_json::to_vec(&(&url, &record))?);
    Ok(Output {
        record: Record::Native(tool),
        identity: format!("{PREFIX}{}", hex::encode(hash)),
        url,
        platform,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(version: &str) -> Vec<u8> {
        let mut nar = Vec::new();
        let module = r#"{ system, ... }: let d = derivation {
          inherit system; name = "sample"; builder = "/unused"; outputs = [ "out" "bin" ];
        } // { version = "rolling"; meta.mainProgram = "sample"; };
        in { inherit d; alias = d; }"#
            .replace("rolling", version);
        for token in [
            "nix-archive-1",
            "(",
            "type",
            "directory",
            "entry",
            "(",
            "name",
            "default.nix",
            "node",
            "(",
            "type",
            "regular",
            "contents",
            &module,
            ")",
            ")",
            ")",
        ] {
            nar.extend((token.len() as u64).to_le_bytes());
            nar.extend(token.as_bytes());
            nar.resize(nar.len().next_multiple_of(8), 0);
        }
        nar
    }

    #[test]
    fn memo_reuses_only_verified_selections_and_evicts_old_entries() -> Result<()> {
        let tools = Tools::new();
        let bytes = archive("rolling");
        let pin =
            |bytes: &[u8]| format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(bytes)));
        let hash = pin(&bytes);
        let source = LargeSource::verify(&bytes, &hash)?;
        let first = tools.select(&source, "x86_64-linux", "d")?;
        let hit = tools.select(&LargeSource::verify(&bytes, &hash)?, "x86_64-linux", "d")?;
        assert!(Arc::ptr_eq(&first, &hit));
        assert!(tools.select(&source, "x86_64-linux", "absent").is_err());
        let long = archive(&"x".repeat(MAX_RETAINED_VERSION_BYTES + 1));
        assert!(LargeSource::verify(&long, &hash).is_err());
        let oversized = LargeSource::verify(&long, &pin(&long))?;
        tools.select(&oversized, "x86_64-linux", "d")?;
        assert_eq!(tools.slots().len(), 1);

        for i in 0..MAX_TOOLS {
            let version = i.to_string();
            let other = archive(&version);
            let source = LargeSource::verify(&other, &pin(&other))?;
            let next = tools.select(&source, "x86_64-linux", "d")?;
            assert_eq!(next.output().record().version, version);
        }
        assert_eq!(tools.slots().len(), MAX_TOOLS);
        let again = tools.select(&source, "x86_64-linux", "d")?;
        assert!(!Arc::ptr_eq(&first, &again));
        assert_eq!(first.record(), again.record());
        Ok(())
    }

    #[test]
    fn overlapping_lookups_of_one_tool_share_an_evaluation() -> Result<()> {
        let bytes = archive("rolling");
        let hash = format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(&bytes)));
        let source = LargeSource::verify(&bytes, &hash)?;
        let tools = Tools::new();
        let select = |attr| tools.select(&source, "x86_64-linux", attr);
        let found = std::thread::scope(|scope| {
            let lookups: Vec<_> = (0..4)
                .flat_map(|_| ["d", "alias", "absent"])
                .map(|attr| (attr, scope.spawn(move || select(attr))))
                .collect();
            lookups
                .into_iter()
                .map(|(attr, lookup)| (attr, lookup.join().unwrap()))
                .collect::<Vec<_>>()
        });
        for (attr, tool) in found {
            if attr == "absent" {
                assert!(tool.is_err());
            } else {
                assert!(Arc::ptr_eq(&tool?, &select(attr)?));
            }
        }
        // A failure is not kept, so it can be tried again.
        assert_eq!(tools.slots().len(), 2);
        Ok(())
    }

    #[test]
    fn evaluated_lock_binds_source_system_attribute_and_version() -> Result<()> {
        let bytes = archive("rolling");
        let hash = format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(&bytes)));
        let source = LargeSource::verify(&bytes, &hash)?;
        let tools = Tools::new();
        let resolve = |name, version, url| {
            from_tool(
                tools.select(&source, "x86_64-linux", name)?,
                "linux-x64",
                version,
                url,
            )
        };
        let output = resolve("d", None, None)?;
        assert_eq!(output.version(), "rolling");
        let mut lock = output.lock();
        assert!(lock.url.is_none());
        assert_eq!(lock.checksum, Some(checksum(&hash)?));
        check_pin(Some(&lock), PREFIX)?;
        resolve("d", Some("rolling"), None)?.check_lock(Some(&lock))?;
        assert!(resolve("d", Some("roll"), None).is_err());
        assert!(
            resolve("alias", None, None)?
                .check_lock(Some(&lock))
                .is_err()
        );
        let changed = resolve("d", None, Some("https://example.invalid/source".into()))?;
        assert!(changed.check_lock(Some(&lock)).is_err());
        let other = from_tool(
            tools.select(&source, "aarch64-darwin", "d")?,
            "macos-arm64",
            None,
            None,
        )?;
        assert!(other.check_lock(Some(&lock)).is_err());
        lock.nix_record = Some(format!("{PREFIX}{}", "0".repeat(64)));
        assert!(output.check_lock(Some(&lock)).is_err());
        lock.checksum = Some(format!("sha256:{}", "0".repeat(64)));
        assert!(replay(Source::Hosted, Some(&lock)).is_err());
        Ok(())
    }

    #[test]
    fn only_unlocked_automatic_lookups_can_change_sources() -> Result<()> {
        let lock = Output::lookup("jq", "linux-x64")?.lock();
        let automatic = Source::from_index(None)?;
        assert!(automatic.allows_fallback(None));
        assert!(!automatic.allows_fallback(Some(&lock)));
        for name in ["hosted", "nixpkgs"] {
            assert!(!Source::from_index(Some(name.as_ref()))?.allows_fallback(None));
        }
        assert!(Source::from_index(Some("".as_ref())).is_err());
        assert!(fallback::<()>(&Err(hosted::Absent.into())));
        assert!(fallback::<()>(&Err(MissingVersion.into())));
        assert!(fallback::<()>(&Err(hosted::Unavailable.into())));
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(!fallback::<()>(&Err(missing.into())));
        Ok(())
    }

    #[test]
    fn explicit_and_automatic_selections_do_not_override_catalog_locks() -> Result<()> {
        let lock = Output::lookup("jq", "linux-x64")?.lock();
        assert!(replay(Source::Nixpkgs, None)?);
        assert!(!replay(Source::Hosted, None)?);
        assert!(!replay(Source::Hosted, Some(&lock))?);
        assert!(replay(Source::Nixpkgs, Some(&lock)).is_err());
        assert!(!fallback::<()>(&Err(super::super::unsupported(
            "jq",
            "linux-x64"
        ))));
        Ok(())
    }
}
