//! The source SRI is the artifact checksum. The record also binds the
//! attribute, system, derivation, output, version and predicted main program.
use super::super::{hosted, nixpkgs};
use super::{CatalogVersions, Output, PlatformInfo, Record, Source, check_pin, target};
use base64::{Engine, prelude::BASE64_STANDARD};
use eyre::{Result, ensure, eyre};
use mise_pkg::nix::nixpkgs::select_tool;
use sha2::{Digest, Sha256};

pub(super) const PREFIX: &str = "nixpkgs-v1-sha256:";

pub(super) fn checksum(hash: &str) -> Result<String> {
    Ok(format!("sha256:{}", hex::encode(nixpkgs::digest(hash)?)))
}

pub(super) fn fallback<T>(lookup: &Result<T>) -> bool {
    lookup
        .as_ref()
        .is_err_and(|e| e.is::<hosted::Absent>() || e.is::<hosted::Unavailable>())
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
        ensure!(
            source != Source::Embedded,
            "cannot replay a nixpkgs lock from the embedded catalog"
        );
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
        let select = |source: &mise_pkg::nix::nixpkgs::LargeSource<'_>| -> Result<_> {
            Ok(select_tool(source, system, &attr)?)
        };
        if let Some(source) = source {
            Ok((source.with_source(select)?, source.url()))
        } else {
            let tool = nixpkgs::with_source(select)?;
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
    tool: mise_pkg::nix::nixpkgs::Tool,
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
        source: Source::Nixpkgs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mise_pkg::nix::nixpkgs::LargeSource;

    fn archive() -> Vec<u8> {
        let mut nar = Vec::new();
        let module = r#"{ system, ... }: let d = derivation {
          inherit system; name = "sample"; builder = "/unused"; outputs = [ "out" "bin" ];
        } // { version = "rolling"; meta.mainProgram = "sample"; };
        in { inherit d; alias = d; }"#;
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
            module,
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
    fn evaluated_lock_binds_source_system_attribute_and_version() -> Result<()> {
        let bytes = archive();
        let hash = format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(&bytes)));
        let source = LargeSource::verify(&bytes, &hash)?;
        let select = |name, version| {
            from_tool(
                select_tool(&source, "x86_64-linux", name)?,
                "linux-x64",
                version,
                None,
            )
        };
        let output = select("d", None)?;
        assert_eq!(output.version(), "rolling");
        let mut lock = output.lock();
        assert!(lock.url.is_none());
        assert_eq!(lock.checksum, Some(checksum(&hash)?));
        check_pin(Some(&lock), PREFIX)?;
        select("d", Some("rolling"))?.check_lock(Some(&lock))?;
        assert!(select("d", Some("roll")).is_err());
        assert!(select("alias", None)?.check_lock(Some(&lock)).is_err());
        let other = from_tool(
            select_tool(&source, "aarch64-darwin", "d")?,
            "macos-arm64",
            None,
            None,
        )?;
        assert!(other.check_lock(Some(&lock)).is_err());
        assert!(replay(Source::Embedded, Some(&lock)).is_err());
        lock.nix_record = Some(format!("{PREFIX}{}", "0".repeat(64)));
        assert!(output.check_lock(Some(&lock)).is_err());
        lock.checksum = Some(format!("sha256:{}", "0".repeat(64)));
        assert!(replay(Source::Hosted, Some(&lock)).is_err());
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
