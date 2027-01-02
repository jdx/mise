//! Running one remote operation on several hosts: which hosts start and when,
//! how their output is told apart, and the summary at the end.
//!
//! Nothing here talks SSH. [`run_hosts`] schedules any per-host job, so
//! `mise bootstrap remote` and other multi-host commands share one policy:
//! hosts start in inventory order, at most `parallel` at a time, and no new
//! host starts once `max_failures` hosts have failed.

mod progress;
pub use progress::{FleetProgress, highlights, totals};
use std::io::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use jdx_err::{Report, Result};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Schedule {
    /// Hosts that may run at the same time; 0 is treated as 1
    pub parallel: usize,
    /// Stop starting hosts once this many have failed; `None` runs them all
    pub max_failures: Option<usize>,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            parallel: 1,
            max_failures: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostResult {
    Ok,
    Failed(String),
    /// Applied, but its health check in a rolling apply did not pass
    Unhealthy(String),
    /// Not started, because the run stopped first
    Skipped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostOutcome<T> {
    pub name: String,
    pub result: HostResult,
    /// Zero for a host that was skipped
    pub duration: Duration,
    /// What the job reported for a host that succeeded
    pub report: Option<T>,
}

/// Run `job(index)` for each of `names`, as `schedule` allows, and return one
/// outcome per host in the order given.
///
/// A job error for which `fatal` is true (an interrupt) stops the run: no new
/// host starts, hosts already running finish, and that error is returned
/// instead of the outcomes.
pub async fn run_hosts<T, F, Fut>(
    names: &[String],
    schedule: Schedule,
    fatal: impl Fn(&Report) -> bool,
    job: F,
) -> Result<Vec<HostOutcome<T>>>
where
    F: Fn(usize) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let failures = AtomicUsize::new(0);
    let stopped = AtomicBool::new(false);
    let fatal_error: Mutex<Option<Report>> = Mutex::new(None);
    let run_one = |index: usize| {
        let (failures, stopped, fatal_error, fatal, job) =
            (&failures, &stopped, &fatal_error, &fatal, &job);
        async move {
            // checked when the host would start, not when the run began, so
            // failures of hosts that ran before this one count
            if stopped.load(Ordering::SeqCst) {
                return (index, HostResult::Skipped, Duration::ZERO, None);
            }
            let started = Instant::now();
            let result = job(index).await;
            let duration = started.elapsed();
            match result {
                Ok(report) => (index, HostResult::Ok, duration, Some(report)),
                Err(error) if fatal(&error) => {
                    stopped.store(true, Ordering::SeqCst);
                    let message = format!("{error:#}");
                    fatal_error.lock().unwrap().get_or_insert(error);
                    (index, HostResult::Failed(message), duration, None)
                }
                Err(error) => {
                    let failed = failures.fetch_add(1, Ordering::SeqCst) + 1;
                    if schedule.max_failures.is_some_and(|max| failed >= max) {
                        stopped.store(true, Ordering::SeqCst);
                    }
                    (
                        index,
                        HostResult::Failed(format!("{error:#}")),
                        duration,
                        None,
                    )
                }
            }
        }
    };
    let mut results = futures_util::stream::iter(0..names.len())
        .map(run_one)
        .buffer_unordered(schedule.parallel.max(1))
        .collect::<Vec<_>>()
        .await;
    if let Some(error) = fatal_error.into_inner().unwrap() {
        return Err(error);
    }
    results.sort_by_key(|(index, ..)| *index);
    Ok(results
        .into_iter()
        .map(|(index, result, duration, report)| HostOutcome {
            name: names[index].clone(),
            result,
            duration,
            report,
        })
        .collect())
}

/// The schedule for the hosts that passed a check before the run (such as
/// sudo's) when `failed` hosts failed it: those failures count towards
/// `max_failures`. Once they reach it, the checks stop, and the hosts checked
/// before then still run, as they would have started first, but the run stops
/// at their first failure.
pub fn remaining_schedule(schedule: Schedule, failed: usize) -> Schedule {
    Schedule {
        parallel: schedule.parallel,
        max_failures: schedule
            .max_failures
            .map(|max| max.saturating_sub(failed).max(1)),
    }
}

/// The prefix for one host's lines, padded so the lines of every host line up.
pub fn host_prefix(name: &str, width: usize) -> String {
    format!("{name:<width$} | ")
}

/// The prefix width for these hosts.
pub fn prefix_width<'a>(names: impl IntoIterator<Item = &'a str>) -> usize {
    names.into_iter().map(str::len).max().unwrap_or(0)
}

/// `line` with `prefix` in front, ended by exactly one newline. A carriage
/// return before the newline is dropped, so a host's CRLF output does not
/// move the cursor back over the prefix.
pub fn prefixed_line(prefix: &str, line: &[u8]) -> Vec<u8> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut out = Vec::with_capacity(prefix.len() + line.len() + 1);
    out.extend_from_slice(prefix.as_bytes());
    out.extend_from_slice(line);
    out.push(b'\n');
    out
}

#[derive(Clone, Copy, Debug)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// Longest piece of output written as one line: a host that never ends a line
/// is cut into pieces this long instead of being held in memory.
const MAX_LINE: u64 = 64 * 1024;

/// Copy `reader` to this process's `stream`, one prefixed line at a time.
/// Each line is one locked write, so lines of hosts running at the same time
/// never mix.
pub async fn copy_prefixed(
    reader: impl AsyncRead + Unpin,
    prefix: &str,
    stream: Stream,
) -> std::io::Result<()> {
    let mut reader = tokio::io::BufReader::new(reader);
    let mut line = vec![];
    loop {
        line.clear();
        if (&mut reader)
            .take(MAX_LINE)
            .read_until(b'\n', &mut line)
            .await?
            == 0
        {
            return Ok(());
        }
        write_line(prefixed_line(prefix, &line), stream).await?;
    }
}

/// Write one whole line under the stream's lock, off the async task: a
/// terminal or pipe that stops reading then holds up only this host, while
/// the other hosts' jobs keep running.
async fn write_line(line: Vec<u8>, stream: Stream) -> std::io::Result<()> {
    tokio::task::spawn_blocking(move || match stream {
        Stream::Stdout => mise_util::output::stdout().write_all(&line),
        Stream::Stderr => mise_util::output::stderr().write_all(&line),
    })
    .await
    .map_err(std::io::Error::other)?
}

/// A duration as the summary shows it: `850ms`, `12.3s`, `4m05s`.
pub fn format_duration(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis < 1000 {
        format!("{millis}ms")
    } else if millis < 60_000 {
        format!("{:.1}s", duration.as_secs_f64())
    } else {
        let seconds = duration.as_secs();
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    }
}

/// The summary's rows: host, result, duration, and what `changes` says about
/// the host's report (`-` when it says nothing).
pub fn summary_rows<T>(
    outcomes: &[HostOutcome<T>],
    changes: impl Fn(&T) -> Option<String>,
) -> Vec<[String; 4]> {
    outcomes
        .iter()
        .map(|outcome| {
            let (result, duration) = match &outcome.result {
                HostResult::Ok => ("ok", format_duration(outcome.duration)),
                HostResult::Failed(_) => ("failed", format_duration(outcome.duration)),
                HostResult::Unhealthy(_) => ("unhealthy", format_duration(outcome.duration)),
                HostResult::Skipped => ("skipped", "-".to_string()),
            };
            [
                outcome.name.clone(),
                result.to_string(),
                duration,
                outcome
                    .report
                    .as_ref()
                    .and_then(&changes)
                    .unwrap_or_else(|| "-".to_string()),
            ]
        })
        .collect()
}

/// How many resources a run set out to change, from the host's last-applied
/// record (`mise bootstrap status --last-applied --json`) read before and
/// after it: the sum of `steps.*.changed`. `None` unless the run wrote a new
/// record, told apart by `applied_at`, so the host's clock does not need to
/// agree with this one. `before` must have been read: `None` (the query
/// failed) or anything but JSON leaves the count unknown, as an older record
/// could then pass for this run's; `null` means the host had no record yet.
pub fn last_applied_changes(before: Option<&str>, after: Option<&str>) -> Option<u64> {
    let parse = |json: &str| serde_json::from_str::<serde_json::Value>(json).ok();
    let after = parse(after?)?;
    let applied_at = after.get("applied_at")?.as_str()?;
    // the record before: `null`, or one with its own `applied_at`; anything
    // else cannot rule out that `after` is that same, older record
    match parse(before?)? {
        serde_json::Value::Null => {}
        previous => {
            if previous.get("applied_at")?.as_str()? == applied_at {
                return None;
            }
        }
    }
    after
        .get("steps")?
        .as_object()?
        .values()
        .map(|counts| counts.get("changed").and_then(serde_json::Value::as_u64))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn names(count: usize) -> Vec<String> {
        (0..count).map(|index| format!("host{index}")).collect()
    }

    fn results<T>(outcomes: &[HostOutcome<T>]) -> Vec<&str> {
        outcomes
            .iter()
            .map(|outcome| match outcome.result {
                HostResult::Ok => "ok",
                HostResult::Failed(_) => "failed",
                HostResult::Unhealthy(_) => "unhealthy",
                HostResult::Skipped => "skipped",
            })
            .collect()
    }

    #[tokio::test]
    async fn sequential_runs_in_order_and_keeps_going_by_default() {
        let started = Arc::new(Mutex::new(vec![]));
        let outcomes = run_hosts(
            &names(4),
            Schedule::default(),
            |_| false,
            |index| {
                let started = started.clone();
                async move {
                    started.lock().unwrap().push(index);
                    if index == 1 {
                        jdx_err::bail!("boom");
                    }
                    Ok(index)
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(*started.lock().unwrap(), vec![0, 1, 2, 3]);
        assert_eq!(results(&outcomes), ["ok", "failed", "ok", "ok"]);
        assert_eq!(outcomes[1].result, HostResult::Failed("boom".to_string()));
        assert_eq!(outcomes[2].report, Some(2));
        assert_eq!(outcomes[1].report, None);
    }

    #[tokio::test]
    async fn max_failures_stops_starting_hosts() {
        let schedule = Schedule {
            parallel: 1,
            max_failures: Some(2),
        };
        let outcomes = run_hosts(
            &names(5),
            schedule,
            |_| false,
            |index| async move {
                if index == 0 || index == 2 {
                    jdx_err::bail!("boom");
                }
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(
            results(&outcomes),
            ["failed", "ok", "failed", "skipped", "skipped"]
        );
        assert_eq!(outcomes[3].duration, Duration::ZERO);
    }

    #[tokio::test]
    async fn max_failures_of_one_is_fail_fast() {
        let schedule = Schedule {
            parallel: 1,
            max_failures: Some(1),
        };
        let outcomes = run_hosts::<(), _, _>(
            &names(3),
            schedule,
            |_| false,
            |_| async { jdx_err::bail!("boom") },
        )
        .await
        .unwrap();
        assert_eq!(results(&outcomes), ["failed", "skipped", "skipped"]);
    }

    #[tokio::test]
    async fn parallel_never_runs_more_than_the_limit() {
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let schedule = Schedule {
            parallel: 2,
            max_failures: None,
        };
        let outcomes = run_hosts(
            &names(6),
            schedule,
            |_| false,
            |_| {
                let (running, peak) = (running.clone(), peak.clone());
                async move {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        assert_eq!(results(&outcomes), ["ok"; 6]);
        // in the order given, whatever order they finished in
        assert_eq!(
            outcomes.iter().map(|o| o.name.as_str()).collect::<Vec<_>>(),
            names(6)
        );
    }

    #[tokio::test]
    async fn parallel_lets_running_hosts_finish_after_the_limit() {
        // host0 fails while host1 is running: host1 finishes, nothing else
        // starts
        let schedule = Schedule {
            parallel: 2,
            max_failures: Some(1),
        };
        let outcomes = run_hosts(
            &names(4),
            schedule,
            |_| false,
            |index| async move {
                if index == 0 {
                    // both have started by the time it fails
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    jdx_err::bail!("boom");
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(results(&outcomes), ["failed", "ok", "skipped", "skipped"]);
    }

    #[tokio::test]
    async fn a_fatal_error_stops_the_run_and_is_returned() {
        let started = Arc::new(AtomicUsize::new(0));
        let result = run_hosts(
            &names(3),
            Schedule::default(),
            |e| e.to_string() == "interrupted",
            |index| {
                let started = started.clone();
                async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    if index == 1 {
                        jdx_err::bail!("interrupted");
                    }
                    Ok(())
                }
            },
        )
        .await;
        assert_eq!(result.unwrap_err().to_string(), "interrupted");
        assert_eq!(started.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn fatal_errors_do_not_count_toward_max_failures() {
        let schedule = Schedule {
            parallel: 1,
            max_failures: Some(1),
        };
        // a fatal error is not a failure: it ends the run either way
        let result = run_hosts::<(), _, _>(
            &names(2),
            schedule,
            |_| true,
            |_| async { jdx_err::bail!("x") },
        )
        .await;
        assert!(result.is_err());
    }

    #[test]
    fn failures_before_the_run_count_towards_the_limit() {
        let schedule = |max_failures| Schedule {
            parallel: 3,
            max_failures,
        };
        assert_eq!(remaining_schedule(schedule(None), 2), schedule(None));
        assert_eq!(remaining_schedule(schedule(Some(3)), 1), schedule(Some(2)));
        assert_eq!(remaining_schedule(schedule(Some(2)), 0), schedule(Some(2)));
        // the limit is reached: hosts checked earlier run until one fails
        assert_eq!(remaining_schedule(schedule(Some(2)), 2), schedule(Some(1)));
        assert_eq!(remaining_schedule(schedule(Some(1)), 1), schedule(Some(1)));
    }

    #[test]
    fn prefixes_line_up_and_end_each_line_once() {
        let width = prefix_width(["m1", "mac-mini-2"]);
        assert_eq!(host_prefix("m1", width), "m1         | ");
        assert_eq!(host_prefix("mac-mini-2", width), "mac-mini-2 | ");
        let prefix = host_prefix("m1", 2);
        assert_eq!(prefixed_line(&prefix, b"hello\n"), b"m1 | hello\n");
        assert_eq!(prefixed_line(&prefix, b"hello\r\n"), b"m1 | hello\n");
        // a last line without a newline still gets one
        assert_eq!(prefixed_line(&prefix, b"partial"), b"m1 | partial\n");
        assert_eq!(prefixed_line(&prefix, b"\n"), b"m1 | \n");
    }

    #[test]
    fn changes_come_only_from_a_record_this_run_wrote() {
        let old = r#"{"applied_at":"2026-11-28T10:00:00Z","steps":{"file":{"changed":9,"unchanged":0,"unknown":0}}}"#;
        let new = r#"{"applied_at":"2026-11-28T11:00:00Z","steps":{"package":{"changed":2,"unchanged":5,"unknown":0},"file":{"changed":1,"unchanged":3,"unknown":1}}}"#;
        assert_eq!(last_applied_changes(Some(old), Some(new)), Some(3));
        // the first record on a host
        assert_eq!(last_applied_changes(Some("null"), Some(new)), Some(3));
        // the record before the run could not be read
        assert_eq!(last_applied_changes(None, Some(new)), None);
        assert_eq!(last_applied_changes(Some("not json"), Some(new)), None);
        assert_eq!(last_applied_changes(Some("{}"), Some(new)), None);
        let no_time = r#"{"applied_at":7}"#;
        assert_eq!(last_applied_changes(Some(no_time), Some(new)), None);
        // the run wrote nothing new
        assert_eq!(last_applied_changes(Some(old), Some(old)), None);
        // no record, an older mise, or something unexpected
        assert_eq!(last_applied_changes(None, Some("null")), None);
        assert_eq!(last_applied_changes(None, None), None);
        assert_eq!(last_applied_changes(None, Some("not json")), None);
        let no_steps = r#"{"applied_at":"2026-11-28T11:00:00Z"}"#;
        assert_eq!(last_applied_changes(Some("null"), Some(no_steps)), None);
        let zero = r#"{"applied_at":"2026-11-28T11:00:00Z","steps":{}}"#;
        assert_eq!(last_applied_changes(Some("null"), Some(zero)), Some(0));
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(Duration::from_millis(850)), "850ms");
        assert_eq!(format_duration(Duration::from_millis(12_340)), "12.3s");
        assert_eq!(format_duration(Duration::from_secs(245)), "4m05s");
    }

    #[test]
    fn summary_rows_show_skipped_hosts_and_unknown_changes() {
        let outcomes = vec![
            HostOutcome {
                name: "m1".to_string(),
                result: HostResult::Ok,
                duration: Duration::from_secs(3),
                report: Some(Some(4_usize)),
            },
            HostOutcome {
                name: "m2".to_string(),
                result: HostResult::Ok,
                duration: Duration::from_secs(3),
                report: Some(None),
            },
            HostOutcome {
                name: "m3".to_string(),
                result: HostResult::Failed("boom".to_string()),
                duration: Duration::from_millis(10),
                report: None,
            },
            HostOutcome {
                name: "m4".to_string(),
                result: HostResult::Skipped,
                duration: Duration::ZERO,
                report: None,
            },
        ];
        let rows = summary_rows(&outcomes, |changes| changes.map(|n| n.to_string()));
        assert_eq!(rows[0], ["m1", "ok", "3.0s", "4"]);
        assert_eq!(rows[1], ["m2", "ok", "3.0s", "-"]);
        assert_eq!(rows[2], ["m3", "failed", "10ms", "-"]);
        assert_eq!(rows[3], ["m4", "skipped", "-", "-"]);
    }
}
