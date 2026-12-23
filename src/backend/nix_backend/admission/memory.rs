//! How much memory this process can still use without swapping, to bound
//! concurrent nixpkgs evaluations.

/// Bytes available now, or `None` when the system does not say.
#[cfg(target_os = "linux")]
pub(super) fn available() -> Option<u64> {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    let system = meminfo(&read("/proc/meminfo")?)?;
    match std::fs::read_to_string("/proc/self/cgroup") {
        Ok(groups) => within(system, &groups, read),
        // A kernel without cgroups.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(system),
        Err(_) => None,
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

/// The files of one cgroup version.
#[cfg(any(target_os = "linux", test))]
struct Files {
    root: &'static str,
    limit: &'static str,
    used: &'static str,
    /// The line of `memory.stat` with the page cache that the kernel can drop.
    cache: &'static str,
}

#[cfg(any(target_os = "linux", test))]
const V1: Files = Files {
    root: "/sys/fs/cgroup/memory",
    limit: "memory.limit_in_bytes",
    used: "memory.usage_in_bytes",
    cache: "total_inactive_file ",
};

#[cfg(any(target_os = "linux", test))]
const V2: Files = Files {
    root: "/sys/fs/cgroup",
    limit: "memory.max",
    used: "memory.current",
    cache: "inactive_file ",
};

/// How much of `system` the cgroups in `groups`, from `/proc/self/cgroup`,
/// leave this process, or `None` if there may be a limit that cannot be read.
#[cfg(any(target_os = "linux", test))]
fn within(system: u64, groups: &str, read: impl Fn(&str) -> Option<String>) -> Option<u64> {
    // Version 1 has one line for each hierarchy. If it controls memory,
    // version 2 does not.
    let v1 = groups.lines().find_map(|line| {
        let (controllers, path) = line.split_once(':')?.1.split_once(':')?;
        controllers
            .split(',')
            .any(|c| c == "memory")
            .then_some(path)
    });
    if let Some(path) = v1 {
        // Even its root has a limit, so without one the limit is unknown.
        return left(&V1, path, read).map(|left| left.min(system));
    }
    let Some(path) = groups.lines().find_map(|line| line.strip_prefix("0::")) else {
        return Some(system);
    };
    // Groups without a limit may have no memory files, but every mounted
    // hierarchy has this one.
    read(&format!("{}/cgroup.controllers", V2.root))?;
    Some(left(&V2, path, read).map_or(system, |left| left.min(system)))
}

/// What the tightest limit on `path` and its parents leaves. The page cache
/// that the kernel can drop counts as available, as in `MemAvailable`. A
/// container may see its own group as the root, and `path` from outside.
#[cfg(any(target_os = "linux", test))]
fn left(files: &Files, path: &str, read: impl Fn(&str) -> Option<String>) -> Option<u64> {
    let mut path = path.trim_end_matches('/');
    let mut least = None;
    loop {
        let file = |name: &str| read(&format!("{}{path}/{name}", files.root));
        let number = |name: &str| file(name)?.trim().parse::<u64>().ok();
        // Version 2 writes no limit as `max`, version 1 as a huge number.
        if let (Some(limit), Some(used)) = (number(files.limit), number(files.used)) {
            let cache = file("memory.stat")
                .and_then(|stat| {
                    let line = stat.lines().find_map(|l| l.strip_prefix(files.cache))?;
                    line.trim().parse::<u64>().ok()
                })
                .unwrap_or(0);
            let left = limit.saturating_sub(used.saturating_sub(cache));
            least = Some(least.map_or(left, |least: u64| least.min(left)));
        }
        let Some((parent, _)) = path.rsplit_once('/') else {
            return least;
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
        assert!(available().is_some_and(|bytes| bytes > 0));
    }

    #[test]
    fn meminfo_is_read_in_kibibytes() {
        let text = "MemTotal:  100 kB\nMemFree:  10 kB\nMemAvailable:   50 kB\n";
        assert_eq!(meminfo(text), Some(50 * 1024));
        assert_eq!(meminfo("MemTotal: 100 kB\n"), None);
    }

    /// Reads from pairs of a path below `/sys/fs/cgroup/` and its content.
    fn files<'a>(files: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'a {
        |path| {
            let path = path.strip_prefix("/sys/fs/cgroup/")?;
            let (_, text) = files.iter().find(|(name, _)| *name == path)?;
            Some(format!("{text}\n"))
        }
    }

    #[test]
    fn the_tightest_cgroup_limit_counts() {
        let files = files(&[
            ("cgroup.controllers", "cpu memory"),
            ("a/b/memory.max", "max"),
            ("a/memory.max", "1000"),
            ("a/memory.current", "700"),
            ("a/memory.stat", "anon 1\ninactive_file 200"),
            ("memory.max", "5000"),
            ("memory.current", "100"),
        ]);
        assert_eq!(within(9000, "1:cpu:/x\n0::/a/b\n", &files), Some(500));
        assert_eq!(within(9000, "0::/\n", &files), Some(4900));
        assert_eq!(within(300, "0::/a/b\n", &files), Some(300));
        // No limit, and one that cannot be read.
        let mounted = |path: &str| path.ends_with("/cgroup.controllers").then(String::new);
        assert_eq!(within(9000, "0::/a/b\n", mounted), Some(9000));
        assert_eq!(within(9000, "0::/a/b\n", |_| None), None);
        assert_eq!(within(9000, "1:cpu:/x\n", &files), Some(9000));
    }

    #[test]
    fn cgroup_v1_limits_count() {
        // As in a container: its own group is the root of the mount.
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
        assert_eq!(within(9000, groups, &limited), Some(500));
        let unlimited = files(&[
            ("memory/memory.limit_in_bytes", "9223372036854771712"),
            ("memory/memory.usage_in_bytes", "700"),
        ]);
        assert_eq!(within(9000, groups, &unlimited), Some(9000));
        // There is a limit, but nothing says what it is.
        assert_eq!(within(9000, groups, |_| None), None);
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
