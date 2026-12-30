use super::*;

#[test]
fn windows_drive_mounts_are_recognized() {
    for p in ["/mnt/c", "/mnt/c/Windows/System32", "/mnt/D/tools"] {
        assert!(is_on_windows_drive(Path::new(p), &[]), "{p}");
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
        assert!(!is_on_windows_drive(Path::new(p), &[]), "{p}");
    }
}

#[test]
fn windows_drives_are_found_where_wsl_mounted_them() {
    // From WSL 2 with `root=/` in /etc/wsl.conf, shortened, and a WSL 1 line.
    let mounts = parse_mounts(
        r"/dev/sdd / ext4 rw,relatime 0 0
drivers /usr/lib/wsl/drivers 9p ro,nosuid,aname=drivers;fmask=222;dmask=222,trans=fd 0 0
C:\134 /c 9p rw,noatime,aname=drvfs;path=C:\;uid=0;gid=0;symlinkroot=/,trans=fd 0 0
D:\134 /my\040drives/d 9p rw,noatime,aname=drvfs;path=D:\;uid=0,trans=fd 0 0
E: /e drvfs rw,noatime,uid=0 0 0
/dev/sdd /c/native ext4 rw,relatime 0 0
/dev/sdd /mnt/c/native ext4 rw,relatime 0 0
broken
",
    );
    let windows = mounts.iter().filter(|mount| mount.windows);
    assert!(
        windows
            .map(|mount| mount.dir.as_path())
            .eq(["/c", "/my drives/d", "/e"].map(Path::new))
    );
    for p in [
        "/c",
        "/c/Windows/System32",
        "/my drives/d/x",
        "/e/x",
        "/mnt/c/x",
        "/c/native2",
    ] {
        assert!(is_on_windows_drive(Path::new(p), &mounts), "{p}");
    }
    for p in [
        "/cc/x",
        "/usr/lib/wsl/drivers",
        "/f/x",
        "/c/native/bin",
        "/mnt/c/native/bin",
        "/c/../usr/bin",
        "c/x",
    ] {
        assert!(!is_on_windows_drive(Path::new(p), &mounts), "{p}");
    }
}

#[cfg(unix)]
#[test]
fn dispatch_dirs_include_another_data_dirs_shims() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    // Each case has its own directory, since a directory is read once.
    let dir = |name: &str| {
        let dir = tmp.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    };
    let mise = tmp.path().join("bin/mise");

    let other = dir("other/shims");
    fs::write(other.join("gem"), "#!/bin/sh\nexec rbenv exec gem\n").unwrap();
    assert!(!is_mise_dispatch_dir(&other));

    // A link to a mise that no longer exists still marks the farm.
    let links = dir("links/shims");
    symlink(&mise, links.join("ruby")).unwrap();
    assert!(is_mise_dispatch_dir(&links));

    // A farm can hold only plugin shims, which are scripts.
    let scripts = dir("scripts/shims");
    let script = format!("{GENERATED_SHELL_SHIM_HEADER}mise x -- gem \"$@\"\n");
    fs::write(scripts.join("gem"), script).unwrap();
    assert!(is_mise_dispatch_dir(&scripts));

    // Plugin shims from before the header count too.
    let legacy = dir("legacy/shims");
    let script = "#!/bin/sh\nexport ASDF_DATA_DIR=/tmp/mise\nexport PATH=\"/tmp/fake:$PATH\"\nmise x -- gem \"$@\"\n";
    fs::write(legacy.join("gem"), script).unwrap();
    assert!(is_mise_dispatch_dir(&legacy));

    // Casing is ignored only where the filesystem ignores it.
    let upper = dir("upper/SHIMS");
    symlink(&mise, upper.join("ruby")).unwrap();
    assert_eq!(is_mise_dispatch_dir(&upper), cfg!(target_os = "macos"));

    // A relative entry is judged only from a known subprocess directory.
    let child = tmp.path().join("links");
    assert!(!is_mise_dispatch_dir(Path::new("shims")));
    assert_eq!(strip_shims_from_path_in("shims", &child), "");

    // This process's own lookups search a relative entry from its directory.
    let here = tempfile::tempdir_in(".").unwrap();
    let relative = Path::new(here.path().file_name().unwrap()).join("shims");
    fs::create_dir(&relative).unwrap();
    symlink(&mise, relative.join("ruby")).unwrap();
    assert!(is_mise_dispatch_dir_here(&relative));

    // A shared directory holding shims keeps its other executables.
    let bin = dir("shared");
    symlink(&mise, bin.join("ruby")).unwrap();
    assert!(!is_mise_dispatch_dir(&bin));
}

#[cfg(windows)]
#[test]
fn dispatch_dirs_include_another_data_dirs_shims_by_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let shims = tmp.path().join("shims");
    fs::create_dir(&shims).unwrap();
    assert!(!is_mise_dispatch_dir(&tmp.path().join("shims")));

    // A directory is read once, so the marked one is another.
    let marked = tmp.path().join("marked/shims");
    fs::create_dir_all(&marked).unwrap();
    fs::write(marked.join(".mode"), "file").unwrap();
    assert!(is_mise_dispatch_dir(&marked));
}
