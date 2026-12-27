use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

#[test]
fn only_builds_reuse_a_signed_output() -> Result<()> {
    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let root = temp.path().canonicalize()?;
    let package = resolve(Installable::Package("tool"))?;
    let app = resolve_app(Some("demo"))?;
    let logical = &package.closure.outputs()["bin"];
    let cache = Cache::signed(logical)?;
    let client = &cache.client;
    // An ordinary app receipt has no build hint and must remain readable.
    let host = stage(&app, &root, client, false, None, |key| cache.fetch(key))?;
    let build = || build::realize(&package, "bin", &root, client, true, None, no_fetch);
    let built = build()?;
    let reused = build()?;
    let prefix = built.parent().unwrap();
    if output::retained::supported(prefix) {
        assert_eq!(built, reused);
        let inode = built.join("bin/file").metadata()?.ino();
        assert_eq!(build()?.join("bin/file").metadata()?.ino(), inode);
        assert_eq!(fs::read_dir(&root)?.count(), 3);
    } else {
        assert_ne!(built, reused);
    }
    let second = stage(&app, &root, client, true, None, no_fetch)?;
    assert!(!host.program.starts_with(prefix));
    assert!(!second.program.starts_with(prefix));
    assert_ne!(host.program, second.program);
    let store = fs::File::open(root.join("runtime/store"))?;
    drop(host);
    assert!(matches!(
        store.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    drop(second);
    store.try_lock()?;
    assert!(built.join("bin/file").is_file());
    crate::file::remove_all(root)?;
    Ok(())
}

#[test]
fn concurrent_builds_publish_one_signed_output() -> Result<()> {
    use std::sync::Barrier;

    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let root = temp.path().canonicalize()?;
    let package = resolve(Installable::Package("tool"))?;
    let cache = Cache::signed(&package.closure.outputs()["bin"])?;
    let start = Barrier::new(2);
    let build = || {
        start.wait();
        build::realize(&package, "bin", &root, &cache.client, false, None, |key| {
            // Check the writer lock even if the scheduler runs one build to completion.
            let runtime = fs::File::open(root.join("runtime"))?;
            assert!(matches!(
                runtime.try_lock_shared(),
                Err(fs::TryLockError::WouldBlock)
            ));
            cache.fetch(key)
        })
    };
    let (first, second) = std::thread::scope(|scope| {
        let worker = scope.spawn(build);
        (build(), worker.join().unwrap())
    });
    let (first, second) = (first?, second?);
    assert!(first.join("bin/file").is_file());
    assert!(second.join("bin/file").is_file());
    if output::retained::supported(first.parent().unwrap()) {
        assert_eq!(first, second);
        assert_eq!(root.read_dir()?.count(), 2); // runtime and one retained copy
        let replay = build::realize(&package, "bin", &root, &cache.client, true, None, no_fetch)?;
        assert_eq!(replay, first);
    } else {
        assert_ne!(first, second);
    }
    crate::file::remove_all(root)?;
    Ok(())
}

#[test]
fn reject_changed_build_without_fetching_repairing_or_removing_it() -> Result<()> {
    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let root = temp.path().canonicalize()?;
    let package = resolve(Installable::Package("tool"))?;
    let logical = &package.closure.outputs()["bin"];
    let signed = Cache::signed(logical)?;
    let built = build::realize(&package, "bin", &root, &signed.client, false, None, |key| {
        signed.fetch(key)
    })?;
    let prefix = built.parent().unwrap();
    if !output::retained::supported(prefix) {
        crate::file::remove_all(root)?;
        return Ok(());
    }
    let build = || {
        build::realize(
            &package,
            "bin",
            &root,
            &signed.client,
            false,
            None,
            no_fetch,
        )
    };
    let slot = prefix.parent().unwrap();
    let key = hex::encode(Sha256::digest(format!("output:{logical}")));
    let metadata = root.join("runtime").join(format!("{key}.json"));
    let receipt = fs::read(&metadata)?;
    let mut invalid: serde_json::Value = serde_json::from_slice(&receipt)?;
    for id in [
        serde_json::json!(".."),
        serde_json::json!("a/b"),
        serde_json::Value::Null,
    ] {
        invalid["build_id"] = id;
        fs::write(&metadata, serde_json::to_vec(&invalid)?)?;
        assert!(build().is_err());
    }
    fs::write(&metadata, receipt)?;
    let marker = slot.join(".mise-flake-build");
    fs::write(&marker, "other")?;
    assert!(build().is_err());
    fs::write(&marker, logical)?;
    let moved = root.join("moved");
    fs::rename(slot, &moved)?;
    assert!(build().is_err());
    symlink(&moved, slot)?;
    assert!(build().is_err());
    assert!(slot.is_symlink());
    fs::remove_file(slot)?;
    fs::rename(&moved, slot)?;
    assert_eq!(build()?, built);
    let file = built.join("bin/file");
    let mut bytes = fs::read(&file)?;
    bytes[1] ^= 1;
    // Outputs are read-only. Change the contents but keep the mode, so only
    // the contents differ.
    let mode = fs::metadata(&file)?.permissions().mode();
    fs::set_permissions(&file, fs::Permissions::from_mode(mode | 0o200))?;
    fs::write(&file, &bytes)?;
    fs::set_permissions(&file, fs::Permissions::from_mode(mode))?;
    assert!(build().is_err());
    assert_eq!(fs::read(file)?, bytes);
    assert_eq!(root.read_dir()?.count(), 2);
    crate::file::remove_all(root)?;
    Ok(())
}

#[test]
fn only_attributes_the_host_assigns_replay_a_retained_build() -> Result<()> {
    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let root = temp.path().canonicalize()?;
    let package = resolve(Installable::Package("tool"))?;
    let signed = Cache::signed(&package.closure.outputs()["bin"])?;
    let build = |offline| {
        build::realize(
            &package,
            "bin",
            &root,
            &signed.client,
            offline,
            None,
            |key| signed.fetch(key),
        )
    };
    let built = build(false)?;
    let file = built.join("bin/file");
    let label = |name: &str| -> Result<bool> {
        let mode = fs::metadata(&file)?.permissions().mode();
        fs::set_permissions(&file, fs::Permissions::from_mode(mode | 0o200))?;
        let set = rustix::fs::setxattr(&file, name, b"1", rustix::fs::XattrFlags::empty());
        fs::set_permissions(&file, fs::Permissions::from_mode(mode))?;
        Ok(set.is_ok())
    };
    if !output::retained::supported(built.parent().unwrap()) {
        crate::file::remove_all(root)?;
        return Ok(());
    }
    // macOS can give a file a provenance attribute that no NAR can
    // authenticate. Replay into a fresh prefix and leave the old one.
    #[cfg(target_os = "macos")]
    if label("com.apple.provenance")? {
        let replayed = build(true)?;
        assert_ne!(replayed, built);
        assert!(file.is_file());
        assert_eq!(build(true)?, replayed);
        crate::file::remove_all(root)?;
        return Ok(());
    }
    // Any other attribute is a change to the copy. Never replace it.
    if label("user.mise-test")? {
        let err = build(true).unwrap_err();
        assert!(
            format!("{err:#}").contains("extended attributes"),
            "{err:#}"
        );
        assert!(file.is_file());
    }
    crate::file::remove_all(root)?;
    Ok(())
}

#[test]
fn a_signed_build_that_another_version_relocated_is_relocated_again_once() -> Result<()> {
    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let root = temp.path().canonicalize()?;
    let package = resolve(Installable::Package("tool"))?;
    let logical = &package.closure.outputs()["bin"];
    let signed = Cache::signed(logical)?;
    let mut built = build::realize(&package, "bin", &root, &signed.client, false, None, |key| {
        signed.fetch(key)
    })?;
    if !output::retained::supported(built.parent().unwrap()) {
        crate::file::remove_all(root)?;
        return Ok(());
    }
    let key = hex::encode(Sha256::digest(format!("output:{logical}")));
    let metadata = root.join("runtime").join(format!("{key}.json"));
    for version in [Some(jdix_relocate::TRANSFORM_VERSION - 1), None] {
        let mut receipt: serde_json::Value = serde_json::from_slice(&fs::read(&metadata)?)?;
        let fields = receipt.as_object_mut().unwrap();
        // Before jdix recorded it, there was no version.
        fields.remove("transform_version").unwrap();
        fields.extend(version.map(|version| ("transform_version".to_owned(), version.into())));
        fs::write(&metadata, serde_json::to_vec(&receipt)?)?;
        let build = || build::realize(&package, "bin", &root, &signed.client, true, None, no_fetch);
        let again = build()?;
        assert_ne!(again, built);
        assert!(built.join("bin/file").is_file());
        assert_eq!(build()?, again);
        built = again;
    }
    crate::file::remove_all(root)?;
    Ok(())
}
