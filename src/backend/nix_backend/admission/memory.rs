//! How much memory this process can still use without swapping, to bound
//! concurrent nixpkgs evaluations.
#[cfg(any(target_os = "linux", test))]
use std::{collections::BTreeMap, io, path::Path};

/// Bytes available now, or `None` when the system does not say.
#[cfg(target_os = "linux")]
pub(super) fn available() -> Option<u64> {
    let read = |path: &str| std::fs::read_to_string(path);
    let system = meminfo(&read("/proc/meminfo").ok()?)?;
    match present(read("/proc/self/cgroup")).ok()? {
        Some(groups) => {
            let mounts = read("/proc/self/mountinfo").ok()?;
            within(system, &groups, &mounts, read)
        }
        // A kernel without cgroups.
        None => Some(system),
    }
}

/// Bytes available now, or `None` when the system does not say.
#[cfg(target_os = "macos")]
pub(super) fn available() -> Option<u64> {
    let out = std::process::Command::new("/usr/bin/vm_stat")
        .env_clear()
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    vm_stat(std::str::from_utf8(&out.stdout).ok()?)
}

#[cfg(any(target_os = "linux", test))]
fn meminfo(text: &str) -> Option<u64> {
    let line = text.lines().find_map(|l| l.strip_prefix("MemAvailable:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kib.checked_mul(1024)
}

/// `None` for a file that does not exist. Any other failure stays an error.
#[cfg(any(target_os = "linux", test))]
fn present(read: io::Result<String>) -> io::Result<Option<String>> {
    match read {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// The files of one cgroup version.
#[cfg(any(target_os = "linux", test))]
struct Files {
    /// Every group has this file, limited or not.
    always: &'static str,
    limit: &'static str,
    used: &'static str,
    /// The line of `memory.stat` with the page cache that the kernel can drop.
    cache: &'static str,
}

#[cfg(any(target_os = "linux", test))]
const V1: Files = Files {
    always: "memory.limit_in_bytes",
    limit: "memory.limit_in_bytes",
    used: "memory.usage_in_bytes",
    cache: "total_inactive_file ",
};

#[cfg(any(target_os = "linux", test))]
const V2: Files = Files {
    always: "cgroup.controllers",
    limit: "memory.max",
    used: "memory.current",
    cache: "inactive_file ",
};

/// How much of `system` the cgroups in `groups`, from `/proc/self/cgroup`,
/// leave this process, or `None` if there may be a limit that cannot be read.
/// `mounts` is from `/proc/self/mountinfo`.
#[cfg(any(target_os = "linux", test))]
fn within(
    system: u64,
    groups: &str,
    mounts: &str,
    read: impl Fn(&str) -> io::Result<String>,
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
    let (point, path) = locate(mounts, path, v1.is_some())?;
    // Without this, a group that is not there would seem to have no limit.
    read(&format!("{point}{path}/{}", files.always)).ok()?;
    let left = left(files, &point, &path, read).ok()?;
    Some(left.map_or(system, |left| left.min(system)))
}

/// Where the hierarchy that limits memory is mounted, and the group `path`
/// below that. A container may mount only its own group, but see `path` from
/// outside. Of several mounts, this is the one that shows the most parents.
#[cfg(any(target_os = "linux", test))]
fn locate(mounts: &str, path: &str, v1: bool) -> Option<(String, String)> {
    // The root of the hierarchy at each mount point, or `None` for any other
    // filesystem. A later mount covers an earlier one at the same point.
    let mut points = BTreeMap::new();
    for line in mounts.lines() {
        let (mount, filesystem) = line.split_once(" - ")?;
        let mut filesystem = filesystem.split(' ');
        let kind = filesystem.next()?;
        let wanted = if v1 {
            let mut options = filesystem.nth(1)?.split(',');
            kind == "cgroup" && options.any(|option| option == "memory")
        } else {
            kind == "cgroup2"
        };
        let mut mount = mount.split(' ').skip(3).map(unescape);
        let (root, point) = (mount.next()?, mount.next()?);
        points.insert(point, wanted.then_some(root));
    }
    let shown = points.iter().filter_map(|(point, root)| {
        let below = path.strip_prefix(root.as_ref()?.trim_end_matches('/'))?;
        let below = below.trim_end_matches('/');
        (below.is_empty() || below.starts_with('/')).then_some((point, below))
    });
    let (point, below) = shown.max_by_key(|(_, below)| below.len())?;
    // Another mount on the way to the group would show other groups' limits.
    let group = format!("{point}{below}");
    let mut others = points.keys().filter(|other| other.len() > point.len());
    let crossed = others.any(|other| Path::new(&group).starts_with(other));
    (!crossed).then(|| (point.clone(), below.to_owned()))
}

/// Decode a path from `/proc/self/mountinfo`. Backslashes, which systemd uses
/// in group names, come last so that nothing is decoded twice.
#[cfg(any(target_os = "linux", test))]
fn unescape(path: &str) -> String {
    let escapes = [
        ("\\040", " "),
        ("\\011", "\t"),
        ("\\012", "\n"),
        ("\\043", "#"),
        ("\\134", "\\"),
    ];
    escapes
        .iter()
        .fold(path.to_owned(), |path, (from, to)| path.replace(from, to))
}

/// What the tightest limit on `path` and its parents up to `point` leaves,
/// `None` without a limit, or an error if one cannot be read. The page cache
/// that the kernel can drop counts as available, as in `MemAvailable`.
#[cfg(any(target_os = "linux", test))]
fn left(
    files: &Files,
    point: &str,
    mut path: &str,
    read: impl Fn(&str) -> io::Result<String>,
) -> io::Result<Option<u64>> {
    let number = |text: &str| text.trim().parse::<u64>().map_err(io::Error::other);
    let mut least = None;
    loop {
        let file = |name: &str| read(&format!("{point}{path}/{name}"));
        // Version 2 writes no limit as `max`, version 1 as a huge number.
        if let Some(limit) = present(file(files.limit))?
            && limit.trim() != "max"
        {
            let used = number(&file(files.used)?)?;
            // Without this, less counts as available.
            let cache = file("memory.stat").ok().and_then(|stat| {
                let line = stat.lines().find_map(|l| l.strip_prefix(files.cache))?;
                number(line).ok()
            });
            let left = number(&limit)?.saturating_sub(used.saturating_sub(cache.unwrap_or(0)));
            least = Some(least.map_or(left, |least: u64| least.min(left)));
        }
        let Some((parent, _)) = path.rsplit_once('/') else {
            return Ok(least);
        };
        path = parent;
    }
}

/// Free pages and those macOS reclaims without swapping.
#[cfg(any(target_os = "macos", test))]
fn vm_stat(text: &str) -> Option<u64> {
    let size: u64 = text
        .split_once("page size of ")?
        .1
        .split_once(' ')?
        .0
        .parse()
        .ok()?;
    let pages = |name: &str| -> Option<u64> {
        let line = text.lines().find_map(|line| line.strip_prefix(name))?;
        line.trim().trim_end_matches('.').parse().ok()
    };
    pages("Pages free:")?
        .checked_add(pages("Pages inactive:")?)?
        .checked_add(pages("Pages speculative:")?)?
        .checked_mul(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_system_says() {
        // Not all of `available`: a sandbox may hide its cgroup limits.
        #[cfg(target_os = "linux")]
        let bytes = meminfo(&std::fs::read_to_string("/proc/meminfo").unwrap());
        #[cfg(target_os = "macos")]
        let bytes = available();
        assert!(bytes.is_some_and(|bytes| bytes > 0));
    }

    #[test]
    fn meminfo_is_read_in_kibibytes() {
        let text = "MemTotal:  100 kB\nMemFree:  10 kB\nMemAvailable:   50 kB\n";
        assert_eq!(meminfo(text), Some(50 * 1024));
        assert_eq!(meminfo("MemTotal: 100 kB\n"), None);
    }

    const DENIED: &str = "denied";
    const V2_MOUNT: &str = "30 20 0:26 / /sys/fs/cgroup rw shared:7 - cgroup2 cgroup2 rw\n";
    /// As in a container: its own group is the root of the mount.
    const V1_MOUNT: &str = "\
        31 30 0:27 /docker/id /sys/fs/cgroup/cpu ro master:8 - cgroup cgroup rw,cpu\n\
        32 30 0:28 /docker/id /sys/fs/cgroup/memory ro master:9 - cgroup cgroup rw,memory\n";

    /// Reads from pairs of a path below `/sys/fs/cgroup/` and its content.
    fn files<'a>(files: &'a [(&str, &str)]) -> impl Fn(&str) -> io::Result<String> + 'a {
        |path| {
            let path = path.strip_prefix("/sys/fs/cgroup/").unwrap();
            match files.iter().find(|(name, _)| *name == path) {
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
        let mount = r"30 20 0:26 /a\134x2db.slice /sys/fs/cgroup/unified rw - cgroup2 cgroup2 rw";
        let group = r"0::/a\x2db.slice/child";
        assert_eq!(within(9000, group, mount, &v2), Some(400));
        assert_eq!(within(9000, group, "", &v2), None);
    }

    #[test]
    fn the_mount_that_shows_the_most_parents_is_used() {
        let all = "0:26 / /sys/fs/cgroup rw - cgroup2 cgroup2 rw";
        let part = "0:26 /a /sys/fs/cgroup/part rw - cgroup2 cgroup2 rw";
        let covering = "0:26 /a /sys/fs/cgroup rw - cgroup2 cgroup2 rw";
        let hiding = "0:30 / /sys/fs/cgroup rw - tmpfs tmpfs rw";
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
        ]);
        let within = |mounts: &[&str]| {
            let mounts: String = mounts.iter().map(|m| format!("30 20 {m}\n")).collect();
            within(9000, "0::/a/b\n", &mounts, &files)
        };
        assert_eq!(within(&[part]), Some(400));
        assert_eq!(within(&[all, part]), Some(200));
        assert_eq!(within(&[part, all]), Some(200));
        // At the same point only the last one can be seen.
        assert_eq!(within(&[all, covering]), Some(50));
        assert_eq!(within(&[all, hiding, part]), Some(400));
        assert_eq!(within(&[all, hiding]), None);
        // Another mount on the way to the group hides it and its parents.
        let other = "0:26 /x /sys/fs/cgroup/a rw - cgroup2 cgroup2 rw";
        let on_group = "0:26 /x /sys/fs/cgroup/a/b rw - cgroup2 cgroup2 rw";
        let beside = "0:26 /x /sys/fs/cgroup/a/bc rw - cgroup2 cgroup2 rw";
        assert_eq!(within(&[all, other]), None);
        assert_eq!(within(&[all, other, part]), None);
        assert_eq!(within(&[all, on_group]), None);
        assert_eq!(within(&[all, beside]), Some(200));
    }

    #[test]
    fn mount_paths_are_unescaped_once() {
        assert_eq!(unescape(r"/a\040b\011c\012d\043e"), "/a b\tc\nd#e");
        assert_eq!(unescape(r"/a\134x2db"), r"/a\x2db");
        assert_eq!(unescape(r"/a\134040b"), r"/a\040b");

        let files = files(&[
            ("my group/child/cgroup.controllers", "memory"),
            ("my group/child/memory.max", "500"),
            ("my group/child/memory.current", "100"),
        ]);
        let mount = r"30 20 0:26 /a\040b /sys/fs/cgroup/my\040group rw - cgroup2 cgroup2 rw";
        assert_eq!(within(9000, "0::/a b/child\n", mount, &files), Some(400));
    }

    #[test]
    fn vm_stat_counts_reclaimable_pages() {
        let text = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
                    Pages free:                                3.\n\
                    Pages active:                            100.\n\
                    Pages inactive:                            4.\n\
                    Pages speculative:                         5.\n";
        assert_eq!(vm_stat(text), Some(12 * 16384));
        assert_eq!(vm_stat("nothing"), None);
    }
}
