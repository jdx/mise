//! What a child process used, read from `wait4` when it is reaped.

use std::sync::Mutex;
use std::time::Duration;

/// CPU time and peak memory of finished commands.
///
/// A command's figures cover the process itself and the descendants it waited
/// for. A process left running in the background is not counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResourceUsage {
    pub user_cpu: Duration,
    pub system_cpu: Duration,
    /// The largest resident set of any one of those processes, not their sum.
    pub peak_rss_bytes: u64,
}

impl ResourceUsage {
    /// Combine with another command's usage: CPU times add up, while the peak
    /// is the larger of the two.
    fn add(&mut self, other: Self) {
        self.user_cpu += other.user_cpu;
        self.system_cpu += other.system_cpu;
        self.peak_rss_bytes = self.peak_rss_bytes.max(other.peak_rss_bytes);
    }
}

/// Collects the usage of every command given to it, see
/// [`super::CmdLineRunner::record_usage`].
#[derive(Debug, Default)]
pub struct UsageRecorder(Mutex<Option<ResourceUsage>>);

impl UsageRecorder {
    pub fn record(&self, usage: ResourceUsage) {
        let mut total = self.0.lock().unwrap();
        total.get_or_insert_default().add(usage);
    }

    /// `None` when no command reported usage: none ran, or the platform has
    /// no `wait4`.
    pub fn total(&self) -> Option<ResourceUsage> {
        *self.0.lock().unwrap()
    }
}

/// Wait for `child` and reap it with `wait4`, which `std` and `tokio` don't
/// expose. The caller must not wait on `child` again.
#[cfg(unix)]
pub(super) fn wait4(
    child: &std::process::Child,
) -> std::io::Result<(std::process::ExitStatus, ResourceUsage)> {
    use nix::libc;
    use std::os::unix::process::ExitStatusExt;

    let pid = child.id() as libc::pid_t;
    let mut status = 0;
    // SAFETY: `rusage` is a plain C struct, for which all zeroes is valid.
    let mut rusage: libc::rusage = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: both out-pointers are valid for the duration of the call.
        if unsafe { libc::wait4(pid, &mut status, 0, &mut rusage) } == pid {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    Ok((
        std::process::ExitStatus::from_raw(status),
        from_rusage(&rusage),
    ))
}

#[cfg(unix)]
fn from_rusage(rusage: &nix::libc::rusage) -> ResourceUsage {
    let duration = |time: nix::libc::timeval| {
        Duration::from_secs(time.tv_sec.max(0) as u64)
            + Duration::from_micros(time.tv_usec.max(0) as u64)
    };
    // Apple reports `ru_maxrss` in bytes, Linux and the BSDs in kibibytes.
    let unit = if cfg!(target_vendor = "apple") {
        1
    } else {
        1024
    };
    ResourceUsage {
        user_cpu: duration(rusage.ru_utime),
        system_cpu: duration(rusage.ru_stime),
        peak_rss_bytes: (rusage.ru_maxrss.max(0) as u64).saturating_mul(unit),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(user_ms: u64, system_ms: u64, peak: u64) -> ResourceUsage {
        ResourceUsage {
            user_cpu: Duration::from_millis(user_ms),
            system_cpu: Duration::from_millis(system_ms),
            peak_rss_bytes: peak,
        }
    }

    #[cfg(unix)]
    #[test]
    fn from_rusage_converts_times_and_the_platform_memory_unit() {
        // SAFETY: `rusage` is a plain C struct, for which all zeroes is valid.
        let mut rusage: nix::libc::rusage = unsafe { std::mem::zeroed() };
        rusage.ru_utime.tv_sec = 2;
        rusage.ru_utime.tv_usec = 500_000;
        rusage.ru_stime.tv_usec = 250;
        rusage.ru_maxrss = 2048;
        let peak = if cfg!(target_vendor = "apple") {
            2048
        } else {
            2048 * 1024
        };
        assert_eq!(
            from_rusage(&rusage),
            ResourceUsage {
                user_cpu: Duration::from_millis(2500),
                system_cpu: Duration::from_micros(250),
                peak_rss_bytes: peak,
            }
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_measured_command_reports_what_it_used_even_when_it_fails() {
        let recorder = std::sync::Arc::new(UsageRecorder::default());
        let result = crate::cmd::CmdLineRunner::new("sh")
            .args([
                "-c",
                "i=0; while [ $i -lt 300000 ]; do i=$((i+1)); done; exit 3",
            ])
            .record_usage(recorder.clone())
            .execute_async()
            .await;
        assert!(result.is_err());
        let usage = recorder.total().unwrap();
        assert!(
            usage.user_cpu + usage.system_cpu >= Duration::from_millis(10),
            "{usage:?}"
        );
        // Wide enough for any shell and for the Linux floor of the test
        // binary's own memory, narrow enough to catch a unit off by 1024.
        assert!(
            (256 * 1024..2 * 1024 * 1024 * 1024).contains(&usage.peak_rss_bytes),
            "{usage:?}"
        );
    }

    #[test]
    fn recorder_adds_cpu_time_and_keeps_the_larger_peak() {
        let recorder = UsageRecorder::default();
        assert_eq!(recorder.total(), None);
        recorder.record(usage(10, 1, 500));
        recorder.record(usage(20, 2, 300));
        assert_eq!(recorder.total(), Some(usage(30, 3, 500)));
    }
}
