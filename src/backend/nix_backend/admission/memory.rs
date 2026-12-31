//! How much memory this process can still use without swapping, to bound
//! concurrent nixpkgs evaluations.

/// Bytes available now, or `None` when the system does not say, or not how much of it this
/// process may use.
pub(super) fn available() -> Option<u64> {
    let system = system()?;
    #[cfg(target_os = "linux")]
    return super::cgroup::available(system);
    #[cfg(target_os = "macos")]
    Some(system)
}

/// The same without the limits on this process.
#[cfg(target_os = "linux")]
pub(super) fn system() -> Option<u64> {
    meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

/// The same without the limits on this process.
#[cfg(target_os = "macos")]
pub(super) fn system() -> Option<u64> {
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
        // Not `available`: a sandbox may hide its cgroup limits.
        let bytes = system();
        assert!(bytes.is_some_and(|bytes| bytes > 0));
    }

    #[test]
    fn meminfo_is_read_in_kibibytes() {
        let text = "MemTotal:  100 kB\nMemFree:  10 kB\nMemAvailable:   50 kB\n";
        assert_eq!(meminfo(text), Some(50 * 1024));
        assert_eq!(meminfo("MemTotal: 100 kB\n"), None);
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
