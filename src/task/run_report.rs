//! The JSON report `mise run --report-file` writes when the run ends.
//!
//! Every task the run schedules is listed, in the order the run created it, with how it
//! ended. A task the run never reached stays `not_run`, so a reader can tell "skipped
//! because up to date" from "never started because something else failed".

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use itertools::Itertools;
use jdx_err::Context;
use serde::Serialize;

use crate::Result;
use crate::task::{Task, TaskKey, task_key};

/// The env var that sets `mise run --report-file`. mise removes it from the environment of
/// the tasks it runs, so a nested `mise run` does not overwrite the outer run's report.
pub const REPORT_FILE_ENV: &str = "MISE_TASK_REPORT_FILE";

/// Bumped when a field changes meaning or goes away; new fields do not bump it.
const REPORT_VERSION: u32 = 1;

/// How one task ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskReportStatus {
    /// Ran and exited 0.
    Passed,
    /// Failed, then passed when it was retried.
    Flaky,
    /// Ran, or failed to start, and did not succeed.
    Failed,
    /// Stopped by an interrupt, by `--timeout`, or by mise after another task failed.
    Cancelled,
    /// Not run: sources up to date, `skip_if` met, or listed in `task.skip`.
    Skipped,
    /// Its result was restored from the artifact cache.
    Cached,
    /// Scheduled, but the run ended before it started.
    NotRun,
}

/// How the whole run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunReportStatus {
    Passed,
    Failed,
    Cancelled,
    TimedOut,
}

/// One execution of a task. A task can run more than once in a run: two parents that each
/// run the same nested task get an entry each.
struct Entry {
    key: TaskKey,
    name: String,
    args: Vec<String>,
    /// The versions of a matrix cell, for a task that runs as one.
    matrix: Option<crate::task::task_matrix::MatrixCell>,
    status: TaskReportStatus,
    exit_code: Option<i32>,
    started: Option<(SystemTime, Instant)>,
    ended: Option<(SystemTime, Instant)>,
    /// Time spent waiting for the task's locks, in waits that are over.
    lock_wait: Duration,
    /// When the wait for a lock that is still going on began.
    lock_wait_since: Option<Instant>,
    /// How many times its commands ran, once they did.
    attempts: Option<u32>,
}

impl Entry {
    /// Adds a wait still going on to `lock_wait`, ending it at `now`.
    fn end_lock_wait(&mut self, now: Instant) {
        if let Some(since) = self.lock_wait_since.take() {
            self.lock_wait += now.saturating_duration_since(since);
        }
    }
}

#[derive(Default)]
struct State {
    tasks: Vec<Entry>,
    timed_out: bool,
}

/// Collects what happened to each task of a run. Shared by the run and its task jobs, and
/// kept outside the run itself so a `--timeout` that drops the run can still write it.
pub struct RunReport {
    started: (SystemTime, Instant),
    state: Mutex<State>,
}

#[derive(Serialize)]
struct TaskJson<'a> {
    name: &'a str,
    args: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    matrix: Option<&'a crate::task::task_matrix::MatrixCell>,
    status: TaskReportStatus,
    exit_code: Option<i32>,
    duration_ms: Option<u128>,
    started_at: Option<String>,
    ended_at: Option<String>,
    lock_wait_ms: Option<u128>,
    attempts: Option<u32>,
}

#[derive(Serialize)]
struct RunJson<'a> {
    version: u32,
    status: RunReportStatus,
    started_at: String,
    ended_at: String,
    duration_ms: u128,
    tasks: Vec<TaskJson<'a>>,
}

/// Redacts an argument as terminal output is, with every redaction the run registered by the
/// time the report is written: a task's own `redact = true` env values are registered only
/// when the task starts, after it was scheduled.
fn redact_arg(arg: &str) -> String {
    mise_util::redactions::redact_output_in_arg(arg)
}

fn timestamp(time: SystemTime) -> String {
    jiff::Timestamp::try_from(time)
        .map(|t| t.to_string())
        .unwrap_or_default()
}

impl Default for RunReport {
    fn default() -> Self {
        Self::new()
    }
}

impl RunReport {
    pub fn new() -> Self {
        Self {
            started: (SystemTime::now(), Instant::now()),
            state: Mutex::new(State::default()),
        }
    }

    /// The index of an entry for `task` that has not started, added if there is none.
    fn unstarted(state: &mut State, task: &Task) -> usize {
        let key = task_key(task);
        match state
            .tasks
            .iter()
            .position(|e| e.key == key && e.started.is_none() && e.ended.is_none())
        {
            Some(i) => i,
            None => Self::add(state, key, task),
        }
    }

    fn add(state: &mut State, key: TaskKey, task: &Task) -> usize {
        state.tasks.push(Entry {
            key,
            name: task.name.clone(),
            args: task.args.clone(),
            matrix: task.matrix_cell.clone(),
            status: TaskReportStatus::NotRun,
            exit_code: None,
            started: None,
            ended: None,
            lock_wait: Duration::ZERO,
            lock_wait_since: None,
            attempts: None,
        });
        state.tasks.len() - 1
    }

    /// Lists a task the run will try to run. Each graph the run schedules lists a task once,
    /// so a task two parents run is listed twice, and one that only one of them reaches stays
    /// `not_run` in the other. Its arguments are redacted when the report is written.
    pub fn schedule(&self, task: &Task) {
        Self::add(&mut self.state.lock().unwrap(), task_key(task), task);
    }

    /// Records that a task started, and returns the id [`RunReport::finish`] takes.
    pub fn start(&self, task: &Task) -> usize {
        let mut state = self.state.lock().unwrap();
        let id = Self::unstarted(&mut state, task);
        state.tasks[id].started = Some((SystemTime::now(), Instant::now()));
        id
    }

    /// Records that a started task has to wait for a lock. A task still waiting when it
    /// ends, or when the report is written, waited until then.
    pub fn start_lock_wait(&self, id: usize) {
        self.state.lock().unwrap().tasks[id].lock_wait_since = Some(Instant::now());
    }

    /// Records that a task got the locks it was waiting for.
    pub fn end_lock_wait(&self, id: usize) {
        self.state.lock().unwrap().tasks[id].end_lock_wait(Instant::now());
    }

    /// Records how a started task ended. `NotRun` takes back the start of a task that was
    /// abandoned before it ran anything.
    pub fn finish(&self, id: usize, status: TaskReportStatus, exit_code: Option<i32>) {
        let mut state = self.state.lock().unwrap();
        let timed_out = state.timed_out;
        let entry = &mut state.tasks[id];
        if status == TaskReportStatus::NotRun {
            entry.status = status;
            entry.exit_code = None;
            entry.started = None;
            entry.ended = None;
            entry.lock_wait = Duration::ZERO;
            entry.lock_wait_since = None;
            entry.attempts = None;
            return;
        }
        let now = (SystemTime::now(), Instant::now());
        entry.started.get_or_insert(now);
        entry.ended = Some(now);
        entry.end_lock_wait(now.1);
        entry.exit_code = exit_code;
        // After `--timeout`, a task that fails was stopped by mise.
        entry.status = if timed_out && status == TaskReportStatus::Failed {
            TaskReportStatus::Cancelled
        } else if status == TaskReportStatus::Passed && entry.attempts.is_some_and(|n| n > 1) {
            TaskReportStatus::Flaky
        } else {
            status
        };
    }

    /// Records how many times a started task's commands ran.
    pub fn record_attempts(&self, id: usize, attempts: u32) {
        self.state.lock().unwrap().tasks[id].attempts = Some(attempts);
    }

    pub fn mark_timed_out(&self) {
        self.state.lock().unwrap().timed_out = true;
    }

    /// Builds the report. A task still running when the run ended was cancelled.
    pub fn to_json(&self, run_failed: bool, interrupted: bool) -> Result<String> {
        let mut state = self.state.lock().unwrap();
        let now = (SystemTime::now(), Instant::now());
        for entry in state.tasks.iter_mut() {
            if entry.started.is_some() && entry.ended.is_none() {
                entry.ended = Some(now);
                entry.end_lock_wait(now.1);
                entry.status = TaskReportStatus::Cancelled;
            }
        }
        let any = |status| state.tasks.iter().any(|e| e.status == status);
        let status = if state.timed_out {
            RunReportStatus::TimedOut
        } else if any(TaskReportStatus::Failed) {
            RunReportStatus::Failed
        } else if interrupted || any(TaskReportStatus::Cancelled) {
            RunReportStatus::Cancelled
        } else if run_failed {
            RunReportStatus::Failed
        } else {
            RunReportStatus::Passed
        };
        // In the order they started, then the tasks that never did, in schedule order.
        let tasks = state
            .tasks
            .iter()
            .sorted_by_key(|e| (e.started.is_none(), e.started.map(|(_, at)| at)))
            .map(|e| TaskJson {
                name: &e.name,
                args: e.args.iter().map(|arg| redact_arg(arg)).collect(),
                matrix: e.matrix.as_ref(),
                status: e.status,
                exit_code: e.exit_code,
                duration_ms: match (e.started, e.ended) {
                    (Some((_, start)), Some((_, end))) => Some((end - start).as_millis()),
                    _ => None,
                },
                started_at: e.started.map(|(t, _)| timestamp(t)),
                ended_at: e.ended.map(|(t, _)| timestamp(t)),
                lock_wait_ms: e.started.map(|_| e.lock_wait.as_millis()),
                attempts: e.attempts,
            })
            .collect();
        let json = RunJson {
            version: REPORT_VERSION,
            status,
            started_at: timestamp(self.started.0),
            ended_at: timestamp(now.0),
            duration_ms: (now.1 - self.started.1).as_millis(),
            tasks,
        };
        Ok(serde_json::to_string_pretty(&json)? + "\n")
    }

    /// Writes the report to `path`, replacing it atomically so a reader never sees half.
    pub fn write(&self, path: &Path, run_failed: bool, interrupted: bool) -> Result<()> {
        let json = self.to_json(run_failed, interrupted)?;
        crate::file::write_atomic(path, json)
    }
}

/// Writes a run's report once, when the run returns or when its future is dropped.
///
/// A Ctrl-C before the tasks start (while tools install, say) makes mise drop the command's
/// future instead of letting it return, so the write must also happen on drop. That run is
/// reported as cancelled.
pub struct RunReportWriter {
    path: PathBuf,
    report: Arc<RunReport>,
    written: bool,
    child_report_dir: Option<tempfile::TempDir>,
}

impl RunReportWriter {
    pub fn new(path: PathBuf, report: Arc<RunReport>) -> Self {
        Self {
            path,
            report,
            written: false,
            child_report_dir: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Gives the child a private staging path. The writer keeps it through
    /// cancellation, even if the worktree containing the tasks is removed first.
    pub fn stage_child_report(&mut self, base: &Path) -> Result<PathBuf> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("task-report-");
        #[cfg(unix)]
        builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let dir = builder
            .tempdir_in(base)
            .wrap_err("failed to create a directory for the child task report")?;
        let path = dir.path().join("report.json");
        self.child_report_dir = Some(dir);
        Ok(path)
    }

    /// Writes the report for a run that returned.
    pub fn finish(mut self, run_failed: bool, interrupted: bool) -> Result<()> {
        self.written = true;
        self.write(run_failed, interrupted)
    }

    fn write(&self, run_failed: bool, interrupted: bool) -> Result<()> {
        if let Some(dir) = &self.child_report_dir {
            match std::fs::read(dir.path().join("report.json")) {
                Ok(bytes) => return crate::file::write_atomic(&self.path, bytes),
                // The child may have failed or been interrupted before writing.
                Err(err) if err.kind() == std::io::ErrorKind::NotFound && run_failed => {}
                Err(err) => {
                    self.report.write(&self.path, true, interrupted)?;
                    return Err(err).wrap_err("failed to read the child task report");
                }
            }
        }
        self.report.write(&self.path, run_failed, interrupted)
    }
}

impl Drop for RunReportWriter {
    fn drop(&mut self) {
        if self.written {
            return;
        }
        if let Err(err) = self.write(true, true) {
            warn!(
                "failed to write {}: {err:#}",
                crate::file::display_path(&self.path)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(name: &str) -> Task {
        Task {
            name: name.to_string(),
            ..Default::default()
        }
    }

    fn report_json(report: &RunReport, run_failed: bool) -> serde_json::Value {
        serde_json::from_str(&report.to_json(run_failed, false).unwrap()).unwrap()
    }

    #[test]
    fn lists_tasks_in_schedule_order_with_their_status() {
        let report = RunReport::new();
        let (a, c) = (task("a"), task("c"));
        let b = Task {
            args: vec!["x".to_string()],
            ..task("b")
        };
        report.schedule(&a);
        report.schedule(&b);
        report.schedule(&c);
        let id = report.start(&b);
        report.finish(id, TaskReportStatus::Failed, Some(3));
        // Two starts in the same tick would keep schedule order.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let id = report.start(&a);
        report.finish(id, TaskReportStatus::Passed, Some(0));

        let json = report_json(&report, true);
        assert_eq!(json["status"], "failed");
        assert_eq!(json["version"], 1);
        let tasks = json["tasks"].as_array().unwrap();
        // Started tasks in start order, then the rest in schedule order.
        let names: Vec<_> = tasks.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["b", "a", "c"]);
        assert_eq!(tasks[0]["status"], "failed");
        assert_eq!(tasks[0]["exit_code"], 3);
        assert_eq!(tasks[0]["args"][0], "x");
        assert!(tasks[0]["duration_ms"].is_u64());
        assert_eq!(tasks[1]["status"], "passed");
        assert_eq!(tasks[2]["status"], "not_run");
        assert!(tasks[2]["started_at"].is_null());
        assert!(tasks[2]["duration_ms"].is_null());
    }

    #[test]
    fn a_task_that_passes_on_a_retry_is_flaky() {
        let report = RunReport::new();
        let (a, b, c) = (task("a"), task("b"), task("c"));
        let id = report.start(&a);
        report.record_attempts(id, 2);
        report.finish(id, TaskReportStatus::Passed, Some(0));
        let id = report.start(&b);
        report.record_attempts(id, 3);
        report.finish(id, TaskReportStatus::Failed, Some(1));
        let id = report.start(&c);
        report.record_attempts(id, 1);
        report.finish(id, TaskReportStatus::Passed, Some(0));

        let json = report_json(&report, true);
        let status = |name: &str| {
            let task = json["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == name)
                .unwrap();
            (task["status"].clone(), task["attempts"].clone())
        };
        assert_eq!(status("a"), ("flaky".into(), 2.into()));
        assert_eq!(status("b"), ("failed".into(), 3.into()));
        assert_eq!(status("c"), ("passed".into(), 1.into()));
    }

    #[test]
    fn a_task_still_running_at_a_timeout_is_cancelled() {
        let report = RunReport::new();
        let a = task("a");
        report.start(&a);
        report.mark_timed_out();

        let json = report_json(&report, true);
        assert_eq!(json["status"], "timed_out");
        assert_eq!(json["tasks"][0]["status"], "cancelled");
        assert!(json["tasks"][0]["ended_at"].is_string());
    }

    #[test]
    fn counts_lock_waits_and_only_them() {
        let report = RunReport::new();
        let (a, b, c) = (task("a"), task("b"), task("c"));
        report.schedule(&c);
        let id = report.start(&a);
        // Two waits add up; the time between them is not one. The instants are given, so
        // the sum is exact however the test is scheduled.
        let t0 = Instant::now();
        for start in [0, 1000] {
            let entry = &mut report.state.lock().unwrap().tasks[id];
            entry.lock_wait_since = Some(t0 + Duration::from_millis(start));
            entry.end_lock_wait(t0 + Duration::from_millis(start + 20));
        }
        report.finish(id, TaskReportStatus::Passed, Some(0));
        let id = report.start(&b);
        report.finish(id, TaskReportStatus::Passed, Some(0));

        let json = report_json(&report, false);
        assert_eq!(json["tasks"][0]["lock_wait_ms"], 40);
        assert_eq!(json["tasks"][1]["lock_wait_ms"], 0);
        assert!(json["tasks"][2]["lock_wait_ms"].is_null());
    }

    #[test]
    fn a_wait_cut_short_by_the_end_of_the_run_counts() {
        let report = RunReport::new();
        let (a, b) = (task("a"), task("b"));
        // One task fails while waiting, one is still waiting when the report is written.
        let failed = report.start(&a);
        report.start_lock_wait(failed);
        std::thread::sleep(Duration::from_millis(20));
        report.finish(failed, TaskReportStatus::Failed, Some(1));
        let waiting = report.start(&b);
        report.start_lock_wait(waiting);
        std::thread::sleep(Duration::from_millis(20));

        let json = report_json(&report, true);
        for task in json["tasks"].as_array().unwrap() {
            assert!(task["lock_wait_ms"].as_u64().unwrap() >= 20, "{task}");
        }
    }

    #[test]
    fn a_task_killed_by_the_timeout_is_cancelled() {
        let report = RunReport::new();
        let a = task("a");
        let id = report.start(&a);
        report.mark_timed_out();
        report.finish(id, TaskReportStatus::Failed, None);

        assert_eq!(
            report_json(&report, true)["tasks"][0]["status"],
            "cancelled"
        );
    }

    #[test]
    fn a_task_abandoned_before_it_started_is_not_run() {
        let report = RunReport::new();
        let a = task("a");
        let id = report.start(&a);
        report.finish(id, TaskReportStatus::NotRun, None);

        let json = report_json(&report, false);
        assert_eq!(json["tasks"][0]["status"], "not_run");
        assert!(json["tasks"][0]["started_at"].is_null());
    }

    #[test]
    fn skipped_and_cached_tasks_pass_the_run() {
        let report = RunReport::new();
        let (a, b) = (task("a"), task("b"));
        let id = report.start(&a);
        report.finish(id, TaskReportStatus::Skipped, None);
        let id = report.start(&b);
        report.finish(id, TaskReportStatus::Cached, None);

        let json = report_json(&report, false);
        assert_eq!(json["status"], "passed");
        assert_eq!(json["tasks"][0]["status"], "skipped");
        assert_eq!(json["tasks"][1]["status"], "cached");
    }

    #[test]
    fn arguments_get_the_redactions_registered_after_scheduling() {
        let report = RunReport::new();
        let a = Task {
            args: vec![
                "run-report-late-secret-4f1c".to_string(),
                "https://user:pw@example.com/x".to_string(),
            ],
            ..task("a")
        };
        report.schedule(&a);
        // A task's `redact = true` env values are registered when it starts.
        {
            let mut redactor = mise_util::redactions::GLOBAL_REDACTOR.lock().unwrap();
            *redactor = redactor.with_additional(["run-report-late-secret-4f1c".to_string()]);
        }

        let json = report_json(&report, false);
        let args = json["tasks"][0]["args"].to_string();
        assert!(!args.contains("run-report-late-secret-4f1c"), "{args}");
        assert!(!args.contains("pw@"), "{args}");
    }

    /// A secret that is a whole URL is matched in the argument as written,
    /// before its query token is marked, so its host and path stay hidden.
    #[test]
    fn an_argument_that_is_a_registered_url_is_hidden_whole() {
        let url = "https://run-report-host-7d2e.example/private?token=T&path=HIDDEN";
        let report = RunReport::new();
        report.schedule(&Task {
            args: vec![url.to_string()],
            ..task("a")
        });
        {
            let mut redactor = mise_util::redactions::GLOBAL_REDACTOR.lock().unwrap();
            *redactor = redactor.with_additional([url.to_string()]);
        }

        let json = report_json(&report, false);
        assert_eq!(json["tasks"][0]["args"][0], "[redacted]");
    }

    #[test]
    fn a_dropped_writer_reports_a_cancelled_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.json");
        let report = Arc::new(RunReport::new());
        report.schedule(&task("a"));
        drop(RunReportWriter::new(path.clone(), report));

        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(json["status"], "cancelled");
        assert_eq!(json["tasks"][0]["status"], "not_run");
    }

    #[test]
    fn a_finished_writer_writes_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.json");
        let writer = RunReportWriter::new(path.clone(), Arc::new(RunReport::new()));
        writer.finish(false, false).unwrap();

        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(json["status"], "passed");
    }

    #[test]
    fn each_execution_of_a_task_gets_its_own_entry() {
        let report = RunReport::new();
        let a = task("a");
        // Two parents schedule and run the same nested task at the same time.
        report.schedule(&a);
        report.schedule(&a);
        let first = report.start(&a);
        let second = report.start(&a);
        report.finish(first, TaskReportStatus::Failed, Some(1));
        report.finish(second, TaskReportStatus::Passed, Some(0));

        let json = report_json(&report, true);
        assert_eq!(json["status"], "failed");
        let statuses: Vec<_> = json["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["status"].as_str().unwrap())
            .collect();
        assert_eq!(statuses, ["failed", "passed"]);
    }

    #[test]
    fn a_task_scheduled_twice_and_run_once_keeps_a_not_run_entry() {
        let report = RunReport::new();
        let a = task("a");
        report.schedule(&a);
        report.schedule(&a);
        let id = report.start(&a);
        report.finish(id, TaskReportStatus::Passed, Some(0));

        let json = report_json(&report, false);
        let statuses: Vec<_> = json["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["status"].as_str().unwrap())
            .collect();
        assert_eq!(statuses, ["passed", "not_run"]);
    }

    #[test]
    fn a_run_that_fails_before_any_task_is_failed() {
        let json = report_json(&RunReport::new(), true);
        assert_eq!(json["status"], "failed");
        assert_eq!(json["tasks"].as_array().unwrap().len(), 0);
    }
}
