//! How much memory this process can still use without swapping, to bound
//! concurrent nixpkgs evaluations.

/// Bytes available now, or `None` when the system does not say.
#[cfg(target_os = "linux")]
pub(super) fn available() -> Option<u64> {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    let system = meminfo(&read("/proc/meminfo")?)?;
    let group = read("/proc/self/cgroup")
        .and_then(|text| cgroup(&text).map(str::to_owned))
        .and_then(|path| cgroup_available(&path, read));
    Some(group.map_or(system, |group| group.min(system)))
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

/// This process's cgroup v2 path.
#[cfg(any(target_os = "linux", test))]
fn cgroup(text: &str) -> Option<&str> {
    text.lines().find_map(|line| line.strip_prefix("0::"))
}

/// What the tightest limit on `path` and its parents leaves. The page cache
/// that the kernel can drop counts as available, as in `MemAvailable`.
#[cfg(any(target_os = "linux", test))]
fn cgroup_available(path: &str, read: impl Fn(&str) -> Option<String>) -> Option<u64> {
    let mut path = path.trim_end_matches('/');
    let mut least = None;
    loop {
        let file = |name: &str| read(&format!("/sys/fs/cgroup{path}/{name}"));
        let number = |name: &str| file(name)?.trim().parse::<u64>().ok();
        // No limit reads as `max`, which is not a number.
        if let (Some(max), Some(current)) = (number("memory.max"), number("memory.current")) {
            let cache = file("memory.stat")
                .and_then(|stat| {
                    let line = stat
                        .lines()
                        .find_map(|l| l.strip_prefix("inactive_file "))?;
                    line.trim().parse::<u64>().ok()
                })
                .unwrap_or(0);
            let left = max.saturating_sub(current.saturating_sub(cache));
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

    #[test]
    fn the_tightest_cgroup_limit_counts() {
        assert_eq!(cgroup("1:cpu:/x\n0::/a/b\n"), Some("/a/b"));
        let files = |path: &str| {
            Some(
                match path {
                    "/sys/fs/cgroup/a/b/memory.max" => "max\n",
                    "/sys/fs/cgroup/a/memory.max" => "1000\n",
                    "/sys/fs/cgroup/a/memory.current" => "700\n",
                    "/sys/fs/cgroup/a/memory.stat" => "anon 1\ninactive_file 200\n",
                    "/sys/fs/cgroup/memory.max" => "5000\n",
                    "/sys/fs/cgroup/memory.current" => "100\n",
                    _ => return None,
                }
                .to_owned(),
            )
        };
        assert_eq!(cgroup_available("/a/b", files), Some(500));
        assert_eq!(cgroup_available("/", files), Some(4900));
        assert_eq!(cgroup_available("/a/b", |_| None), None);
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
