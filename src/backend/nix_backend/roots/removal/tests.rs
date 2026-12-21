use super::super::create_root;
use super::*;
use std::os::unix::fs::{DirBuilderExt, symlink};

fn private_home() -> std::io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
}

#[test]
fn containment_checks_the_parent_identity_before_store_creation() -> Result<()> {
    let tmp = private_home()?;
    let data = tmp.path().join("data");
    fs::create_dir(&data)?;
    let alias = tmp.path().join("alias");
    symlink(&data, &alias)?;
    assert!(NixStoreRemoval::contains(&data, &alias.join("new"))?);
    assert!(NixStoreRemoval::contains(
        &data,
        &alias.join("absent/shared")
    )?);
    assert!(NixStoreRemoval::contains(&alias, &data.join("new"))?);
    assert!(!NixStoreRemoval::contains(
        &data,
        &tmp.path().join("sibling")
    )?);
    Ok(())
}

#[test]
fn data_removal_retires_owned_stores_and_preserves_link_targets() -> Result<()> {
    let tmp = private_home()?;
    let data = tmp.path().canonicalize()?;
    let root = data.join("nix");
    create_root(&root, &data, false)?;
    fs::write(root.join("payload"), b"contents")?;
    let held = NixStoreRemoval::lock_data(&data)?;
    NixStoreRemoval::retire_in_data(&data, &data, None)?;
    assert!(root.exists());
    NixStoreRemoval::retire_in_data(&data, &data, Some(&held))?;
    assert!(!root.exists());
    assert!(open_directory(&data)?.try_lock().is_err());
    create_root(&root, &data, true)?;
    assert!(NixStoreRemoval::retire_in_data(&data, &data, Some(&held)).is_err());
    assert!(root.is_dir());
    fs::remove_dir(&root)?;
    drop(held);
    let target = data.join("keep");
    create_root(&target, &data, false)?;
    symlink(&target, &root)?;
    let held = NixStoreRemoval::lock_data(&data)?;
    NixStoreRemoval::retire_in_data(&data, &data, Some(&held))?;
    assert!(target.is_dir());
    assert!(root.is_symlink());
    Ok(())
}

#[test]
fn recursive_removal_never_authorizes_another_installations_store() -> Result<()> {
    let tmp = private_home()?;
    let parent = tmp.path().canonicalize()?;
    let outer = parent.join("data");
    let child = outer.join("child");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&child)?;
    let owned = outer.join("nix");
    create_root(&owned, &outer, false)?;
    for name in ["nix", ".mpkg"] {
        let store = child.join(name);
        create_root(&store, &child, false)?;
        let held = NixStoreRemoval::lock_data(&outer)?;
        assert!(NixStoreRemoval::retire_in_data(&parent, &outer, Some(&held)).is_err());
        assert!(NixStoreRemoval::retire_in_data(&parent, &outer, None).is_err());
        assert!(owned_by_mise(&owned, &outer));
        assert!(NixStoreRemoval::protect_cache(&store).is_err());
        assert!(owned_by_mise(&store, &child));
        let outside = parent.join(name);
        fs::rename(&store, &outside)?;
        symlink(&outside, &store)?;
        NixStoreRemoval::retire_in_data(&outer, &outer, None)?;
        NixStoreRemoval::protect_cache(&store)?;
    }
    let held = NixStoreRemoval::lock_data(&outer)?;
    NixStoreRemoval::retire_in_data(&outer, &outer, Some(&held))?;
    assert!(!owned.exists());
    Ok(())
}

#[test]
fn recursive_cleanup_excludes_first_managed_publication() -> Result<()> {
    let tmp = private_home()?;
    let parent = tmp.path().canonicalize()?;
    let child = parent.join("child");
    fs::DirBuilder::new().mode(0o700).create(&child)?;
    let root = child.join("nix");
    let guard = NixStoreRemoval::protect_cache(&parent)?;
    assert!(create_root(&root, &child, false).is_err());
    assert!(!root.exists());
    drop(guard);
    create_root(&root, &child, false)?;
    assert!(NixStoreRemoval::protect_cache(&parent).is_err());
    let held = NixStoreRemoval::lock_data(&child)?;
    NixStoreRemoval::retire_in_data(&parent, &child, Some(&held))?;
    assert!(!root.exists());
    Ok(())
}

#[test]
fn short_store_removal_keeps_the_data_lock_until_the_slot_is_gone() -> Result<()> {
    let tmp = private_home()?;
    let home = tmp.path().canonicalize()?;
    let data = home.join("data");
    fs::create_dir(&data)?;
    let root = home.join(".mpkg");
    create_root(&root, &data, false)?;
    let held = NixStoreRemoval::lock_data(&data)?;
    let removal = NixStoreRemoval::inspect(root.clone(), &data).unwrap();
    removal.remove_owned(&data, Some(&held))?;
    assert!(!root.exists());
    let publisher = open_directory(&data)?;
    assert!(publisher.try_lock_shared().is_err());
    fs::remove_dir(&data)?;
    drop(held);
    fs::create_dir(&data)?;
    publisher.lock_shared()?;
    assert!(check_locked_directory(&publisher, &data).is_err());
    Ok(())
}

#[test]
fn confirmation_does_not_authorize_a_replacement_store() -> Result<()> {
    let tmp = private_home()?;
    let home = tmp.path().canonicalize()?;
    let data = home.join("data");
    fs::create_dir(&data)?;
    let root = home.join(".mpkg");
    create_root(&root, &data, false)?;
    let removal = NixStoreRemoval::inspect(root.clone(), &data).unwrap();
    let installer = open_directory(&root)?;
    fs::rename(&root, home.join("old"))?;
    create_root(&root, &data, false)?;
    fs::write(root.join("keep"), "new")?;
    installer.lock_shared()?;
    assert!(check_locked_directory(&installer, &root).is_err());
    drop(installer);
    let held = NixStoreRemoval::lock_data(&data)?;
    assert!(removal.remove_owned(&data, Some(&held)).is_err());
    drop(held);
    assert_eq!(fs::read(root.join("keep"))?, b"new");
    let alias = home.join("alias");
    symlink(&home, &alias)?;
    fs::remove_dir(&data)?;
    let missing = alias.join("data");
    let retry = NixStoreRemoval::inspect(root.clone(), &missing).unwrap();
    fs::create_dir(&data)?;
    assert!(retry.remove_owned(&missing, None).is_err());
    assert_eq!(fs::read(root.join("keep"))?, b"new");
    fs::remove_dir(&data)?;
    NixStoreRemoval::inspect(root.clone(), &missing)
        .unwrap()
        .remove_owned(&missing, None)?;
    assert!(!root.exists());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn removal_refuses_mounts_at_or_below_a_store() -> Result<()> {
    let mounts = b"1 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
2 1 8:1 /other/store /data/nix rw - ext4 /dev/sda1 rw\n\
3 1 8:1 /other/payload /home/.mpkg/store rw - ext4 /dev/sda1 rw\n";
    assert!(check_mounts(Path::new("/data"), mounts, false).is_err());
    assert!(check_mounts(Path::new("/data/nix"), mounts, true).is_err());
    assert!(check_mounts(Path::new("/home/.mpkg"), mounts, true).is_err());
    assert!(!check_mounts(Path::new("/data/n"), mounts, false)?);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn mounted_cache_root_is_emptied_without_crossing_mounts() -> Result<()> {
    let tmp = private_home()?;
    let cache = tmp.path().canonicalize()?;
    let nested = cache.join("nested");
    fs::create_dir(&nested)?;
    fs::write(nested.join("file"), b"payload")?;
    let outside = private_home()?;
    symlink(outside.path(), cache.join("link"))?;
    let mounts = format!(
        "1 1 8:1 / / rw - ext4 /dev/sda1 rw\n2 1 8:1 /volume {} rw - ext4 /dev/sda1 rw\n",
        cache.display()
    );
    let with_child = format!(
        "{mounts}3 2 8:2 /other {} rw - ext4 /dev/sda2 rw\n",
        nested.display()
    );
    assert!(check_mounts(&cache, with_child.as_bytes(), false).is_err());
    assert!(check_mounts(&cache, mounts.as_bytes(), false)?);
    NixStoreRemoval::clear_contents(&cache)?;
    assert_eq!(cache.read_dir()?.count(), 0);
    assert!(outside.path().exists());
    Ok(())
}

#[test]
fn publication_through_a_search_only_ancestor_still_locks_readable_parents() -> Result<()> {
    let tmp = private_home()?;
    let home = tmp.path().canonicalize()?;
    let search = home.join("search");
    let data = search.join("data");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&data)?;
    fs::set_permissions(&search, fs::Permissions::from_mode(0o111))?;
    let root = data.join("nix");
    validate_root(&root)?;
    let lock = NixStoreRemoval::lock_tree(&home)?;
    assert!(create_root(&root, &data, false).is_err());
    drop(lock);
    let created = create_root(&root, &data, false);
    fs::set_permissions(&search, fs::Permissions::from_mode(0o700))?;
    created?;
    assert!(owned_by_mise(&root, &data));
    Ok(())
}

#[test]
fn removal_fails_fast_when_another_command_holds_shared_locks() -> Result<()> {
    let tmp = private_home()?;
    let home = tmp.path().canonicalize()?;
    let data = home.join("data");
    fs::create_dir(&data)?;
    let root = home.join(".mpkg");
    create_root(&root, &data, false)?;

    let data_holder = open_directory(&data)?;
    data_holder.lock_shared()?;
    let err = NixStoreRemoval::lock_data(&data).unwrap_err();
    assert!(
        err.to_string()
            .contains(&format!("another command is using {}", data.display())),
        "unexpected error: {err:#}"
    );
    drop(data_holder);

    let root_holder = open_directory(&root)?;
    root_holder.lock_shared()?;
    let held = NixStoreRemoval::lock_data(&data)?;
    let removal = NixStoreRemoval::inspect(root.clone(), &data).unwrap();
    let err = removal.remove_owned(&data, Some(&held)).unwrap_err();
    assert!(
        err.to_string()
            .contains(&format!("another command is using {}", root.display())),
        "unexpected error: {err:#}"
    );
    assert!(root.is_dir());
    drop(root_holder);

    NixStoreRemoval::inspect(root.clone(), &data)
        .unwrap()
        .remove_owned(&data, Some(&held))?;
    assert!(!root.exists());
    Ok(())
}

#[test]
fn preview_does_not_mutate_directory_permissions() -> Result<()> {
    let tmp = private_home()?;
    let root = tmp.path().canonicalize()?;
    let locked = root.join("locked");
    let nested = locked.join("nested");
    fs::create_dir_all(&nested)?;
    fs::write(nested.join("file"), b"payload")?;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o400))?;

    // Dry-run / preview must fail without modifying directory permissions.
    assert!(NixStoreRemoval::check_managed(&root, None, false).is_err());
    assert_eq!(fs::metadata(&locked)?.permissions().mode() & 0o777, 0o400);

    // Approved removal restores owner access so the scan can complete.
    NixStoreRemoval::check_managed(&root, None, true)?;
    assert_eq!(fs::metadata(&locked)?.permissions().mode() & 0o700, 0o700);
    Ok(())
}

#[test]
fn system_store_running_marker_blocks_root_removal() -> Result<()> {
    let tmp = private_home()?;
    let root = tmp.path().join("nix");
    fs::create_dir_all(root.join("runtime"))?;
    let system_store = tmp.path().join("system-store");
    fs::create_dir(&system_store)?;
    let marker = system_store.join(".mise-running-test");
    fs::write(&marker, b"")?;

    // Blocks even when root/runtime/store does not exist.
    let err = NixStoreRemoval::check_no_running_workloads_in(&root, Some(&system_store))
        .unwrap_err()
        .to_string();
    assert!(err.contains("unfinished Nix workload"), "{err}");
    assert!(err.contains(&marker.display().to_string()), "{err}");

    // Also blocks when root/runtime/store exists and is empty.
    fs::create_dir(root.join("runtime/store"))?;
    assert!(NixStoreRemoval::check_no_running_workloads_in(&root, Some(&system_store)).is_err());

    // Succeeds once the marker is removed, or when the system store is absent.
    fs::remove_file(&marker)?;
    assert!(NixStoreRemoval::check_no_running_workloads_in(&root, Some(&system_store))?.is_some());
    assert!(
        NixStoreRemoval::check_no_running_workloads_in(&root, Some(&tmp.path().join("missing")))?
            .is_some()
    );
    Ok(())
}

#[test]
fn owned_system_store_ignores_foreign_and_unreadable_stores() -> Result<()> {
    let tmp = private_home()?;
    let fs_root = tmp.path().join("fs");
    let nix_dir = fs_root.join("nix");
    let store = nix_dir.join("store");
    let root = tmp.path().join("mise-root");
    fs::create_dir_all(root.join("runtime/store"))?;
    let user = nix::unistd::geteuid().as_raw();

    // Absent /nix is not treated as an owned system store.
    assert!(NixStoreRemoval::owned_system_store_in(&fs_root, user).is_none());

    // Foreign /nix/store (no mise-pkg marker) and unreadable /nix or /nix/store
    // are skipped rather than failing root removal.
    fs::create_dir_all(&store)?;
    fs::set_permissions(&nix_dir, fs::Permissions::from_mode(0o755))?;
    fs::set_permissions(&store, fs::Permissions::from_mode(0o000))?;
    let system = NixStoreRemoval::owned_system_store_in(&fs_root, user);
    assert!(system.is_none());
    assert!(NixStoreRemoval::check_no_running_workloads_in(&root, system.as_deref())?.is_some());

    fs::set_permissions(&nix_dir, fs::Permissions::from_mode(0o000))?;
    let system = NixStoreRemoval::owned_system_store_in(&fs_root, user);
    fs::set_permissions(&nix_dir, fs::Permissions::from_mode(0o755))?;
    assert!(system.is_none());
    assert!(NixStoreRemoval::check_no_running_workloads_in(&root, system.as_deref())?.is_some());

    // A marker belonging to a different uid is ignored.
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700))?;
    let marker = nix_dir.join(".mise-pkg-store");
    fs::write(
        &marker,
        format!("mise-pkg-store v1\nuid {}\n", user.wrapping_add(1)),
    )?;
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o644))?;
    assert!(NixStoreRemoval::owned_system_store_in(&fs_root, user).is_none());

    // A mise-managed system store is still detected (and its running marker blocks
    // removal) even if permissions on /nix, the marker, or /nix/store drifted.
    fs::write(&marker, format!("mise-pkg-store v1\nuid {user}\n"))?;
    fs::set_permissions(&nix_dir, fs::Permissions::from_mode(0o775))?;
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o664))?;
    fs::set_permissions(&store, fs::Permissions::from_mode(0o755))?;
    let system = NixStoreRemoval::owned_system_store_in(&fs_root, user);
    assert_eq!(system.as_deref(), Some(store.as_path()));
    let running = store.join(".mise-running-test");
    fs::write(&running, b"")?;
    let err = NixStoreRemoval::check_no_running_workloads_in(&root, system.as_deref())
        .unwrap_err()
        .to_string();
    assert!(err.contains("unfinished Nix workload"), "{err}");
    assert!(err.contains(&running.display().to_string()), "{err}");

    // Standard 0700 permissions also succeed once the running marker is removed.
    fs::set_permissions(&nix_dir, fs::Permissions::from_mode(0o755))?;
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o644))?;
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700))?;
    let system = NixStoreRemoval::owned_system_store_in(&fs_root, user);
    assert_eq!(system.as_deref(), Some(store.as_path()));
    fs::remove_file(&running)?;
    assert!(NixStoreRemoval::check_no_running_workloads_in(&root, system.as_deref())?.is_some());
    Ok(())
}
