use pretty_assertions::assert_eq;

use super::*;

#[cfg(unix)]
#[test]
fn test_desymlink_path_resolves_relative_target_from_link_parent() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let target_dir = root.path().join("target");
    let link_dir = root.path().join("links");
    fs::create_dir_all(&target_dir).unwrap();
    fs::create_dir_all(&link_dir).unwrap();
    let target = target_dir.join("file");
    fs::write(&target, "test").unwrap();
    let link = link_dir.join("file");
    symlink("../target/file", &link).unwrap();

    assert_eq!(desymlink_path(&link), target.canonicalize().unwrap());
}

#[cfg(unix)]
#[test]
fn test_desymlink_path_cached_matches_uncached_and_rechecks_missing_paths() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    fs::write(&target, "test").unwrap();
    let link = root.path().join("link");
    symlink(&target, &link).unwrap();
    assert_eq!(desymlink_path_cached(&link), desymlink_path(&link));
    assert_eq!(desymlink_path_cached(&link), target.canonicalize().unwrap());

    // Clearing the cache follows a link that was retargeted since.
    let other = root.path().join("other");
    fs::write(&other, "test").unwrap();
    fs::remove_file(&link).unwrap();
    symlink(&other, &link).unwrap();
    assert_eq!(desymlink_path_cached(&link), target.canonicalize().unwrap());
    clear_desymlink_cache();
    assert_eq!(desymlink_path_cached(&link), other.canonicalize().unwrap());

    // A path that does not exist yet is not cached: once it becomes a
    // link, the next call follows it.
    let later = root.path().join("later");
    let before = desymlink_path_cached(&later);
    assert_eq!(before, desymlink_path(&later));
    symlink(&target, &later).unwrap();
    assert_eq!(
        desymlink_path_cached(&later),
        target.canonicalize().unwrap()
    );
}

#[cfg(unix)]
#[test]
fn test_desymlink_path_normalizes_broken_relative_target() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let link_dir = root.path().join("links");
    let nested_dir = root.path().join("nested");
    fs::create_dir_all(&link_dir).unwrap();
    fs::create_dir_all(&nested_dir).unwrap();
    let link = link_dir.join("missing");
    symlink("../nested/../missing", &link).unwrap();
    let expected = root.path().canonicalize().unwrap().join("missing");

    assert_eq!(desymlink_path(&link), expected);
    assert_eq!(
        desymlink_path(&link),
        desymlink_path(&root.path().join("missing"))
    );
}

#[cfg(unix)]
#[test]
fn test_desymlink_path_resolves_existing_symlink_prefix_before_parent() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let outside_nested = outside.path().join("nested");
    fs::create_dir_all(&outside_nested).unwrap();
    let link = root.path().join("link");
    symlink(&outside_nested, &link).unwrap();

    let through_link = link.join("../.config/mise/tasks/same");
    let expected = outside
        .path()
        .canonicalize()
        .unwrap()
        .join(".config/mise/tasks/same");
    let false_match = root
        .path()
        .canonicalize()
        .unwrap()
        .join(".config/mise/tasks/same");

    assert_eq!(desymlink_path(&through_link), expected);
    assert_ne!(desymlink_path(&through_link), desymlink_path(&false_match));
}

#[test]
fn test_desymlink_path_preserves_parent_after_missing_component() {
    let root = tempfile::tempdir().unwrap();
    let unresolved = root.path().join("missing/../target");
    let canonical_root = root.path().canonicalize().unwrap();
    #[cfg(windows)]
    let expected = {
        let mut expected = canonical_root.as_os_str().to_os_string();
        expected.push("\\missing\\..\\target");
        PathBuf::from(expected)
    };
    #[cfg(not(windows))]
    let expected = canonical_root.join("missing/../target");

    assert_eq!(desymlink_path(&unresolved), expected);
    assert_ne!(
        desymlink_path(&unresolved),
        desymlink_path(&canonical_root.join("target"))
    );
}

#[cfg(unix)]
#[test]
fn test_desymlink_path_preserves_absolute_target() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    fs::write(&target, "test").unwrap();
    let link = root.path().join("link");
    symlink(&target, &link).unwrap();

    assert_eq!(desymlink_path(&link), target.canonicalize().unwrap());
}

#[cfg(unix)]
#[test]
fn test_ensure_symlinks_stay_within_accepts_links_inside_the_tree() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("install");
    fs::create_dir_all(root.join("libexec/bin")).unwrap();
    fs::write(root.join("libexec/bin/tool"), "tool").unwrap();
    symlink("libexec/bin", root.join("bin")).unwrap();
    symlink("../bin/tool", root.join("libexec/alias")).unwrap();
    symlink("missing", root.join("dangling")).unwrap();
    // Absolute targets inside the tree, spelled from the root as given and
    // from its real path.
    symlink(root.join("libexec/bin/tool"), root.join("abs")).unwrap();
    symlink(
        root.canonicalize().unwrap().join("libexec/bin"),
        root.join("libexec/abs-dir"),
    )
    .unwrap();
    symlink(&root, root.join("libexec/to-root")).unwrap();

    ensure_symlinks_stay_within(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn test_ensure_symlinks_stay_within_refuses_links_out_of_the_tree() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    for (name, target) in [
        ("bin", PathBuf::from("../outside")),
        ("nested/deep/bin", PathBuf::from("../../../outside")),
        ("abs", outside.clone()),
        // Starts with the root's path but climbs out of it.
        ("abs-climb", tmp.path().join("install-abs-climb/../outside")),
        // The root's parent, and a sibling sharing the root's name as a prefix.
        ("abs-parent", tmp.path().to_path_buf()),
        ("abs-sibling", tmp.path().join("install-abs-sibling-2")),
    ] {
        let root = tmp
            .path()
            .join(format!("install-{}", name.replace('/', "-")));
        let link = root.join(name);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&target, &link).unwrap();
        let err = ensure_symlinks_stay_within(&root).unwrap_err();
        assert!(
            format!("{err:#}").contains("points outside of"),
            "{name}: {err:#}"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_rebase_guest_rootfs_absolute_symlinks_keeps_the_tree_contained() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("install");
    let rootfs = root.join("agent-rootfs");
    fs::create_dir_all(rootfs.join("var")).unwrap();
    fs::create_dir_all(rootfs.join("bin")).unwrap();
    fs::write(rootfs.join("bin/busybox"), "busybox").unwrap();
    symlink("/run", rootfs.join("var/run")).unwrap();
    symlink("/bin/busybox", rootfs.join("bin/sh")).unwrap();

    rebase_guest_rootfs_absolute_symlinks(&rootfs).unwrap();

    assert_eq!(
        fs::read_link(rootfs.join("var/run")).unwrap(),
        PathBuf::from("../run")
    );
    assert_eq!(
        fs::read_link(rootfs.join("bin/sh")).unwrap(),
        PathBuf::from("busybox")
    );
    ensure_symlinks_stay_within(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn test_rebase_guest_rootfs_absolute_symlinks_refuses_traversal() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let rootfs = tmp.path().join("agent-rootfs");
    fs::create_dir_all(rootfs.join("bin")).unwrap();
    symlink("/../outside", rootfs.join("bin/tool")).unwrap();

    let err = rebase_guest_rootfs_absolute_symlinks(&rootfs).unwrap_err();
    assert!(format!("{err:#}").contains("escapes guest rootfs"));
}

#[cfg(unix)]
#[test]
fn test_rebase_guest_rootfs_absolute_symlinks_refuses_a_symlinked_root() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let rootfs = tmp.path().join("agent-rootfs");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    symlink(&outside, &rootfs).unwrap();

    let err = rebase_guest_rootfs_absolute_symlinks(&rootfs).unwrap_err();
    assert!(format!("{err:#}").contains("is a symlink"));
}

#[cfg(unix)]
#[test]
fn test_rebase_guest_rootfs_absolute_symlinks_preserves_dangling_guest_link() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("install");
    let rootfs = root.join("agent-rootfs");
    fs::create_dir_all(rootfs.join("bin")).unwrap();
    symlink("/run/missing", rootfs.join("bin/missing")).unwrap();

    rebase_guest_rootfs_absolute_symlinks(&rootfs).unwrap();

    assert_eq!(
        fs::read_link(rootfs.join("bin/missing")).unwrap(),
        PathBuf::from("../run/missing")
    );
    ensure_symlinks_stay_within(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn test_rebase_guest_rootfs_absolute_symlinks_rebases_owning_directory_to_dot() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("install");
    let rootfs = root.join("agent-rootfs");
    fs::create_dir_all(rootfs.join("usr/bin")).unwrap();
    symlink("/usr/bin", rootfs.join("usr/bin/X11")).unwrap();

    rebase_guest_rootfs_absolute_symlinks(&rootfs).unwrap();

    assert_eq!(
        fs::read_link(rootfs.join("usr/bin/X11")).unwrap(),
        PathBuf::from(".")
    );
    ensure_symlinks_stay_within(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn test_rebase_guest_rootfs_absolute_symlinks_rebases_guest_root_to_dot() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("install");
    let rootfs = root.join("agent-rootfs");
    fs::create_dir_all(&rootfs).unwrap();
    symlink("/", rootfs.join("root")).unwrap();

    rebase_guest_rootfs_absolute_symlinks(&rootfs).unwrap();

    assert_eq!(
        fs::read_link(rootfs.join("root")).unwrap(),
        PathBuf::from(".")
    );
    ensure_symlinks_stay_within(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn test_rebase_guest_rootfs_absolute_symlinks_leaves_chained_escapes_for_containment_check() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("install");
    let rootfs = root.join("agent-rootfs");
    fs::create_dir_all(rootfs.join("etc")).unwrap();
    symlink("../../outside", rootfs.join("chain")).unwrap();
    symlink("/chain", rootfs.join("etc/config")).unwrap();

    rebase_guest_rootfs_absolute_symlinks(&rootfs).unwrap();

    assert_eq!(
        fs::read_link(rootfs.join("etc/config")).unwrap(),
        PathBuf::from("../chain")
    );
    let err = ensure_symlinks_stay_within(&root).unwrap_err();
    assert!(format!("{err:#}").contains("points outside of"));
}

#[test]
fn test_retry_remove_all_retries_directory_not_empty() {
    let mut attempts = 0;
    retry_remove_all(|| {
        attempts += 1;
        if attempts < 3 {
            Err(std::io::Error::from(std::io::ErrorKind::DirectoryNotEmpty))
                .wrap_err("failed rm -rf")
        } else {
            Ok(())
        }
    })
    .unwrap();

    assert_eq!(attempts, 3);
}

#[test]
fn test_retry_remove_all_does_not_retry_other_errors() {
    let mut attempts = 0;
    let err = retry_remove_all(|| {
        attempts += 1;
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into())
    })
    .unwrap_err();

    assert_eq!(attempts, 1);
    assert_eq!(
        err.downcast_ref::<std::io::Error>().map(|err| err.kind()),
        Some(std::io::ErrorKind::PermissionDenied)
    );
}

#[test]
fn test_retry_remove_all_propagates_final_attempt() {
    let mut attempts = 0;
    let err = retry_remove_all(|| {
        attempts += 1;
        Err(std::io::Error::from(std::io::ErrorKind::DirectoryNotEmpty).into())
    })
    .unwrap_err();

    assert_eq!(attempts, 5);
    assert_eq!(
        err.downcast_ref::<std::io::Error>().map(|err| err.kind()),
        Some(std::io::ErrorKind::DirectoryNotEmpty)
    );
}

#[test]
#[cfg(windows)]
fn test_symlink_prefix_detection_uses_filesystem_casing() {
    let dir = tempfile::tempdir().unwrap();
    let prefix = dir.path().join("Provider");
    let target = prefix.join("version");
    let link = dir.path().join("link");
    fs::create_dir_all(&target).unwrap();
    junction::create(&target, &link).unwrap();

    assert!(
        is_symlink_target_within(&link, &dir.path().join("PROVIDER")).unwrap(),
        "Windows path containment should honor filesystem casing semantics"
    );

    fs::remove_dir_all(&prefix).unwrap();
    assert!(
        is_symlink_target_within(&link, &dir.path().join("PROVIDER")).unwrap(),
        "dangling Windows targets should retain case-insensitive containment"
    );
}

#[test]
#[cfg(windows)]
fn test_dangling_symlink_prefix_detection_honors_case_sensitive_directories() {
    let dir = tempfile::tempdir().unwrap();
    let case_sensitive_parent = dir.path().join("case-sensitive");
    fs::create_dir(&case_sensitive_parent).unwrap();
    if enable_directory_case_sensitivity(&case_sensitive_parent).is_err() {
        return;
    }
    assert_eq!(
        directory_is_case_sensitive(&case_sensitive_parent),
        Some(true)
    );

    let prefix = case_sensitive_parent.join("Provider");
    let target = prefix.join("version");
    let link = dir.path().join("link");
    fs::create_dir_all(&target).unwrap();
    junction::create(&target, &link).unwrap();
    fs::remove_dir_all(&prefix).unwrap();

    assert!(
        !is_symlink_target_within(&link, &case_sensitive_parent.join("PROVIDER")).unwrap(),
        "case-sensitive directories must not equate differently-cased dangling paths"
    );
}

#[cfg(windows)]
fn enable_directory_case_sensitivity(path: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_CASE_SENSITIVE_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
        FileCaseSensitiveInfo, SetFileInformationByHandle,
    };
    use windows_sys::Win32::System::SystemServices::FILE_CS_FLAG_CASE_SENSITIVE_DIR;

    let directory = fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let case_info = FILE_CASE_SENSITIVE_INFO {
        Flags: FILE_CS_FLAG_CASE_SENSITIVE_DIR,
    };
    let updated = unsafe {
        SetFileInformationByHandle(
            directory.as_raw_handle(),
            FileCaseSensitiveInfo,
            std::ptr::from_ref(&case_info).cast(),
            std::mem::size_of::<FILE_CASE_SENSITIVE_INFO>() as u32,
        )
    };
    if updated == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}
#[test]
#[cfg(unix)]
fn test_symlink_prefix_detection_uses_the_immediate_target() {
    let dir = tempfile::tempdir().unwrap();
    let cellar = dir.path().join("Cellar");
    let target = cellar.join("node@22").join("22.0.0");
    let opt = dir.path().join("opt");
    let opt_entry = opt.join("node@22");
    let link = dir.path().join("link");
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(&opt).unwrap();
    std::os::unix::fs::symlink(&target, &opt_entry).unwrap();
    std::os::unix::fs::symlink(&opt_entry, &link).unwrap();

    assert!(!is_symlink_target_within(&link, &cellar).unwrap());
    assert!(is_symlink_target_within(&link, &opt).unwrap());

    fs::remove_file(&opt_entry).unwrap();
    assert!(is_symlink_target_within(&link, &opt).unwrap());
}

#[test]
fn test_remove_symlink_or_junction_rejects_non_links() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    let directory = dir.path().join("directory");
    fs::write(&file, "contents").unwrap();
    fs::create_dir(&directory).unwrap();

    assert!(remove_symlink_or_junction(&file).is_err());
    assert!(remove_symlink_or_junction(&directory).is_err());
    assert!(file.is_file());
    assert!(directory.is_dir());
}

#[test]
#[cfg(windows)]
fn test_remove_symlink_or_junction_removes_a_directory_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    let link = dir.path().join("link");
    fs::create_dir(&target).unwrap();
    match std::os::windows::fs::symlink_dir(&target, &link) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => return,
        Err(err) => panic!("failed to create directory symlink: {err}"),
    }

    remove_symlink_or_junction(&link).unwrap();
    assert!(fs::symlink_metadata(&link).is_err());
    assert!(target.is_dir());
}

#[test]
#[cfg(windows)]
fn test_remove_open_link_preserves_path_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    let link = dir.path().join("link");
    let moved_link = dir.path().join("moved-link");
    fs::create_dir(&target).unwrap();
    junction::create(&target, &link).unwrap();

    let link_handle = open_link_for_removal(&link).unwrap();
    fs::rename(&link, &moved_link).unwrap();
    fs::create_dir(&link).unwrap();
    remove_open_link(link_handle).unwrap();

    assert!(link.is_dir());
    assert!(fs::symlink_metadata(&moved_link).is_err());
    assert!(target.is_dir());
}

#[test]
#[cfg(unix)]
fn test_symlink_prefix_detection_rejects_escapes() {
    let dir = tempfile::tempdir().unwrap();
    let prefix = dir.path().join("source");
    let foreign = dir.path().join("foreign");
    let escaped = dir.path().join("escaped");
    fs::create_dir_all(&prefix).unwrap();
    fs::create_dir_all(&foreign).unwrap();

    std::os::unix::fs::symlink(prefix.join("..").join("foreign"), &escaped).unwrap();
    assert!(!is_symlink_target_within(&escaped, &prefix).unwrap());

    let relative_inside = dir.path().join("relative-inside");
    std::os::unix::fs::symlink("source/version", &relative_inside).unwrap();
    assert!(is_symlink_target_within(&relative_inside, &prefix).unwrap());

    let relative_escape = dir.path().join("relative-escape");
    std::os::unix::fs::symlink("source/../foreign", &relative_escape).unwrap();
    assert!(!is_symlink_target_within(&relative_escape, &prefix).unwrap());
}

#[test]
#[cfg(unix)]
fn test_copy_dir_all_preserve_symlinks_does_not_follow_loops() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let dest = dir.path().join("dest");
    fs::create_dir_all(source.join("Example.app/Contents")).unwrap();
    fs::write(source.join("Example.app/Contents/example"), "example").unwrap();
    std::os::unix::fs::symlink(".", source.join("Applications")).unwrap();

    copy_dir_all_preserve_symlinks(&source, &dest).unwrap();

    assert_eq!(
        fs::read_to_string(dest.join("Example.app/Contents/example")).unwrap(),
        "example"
    );
    assert_eq!(
        fs::read_link(dest.join("Applications")).unwrap(),
        Path::new(".")
    );
}

#[test]
fn test_copy_dir_all_preserve_symlinks_copies_empty_directory() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let dest = dir.path().join("dest");
    fs::create_dir(&source).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut permissions = fs::metadata(&source).unwrap().permissions();
        permissions.set_mode(0o555);
        fs::set_permissions(&source, permissions).unwrap();
    }

    copy_dir_all_preserve_symlinks(&source, &dest).unwrap();

    assert!(dest.is_dir());
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o555
        );
    }
}

#[test]
#[cfg(target_os = "macos")]
fn test_copy_dmg_volume_preserves_app_directory_xattrs() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let volume = tmp.path().join("volume");
    let app = volume.join("Example.app");
    let dest = tmp.path().join("extracted");
    let attr = "com.apple.FinderInfo";
    let value = "4150504C00000000000000000000000000000000000000000000000000000000";

    create_dir_all(app.join("Contents"))?;
    cmd!("/usr/bin/xattr", "-wx", attr, value, &app).run()?;
    copy_dmg_volume(&volume, &dest, None, false)?;

    // Parallels' preflight fails if the attribute is absent on the staged bundle.
    cmd!("/usr/bin/xattr", "-d", attr, dest.join("Example.app")).run()?;
    Ok(())
}

#[test]
#[cfg(unix)]
fn test_copy_dmg_volume_skips_unreadable_volume_metadata() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let volume = dir.path().join("volume");
    let dest = dir.path().join("dest");
    fs::create_dir_all(volume.join("Example.app/Contents/.Trashes")).unwrap();
    fs::write(volume.join("Example.app/Contents/.Trashes/kept"), "kept").unwrap();
    fs::write(volume.join(".DS_Store"), "metadata").unwrap();
    fs::create_dir_all(volume.join(".fseventsd")).unwrap();
    fs::write(volume.join(".fseventsd/log"), "metadata").unwrap();
    // mysql-workbench-community-8.0.47-macos-arm64.dmg ships `.Trashes`
    // with mode 0333, which a non-root user cannot list.
    fs::create_dir(volume.join(".Trashes")).unwrap();
    fs::set_permissions(volume.join(".Trashes"), fs::Permissions::from_mode(0o333)).unwrap();

    let result = copy_dmg_volume(&volume, &dest, None, false);
    fs::set_permissions(volume.join(".Trashes"), fs::Permissions::from_mode(0o755)).unwrap();
    result.unwrap();

    assert_eq!(
        fs::read_to_string(dest.join("Example.app/Contents/.Trashes/kept")).unwrap(),
        "kept"
    );
    assert!(!dest.join(".Trashes").exists());
    assert!(!dest.join(".DS_Store").exists());
    assert!(!dest.join(".fseventsd").exists());
}

#[test]
#[cfg(unix)]
fn test_make_symlink_creates_and_atomically_replaces() {
    let dir = tempfile::tempdir().unwrap();
    let target_a = dir.path().join("a");
    let target_b = dir.path().join("b");
    fs::write(&target_a, "a").unwrap();
    fs::write(&target_b, "b").unwrap();
    let link = dir.path().join("link");

    // Creates a new symlink.
    make_symlink(&target_a, &link).unwrap();
    assert_eq!(fs::read_link(&link).unwrap(), target_a);

    // Atomically replaces an existing symlink (no EEXIST).
    make_symlink(&target_b, &link).unwrap();
    assert_eq!(fs::read_link(&link).unwrap(), target_b);

    // The temporary symlink is consumed by the rename — nothing left behind.
    let leftovers: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .map(|e| e.file_name())
        .collect();
    assert!(
        leftovers.is_empty(),
        "temp symlink left behind: {leftovers:?}"
    );
}

#[test]
#[cfg(windows)]
fn test_is_unc_path() {
    assert!(is_unc_path(Path::new(
        r"\\wsl.localhost\DistroName\github\verzly\mise-php"
    )));
    assert!(is_unc_path(Path::new(
        r"\\wsl$\DistroName\github\verzly\mise-php"
    )));
    assert!(is_unc_path(Path::new(
        r"\\?\UNC\wsl.localhost\DistroName\github\verzly\mise-php"
    )));

    assert!(!is_unc_path(Path::new(r"D:\github\verzly\mise-php")));
}

#[test]
fn dir_link_is_a_real_directory_link_that_resolves_and_removes() {
    let tmp = tempfile::tempdir().unwrap();
    let installs = tmp.path().join("installs");
    fs::create_dir_all(installs.join("3.9.16")).unwrap();
    fs::write(installs.join("3.9.16").join("tool.txt"), "x").unwrap();
    let link = installs.join("3");

    // A text-file alias left by an older mise is replaced.
    fs::write(&link, "./3.9.16").unwrap();
    make_dir_link(Path::new("./3.9.16"), &link).unwrap();

    assert!(link.is_dir());
    assert!(link.join("tool.txt").exists());
    assert!(is_symlink_or_junction(&link));
    let target = resolve_symlink(&link).unwrap().unwrap();
    assert_eq!(target.file_name().unwrap(), "3.9.16");

    // Retargeting an existing link works.
    fs::create_dir_all(installs.join("3.9.17")).unwrap();
    make_dir_link(Path::new("./3.9.17"), &link).unwrap();
    assert_eq!(
        resolve_symlink(&link)
            .unwrap()
            .unwrap()
            .file_name()
            .unwrap(),
        "3.9.17"
    );

    remove_dir_link(&link).unwrap();
    assert!(!link.exists());
    assert!(installs.join("3.9.16").join("tool.txt").exists());
}

#[cfg(windows)]
#[test]
fn failed_junction_creation_leaves_no_placeholder_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let link = tmp.path().join("3");
    // A target too long for the reparse buffer fails after the directory exists.
    let target = tmp.path().join("x".repeat(9000));
    assert!(make_dir_link(&target, &link).is_err());
    assert!(!link.exists(), "a placeholder directory was left behind");

    // A directory that was already there is never removed.
    fs::create_dir(&link).unwrap();
    assert!(make_symlink(&target, &link).is_err());
    assert!(link.is_dir());
}

#[cfg(unix)]
#[test]
fn test_ensure_symlinks_stay_within_rebases_absolute_links_into_the_tree() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("install");
    fs::create_dir_all(root.join("opt/pkg/bin")).unwrap();
    fs::create_dir_all(root.join("usr/bin")).unwrap();
    fs::write(root.join("opt/pkg/bin/tool"), "tool").unwrap();
    symlink("/opt/pkg/bin/tool", root.join("usr/bin/tool")).unwrap();

    ensure_symlinks_stay_within(&root).unwrap();

    assert_eq!(
        fs::read_link(root.join("usr/bin/tool")).unwrap(),
        PathBuf::from("../../opt/pkg/bin/tool")
    );
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/tool")).unwrap(),
        "tool"
    );
}

#[cfg(unix)]
#[test]
fn test_ensure_symlinks_stay_within_still_refuses_absolute_links_not_in_the_tree() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("install");
    fs::create_dir_all(root.join("opt/pkg")).unwrap();
    fs::create_dir_all(root.join("usr/bin")).unwrap();
    // Missing from the tree, even though it may exist on the host.
    symlink("/etc/passwd", root.join("usr/bin/passwd")).unwrap();
    let err = ensure_symlinks_stay_within(&root).unwrap_err();
    assert!(format!("{err:#}").contains("points outside of"));
    fs::remove_file(root.join("usr/bin/passwd")).unwrap();

    // In the tree, but only as a link that leaves it.
    symlink("/etc/passwd", root.join("opt/pkg/escape")).unwrap();
    symlink("/opt/pkg/escape", root.join("usr/bin/escape")).unwrap();
    let err = ensure_symlinks_stay_within(&root).unwrap_err();
    assert!(format!("{err:#}").contains("points outside of"));
}

#[cfg(unix)]
#[test]
fn test_ensure_symlinks_stay_within_rebases_chained_absolute_links() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("install");
    fs::create_dir_all(root.join("opt/pkg")).unwrap();
    fs::write(root.join("opt/pkg/tool-real"), "tool").unwrap();
    symlink("/opt/pkg/tool-real", root.join("opt/pkg/tool")).unwrap();
    symlink("/opt/pkg/tool", root.join("tool")).unwrap();

    ensure_symlinks_stay_within(&root).unwrap();

    assert_eq!(fs::read_to_string(root.join("tool")).unwrap(), "tool");
}

#[cfg(unix)]
#[test]
fn path_starts_with_resolved_does_not_take_a_parent_dir_behind_the_prefix_as_written() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let (inside, outside) = (root.join("config/tasks"), root.join("project"));
    fs::create_dir_all(&inside).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(inside.join("own.toml"), "").unwrap();
    fs::write(outside.join("theirs.toml"), "").unwrap();

    assert!(path_stays_within(&inside, &inside));
    assert!(path_stays_within(&inside.join("own.toml"), &inside));
    assert!(path_starts_with_resolved(&inside.join("own.toml"), &inside));

    let leaving = inside.join("../../project/theirs.toml");
    assert!(leaving.starts_with(&inside) && leaving.exists());
    assert!(!path_stays_within(&leaving, &inside));
    assert!(!path_starts_with_resolved(&leaving, &inside));

    // A `..` that comes back is inside once resolved.
    let returning = inside.join("../tasks/own.toml");
    assert!(!path_stays_within(&returning, &inside));
    assert!(path_starts_with_resolved(&returning, &inside));

    // Resolving stops at a missing component, so a `..` behind it stays as
    // written and is not inside either.
    let past_missing = inside.join("missing/../../../project/theirs.toml");
    assert!(desymlink_path(&past_missing).starts_with(&inside));
    assert!(!path_starts_with_resolved(&past_missing, &inside));
}

/// Resolving a path also resolves its ancestors: they are the ancestors of the
/// resolved path, which are canonical, not those of the path given, which may
/// pass through a link. A walk up from a deep directory then resolves one path.
#[cfg(unix)]
#[test]
fn canonicalize_cached_remembers_the_ancestors_of_a_resolved_path() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let target = root.join("target");
    fs::create_dir_all(target.join("a/b")).unwrap();
    let link = root.join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    assert_eq!(
        canonicalize_cached(&link.join("a/b")),
        Some(target.join("a/b"))
    );
    // Gone from disk, still answered: the first call remembered them.
    fs::remove_dir_all(&target).unwrap();
    assert_eq!(
        canonicalize_cached(&target.join("a")),
        Some(target.join("a"))
    );
    assert_eq!(canonicalize_cached(&target), Some(target.clone()));
    // The link itself was never resolved on its own.
    assert_eq!(canonicalize_cached(&link), None);
}

/// A path below a directory resolved earlier resolves to what the system gives,
/// whatever lies below that directory: a plain name, a link, a `..` that leaves
/// a link's target, or a spelling only a directory can have.
#[cfg(unix)]
#[test]
fn canonicalize_cached_resolves_below_a_resolved_directory_as_the_system_does() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("a/b")).unwrap();
    fs::create_dir_all(root.join("a/c/d")).unwrap();
    fs::create_dir_all(root.join("elsewhere/target/e")).unwrap();
    fs::write(root.join("a/file"), "").unwrap();
    fs::write(root.join("a/other-file"), "").unwrap();
    symlink(root.join("elsewhere/target"), root.join("a/link")).unwrap();
    assert_eq!(
        canonicalize_cached(&root.join("a/b")),
        Some(root.join("a/b"))
    );

    for below in [
        "a/c/d",
        "a/file",
        "a/link",
        "a/link/e",
        "a/link/..",
        "a/link/../target/e",
        "a/c/../b",
        "a/./c",
        "a//c",
        "a/c/",
        // Not `a/file/`: the answer for `a/file` is remembered under a key that
        // compares equal to it.
        "a/other-file/",
        "a/file/x",
        "a/missing",
        "a/missing/x",
    ] {
        let path = PathBuf::from(format!("{}/{below}", root.display()));
        assert_eq!(
            canonicalize_cached(&path),
            path.canonicalize().ok(),
            "{below}"
        );
    }

    // A name that was missing is asked about again once it exists.
    fs::create_dir(root.join("a/missing")).unwrap();
    assert_eq!(
        canonicalize_cached(&root.join("a/missing")),
        Some(root.join("a/missing"))
    );
}

/// On Linux a resolved directory answers for the names below it, as it already
/// does for itself, so only those names are looked at.
#[cfg(target_os = "linux")]
#[test]
fn canonicalize_cached_resolves_only_the_names_below_a_resolved_directory() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("real/a")).unwrap();
    fs::create_dir_all(root.join("real/b")).unwrap();
    assert_eq!(
        canonicalize_cached(&root.join("real/a")),
        Some(root.join("real/a"))
    );

    // `real` becomes a link. It was resolved while it was a directory, and that
    // answer stands, so `b` is looked up below it and `real` is not read again.
    fs::rename(root.join("real"), root.join("moved")).unwrap();
    symlink(root.join("moved"), root.join("real")).unwrap();
    assert_eq!(
        canonicalize_cached(&root.join("real/b")),
        Some(root.join("real/b"))
    );
}

#[cfg(unix)]
#[test]
fn test_ensure_symlinks_stay_within_refuses_a_chain_of_more_than_40_links() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    // The link itself is the first of the links followed.
    for hops in [39, 40, 100] {
        let root = tmp.path().join(format!("install-{hops}"));
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/tool"), "tool").unwrap();
        symlink(".", root.join("d")).unwrap();
        // Every `d/` follows a link without moving; the rest of the target
        // leads out of the tree.
        symlink(
            format!("{}../../outside", "d/".repeat(hops)),
            root.join("escape"),
        )
        .unwrap();
        let err = ensure_symlinks_stay_within(&root).unwrap_err();
        let expected = if hops >= 40 {
            "more than 40 links"
        } else {
            "points outside of"
        };
        assert!(format!("{err:#}").contains(expected), "{hops}: {err:#}");
    }

    // 40 links in all that end inside the tree are fine, and open.
    let root = tmp.path().join("install-39");
    fs::remove_file(root.join("escape")).unwrap();
    symlink(format!("{}bin/tool", "d/".repeat(39)), root.join("inside")).unwrap();
    ensure_symlinks_stay_within(&root).unwrap();
    #[cfg(target_os = "linux")]
    assert_eq!(fs::read_to_string(root.join("inside")).unwrap(), "tool");

    // One more is refused, as Linux refuses to open it.
    symlink(format!("{}bin/tool", "d/".repeat(40)), root.join("too-far")).unwrap();
    let err = ensure_symlinks_stay_within(&root).unwrap_err();
    assert!(format!("{err:#}").contains("more than 40 links"), "{err:#}");
    #[cfg(target_os = "linux")]
    assert!(fs::read(root.join("too-far")).is_err());
}

#[cfg(unix)]
#[test]
fn test_ensure_symlinks_stay_within_checks_the_path_after_a_loop() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("install");
    fs::create_dir_all(&root).unwrap();
    symlink("b", root.join("a")).unwrap();
    symlink("a", root.join("b")).unwrap();
    symlink("a/x", root.join("through")).unwrap();
    ensure_symlinks_stay_within(&root).unwrap();

    symlink("a/../../outside", root.join("escape")).unwrap();
    let err = ensure_symlinks_stay_within(&root).unwrap_err();
    assert!(format!("{err:#}").contains("points outside of"), "{err:#}");
}

#[cfg(unix)]
#[test]
fn test_ensure_symlinks_stay_within_bounds_the_work_for_one_tree() {
    use std::os::unix::fs::symlink;

    // Ten chained links whose targets walk `x/..` 200 times, and twenty short
    // links into the chain: every link stays inside, but each short link costs
    // thousands of lookups.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("install");
    fs::create_dir_all(root.join("x")).unwrap();
    fs::create_dir_all(root.join("s")).unwrap();
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(root.join("bin/tool"), "tool").unwrap();
    for i in 0..10 {
        let next = if i == 9 {
            "bin/tool".to_string()
        } else {
            format!("L{}", i + 1)
        };
        symlink(
            format!("{}{next}", "x/../".repeat(200)),
            root.join(format!("L{i}")),
        )
        .unwrap();
    }
    for i in 0..20 {
        symlink("../L0", root.join(format!("s/{i}"))).unwrap();
    }
    ensure_symlinks_stay_within(&root).unwrap();
    let err = ensure_symlinks_stay_within_steps(&root, 100_000).unwrap_err();
    assert!(
        format!("{err:#}").contains("take too long to check"),
        "{err:#}"
    );
}

/// Whether this process may create symlinks (Developer Mode or elevation).
#[cfg(windows)]
fn can_symlink(dir: &Path) -> bool {
    let probe = dir.join("probe");
    let created = std::os::windows::fs::symlink_file("missing", &probe).is_ok();
    let _ = fs::remove_file(&probe);
    created
}

#[cfg(windows)]
#[test]
fn test_restore_symlink_keeps_relative_targets_and_kind() {
    use std::os::windows::fs::FileTypeExt;

    let root = tempfile::tempdir().unwrap();
    if !can_symlink(root.path()) {
        return;
    }
    fs::create_dir_all(root.path().join("agent/skills")).unwrap();
    fs::write(root.path().join("agent/AGENTS.md"), "rules").unwrap();
    let file_link = root.path().join("file-link.md");
    let dir_link = root.path().join("dir-link");

    restore_symlink(Path::new("agent/AGENTS.md"), &file_link).unwrap();
    restore_symlink(Path::new("agent/skills"), &dir_link).unwrap();

    assert_eq!(
        fs::read_link(&file_link).unwrap().to_str(),
        Some(r"agent\AGENTS.md")
    );
    assert_eq!(fs::read_to_string(&file_link).unwrap(), "rules");
    let dir_type = fs::symlink_metadata(&dir_link).unwrap().file_type();
    assert!(dir_type.is_symlink_dir());
    assert!(fs::read_dir(&dir_link).is_ok());
}

#[cfg(windows)]
#[test]
fn test_copy_dir_all_keeps_each_kind_of_windows_link() {
    use std::os::windows::fs::{FileTypeExt, symlink_dir, symlink_file};

    let root = tempfile::tempdir().unwrap();
    if !can_symlink(root.path()) {
        return;
    }
    let from = root.path().join("from");
    let to = root.path().join("to");
    fs::create_dir_all(from.join("real")).unwrap();
    fs::write(from.join("real/file"), "hi").unwrap();
    // Windows keeps this text but does not resolve it
    symlink_file("real/file", from.join("slash")).unwrap();
    symlink_dir("missing", from.join("dangling")).unwrap();
    junction::create(from.join("real"), from.join("junction")).unwrap();

    copy_dir_all_preserve_symlinks(&from, &to).unwrap();

    assert_eq!(fs::read_to_string(to.join("slash")).unwrap(), "hi");
    let dangling = fs::symlink_metadata(to.join("dangling")).unwrap();
    assert!(dangling.file_type().is_symlink_dir());
    assert!(junction::get_target(to.join("dangling")).is_err());
    assert_eq!(
        fs::read_link(to.join("dangling")).unwrap(),
        Path::new("missing")
    );
    assert_eq!(
        junction::get_target(to.join("junction")).unwrap(),
        from.join("real")
    );
}

#[cfg(windows)]
#[test]
fn test_saved_link_with_text_keeps_the_type_of_a_dangling_link() {
    use std::os::windows::fs::FileTypeExt;

    let root = tempfile::tempdir().unwrap();
    if !can_symlink(root.path()) {
        return;
    }
    let link = root.path().join("link");
    std::os::windows::fs::symlink_dir("missing", &link).unwrap();
    let copy = root.path().join("copy");
    SavedLink::read(&link)
        .unwrap()
        .with_text(PathBuf::from("later"))
        .write(&copy)
        .unwrap();
    assert_eq!(fs::read_link(&copy).unwrap(), PathBuf::from("later"));
    assert!(
        fs::symlink_metadata(&copy)
            .unwrap()
            .file_type()
            .is_symlink_dir()
    );
}

#[cfg(windows)]
#[test]
fn test_retype_symlink_follows_a_target_written_after_the_link() {
    use std::os::windows::fs::FileTypeExt;

    let root = tempfile::tempdir().unwrap();
    if !can_symlink(root.path()) {
        return;
    }
    let link = root.path().join("link");
    restore_symlink(Path::new("later"), &link).unwrap();
    // a target that is still missing leaves the link alone
    retype_symlink(&link).unwrap();
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink_file()
    );

    fs::create_dir(root.path().join("later")).unwrap();
    retype_symlink(&link).unwrap();
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink_dir()
    );
    assert_eq!(fs::read_link(&link).unwrap().to_str(), Some("later"));
}

#[cfg(windows)]
#[test]
fn test_retype_symlink_leaves_nothing_beside_the_link() {
    let root = tempfile::tempdir().unwrap();
    if !can_symlink(root.path()) {
        return;
    }
    let dir = root.path().join("dir");
    fs::create_dir(&dir).unwrap();
    let link = dir.join("link");
    restore_symlink(Path::new("target"), &link).unwrap();
    fs::create_dir(dir.join("target")).unwrap();
    retype_symlink(&link).unwrap();
    assert!(fs::read_dir(&link).is_ok());
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
}

/// History records what `read_link` returns: the junction fallback is only
/// usable if a junction reads back as the target it was made with.
#[cfg(windows)]
#[test]
fn test_junction_reads_back_as_its_target() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    fs::create_dir(&target).unwrap();
    let link = root.path().join("link");
    make_symlink(&target, &link).unwrap();
    assert_eq!(fs::read_link(&link).unwrap(), target);
}

#[cfg(windows)]
#[test]
fn test_replace_symlink_puts_a_directory_link_over_a_file() {
    let root = tempfile::tempdir().unwrap();
    if !can_symlink(root.path()) {
        return;
    }
    fs::create_dir(root.path().join("target")).unwrap();
    let link = root.path().join("link");
    fs::write(&link, "").unwrap();
    replace_symlink(Path::new("target"), &link).unwrap();
    assert!(fs::read_dir(&link).is_ok());
    assert!(!symlink_was_interrupted(&link));
}

#[test]
fn test_replace_symlink_keeps_an_earlier_trace_when_it_cannot_make_a_link() {
    let root = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    if !can_symlink(root.path()) {
        return;
    }
    let link = root.path().join("link");
    restore_symlink(Path::new("target"), &staged_symlink_path(&link)).unwrap();
    // no platform can make a link to a target holding a NUL
    assert!(replace_symlink(Path::new("bad\0target"), &link).is_err());
    assert!(symlink_was_interrupted(&link));
    replace_symlink(Path::new("target"), &link).unwrap();
    assert!(!symlink_was_interrupted(&link));
}

#[cfg(windows)]
#[test]
fn test_retype_symlink_reports_a_link_left_missing() {
    let root = tempfile::tempdir().unwrap();
    if !can_symlink(root.path()) {
        return;
    }
    let link = root.path().join("link");
    retype_symlink(&link).unwrap();
    restore_symlink(Path::new("target"), &staged_symlink_path(&link)).unwrap();
    assert!(retype_symlink(&link).is_err());
}

#[test]
fn test_check_symlink_creation_leaves_no_trace() {
    let root = tempfile::tempdir().unwrap();
    let link = root.path().join("link");
    // Windows needs Developer Mode or elevation for this one
    if check_symlink_creation(Path::new("target"), &link).is_err() && cfg!(windows) {
        return;
    }
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    // nor does one that could not be removed count as an interrupted replacement
    let prefix = staged_symlink_prefix(&link);
    let probe = link.with_file_name(format!("{prefix}probe-1"));
    restore_symlink(Path::new("target"), &probe).unwrap();
    assert!(!symlink_was_interrupted(&link));
}

#[test]
#[cfg(unix)]
fn test_copy_dmg_volume_can_skip_absolute_root_links() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let volume = tmp.path().join("volume");
    fs::create_dir_all(volume.join("Example.app/Contents"))?;
    make_symlink(Path::new("/Applications"), &volume.join("Applications"))?;
    make_symlink(Path::new("Example.app"), &volume.join("Current.app"))?;
    make_symlink(
        Path::new("/usr/lib"),
        &volume.join("Example.app/Contents/lib"),
    )?;

    let dest = tmp.path().join("skipped");
    copy_dmg_volume(&volume, &dest, None, true)?;
    assert!(fs::symlink_metadata(dest.join("Applications")).is_err());
    // Only absolute links at the root of the volume are left out.
    assert!(fs::symlink_metadata(dest.join("Current.app"))?.is_symlink());
    assert!(fs::symlink_metadata(dest.join("Example.app/Contents/lib"))?.is_symlink());

    let dest = tmp.path().join("kept");
    copy_dmg_volume(&volume, &dest, None, false)?;
    assert!(fs::symlink_metadata(dest.join("Applications"))?.is_symlink());
    Ok(())
}
