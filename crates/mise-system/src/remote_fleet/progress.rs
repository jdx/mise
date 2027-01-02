use super::{HostOutcome, HostResult};
use mise_ui::activity::Activity;
use std::sync::Mutex;

/// Mirrors the scheduler. Only a host actually polled takes a slot.
pub struct FleetProgress {
    job: Option<Activity>,
    total: usize,
    limit: usize,
    counts: Mutex<(usize, usize, usize)>,
}

impl FleetProgress {
    pub fn new(total: usize, limit: usize) -> Self {
        Self {
            job: Activity::start("Fleet", Some(total)),
            total,
            limit: limit.max(1).min(total),
            counts: Mutex::default(),
        }
    }

    fn update(&self, batch: Option<(usize, usize)>, outcome: Option<bool>) {
        let Some(job) = &self.job else { return };
        let mut counts = self.counts.lock().unwrap();
        let (started, done, failed) = &mut *counts;
        match outcome {
            None => *started += 1,
            Some(ok) => {
                *done += 1;
                *failed += usize::from(!ok);
            }
        }
        let prefix = batch
            .map(|(n, total)| format!("batch {n}/{total} · "))
            .unwrap_or_default();
        job.message(format!(
            "{prefix}{}/{} active · {} pending · {failed} failed",
            *started - *done,
            self.limit,
            self.total - *started
        ));
    }

    pub async fn track<T>(
        &self,
        label: &str,
        batch: Option<(usize, usize)>,
        work: impl Future<Output = T>,
        success: impl FnOnce(&T) -> bool,
    ) -> T {
        self.update(batch, None);
        Activity::track(self.job.as_ref(), label, work, |result| {
            let ok = success(result);
            self.update(batch, Some(ok));
            ok
        })
        .await
    }

    pub fn finish(self, success: bool) {
        if let Some(job) = self.job {
            job.finish(success)
        }
    }
}

pub fn totals(hosts: &[HostOutcome<Option<u64>>]) -> String {
    let (mut changed, mut unchanged, mut unknown, mut failed, mut skipped) = (0, 0, 0, 0, 0);
    for host in hosts {
        match (&host.result, host.report.flatten()) {
            (HostResult::Ok, Some(0)) => unchanged += 1,
            (HostResult::Ok, Some(_)) => changed += 1,
            (HostResult::Ok, None) => unknown += 1,
            (HostResult::Skipped, _) => skipped += 1,
            _ => failed += 1,
        }
    }
    let mut line = format!(
        "{} hosts · {changed} changed · {unchanged} unchanged",
        hosts.len()
    );
    if unknown > 0 {
        line.push_str(&format!(" · {unknown} without a change count"));
    }
    format!("{line} · {failed} failed · {skipped} skipped")
}

/// For a large live run keep the two slowest successes and every exception.
pub fn highlights(hosts: &[HostOutcome<Option<u64>>]) -> Vec<HostOutcome<Option<u64>>> {
    let mut slow = hosts
        .iter()
        .filter(|h| h.result == HostResult::Ok)
        .collect::<Vec<_>>();
    slow.sort_by_key(|h| std::cmp::Reverse(h.duration));
    hosts
        .iter()
        .filter(|h| h.result != HostResult::Ok || slow.iter().take(2).any(|s| std::ptr::eq(*s, *h)))
        .cloned()
        .collect()
}

#[test]
fn unknown_is_not_unchanged_and_failures_are_kept() {
    let host = |n, result, report| HostOutcome {
        name: format!("h{n}"),
        duration: std::time::Duration::from_secs(n),
        report,
        result,
    };
    let hosts = [
        host(1, HostResult::Ok, Some(Some(0))),
        host(2, HostResult::Ok, Some(None)),
        host(3, HostResult::Ok, Some(Some(1))),
        host(0, HostResult::Unhealthy("failed".into()), Some(Some(2))),
        host(4, HostResult::Skipped, None),
    ];
    assert_eq!(
        totals(&hosts),
        "5 hosts · 1 changed · 1 unchanged · 1 without a change count · 1 failed · 1 skipped"
    );
    assert_eq!(highlights(&hosts), hosts[1..]);
}
