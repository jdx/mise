//! How much memory the cgroups of this process leave it.
use std::io;
use std::path::{Path, PathBuf};

/// How much of `system` this process may use, or `None` if there may be a
/// limit that cannot be read.
pub(super) fn available(system: u64) -> Option<u64> {
    let read = |path: &Path| std::fs::read_to_string(path);
    match present(read(Path::new("/proc/self/cgroup"))).ok()? {
        Some(groups) => {
            let mounts = std::fs::read("/proc/self/mountinfo").ok()?;
            within(system, &groups, &mounts, read)
        }
        // A kernel without cgroups.
        None => Some(system),
    }
}

/// `None` for a file that does not exist. Any other failure stays an error.
fn present(read: io::Result<String>) -> io::Result<Option<String>> {
    match read {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// The files of one cgroup version.
struct Files {
    /// Every group has this file, limited or not.
    always: &'static str,
    limit: &'static str,
    used: &'static str,
    /// The line of `memory.stat` with the page cache that the kernel can drop.
    cache: &'static str,
    /// A file that tells the root of all groups from the others, and whether it
    /// is the root that has it.
    root: (&'static str, bool),
}

/// Version 1 writes no limit as the largest number of whole pages. Nothing has
/// this much memory.
const UNLIMITED: u64 = 1 << 60;

const V1: Files = Files {
    always: "memory.limit_in_bytes",
    limit: "memory.limit_in_bytes",
    used: "memory.usage_in_bytes",
    cache: "total_inactive_file ",
    root: ("release_agent", true),
};

const V2: Files = Files {
    always: "cgroup.controllers",
    limit: "memory.max",
    used: "memory.current",
    cache: "inactive_file ",
    root: ("cgroup.type", false),
};

/// How much of `system` the cgroups in `groups`, from `/proc/self/cgroup`,
/// leave this process, or `None` if there may be a limit that cannot be read.
/// `mounts` is from `/proc/self/mountinfo`.
fn within(
    system: u64,
    groups: &str,
    mounts: &[u8],
    read: impl Fn(&Path) -> io::Result<String>,
) -> Option<u64> {
    // Version 1 has one line for each hierarchy. If it controls memory,
    // version 2 does not.
    let v1 = groups.lines().find_map(|line| {
        let (controllers, path) = line.split_once(':')?.1.split_once(':')?;
        controllers
            .split(',')
            .any(|c| c == "memory")
            .then_some(path)
    });
    let v2 = || groups.lines().find_map(|line| line.strip_prefix("0::"));
    let (files, path) = match v1 {
        Some(path) => (&V1, path),
        None => match v2() {
            Some(path) => (&V2, path),
            None => return Some(system),
        },
    };
    let (point, group) = locate(mounts, path, v1.is_some())?;
    // Without this, a group that is not there would seem to have no limit.
    read(&group.join(files.always)).ok()?;
    match left(files, &point, &group, &read).ok()? {
        Some(left) => Some(left.min(system)),
        // A container may hide a parent group, whose limit still applies.
        None => is_root(files, &point, &read).then_some(system),
    }
}

/// Whether `point` shows the root of all groups, which has no parents. The
/// mount's own root does not tell, as a cgroup namespace shows it as `/`.
fn is_root(files: &Files, point: &Path, read: impl Fn(&Path) -> io::Result<String>) -> bool {
    let (name, on_root) = files.root;
    present(read(&point.join(name))).is_ok_and(|file| file.is_some() == on_root)
}

/// The visible mount point of the hierarchy that limits memory, and the
/// directory of the group `path` below it. A container may mount only its own
/// group, but see `path` from outside. Of several mounts, this is the one that
/// shows the most parents, if no other mount is on the way to the group.
fn locate(mounts: &[u8], path: &str, v1: bool) -> Option<(PathBuf, PathBuf)> {
    let mounts = crate::linux_mounts::visible(mounts);
    // Another mount on the way to the group would show other groups' limits.
    let is_clear = |point: &Path, group: &Path| {
        !mounts.iter().any(|other| {
            other.mount_point != point
                && other.mount_point.starts_with(point)
                && group.starts_with(&other.mount_point)
        })
    };
    let shown = mounts.iter().filter_map(|mount| {
        let wanted = if v1 {
            mount.fstype == "cgroup" && mount.has_super_option("memory")
        } else {
            mount.fstype == "cgroup2"
        };
        let root = wanted.then(|| mount.root())?;
        let below = Path::new(path).strip_prefix(root).ok()?;
        let group = mount.mount_point.join(below);
        let clear = is_clear(&mount.mount_point, &group);
        Some((below.components().count(), clear, &mount.mount_point, group))
    });
    let (_, clear, point, group) = shown.max_by_key(|(depth, clear, ..)| (*depth, *clear))?;
    clear.then(|| (point.clone(), group))
}

/// What the tightest limit on `group` and its parents up to `point` leaves,
/// `None` without a limit, or an error if one cannot be read. The page cache
/// that the kernel can drop counts as available, as in `MemAvailable`.
fn left(
    files: &Files,
    point: &Path,
    group: &Path,
    read: impl Fn(&Path) -> io::Result<String>,
) -> io::Result<Option<u64>> {
    let number = |text: &str| text.trim().parse::<u64>().map_err(io::Error::other);
    let mut least = None;
    for dir in group.ancestors().take_while(|dir| dir.starts_with(point)) {
        let file = |name: &str| read(&dir.join(name));
        let limit = match present(file(files.limit))? {
            Some(limit) if limit.trim() != "max" => number(&limit)?,
            _ => continue,
        };
        if limit < UNLIMITED {
            let used = number(&file(files.used)?)?;
            // Without this, less counts as available.
            let cache = file("memory.stat").ok().and_then(|stat| {
                let line = stat.lines().find_map(|l| l.strip_prefix(files.cache))?;
                number(line).ok()
            });
            let left = limit.saturating_sub(used.saturating_sub(cache.unwrap_or(0)));
            least = Some(least.map_or(left, |least: u64| least.min(left)));
        }
    }
    Ok(least)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DENIED: &str = "denied";
    const V2_MOUNT: &[u8] = b"30 20 0:26 / /sys/fs/cgroup rw shared:7 - cgroup2 cgroup2 rw\n";
    /// As in a container: its own group is the root of the mount.
    const V1_MOUNT: &[u8] = b"\
        31 30 0:27 /docker/id /sys/fs/cgroup/cpu ro master:8 - cgroup cgroup rw,cpu\n\
        32 30 0:28 /docker/id /sys/fs/cgroup/memory ro master:9 - cgroup cgroup rw,memory\n";

    /// Reads from pairs of a path below `/sys/fs/cgroup/` and its content.
    fn files<'a>(files: &'a [(&str, &str)]) -> impl Fn(&Path) -> io::Result<String> + 'a {
        |path| {
            let path = path.strip_prefix("/sys/fs/cgroup").unwrap();
            match files.iter().find(|(name, _)| Path::new(name) == path) {
                Some((_, DENIED)) => Err(io::ErrorKind::PermissionDenied.into()),
                Some((_, text)) => Ok(format!("{text}\n")),
                None => Err(io::ErrorKind::NotFound.into()),
            }
        }
    }

    #[test]
    fn the_tightest_cgroup_limit_counts() {
        let files = files(&[
            ("cgroup.controllers", "cpu memory"),
            ("a/b/cgroup.controllers", "memory"),
            ("a/b/memory.max", "max"),
            ("a/memory.max", "1000"),
            ("a/memory.current", "700"),
            ("a/memory.stat", "anon 1\ninactive_file 200"),
            ("memory.max", "5000"),
            ("memory.current", "100"),
        ]);
        assert_eq!(
            within(9000, "1:cpu:/x\n0::/a/b\n", V2_MOUNT, &files),
            Some(500)
        );
        assert_eq!(within(9000, "0::/\n", V2_MOUNT, &files), Some(4900));
        assert_eq!(within(300, "0::/a/b\n", V2_MOUNT, &files), Some(300));
        let mounted = self::files(&[("a/b/cgroup.controllers", "")]);
        assert_eq!(within(9000, "0::/a/b\n", V2_MOUNT, mounted), Some(9000));
        assert_eq!(within(9000, "1:cpu:/x\n", V2_MOUNT, &files), Some(9000));
    }

    #[test]
    fn cgroup_v1_limits_count() {
        let limited = files(&[
            ("memory/memory.limit_in_bytes", "1000"),
            ("memory/memory.usage_in_bytes", "700"),
            (
                "memory/memory.stat",
                "inactive_file 1\ntotal_inactive_file 200",
            ),
            ("memory.max", "10"),
            ("memory.current", "0"),
        ]);
        let groups = "5:cpu,cpuacct:/docker/id\n4:hugetlb,memory:/docker/id\n0::/docker/id\n";
        assert_eq!(within(9000, groups, V1_MOUNT, &limited), Some(500));
        let unlimited = files(&[
            ("memory/memory.limit_in_bytes", "9223372036854771712"),
            ("memory/memory.usage_in_bytes", "700"),
            ("memory/release_agent", ""),
        ]);
        assert_eq!(within(9000, groups, V1_MOUNT, &unlimited), Some(9000));
        // There is a limit, but nothing says what it is.
        assert_eq!(within(9000, groups, V1_MOUNT, files(&[])), None);
    }

    #[test]
    fn a_limit_that_cannot_be_read_is_unknown() {
        let v2 = "0::/a/b\n";
        assert_eq!(within(9000, v2, V2_MOUNT, files(&[])), None);
        // A readable parent says nothing about a tighter limit below it.
        let parent = [
            ("a/b/cgroup.controllers", "memory"),
            ("a/memory.max", "1000"),
            ("a/memory.current", "0"),
        ];
        assert_eq!(within(9000, v2, V2_MOUNT, files(&parent)), Some(1000));
        for child in [
            vec![("a/b/memory.max", DENIED)],
            vec![("a/b/memory.max", "nonsense"), ("a/b/memory.current", "1")],
            vec![("a/b/memory.max", "500"), ("a/b/memory.current", DENIED)],
            vec![("a/b/memory.max", "500")],
        ] {
            let all = [&parent[..], &child].concat();
            assert_eq!(within(9000, v2, V2_MOUNT, files(&all)), None, "{child:?}");
        }
        let v1 = [
            ("memory/child/memory.limit_in_bytes", DENIED),
            ("memory/memory.limit_in_bytes", "1000"),
            ("memory/memory.usage_in_bytes", "0"),
        ];
        assert_eq!(
            within(9000, "4:memory:/docker/id/child\n", V1_MOUNT, files(&v1)),
            None
        );
    }

    #[test]
    fn a_hidden_parent_may_have_a_limit() {
        // The root of all groups has no `cgroup.type`.
        let group = [
            ("cgroup.controllers", "memory"),
            ("cgroup.type", "domain"),
            ("memory.max", "max"),
            ("a/cgroup.controllers", "memory"),
            ("a/memory.max", "max"),
        ];
        let own = br"30 20 0:26 /docker/id /sys/fs/cgroup ro - cgroup2 cgroup2 rw";
        for (path, mount) in [
            // In a cgroup namespace, a container's group looks like the root.
            ("0::/", V2_MOUNT),
            ("0::/a", V2_MOUNT),
            ("0::/docker/id", &own[..]),
        ] {
            assert_eq!(within(9000, path, mount, files(&group)), None, "{path}");
            // A limit that shows is the container's share.
            let mut limited = group.to_vec();
            limited[2].1 = "1000";
            limited.push(("memory.current", "300"));
            assert_eq!(within(9000, path, mount, files(&limited)), Some(700));
        }
        let denied = [("cgroup.controllers", "memory"), ("cgroup.type", DENIED)];
        assert_eq!(within(9000, "0::/", V2_MOUNT, files(&denied)), None);

        // In version 1, only the root of all groups has `release_agent`.
        let v1 = [
            ("memory/memory.limit_in_bytes", "9223372036854771712"),
            ("memory/memory.usage_in_bytes", "700"),
        ];
        let groups = "4:memory:/docker/id\n";
        assert_eq!(within(9000, groups, V1_MOUNT, files(&v1)), None);
    }

    #[test]
    fn a_group_is_found_below_the_root_of_its_mount() {
        let v1 = files(&[
            ("memory/child/memory.limit_in_bytes", "500"),
            ("memory/child/memory.usage_in_bytes", "100"),
            ("memory/memory.limit_in_bytes", "1000"),
            ("memory/memory.usage_in_bytes", "100"),
        ]);
        let within_v1 = |group: &str| within(9000, &format!("4:memory:{group}\n"), V1_MOUNT, &v1);
        assert_eq!(within_v1("/docker/id/child"), Some(400));
        assert_eq!(within_v1("/docker/id"), Some(900));
        // Neither a group that is gone nor one outside the mount can be read.
        assert_eq!(within_v1("/docker/id/gone"), None);
        assert_eq!(within_v1("/docker/idle"), None);
        assert_eq!(within_v1("/"), None);

        let v2 = files(&[
            ("unified/child/cgroup.controllers", "memory"),
            ("unified/child/memory.max", "500"),
            ("unified/child/memory.current", "100"),
        ]);
        let mount = br"30 20 0:26 /a\134x2db.slice /sys/fs/cgroup/unified rw - cgroup2 cgroup2 rw";
        let group = r"0::/a\x2db.slice/child";
        assert_eq!(within(9000, group, mount, &v2), Some(400));
        assert_eq!(within(9000, group, b"", &v2), None);
    }

    #[test]
    fn the_mount_that_shows_the_most_parents_is_used() {
        // A mount over another one has it as its parent.
        let all = "30 20 0:26 / /sys/fs/cgroup rw - cgroup2 cgroup2 rw";
        let part = "31 30 0:26 /a /sys/fs/cgroup/part rw - cgroup2 cgroup2 rw";
        let covering = "32 30 0:26 /a /sys/fs/cgroup rw - cgroup2 cgroup2 rw";
        let hiding = "33 30 0:30 / /sys/fs/cgroup rw - tmpfs tmpfs rw";
        let part_after = "34 33 0:26 /a /sys/fs/cgroup/part rw - cgroup2 cgroup2 rw";
        let files = files(&[
            ("a/b/cgroup.controllers", "memory"),
            ("a/memory.max", "500"),
            ("a/memory.current", "100"),
            ("memory.max", "300"),
            ("memory.current", "100"),
            ("part/b/cgroup.controllers", "memory"),
            ("part/memory.max", "500"),
            ("part/memory.current", "100"),
            ("b/cgroup.controllers", "memory"),
            ("b/memory.max", "50"),
            ("b/memory.current", "0"),
            ("clear/a/b/cgroup.controllers", "memory"),
            ("clear/memory.max", "250"),
            ("clear/memory.current", "0"),
        ]);
        let within =
            |mounts: &[&str]| within(9000, "0::/a/b\n", mounts.join("\n").as_bytes(), &files);
        assert_eq!(within(&[part]), Some(400));
        assert_eq!(within(&[all, part]), Some(200));
        assert_eq!(within(&[part, all]), Some(200));
        // Hidden mounts do not count.
        assert_eq!(within(&[all, covering]), Some(50));
        assert_eq!(within(&[all, hiding]), None);
        assert_eq!(within(&[all, part, hiding]), None);
        assert_eq!(within(&[all, hiding, part_after]), Some(400));
        // Another mount on the way to the group hides it and its parents.
        let other = "35 30 0:26 /x /sys/fs/cgroup/a rw - cgroup2 cgroup2 rw";
        let on_group = "36 30 0:26 /x /sys/fs/cgroup/a/b rw - cgroup2 cgroup2 rw";
        let beside = "37 30 0:26 /x /sys/fs/cgroup/a/bc rw - cgroup2 cgroup2 rw";
        let all_again = "38 30 0:26 / /sys/fs/cgroup rw - cgroup2 cgroup2 rw";
        assert_eq!(within(&[all, other]), None);
        assert_eq!(within(&[all, other, part]), None);
        assert_eq!(within(&[all, on_group]), None);
        assert_eq!(within(&[all, beside]), Some(200));
        assert_eq!(within(&[all, other, all_again]), Some(200));
        // A mount over a directory above the group's own mount hides that.
        let below = "39 20 0:26 /a /sys/fs/cgroup/part rw - cgroup2 cgroup2 rw";
        let above = "40 20 0:26 /q /sys/fs/cgroup rw - cgroup2 cgroup2 rw";
        assert_eq!(within(&[below, above]), None);
        // Of two that show as much, one without a mount on the way is used.
        let same = "41 20 0:26 / /sys/fs/cgroup/same rw - cgroup2 cgroup2 rw";
        let on_same = "42 41 0:30 / /sys/fs/cgroup/same/a rw - tmpfs tmpfs rw";
        let clear = "43 20 0:26 / /sys/fs/cgroup/clear rw - cgroup2 cgroup2 rw";
        assert_eq!(within(&[same, on_same, clear]), Some(250));
        assert_eq!(within(&[clear, same, on_same]), Some(250));
        // One that shows less is not, as it hides limits.
        assert_eq!(within(&[same, on_same, part]), None);
    }

    #[test]
    fn mount_paths_are_unescaped() {
        let files = files(&[
            ("my group/child/cgroup.controllers", "memory"),
            ("my group/child/memory.max", "500"),
            ("my group/child/memory.current", "100"),
        ]);
        let mount = br"30 20 0:26 /a\040b /sys/fs/cgroup/my\040group rw - cgroup2 cgroup2 rw";
        assert_eq!(within(9000, "0::/a b/child\n", mount, &files), Some(400));
    }
}
