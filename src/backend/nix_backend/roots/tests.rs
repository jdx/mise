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
fn evaluated_root_preserves_the_catalog_path_in_either_order() -> Result<()> {
    for evaluated_first in [true, false] {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let data = tmp.path().canonicalize()?;
        let catalog = data.join("nix");
        let limit = catalog.as_os_str().len();
        let evaluated = data.join(".mpkg");
        assert!(evaluated.as_os_str().len() > limit);
        if evaluated_first {
            drop(open_root(&evaluated, &data, true)?);
        }
        assert!(prefer_data_path(&data, limit));
        let store = open_root(&catalog, &data, true)?;
        if !evaluated_first {
            drop(open_root(&evaluated, &data, true)?);
        }
        check_locked_directory(&store, &catalog)?;
        assert!(prefer_data_path(&data, limit));
    }
    Ok(())
}

#[test]
fn a_link_that_another_first_install_makes_meanwhile_is_no_error() -> Result<()> {
    let data_dir = || {
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
    };
    // Whether the root behind the link is one that mise may use.
    for is_ours in [true, false] {
        let tmp = data_dir()?;
        let data = tmp.path().canonicalize()?;
        let (path, short) = (data.join("nix"), data.join(".mpkg"));
        let limit = path.as_os_str().len();
        let choices = std::cell::Cell::new(0);
        let opened = open_selected(&data, || {
            choices.set(choices.get() + 1);
            if !prefer_data_path(&data, limit) {
                return Ok(short.clone());
            }
            // The other install comes in right after this one has made its choice.
            if is_ours {
                create_root(&short, &data, false)?;
            } else {
                fs::create_dir(&short)?;
                fs::set_permissions(&short, fs::Permissions::from_mode(0o777))?;
            }
            link_short_root(&data, &short)?;
            Ok(path.clone())
        });
        assert_eq!(choices.get(), 2);
        assert_eq!(path.read_link()?, short);
        if is_ours {
            assert_eq!(opened?.0, short);
        } else {
            assert!(opened.is_err());
            assert!(short.read_dir()?.next().is_none());
        }
    }
    // Any other failure is final.
    let tmp = data_dir()?;
    let data = tmp.path().canonicalize()?;
    fs::write(data.join("nix"), "other")?;
    let choices = std::cell::Cell::new(0);
    let opened = open_selected(&data, || {
        choices.set(choices.get() + 1);
        Ok(data.join("nix"))
    });
    assert!(opened.is_err());
    assert_eq!(choices.get(), 1);
    Ok(())
}

#[test]
fn a_link_that_appears_while_a_root_is_checked_is_no_error() -> Result<()> {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let data = tmp.path().canonicalize()?;
    let (path, short) = (data.join("nix"), data.join(".mpkg"));
    create_root(&short, &data, false)?;
    // As `select_root` does, without creating or opening anything.
    let chosen = or_again(&data, || {
        let free = prefer_data_path(&data, path.as_os_str().len());
        link_short_root(&data, &short)?;
        let root = if free { &path } else { &short };
        check_existing(root, &data, false)?;
        Ok(root.clone())
    });
    assert_eq!(chosen?, short);
    Ok(())
}

#[test]
fn evaluated_root_does_not_replace_or_authorize_a_foreign_link() -> Result<()> {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let data = tmp.path().canonicalize()?;
    let foreign = data.join("foreign");
    fs::create_dir(&foreign)?;
    symlink(&foreign, data.join("nix"))?;
    let _guard = open_root(&data.join(".mpkg"), &data, true)?;
    assert!(!prefer_data_path(&data, usize::MAX));
    assert_eq!(data.join("nix").read_link()?, foreign);
    assert!(foreign.read_dir()?.next().is_none());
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

#[test]
fn custom_parent_aliases_must_be_trusted_throughout() -> Result<()> {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let base = tmp.path().canonicalize()?;
    let alias = base.join("alias");
    let real = base.join("real");
    fs::create_dir(&real)?;
    fs::set_permissions(&real, fs::Permissions::from_mode(0o700))?;
    symlink("real", &alias)?;
    let path = alias.join("root");
    assert_eq!(resolve_root(&path)?, real.join("root"));
    assert!(validate_root(&path).is_err());
    assert!(resolve_root(&base.join("missing/root")).is_err());
    symlink("/nix", base.join("forbidden"))?;
    assert!(resolve_root(&base.join("forbidden/root")).is_err());
    symlink("loop", base.join("loop"))?;
    assert!(resolve_root(&base.join("loop/root")).is_err());
    symlink(&base, real.join("back"))?;
    fs::set_permissions(&real, fs::Permissions::from_mode(0o777))?;
    assert!(resolve_root(&alias.join("back/root")).is_err());
    Ok(())
}

#[test]
fn preview_checks_the_resolved_parent_without_creating_data() -> Result<()> {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let base = tmp.path().canonicalize()?;
    let real = base.join("real");
    fs::create_dir(&real)?;
    fs::set_permissions(&real, fs::Permissions::from_mode(0o700))?;
    symlink("real", base.join("alias"))?;
    let data = base.join("alias/a/b");
    let path = real.join("a/b/nix");
    let limit = path.as_os_str().len();
    assert_eq!(planned_data_root(&data, limit)?, Some(path));
    assert_eq!(planned_data_root(&data, limit - 1)?, None);
    assert_eq!(planned_data_root(&real.join("bad name"), usize::MAX)?, None);
    fs::set_permissions(&real, fs::Permissions::from_mode(0o777))?;
    assert_eq!(planned_data_root(&data, limit)?, None);
    assert!(!real.join("a").try_exists()?);
    symlink("missing", base.join("dangling"))?;
    assert!(planned_data_root(&base.join("dangling/d"), limit).is_err());
    Ok(())
}

#[test]
fn parent_components_must_resolve_before_creating_external_storage() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let project = root.join("project");
    fs::create_dir_all(project.join("sub"))?;
    symlink(project.join("sub"), root.join("alias"))?;

    assert!(outside_project(&project, &project.join("../new/cache"))?);
    assert!(outside_project(
        &project,
        &root.join("alias/../../external")
    )?);
    assert!(!outside_project(&project, &root.join("alias/../cache"))?);
    assert!(!outside_project(
        &project,
        &project.join("missing/../../external")
    )?);
    assert!(!project.join("missing").exists());
    Ok(())
}

#[test]
fn an_unsafe_parent_folder_says_what_is_wrong_and_how_to_fix_it() -> Result<()> {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let parent = tmp.path().canonicalize()?.join("shared");
    fs::create_dir(&parent)?;
    let root = parent.join("nix");
    for mode in [0o775, 0o757, 0o777] {
        fs::set_permissions(&parent, fs::Permissions::from_mode(mode))?;
        assert_eq!(
            validate_root(&root).unwrap_err().to_string(),
            format!(
                "other users can write to {path}, so a Nix store is not safe there. \
                 Run `chmod go-w {path}`, or use another folder",
                path = parent.display()
            )
        );
    }
    // What the message says is enough.
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755))?;
    validate_root(&root)?;
    fs::write(&root, "")?;
    assert_eq!(
        validate_root(&root.join("nix")).unwrap_err().to_string(),
        format!("{} is not a folder", root.display())
    );
    Ok(())
}

#[test]
fn a_store_of_another_data_directory_names_it() -> Result<()> {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let home = tmp.path().canonicalize()?;
    let (first, second, root) = (home.join("one"), home.join("two"), home.join(".mpkg"));
    fs::create_dir(&first)?;
    fs::create_dir(&second)?;
    create_root(&root, &first, false)?;
    let refusal = || {
        check_existing(&root, &second, false)
            .unwrap_err()
            .to_string()
    };
    let belongs = format!("belongs to the mise data in {}", first.display());
    assert!(refusal().contains(&belongs), "{}", refusal());
    check_existing(&root, &first, false)?;
    fs::remove_dir(&first)?;
    assert!(!refusal().contains(&belongs), "{}", refusal());
    Ok(())
}

#[test]
fn only_a_folder_without_a_marker_can_be_a_leftover() -> Result<()> {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let data = tmp.path().canonicalize()?;
    let root = data.join("it's");
    create_root(&root, &data, false)?;
    assert_eq!(leftover_hint(&root, &data.join("other")), None);
    fs::remove_file(root.join(".mise-data"))?;
    let hint = leftover_hint(&root, &data).unwrap();
    let path = root.display().to_string();
    let path = shell_words::quote(&path);
    assert!(hint.contains(&format!("chmod -R u+w {path} && rm -rf {path}")));
    // Never name a folder that has mise's data in it.
    assert_eq!(leftover_hint(&root, &root.join("data")), None);
    fs::create_dir(root.join("data"))?;
    let alias = data.join("alias");
    std::os::unix::fs::symlink(root.join("data"), &alias)?;
    assert_eq!(leftover_hint(&root, &alias), None);
    // Nor if that can't be checked.
    assert_eq!(leftover_hint(&root, &data.join("gone")), None);
    Ok(())
}

#[test]
fn a_data_folder_that_cannot_be_created_names_the_folder_above() -> Result<()> {
    // Root can write anywhere.
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let tmp = tempfile::tempdir()?;
    let share = tmp.path().join("share");
    fs::create_dir(&share)?;
    fs::set_permissions(&share, fs::Permissions::from_mode(0o500))?;
    let error = create_data(&share.join("mise/data"))
        .unwrap_err()
        .to_string();
    fs::set_permissions(&share, fs::Permissions::from_mode(0o700))?;
    assert!(
        error.ends_with(&format!("no permission to write in {}", share.display())),
        "{error}"
    );
    create_data(&share.join("mise/data"))
}

#[test]
fn a_root_that_cannot_be_created_names_the_setting_and_a_command() -> Result<()> {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let root = tmp.path().canonicalize()?.join("mise");
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o500))?;
    // Permissions don't stop root.
    if tempfile::tempdir_in(tmp.path()).is_ok() {
        return Ok(());
    }
    let said = |custom| format!("{:#}", create_root(&root, tmp.path(), custom).unwrap_err());
    let custom = said(true);
    assert!(
        custom.starts_with("cannot use MISE_NIX_ROOT: cannot create "),
        "{custom}"
    );
    assert!(custom.contains("no permission to write in "), "{custom}");
    let command = format!("-o {} {}`", nix::unistd::geteuid(), root.display());
    assert!(custom.contains(&command), "{custom}");
    // mise chose this one.
    let own = said(false);
    assert!(own.contains("no permission to write in "), "{own}");
    assert!(!own.contains("MISE_NIX_ROOT"), "{own}");
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[test]
fn a_root_that_cannot_be_created_names_the_reason_but_no_temporary_folder() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    // A file in place of the parent folder also stops root.
    let parent = tmp.path().join("file");
    fs::write(&parent, "")?;
    let error = tempfile::tempdir_in(&parent).unwrap_err();
    assert!(error.to_string().contains(".tmp"), "{error}");
    let said = not_created(&parent.join("mise"), true, error).to_string();
    let reason = io::Error::from(nix::errno::Errno::ENOTDIR);
    assert!(
        said.ends_with(&format!("mise: {reason}. Set it to another folder")),
        "{said}"
    );
    Ok(())
}
