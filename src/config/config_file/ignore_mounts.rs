//! Keeps `ignored_config_paths` away from mounts that can hang.
//!
//! Matching an entry through symlinks means resolving it, and resolving a path on a FUSE,
//! automount or network mount blocks for as long as the mount does not answer. Every command,
//! `mise activate` and `hook-env` among them, checks configs against every entry, so one dead
//! mount in the list would stall the shell anywhere on the machine.

use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use once_cell::sync::Lazy;

/// As many links as Linux follows in one path.
const MAX_LINKS: usize = 40;

/// What is mounted at a point.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Local,
    /// A filesystem that answers from another process or machine.
    Remote,
    /// A remote one that is autofs with nothing mounted over it. Each name in it can be a key
    /// that is mounted on its own when first looked up.
    Autofs,
}

/// The mount points that paths lead to.
#[derive(Debug, Default, PartialEq)]
struct Mounts(HashMap<PathBuf, Kind>);

impl Mounts {
    /// The mount that `path` is on.
    fn of<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        path.ancestors().find(|dir| self.0.contains_key(*dir))
    }

    fn is_remote(&self, mount: &Path) -> bool {
        self.0.get(mount).is_some_and(|kind| *kind != Kind::Local)
    }
}

/// Reading the mount table does not touch any of the mounts.
static MOUNTS: Lazy<Mounts> = Lazy::new(|| {
    std::fs::read("/proc/self/mountinfo")
        .map(|mountinfo| parse_mounts(&mountinfo))
        .unwrap_or_default()
});

/// Every config and directory is checked against every entry, so each entry is followed once.
static WALKS: Lazy<Walks> = Lazy::new(Walks::default);

/// Whether resolving `entry` would look something up on a remote mount that `candidate`, a
/// resolved path, is not on. Such an entry is only compared as written.
pub(super) fn leads_into_other_mount(entry: &Path, candidate: &Path) -> bool {
    WALKS.enters_other_mount(entry, candidate, &MOUNTS)
}

/// Forgets the walks, so that entries created or retargeted since are followed again.
pub(super) fn clear_walks() {
    WALKS.clear();
}

/// What following an entry found.
#[derive(Clone)]
struct Walk {
    /// The remote mount points and autofs keys the entry goes through, which a candidate has to
    /// be under.
    through: Vec<PathBuf>,
    /// The remote mounts that names of the entry are looked up on, which a candidate has to be
    /// on.
    looked_up_on: Vec<PathBuf>,
    /// Whether the whole entry was followed. If not, it stopped at the last remote mount found.
    complete: bool,
}

/// The walks made so far, by entry.
#[derive(Default)]
struct Walks(Mutex<HashMap<PathBuf, Walk>>);

impl Walks {
    fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    fn enters_other_mount(&self, entry: &Path, candidate: &Path, mounts: &Mounts) -> bool {
        if mounts.0.values().all(|kind| *kind == Kind::Local) || !entry.is_absolute() {
            return false;
        }
        let on = mounts.of(candidate);
        let outside = |walk: &Walk| {
            walk.through.iter().any(|m| !candidate.starts_with(m))
                || walk.looked_up_on.iter().any(|m| on != Some(m.as_path()))
        };
        // Held while following, so that a walk begun before `clear` cannot be stored after it.
        let mut walks = self.0.lock().unwrap();
        if let Some(walk) = walks.get(entry) {
            if outside(walk) {
                return true;
            }
            if walk.complete {
                return false;
            }
        }
        // Not made yet, or it stopped at a mount that `candidate` is in and can go further.
        let walk = follow(entry, candidate, mounts);
        let entered = outside(&walk);
        walks.insert(entry.to_path_buf(), walk);
        entered
    }
}

/// Follows `entry` one name at a time, as resolving it would, and stops before the first
/// remote mount point or autofs key `candidate` is not under, or lookup on a remote mount it is
/// not on.
fn follow(entry: &Path, candidate: &Path, mounts: &Mounts) -> Walk {
    let on = mounts.of(candidate);
    let mut pending: VecDeque<OsString> = names(entry).collect();
    let mut resolved = PathBuf::from("/");
    let mut walk = Walk {
        through: vec![],
        looked_up_on: vec![],
        complete: false,
    };
    let mut links = 0;
    while let Some(name) = pending.pop_front() {
        if name == ".." {
            resolved.pop();
            continue;
        }
        resolved.push(name);
        // A mount point is known from the table to be a directory, so there is no link to
        // read. Resolving the entry still asks the mounted filesystem about it.
        if mounts.0.contains_key(&resolved) {
            if mounts.is_remote(&resolved) {
                walk.through.push(resolved.clone());
                if !candidate.starts_with(&resolved) {
                    return walk;
                }
            }
            continue;
        }
        // A directory above the candidate is on the autofs mount too, so being on that mount
        // does not make another key safe to look up.
        let parent = resolved.parent();
        if parent.is_some_and(|parent| mounts.0.get(parent) == Some(&Kind::Autofs)) {
            walk.through.push(resolved.clone());
            if !candidate.starts_with(&resolved) {
                return walk;
            }
        }
        if let Some(mount) = mounts.of(&resolved).filter(|m| mounts.is_remote(m)) {
            walk.looked_up_on.push(mount.to_path_buf());
            if on != Some(mount) {
                return walk;
            }
        }
        let Ok(target) = std::fs::read_link(&resolved) else {
            // Not a link, or missing, which `canonicalize` reports itself.
            continue;
        };
        links += 1;
        if links > MAX_LINKS {
            break;
        }
        resolved.pop();
        if target.is_absolute() {
            resolved = PathBuf::from("/");
        }
        for name in names(&target).collect::<Vec<_>>().into_iter().rev() {
            pending.push_front(name);
        }
    }
    walk.complete = true;
    walk
}

/// The names of `path`, `..` included.
fn names(path: &Path) -> impl Iterator<Item = OsString> + '_ {
    path.components().filter_map(|c| match c {
        Component::Normal(name) => Some(name.to_os_string()),
        Component::ParentDir => Some(OsString::from("..")),
        _ => None,
    })
}

/// One line of `/proc/self/mountinfo`.
struct MountLine<'a> {
    id: &'a [u8],
    parent: &'a [u8],
    mount_point: PathBuf,
    fstype: &'a OsStr,
}

/// The mounts listed in `/proc/self/mountinfo` that paths still lead to.
fn parse_mounts(mountinfo: &[u8]) -> Mounts {
    let lines: Vec<_> = mountinfo
        .split(|b| *b == b'\n')
        .filter_map(|line| {
            let mut fields = line.split(|b| *b == b' ');
            let id = fields.next()?;
            let parent = fields.next()?;
            let mount_point = unescape(fields.nth(2)?);
            // Optional fields end with a lone `-`, and the filesystem type follows it.
            let fstype = fields.skip_while(|f| *f != b"-").nth(1)?;
            Some(MountLine {
                id,
                parent,
                mount_point,
                fstype: OsStr::from_bytes(fstype),
            })
        })
        .collect();
    let by_id: HashMap<_, _> = lines.iter().map(|line| (line.id, line)).collect();
    let mut children: HashMap<_, Vec<_>> = HashMap::new();
    // The root of a namespace can name itself as its parent.
    for line in lines.iter().filter(|line| line.id != line.parent) {
        children.entry(line.parent).or_default().push(line);
    }
    Mounts(
        lines
            .iter()
            .filter(|line| !is_hidden(line, &by_id, &children))
            .map(|line| (line.mount_point.clone(), kind(line.fstype)))
            .collect(),
    )
}

/// Whether another mount covers `line`: one made over it at the same point, or one made over a
/// directory above it or above a mount it sits in.
fn is_hidden(
    line: &MountLine,
    by_id: &HashMap<&[u8], &MountLine>,
    children: &HashMap<&[u8], Vec<&MountLine>>,
) -> bool {
    let children_of = |id| children.get(id).into_iter().flatten();
    if children_of(line.id).any(|over| over.mount_point == line.mount_point) {
        return true;
    }
    std::iter::successors(Some(line), |line| by_id.get(line.parent).copied())
        // The table is a tree, but do not loop forever on one that is not.
        .take(by_id.len())
        .any(|line| {
            children_of(line.parent).any(|other| {
                other.mount_point != line.mount_point
                    && line.mount_point.starts_with(&other.mount_point)
            })
        })
}

/// `fuseblk`, a FUSE driver for a local disk such as ntfs-3g, counts as local.
fn kind(fstype: &OsStr) -> Kind {
    match &*fstype.to_string_lossy() {
        "autofs" => Kind::Autofs,
        "fuse" | "nfs" | "nfs4" | "cifs" | "smb3" => Kind::Remote,
        fstype if fstype.starts_with("fuse.") => Kind::Remote,
        _ => Kind::Local,
    }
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
    use std::collections::BTreeSet;
    use std::os::unix::fs::symlink;

    use super::*;

    /// A local root, and the given mounts as remote ones.
    fn remote(paths: &[&Path]) -> Mounts {
        let mut mounts = Mounts::default();
        mounts.0.insert(PathBuf::from("/"), Kind::Local);
        mounts
            .0
            .extend(paths.iter().map(|p| (p.to_path_buf(), Kind::Remote)));
        mounts
    }

    fn remote_points(mounts: &Mounts) -> BTreeSet<&Path> {
        let remote = mounts.0.iter().filter(|(_, kind)| **kind != Kind::Local);
        remote.map(|(point, _)| point.as_path()).collect()
    }

    #[test]
    fn parses_remote_mount_points() {
        let mountinfo = b"\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
40 22 0:40 / /mnt/auto rw shared:2 - autofs systemd-1 rw,direct
41 22 0:41 / /mnt/my\\040drive rw shared:3 master:1 - fuse.sshfs host: rw
42 22 0:42 / /srv/nfs rw - nfs4 server:/ rw
43 22 8:2 / /mnt/windows rw - fuseblk /dev/sdb1 rw
44 22 0:44 / /mnt/covered rw - fuse.sshfs host: rw
45 44 8:3 / /mnt/covered rw - ext4 /dev/sdc1 rw
46 22 0:46 / /mnt/triggered rw - autofs systemd-1 rw,direct
47 46 0:47 / /mnt/triggered rw - nfs4 server:/ rw
48 22 0:48 / /mnt/under/share rw - fuse.sshfs host: rw
49 48 0:49 / /mnt/under/share/nested rw - nfs4 server:/ rw
50 22 8:4 / /mnt/under rw - ext4 /dev/sdd1 rw
51 50 0:51 / /mnt/under/other rw - cifs //host/share rw
";
        let mounts = parse_mounts(mountinfo);
        let expected = [
            "/mnt/auto",
            "/mnt/my drive",
            "/srv/nfs",
            "/mnt/triggered",
            "/mnt/under/other",
        ];
        assert_eq!(remote_points(&mounts), expected.map(Path::new).into());
        // The local mounts that are on top are kept as well.
        assert_eq!(mounts.0.get(Path::new("/mnt/covered")), Some(&Kind::Local));
        assert_eq!(mounts.0.get(Path::new("/mnt/auto")), Some(&Kind::Autofs));
        assert_eq!(mounts.0.get(Path::new("/mnt/under/share")), None);
    }

    #[test]
    fn root_that_is_its_own_parent_hides_nothing() {
        let mountinfo = b"\
22 22 8:1 / / rw - ext4 /dev/sda1 rw
40 22 0:40 / /mnt/remote rw - nfs4 server:/ rw
";
        assert_eq!(parse_mounts(mountinfo), remote(&[Path::new("/mnt/remote")]));
    }

    #[test]
    fn leaves_other_autofs_keys_alone() {
        // Nothing below the map is on disk: it is told apart by name.
        let map = Path::new("/nonexistent-autofs");
        let me = map.join("me");
        let mut mounts = remote(&[&me]);
        mounts.0.insert(map.to_path_buf(), Kind::Autofs);

        let walks = Walks::default();
        let candidate = me.join("project");
        assert!(walks.enters_other_mount(&map.join("other"), &candidate, &mounts));
        assert!(!walks.enters_other_mount(&me, &candidate, &mounts));
        assert!(!walks.enters_other_mount(&me.join("old"), &candidate, &mounts));
        // The map itself, which discovery checks too, is above no key.
        assert!(walks.enters_other_mount(&map.join("other"), map, &mounts));
    }

    #[test]
    fn tells_mounts_apart_by_more_than_the_prefix() {
        let share = Path::new("/nonexistent-share");
        let bound = share.join("bound");
        let mut mounts = remote(&[share]);
        mounts.0.insert(bound.clone(), Kind::Local);

        // A local mount inside a remote one is a different mount.
        let walks = Walks::default();
        assert!(walks.enters_other_mount(&share.join("old"), &bound.join("project"), &mounts));
        assert!(!walks.enters_other_mount(&bound.join("old"), &bound.join("project"), &mounts));
        // The remote mount point itself is on the way to the candidate.
        assert!(!walks.enters_other_mount(share, &bound.join("project"), &mounts));

        // So is any other mount when the root itself is remote.
        mounts.0.insert(PathBuf::from("/"), Kind::Remote);
        let walks = Walks::default();
        let entry = Path::new("/nonexistent-entry");
        assert!(walks.enters_other_mount(entry, &bound, &mounts));
        assert!(!walks.enters_other_mount(entry, Path::new("/project"), &mounts));
    }

    #[test]
    fn follows_links_into_another_mount() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        // The mount is only a name here: nothing below it is looked at.
        let mount = root.join("mount");
        let mounts = remote(&[&mount]);
        let local = root.join("local");
        std::fs::create_dir_all(&local).unwrap();
        symlink("mount/project", root.join("relative")).unwrap();
        symlink(&mount, root.join("absolute")).unwrap();
        symlink("../local", local.join("again")).unwrap();

        let walks = Walks::default();
        let enters = |entry: PathBuf| walks.enters_other_mount(&entry, &local, &mounts);
        assert!(enters(mount.clone()));
        assert!(enters(mount.join("project")));
        assert!(enters(root.join("relative")));
        assert!(enters(root.join("absolute").join("project")));
        assert!(!enters(local.clone()));
        assert!(!enters(local.join("again").join("missing")));
        // From inside the mount the entry is resolved as usual.
        assert!(!walks.enters_other_mount(
            &mount.join("project"),
            &mount.join("project").join("mise.toml"),
            &mounts
        ));
    }

    #[test]
    fn follows_an_entry_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mount = root.join("mount");
        let mounts = remote(&[&mount]);
        std::fs::create_dir_all(&mount).unwrap();
        let link = root.join("link");
        symlink(mount.join("hop"), &link).unwrap();
        symlink(&root, mount.join("hop")).unwrap();

        let walks = Walks::default();
        assert!(walks.enters_other_mount(&link, &root, &mounts));
        // A candidate on the mount where the walk stopped takes it further.
        assert!(!walks.enters_other_mount(&link, &mount, &mounts));
        // The finished walk answers without reading the links again.
        std::fs::remove_file(&link).unwrap();
        assert!(walks.enters_other_mount(&link, &root, &mounts));
        assert!(!walks.enters_other_mount(&link, &mount, &mounts));
        walks.clear();
        assert!(!walks.enters_other_mount(&link, &root, &mounts));
    }
}
