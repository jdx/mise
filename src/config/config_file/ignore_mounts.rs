//! Keeps `ignored_config_paths` away from mounts that can hang.
//!
//! Matching an entry through symlinks means resolving it, and resolving a path on a FUSE,
//! automount or network mount blocks for as long as the mount does not answer. Every command,
//! `mise activate` and `hook-env` among them, checks configs against every entry, so one dead
//! mount in the list would stall the shell anywhere on the machine.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

use once_cell::sync::Lazy;

/// As many links as Linux follows in one path.
const MAX_LINKS: usize = 40;

/// Where filesystems that answer from another process or machine are mounted. Reading the
/// mount table does not touch any of them.
static REMOTE_MOUNTS: Lazy<Vec<PathBuf>> = Lazy::new(|| {
    std::fs::read("/proc/self/mountinfo")
        .map(|mountinfo| parse_remote_mounts(&mountinfo))
        .unwrap_or_default()
});

/// Whether resolving `entry` would look into a remote mount that `candidate`, a resolved path,
/// is not in. Such an entry is only compared as written.
pub(super) fn leads_into_other_mount(entry: &Path, candidate: &Path) -> bool {
    enters_other_mount(entry, candidate, &REMOTE_MOUNTS)
}

/// Follows `entry` one name at a time, as resolving it would, and stops before the first
/// lookup that a remote mount would have to answer.
fn enters_other_mount(entry: &Path, candidate: &Path, mounts: &[PathBuf]) -> bool {
    if mounts.is_empty() || !entry.is_absolute() {
        return false;
    }
    let mut pending: VecDeque<OsString> = names(entry).collect();
    let mut resolved = PathBuf::from("/");
    let mut links = 0;
    while let Some(name) = pending.pop_front() {
        if name == ".." {
            resolved.pop();
            continue;
        }
        resolved.push(name);
        // A mount point is known from the table to be a directory, so nothing has to be
        // asked about it.
        if mounts.contains(&resolved) {
            if !candidate.starts_with(&resolved) {
                return true;
            }
            continue;
        }
        let Ok(target) = std::fs::read_link(&resolved) else {
            // Not a link, or missing, which `canonicalize` reports itself.
            continue;
        };
        links += 1;
        if links > MAX_LINKS {
            return false;
        }
        resolved.pop();
        if target.is_absolute() {
            resolved = PathBuf::from("/");
        }
        for name in names(&target).collect::<Vec<_>>().into_iter().rev() {
            pending.push_front(name);
        }
    }
    false
}

/// The names of `path`, `..` included.
fn names(path: &Path) -> impl Iterator<Item = OsString> + '_ {
    path.components().filter_map(|c| match c {
        Component::Normal(name) => Some(name.to_os_string()),
        Component::ParentDir => Some(OsString::from("..")),
        _ => None,
    })
}

/// The mount points of the remote filesystems listed in `/proc/self/mountinfo`.
fn parse_remote_mounts(mountinfo: &[u8]) -> Vec<PathBuf> {
    mountinfo
        .split(|b| *b == b'\n')
        .filter_map(|line| {
            let mut fields = line.split(|b| *b == b' ');
            let mount_point = fields.nth(4)?;
            // Optional fields end with a lone `-`, and the filesystem type follows it.
            let fstype = fields.skip_while(|f| *f != b"-").nth(1)?;
            is_remote(OsStr::from_bytes(fstype)).then(|| unescape(mount_point))
        })
        .collect()
}

/// `fuseblk`, a FUSE driver for a local disk such as ntfs-3g, is left out.
fn is_remote(fstype: &OsStr) -> bool {
    let fstype = fstype.to_string_lossy();
    matches!(
        &*fstype,
        "autofs" | "fuse" | "nfs" | "nfs4" | "cifs" | "smb3"
    ) || fstype.starts_with("fuse.")
}

/// The mount table writes space, tab, newline and backslash as `\` and three octal digits.
fn unescape(field: &[u8]) -> PathBuf {
    let mut bytes = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&first, tail)) = rest.split_first() {
        let escaped = (first == b'\\')
            .then(|| tail.get(..3))
            .flatten()
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match escaped {
            Some(byte) => {
                bytes.push(byte);
                rest = &tail[3..];
            }
            None => {
                bytes.push(first);
                rest = tail;
            }
        }
    }
    PathBuf::from(OsString::from_vec(bytes))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn parses_remote_mount_points() {
        let mountinfo = b"\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
40 22 0:40 / /mnt/auto rw shared:2 - autofs systemd-1 rw,direct
41 22 0:41 / /mnt/my\\040drive rw shared:3 master:1 - fuse.sshfs host: rw
42 22 0:42 / /srv/nfs rw - nfs4 server:/ rw
43 22 8:2 / /mnt/windows rw - fuseblk /dev/sdb1 rw
";
        assert_eq!(
            parse_remote_mounts(mountinfo),
            ["/mnt/auto", "/mnt/my drive", "/srv/nfs"].map(PathBuf::from)
        );
    }

    #[test]
    fn follows_links_into_another_mount() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        // The mount is only a name here: nothing below it is looked at.
        let mount = root.join("mount");
        let mounts = vec![mount.clone()];
        let local = root.join("local");
        std::fs::create_dir_all(&local).unwrap();
        symlink("mount/project", root.join("relative")).unwrap();
        symlink(&mount, root.join("absolute")).unwrap();
        symlink("../local", local.join("again")).unwrap();

        let enters = |entry: PathBuf| enters_other_mount(&entry, &local, &mounts);
        assert!(enters(mount.clone()));
        assert!(enters(mount.join("project")));
        assert!(enters(root.join("relative")));
        assert!(enters(root.join("absolute").join("project")));
        assert!(!enters(local.clone()));
        assert!(!enters(local.join("again").join("missing")));
        // From inside the mount the entry is resolved as usual.
        assert!(!enters_other_mount(
            &mount.join("project"),
            &mount.join("project").join("mise.toml"),
            &mounts
        ));
    }
}
