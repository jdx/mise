use super::*;

#[test]
fn windows_drive_mounts_are_recognized() {
    for p in ["/mnt/c", "/mnt/c/Windows/System32", "/mnt/D/tools"] {
        assert!(is_windows_drive_mount(Path::new(p)), "{p}");
    }
    for p in [
        "/mnt",
        "/mnt/wsl",
        "/mnt/cc/x",
        "/usr/bin",
        "mnt/c/x",
        "/home/mnt/c",
        "/mnt/c/mise/../custom-bin",
        "/mnt/c/..",
    ] {
        assert!(!is_windows_drive_mount(Path::new(p)), "{p}");
    }
}

#[cfg(unix)]
#[test]
fn dispatch_dirs_include_another_data_dirs_shims() {
    let tmp = tempfile::tempdir().unwrap();
    let shims = tmp.path().join("shims");
    fs::create_dir(&shims).unwrap();
    fs::write(shims.join("gem"), "").unwrap();
    assert!(!is_mise_dispatch_dir(&shims));

    // A link to a mise that no longer exists still marks the farm.
    std::os::unix::fs::symlink(tmp.path().join("bin/mise"), shims.join("ruby")).unwrap();
    assert!(is_mise_dispatch_dir(&shims));

    // Casing is ignored only where the filesystem ignores it.
    let upper = tmp.path().join("other/SHIMS");
    fs::create_dir_all(&upper).unwrap();
    std::os::unix::fs::symlink(tmp.path().join("bin/mise"), upper.join("ruby")).unwrap();
    assert_eq!(is_mise_dispatch_dir(&upper), cfg!(target_os = "macos"));

    // A shared directory holding shims keeps its other executables.
    let bin = tmp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(tmp.path().join("elsewhere/mise"), bin.join("ruby")).unwrap();
    assert!(!is_mise_dispatch_dir(&bin));
}
