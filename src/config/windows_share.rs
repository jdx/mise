//! Finding out that a path leads to a Windows network share without opening it.
//!
//! Safe mode loads project config that nobody has reviewed, and such a config, or a link in the
//! checkout, can name `\\server\share\...`. Resolving that path, or only asking whether it
//! exists, contacts the server and signs in to it with the user's account. So safe mode asks
//! here before it looks at a path the project chose. Everything here is `false` on other
//! systems, where a path names no server.

use crate::config::config_file::config_root::is_link;
use crate::dirs;
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf, Prefix, absolute};
use std::sync::LazyLock;

/// What a path on a network share starts with.
#[derive(Debug, PartialEq, Eq)]
enum Share {
    /// `\\server\share`, in one spelling.
    Unc(OsString, OsString),
    /// A drive letter the user mapped to a share.
    Drive(u8),
    /// Another device, such as `\\.\pipe`, which can also name a server.
    Device,
}

/// Whether `path` is on a network share that this process is not already working on.
fn names_network_share(path: &Path) -> bool {
    share_of(path, is_remote_drive)
        .is_some_and(|share| share == Share::Device || !current_shares().contains(&share))
}

/// The share `path` is on, if any. `is_remote` tells a mapped drive from a local one.
fn share_of(path: &Path, is_remote: impl Fn(u8) -> bool) -> Option<Share> {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            let letter = letter.to_ascii_uppercase();
            is_remote(letter).then_some(Share::Drive(letter))
        }
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => Some(Share::Unc(
            server.to_ascii_lowercase(),
            share.to_ascii_lowercase(),
        )),
        // a drive mounted in a folder has no letter
        Prefix::Verbatim(name) if name.to_string_lossy().starts_with("Volume{") => None,
        _ => Some(Share::Device),
    }
}

/// Whether the drive `letter` is mapped to a share, from what Windows knows of its drives.
#[cfg(windows)]
fn is_remote_drive(letter: u8) -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    // `DRIVE_REMOTE`, which windows-sys keeps behind another feature
    const DRIVE_REMOTE: u32 = 4;
    let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: `root` is a wide string that ends in a zero and outlives the call.
    unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
}

#[cfg(not(windows))]
fn is_remote_drive(_letter: u8) -> bool {
    false
}

/// The share the current directory is on, as written and behind a mapped drive. A project can be
/// on a share itself, such as `\\wsl.localhost\Ubuntu`; the user then uses that one already, and
/// a path that stays on it contacts nobody new.
fn current_shares() -> &'static [Share] {
    static SHARES: LazyLock<Vec<Share>> = LazyLock::new(|| {
        let Some(cwd) = dirs::CWD.as_ref() else {
            return vec![];
        };
        let resolved = cwd.canonicalize().ok();
        std::iter::once(cwd)
            .chain(&resolved)
            .filter_map(|dir| share_of(dir, is_remote_drive))
            .collect()
    });
    &SHARES
}

/// Whether opening `path` on Windows would reach a network share, by its own spelling or
/// through a link on the way. The links are read one at a time, as Windows follows them, and
/// none is followed before its target is known to be on a drive. A link that cannot be read
/// counts as leading to a share. The share the current directory is on does not count.
pub(super) fn leads_to_network_share(path: &Path) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let mut path = path.to_path_buf();
    // as many links as Windows follows in one path
    for _ in 0..=63 {
        // Windows takes out `..` before it looks at any link. This does the same, and reads
        // no file.
        let Ok(spelled) = absolute(&path) else {
            return true;
        };
        if names_network_share(&spelled) {
            return true;
        }
        let mut walked = PathBuf::new();
        let mut components = spelled.components();
        let mut followed = None;
        while let Some(component) = components.next() {
            walked.push(component);
            if !matches!(component, Component::Normal(_)) || !is_link(&walked) {
                continue;
            }
            let (Ok(target), Some(dir)) = (std::fs::read_link(&walked), walked.parent()) else {
                return true;
            };
            followed = Some(dir.join(target).join(components.as_path()));
            break;
        }
        match followed {
            Some(next) => path = next,
            None => return false,
        }
    }
    true
}

/// Whether going through `path` and the `depth` levels below it, links to other folders
/// included, would reach a network share. Also `true` when that takes looking at more than
/// `limit` entries, or one of them cannot be read.
pub(super) fn tree_reaches_network_share(path: &Path, depth: usize, limit: usize) -> bool {
    if !cfg!(windows) {
        return false;
    }
    if leads_to_network_share(path) {
        return true;
    }
    let mut visited = 0;
    let mut seen = HashSet::new();
    let mut folders = vec![(path.to_path_buf(), depth)];
    while let Some((folder, depth)) = folders.pop() {
        let resolved = match folder.canonicalize() {
            Ok(resolved) => resolved,
            // nothing to go through, as for a link whose target is missing
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return true,
        };
        if !seen.insert((resolved, depth)) {
            continue;
        }
        let mut walk = walkdir::WalkDir::new(&folder).max_depth(depth).into_iter();
        while let Some(entry) = walk.next() {
            let Ok(entry) = entry else {
                return true;
            };
            if entry.depth() == 0 {
                continue;
            }
            visited += 1;
            if visited > limit {
                return true;
            }
            if is_link(entry.path()) {
                if entry.file_type().is_dir() {
                    // a junction that is taken for a plain folder
                    walk.skip_current_dir();
                }
                if leads_to_network_share(entry.path()) {
                    return true;
                }
                // without a depth to use up, a loop ends at a folder already seen
                let left = match depth {
                    usize::MAX => depth,
                    _ => depth - entry.depth(),
                };
                folders.push((entry.into_path(), left));
            }
        }
    }
    false
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::os::windows::fs::{symlink_dir, symlink_file};

    #[test]
    fn a_network_share_is_told_from_a_drive() {
        assert!(names_network_share(Path::new(r"\\server\share\a.toml")));
        assert!(names_network_share(Path::new("//server/share/a.toml")));
        assert!(names_network_share(Path::new(
            r"\\?\UNC\server\share\a.toml"
        )));
        assert!(!names_network_share(Path::new(r"C:\shared\a.toml")));
        assert!(!names_network_share(Path::new(r"\\?\Volume{0-1}\a.toml")));
        assert!(!names_network_share(Path::new("shared/a.toml")));
    }

    #[test]
    fn a_share_has_one_spelling() {
        let of = |path: &str| share_of(Path::new(path), |letter| letter == b'Z');
        let share = of(r"\\Server\Share\a");
        assert!(share.is_some());
        assert_eq!(share, of(r"\\?\UNC\server\share\b"));
        assert_ne!(share, of(r"\\server\other\a"));
        assert_eq!(of(r"C:\a"), None);
        assert_eq!(of(r"z:\a"), Some(Share::Drive(b'Z')));
        assert_eq!(of(r"\\?\Z:\a"), Some(Share::Drive(b'Z')));
        assert_eq!(of(r"\\?\GLOBALROOT\Device\Mup\server"), Some(Share::Device));
    }

    #[test]
    fn a_junction_on_the_way_to_a_network_share_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("real")).unwrap();
        std::fs::create_dir(root.join("tasks")).unwrap();
        for junction in ["junction", r"tasks\junction"] {
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(root.join(junction))
                .arg(root.join("real"))
                .output()
                .unwrap();
            assert!(made.status.success(), "mklink /J failed");
        }
        let tasks = root.join("tasks");
        assert!(!leads_to_network_share(&root.join(r"junction\share")));
        assert!(!tree_reaches_network_share(&tasks, usize::MAX, 100));
        if symlink_dir(r"\\mise-test.invalid\share", root.join(r"real\share")).is_err() {
            return; // this account may not create symlinks
        }
        assert!(leads_to_network_share(&root.join(r"junction\share")));
        assert!(leads_to_network_share(&root.join(r"junction\share\a")));
        assert!(tree_reaches_network_share(&tasks, usize::MAX, 100));
    }

    #[test]
    fn a_link_to_a_network_share_is_found_without_following_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("real")).unwrap();
        std::fs::write(root.join("real/a.toml"), "").unwrap();
        // no such server: following one of these links would fail, and take seconds
        let share = r"\\mise-test.invalid\share";
        if symlink_file(format!(r"{share}\a.toml"), root.join("file.toml")).is_err() {
            return; // this account may not create symlinks
        }
        symlink_dir(share, root.join("dir")).unwrap();
        symlink_file("file.toml", root.join("chain.toml")).unwrap();
        symlink_dir("real", root.join("inside")).unwrap();
        symlink_file(r"inside\..\file.toml", root.join("dots.toml")).unwrap();
        symlink_file("loop.toml", root.join("loop.toml")).unwrap();
        for path in [
            "file.toml",
            "dir/a.toml",
            "chain.toml",
            "real/../file.toml",
            "inside/../dir/a.toml",
            "dots.toml",
            "loop.toml",
        ] {
            assert!(leads_to_network_share(&root.join(path)), "{path}");
        }
        for path in [
            "real/a.toml",
            "inside/a.toml",
            "absent/a.toml",
            "dir/../real/a.toml",
        ] {
            assert!(!leads_to_network_share(&root.join(path)), "{path}");
        }
    }

    #[test]
    fn a_link_to_a_network_share_is_found_below_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for folder in ["plain/sub", "tasks", "other"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        // each links to the other
        if symlink_dir(root.join("other"), root.join("tasks/other")).is_err() {
            return; // this account may not create symlinks
        }
        symlink_dir(root.join("tasks"), root.join("other/tasks")).unwrap();
        assert!(!tree_reaches_network_share(
            &root.join("plain"),
            usize::MAX,
            100
        ));
        assert!(!tree_reaches_network_share(
            &root.join("tasks"),
            usize::MAX,
            100
        ));
        assert!(!tree_reaches_network_share(
            &root.join("absent"),
            usize::MAX,
            100
        ));
        assert!(tree_reaches_network_share(
            &root.join("tasks"),
            usize::MAX,
            1
        ));

        symlink_dir(r"\\mise-test.invalid\share", root.join("other/share")).unwrap();
        assert!(tree_reaches_network_share(
            &root.join("tasks"),
            usize::MAX,
            100
        ));
        assert!(!tree_reaches_network_share(
            &root.join("plain"),
            usize::MAX,
            100
        ));
        // tasks/other/share is two levels down
        assert!(!tree_reaches_network_share(&root.join("tasks"), 1, 100));
        assert!(tree_reaches_network_share(&root.join("tasks"), 2, 100));
    }
}
