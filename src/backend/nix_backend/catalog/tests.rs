use super::*;

impl Output {
    fn indexed(&self) -> &InstallRecord {
        match &self.record {
            Record::Indexed(record) => record,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Record::Native(_) => panic!("expected embedded record"),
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
        url.replace("m3y", "e3y"),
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
    use ed25519_dalek::{Signer, SigningKey};
    let row = Output::lookup("jq", "linux-x64")?.indexed().clone();
    let rows = ["1.8", "2.0", "2.0.1", "2.1", "edge"]
        .into_iter()
        .map(|version| {
            let mut record = row.clone();
            record.resolution.version = version.to_owned();
            record
        })
        .collect();
    let bundle = mise_pkg_index::generate_install_with_preference(rows, |r| {
        mark == Some(r.resolution.version.as_str())
    })?;
    let key = SigningKey::from_bytes(&[42; 32]);
    let manifest = Manifest::verify(
        &bundle.manifest,
        &key.sign(&bundle.manifest).to_bytes(),
        &key.verifying_key().to_bytes(),
    )?;
    let hash = manifest.digest("jq", "x86_64-linux").unwrap();
    Ok(manifest.open("jq", "x86_64-linux", &bundle.shards[hash])?)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn signed_preference_and_exact_versions_are_independent() -> Result<()> {
    use super::super::{BackendArg, NixBackend};
    use crate::backend::find_match_in_list;
    let backend = NixBackend::from_arg(BackendArg::new("jq".into(), Some("nix:jq".into())));
    let select = |shard: &Shard, version: Option<&str>| {
        Output::select(Source::Embedded, "jq", "linux-x64", version, shard)
    };
    let listing = |shard| Output::listing(Source::Embedded, "jq", "linux-x64", shard);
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
        let record = selected.indexed();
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
    let mut changed = MANIFEST.to_vec();
    changed.push(b' ');
    assert!(Manifest::verify(&changed, SIGNATURE, PUBLIC_KEY).is_err());
    let manifest = Manifest::verify(MANIFEST, SIGNATURE, PUBLIC_KEY)?;
    let bytes = Shards::get("aarch64-darwin/jq.shard").unwrap().data;
    assert!(manifest.open("jq", "x86_64-linux", &bytes).is_err());
    Ok(())
}
