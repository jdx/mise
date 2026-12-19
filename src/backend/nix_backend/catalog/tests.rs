use super::*;
use mise_pkg::nix::catalog::Manifest;

// Synthetic v2 rows signed offline with the test seed [42; 32]. The verifier
// gets its own fixed key and digests, independent of the bytes under test.
const KEY: &str = "197f6b23e16c8532c6abc838facd5ea789be0c76b2920334039bfa8b3d368d61";
const SIGNATURE: &str = concat!(
    "99980daf54be1a204c9400646a8389ac81ed056deb75d5d719a5a4e54795236f",
    "8678bf5ef8707b491ede6ade5e7066ec2c5ad2e9699b49d40499104cd76ea603",
);
const MANIFEST: &[u8] = concat!(
    r#"{"format":"mise-pkg-index-v2","shards":["#,
    r#"{"tool":"jq","system":"aarch64-darwin","sha256":"fcc3fad9753b6a206eb3bb35391b086e8525b16eece984edc977a369195b28dd"},"#,
    r#"{"tool":"jq","system":"x86_64-linux","sha256":"54683411142fa60b79bd83725f4f3d7ca33a28c29816794797b07e38b2a5b70d"}]}"#,
).as_bytes();

fn decode<const N: usize>(s: &str) -> [u8; N] {
    let mut bytes = [0; N];
    hex::decode_to_slice(s, &mut bytes).unwrap();
    bytes
}

fn fixture_shard(system: &str) -> Vec<u8> {
    let digit = if system == "x86_64-linux" { "1" } else { "2" };
    let row: InstallRecord = serde_json::from_value(serde_json::json!({
        "resolution": {
            "tool": "jq", "version": "test", "system": system,
            "flake": { "type": "github", "owner": "fixture", "repo": "tools", "rev": "a".repeat(40) },
            "attr": "jq", "output": "bin",
            "store_path": format!("/nix/store/{}-jq-test", digit.repeat(32)),
        },
        "narinfo_sha256": digit.repeat(64),
        "max_prefix_bytes": 45,
    })).unwrap();
    serde_json::to_vec(&[row]).unwrap()
}

impl Output {
    pub(in crate::backend::nix_backend) fn lookup(name: &str, platform: &str) -> Result<Self> {
        let (platform, system) = target(name, platform)?;
        let manifest = Manifest::verify(MANIFEST, &decode(SIGNATURE), &decode(KEY))?;
        let shard = manifest.open(name, system, &fixture_shard(system))?;
        Self::select(name, platform, None, &shard)
    }

    fn indexed(&self) -> &InstallRecord {
        match &self.record {
            Record::Indexed(record) => record,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn signed_rows(rows: Vec<InstallRecord>, mark: Option<&str>) -> Result<Shard> {
    use ed25519_dalek::{Signer, SigningKey};
    let bundle = mise_pkg_index::generate_install_with_preference(rows, |r| {
        mark == Some(r.resolution.version.as_str())
    })?;
    let key = SigningKey::from_bytes(&[42; 32]);
    let manifest = Manifest::verify(
        &bundle.manifest,
        &key.sign(&bundle.manifest).to_bytes(),
        &decode(KEY),
    )?;
    let hash = manifest.digest("jq", "x86_64-linux").unwrap();
    Ok(manifest.open("jq", "x86_64-linux", &bundle.shards[hash])?)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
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
    for platform in ["linux-x64", "macos-arm64"] {
        let selected = Output::lookup("jq", platform)?;
        let record = selected.indexed();
        assert_eq!(selected.version(), "test");
        assert_eq!(record.resolution.output, "bin");
        assert_eq!(record.max_prefix_bytes, 45);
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
fn rejects_changed_manifest_or_substituted_shard() -> Result<()> {
    let signature = decode(SIGNATURE);
    let key = decode(KEY);
    let mut changed = MANIFEST.to_vec();
    changed.push(b' ');
    assert!(Manifest::verify(&changed, &signature, &key).is_err());
    assert!(Manifest::verify(MANIFEST, &[0; 64], &key).is_err());
    assert!(Manifest::verify(MANIFEST, &signature, &[0; 32]).is_err());
    let manifest = Manifest::verify(MANIFEST, &signature, &key)?;
    let bytes = fixture_shard("aarch64-darwin");
    assert!(manifest.open("jq", "x86_64-linux", &bytes).is_err());
    Ok(())
}
