use super::*;
use jdix_index::Bundle;
use jdix_lib::nix::catalog::Index;

// Synthetic v2 rows for both supported systems.
fn fixture_row(system: &str) -> InstallRecord {
    let digit = if system == "x86_64-linux" { "1" } else { "2" };
    serde_json::from_value(serde_json::json!({
        "resolution": {
            "tool": "jq", "version": "test", "system": system,
            "flake": { "type": "github", "owner": "fixture", "repo": "tools", "rev": "a".repeat(40) },
            "attr": "jq", "output": "bin",
            "store_path": format!("/nix/store/{}-jq-test", digit.repeat(32)),
        },
        "narinfo_sha256": digit.repeat(64),
        "max_prefix_bytes": 45,
    }))
    .unwrap()
}

fn fixture_bundle() -> Bundle {
    jdix_index::generate_install(vec![
        fixture_row("x86_64-linux"),
        fixture_row("aarch64-darwin"),
    ])
    .unwrap()
}

impl Output {
    pub(in crate::backend::nix_backend) fn lookup(name: &str, platform: &str) -> Result<Self> {
        let (platform, system) = target(name, platform)?;
        let shard = fixture_bundle().shard(name, system)?;
        Self::select(name, platform, None, &shard)
    }

    fn indexed(&self) -> &InstallRecord {
        match &self.record {
            Record::Indexed(record) => record,
            #[cfg(nix_store)]
            Record::Native(_) => panic!("expected indexed record"),
        }
    }
}

#[test]
fn hosted_check_requires_complete_digests_and_a_canonical_cache_url() {
    let mut pin = Output::lookup("jq", "linux-x64").unwrap().lock();
    assert!(check_hosted_pin(None).is_err());
    check_hosted_pin(Some(&pin)).unwrap();
    let url = pin.url.take().unwrap();
    check_hosted_pin(Some(&pin)).unwrap();
    for bad in [
        format!("{url}?other"),
        url.replace(".org/", ".org//"),
        url.replacen("111", "e11", 1),
    ] {
        pin.url = Some(bad);
        assert!(check_hosted_pin(Some(&pin)).is_err());
    }
    pin.url = None;
    let checksum = pin.checksum.take();
    assert!(check_hosted_pin(Some(&pin)).is_err());
    pin.checksum = Some("sha256:abcd".into());
    assert!(check_hosted_pin(Some(&pin)).is_err());
    pin.checksum = checksum;
    pin.nix_record = Some(format!("v1-sha256:{}", "z".repeat(64)));
    assert!(check_hosted_pin(Some(&pin)).is_err());
}

#[cfg(nix_store)]
fn signed_shard(mark: Option<&str>) -> Result<Shard> {
    let row = Output::lookup("jq", "linux-x64")?.indexed().clone();
    let rows = ["1.8", "2.0", "2.0.1", "2.1", "edge"]
        .into_iter()
        .map(|version| {
            let mut record = row.clone();
            record.resolution.version = version.to_owned();
            record
        })
        .collect();
    signed_rows(rows, mark)
}

#[cfg(nix_store)]
fn signed_rows(rows: Vec<InstallRecord>, mark: Option<&str>) -> Result<Shard> {
    let bundle = jdix_index::generate_install_with_preference(rows, |r| {
        mark == Some(r.resolution.version.as_str())
    })?;
    // The test bundle is consistent by construction; the shard comes out
    // through its own root, bucket and shard digests.
    Ok(bundle.shard("jq", "x86_64-linux")?)
}

#[cfg(nix_store)]
#[test]
fn exact_miss_requires_a_usable_shard_and_an_absent_version() -> Result<()> {
    let missing =
        |shard: &Shard, version| Output::missing_version("jq", "linux-x64", version, shard);
    for mark in [Some("edge"), None] {
        let shard = signed_shard(mark)?;
        assert!(missing(&shard, "opaque-release")?);
        assert!(!missing(&shard, "edge")?);
        assert!(!missing(&shard, "latest")?);
    }

    let row = Output::lookup("jq", "linux-x64")?.indexed().clone();
    let mut dev = row.clone();
    dev.resolution.version = "opaque-release".into();
    dev.resolution.output = "dev".into();
    let partial = signed_rows(vec![row.clone(), dev.clone()], Some("test"))?;
    assert!(!missing(&partial, "opaque-release")?);
    let invalid = signed_rows(vec![row, dev], Some("opaque-release"))?;
    assert!(missing(&invalid, "other").is_err());
    assert_eq!(
        Output::select("jq", "linux-x64", Some("test"), &invalid)?.version(),
        "test"
    );
    Ok(())
}

#[cfg(nix_store)]
#[test]
fn signed_preference_and_exact_versions_are_independent() -> Result<()> {
    use super::super::{BackendArg, NixBackend};
    use crate::backend::find_match_in_list;
    let backend = NixBackend::from_arg(BackendArg::new("jq".into(), Some("nix:jq".into())));
    let select =
        |shard: &Shard, version: Option<&str>| Output::select("jq", "linux-x64", version, shard);
    let listing = |shard| Output::listing("jq", "linux-x64", shard);
    let first = signed_shard(Some("2.0"))?;
    let latest = select(&first, None)?;
    assert_eq!(latest.version(), "2.0");
    assert_eq!(listing(&first)?.versions.len(), 5);
    assert_eq!(
        backend.catalog_matches(listing(&first)?, "1.8", true)?,
        ["1.8"]
    );
    assert_eq!(
        backend.catalog_matches(listing(&first)?, "1", true)?,
        ["1.8"]
    );
    assert_eq!(
        backend
            .catalog_matches(listing(&first)?, "2", true)?
            .last()
            .unwrap(),
        "2.0"
    );
    assert_eq!(
        backend.catalog_matches(listing(&first)?, "latest", true)?,
        ["2.0"]
    );

    let changed = signed_shard(Some("edge"))?;
    let other = select(&changed, None)?;
    assert_eq!(other.version(), "edge");
    assert_eq!(
        backend.catalog_matches(listing(&changed)?, "latest", true)?,
        ["edge"]
    );
    assert!(
        backend
            .catalog_matches(listing(&changed)?, "2", true)
            .is_err()
    );
    assert_eq!(
        backend.catalog_matches(listing(&changed)?, "2.0", true)?,
        ["2.0"]
    );
    let point_release = signed_shard(Some("2.0.1"))?;
    assert_eq!(
        backend.catalog_matches(listing(&point_release)?, "latest", true)?,
        ["2.0.1"]
    );
    let unmarked = signed_shard(None)?;
    assert!(select(&unmarked, None).is_err());
    let lock = latest.lock();
    for shard in [&first, &changed, &point_release, &unmarked] {
        let matches = backend.catalog_matches(listing(shard)?, "2.0", true)?;
        let version = find_match_in_list(&matches, "2.0").expect("exact release matches");
        assert_eq!(version, "2.0");
        select(shard, Some(&version))?.check_lock(Some(&lock))?;
    }
    assert_eq!(
        backend.catalog_matches(listing(&unmarked)?, "edge", true)?,
        ["edge"]
    );
    assert_eq!(
        backend.catalog_matches(listing(&unmarked)?, "1", true)?,
        ["1.8"]
    );
    assert!(
        backend
            .catalog_matches(listing(&unmarked)?, "2", true)
            .is_err()
    );
    assert!(
        backend
            .catalog_matches(listing(&unmarked)?, "latest", true)
            .is_err()
    );
    Ok(())
}

#[test]
fn latest_requires_a_preferred_tool_output() -> Result<()> {
    let mut row = Output::lookup("jq", "linux-x64")?.indexed().clone();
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
fn signed_rows_are_bound_to_their_tool_and_platform() -> Result<()> {
    for platform in ["linux-x64", "linux-x64-musl", "macos-arm64"] {
        let selected = Output::lookup("jq", platform)?;
        let record = selected.indexed();
        assert_eq!(selected.version(), "test");
        assert_eq!(record.resolution.output, "bin");
        assert_eq!(record.max_prefix_bytes, 45);
    }
    for (name, platform) in [
        ("jq", "linux-arm64"),
        ("jq", "linux-arm64-musl"),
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
    let mut changed = serde_json::to_value(selected.indexed())?;
    changed["resolution"]["flake"]["rev"] = "0123456789012345678901234567890123456789".into();
    assert_ne!(identity(&serde_json::from_value(changed)?)?, original);
    let mut record = selected.indexed().clone();
    record.max_prefix_bytes -= 1;
    selected.identity = identity(&record)?;
    assert_ne!(selected.identity, original);
    assert!(selected.check_lock(Some(&lock)).is_err());
    Ok(())
}

#[test]
fn rejects_changed_root_or_substituted_shard() -> Result<()> {
    let bundle = fixture_bundle();
    let sha256 = bundle.root_sha256();
    let mut changed = bundle.root.clone();
    changed.push(b' ');
    assert!(Index::open(&changed, &sha256).is_err());
    assert!(Index::open(&bundle.root, &"0".repeat(64)).is_err());
    let index = Index::open(&bundle.root, &sha256)?;
    let bucket = index.open_bucket("jq", &bundle.buckets[index.bucket_sha256("jq")])?;
    let darwin = bucket.digest("jq", "aarch64-darwin")?.unwrap();
    assert!(
        bucket
            .open("jq", "x86_64-linux", &bundle.shards[darwin])
            .is_err()
    );
    Ok(())
}

#[test]
fn an_unevaluated_entry_has_nothing_left_to_download() {
    let hex = "0".repeat(64);
    let entry = PlatformInfo {
        url: Some("https://example.com/nixpkgs".into()),
        checksum: Some(format!("sha256:{hex}")),
        nix_record: Some(format!("nixpkgs-v1-sha256:{hex}")),
        ..Default::default()
    };
    assert_eq!(unevaluated(&entry), Some(entry.clone()));
    let build = PlatformInfo {
        nix_record: Some(format!("nixpkgs-build-v1-sha256:{hex}")),
        ..entry.clone()
    };
    assert_eq!(unevaluated(&build), Some(build.clone()));
    let more = PlatformInfo {
        additional_artifacts: vec![Default::default()],
        ..entry.clone()
    };
    assert_eq!(unevaluated(&more), Some(entry.clone()));
    for checksum in [None, Some("md5:00".to_string())] {
        let weak = PlatformInfo {
            checksum,
            ..entry.clone()
        };
        assert_eq!(unevaluated(&weak), None);
        assert_eq!(unevaluated(&PlatformInfo { url: None, ..weak }), None);
    }
}

#[tokio::test]
async fn a_look_up_that_the_end_of_mise_cancels_is_no_failure() {
    assert_eq!(answer(tokio::spawn(async { Ok(1) })).await.unwrap(), 1);
    let failed = tokio::spawn(async { Err::<(), _>(jdx_err::err!("why")) });
    assert_eq!(answer(failed).await.unwrap_err().to_string(), "why");
    let task = tokio::spawn(std::future::pending::<Result<()>>());
    task.abort();
    let waited = tokio::time::timeout(std::time::Duration::from_millis(200), answer(task));
    assert!(waited.await.is_err());
}
