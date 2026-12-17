use super::*;

#[test]
fn data_path_fits_exactly_or_links_to_an_owned_short_store() -> Result<()> {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let data = tmp.path().canonicalize()?;
    let path = data.join("nix");
    let limit = path.as_os_str().len();
    assert!(prefer_data_path(&data, limit));
    assert!(!prefer_data_path(&data, limit - 1));
    let root = data.join(".mpkg");
    create_root(&root, &data, false)?;
    link_short_root(&data, &root)?;
    link_short_root(&data, &root)?;
    assert_eq!(path.read_link()?, root);
    assert!(!prefer_data_path(&data, limit));
    let alias = data.join("alias");
    symlink(&data, &alias)?;
    check_existing(&root, &alias, false)?;
    assert!(check_existing(&root, &root, true).is_err());
    fs::remove_file(&path)?;
    fs::write(&path, "other")?;
    link_short_root(&data, &root)?;
    assert_eq!(fs::read(&path)?, b"other");
    Ok(())
}

#[test]
fn only_a_marked_private_store_belongs_to_this_data_directory() -> Result<()> {
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let data = root.path();
    assert!(!owned_by_mise(root.path(), data));
    let marker = root.path().join(".mise-data");
    fs::write(&marker, data.canonicalize()?.as_os_str().as_bytes())?;
    assert!(owned_by_mise(root.path(), data));
    assert!(!owned_by_mise(root.path(), Path::new("/home/test/else")));
    fs::rename(&marker, root.path().join("other"))?;
    symlink("other", &marker)?;
    assert!(!owned_by_mise(root.path(), data));
    Ok(())
}

#[test]
fn root_must_be_absolute_and_outside_nix() -> Result<()> {
    for bad in [
        "",
        ".",
        "/",
        "relative",
        "/nix",
        "/nix/store",
        "/mise/../nix",
        "/with space",
    ] {
        assert!(validate_root(Path::new(bad)).is_err(), "{bad}");
    }
    validate_root(Path::new("/mise"))?;
    Ok(())
}

#[test]
fn publication_excludes_removal_but_allows_parallel_installs() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let data = tmp.path().canonicalize()?;
    let first = lock_publication(&data)?;
    let second = open_directory(&data)?;
    second.try_lock_shared()?;
    let removal = open_directory(&data)?;
    drop(second);
    assert!(matches!(
        removal.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(first);
    removal.try_lock()?;
    Ok(())
}
