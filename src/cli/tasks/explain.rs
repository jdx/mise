use jdx_err::{Result, bail};
use serde::Serialize;
use serde_json::Value;

use super::history::{escape_control, format_ms, local_time, status, task_name};
use crate::config::Config;
#[cfg(unix)]
use crate::task::task_history::{RunStatus, comparable};
use crate::task::task_history::{TaskHistory, TaskRun, usual_ms};

/// Explain where a task's last run spent its time
///
/// Compares the run with how long the task usually takes, from the history
/// that `mise run` keeps. If the run was also recorded with `CLX_HISTORY=1`,
/// this shows what the task waited for, the slow steps inside it, and what changed
/// since its last successful recording with the same arguments.
///
/// Recordings belong to the directory that `mise run` was started in, so
/// explain a run from there. They are made on Linux and macOS only.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        r###"mise tasks explain"###,
        help = r###"Explain the last task that ran in this project"###
    ),
    example(
        r###"CLX_HISTORY=1 mise run build
mise tasks explain build"###,
        help = r###"Record a run, then see which of its steps were slow"###
    ),
    example(
        r###"mise tasks explain build --json"###,
        help = r###"Get the same for scripts and agents"###
    )
)]
pub(super) struct TasksExplain {
    /// Task to explain; defaults to the one that ran last
    task: Option<String>,
    /// Output in JSON format
    #[usage(short = 'J', long)]
    json: bool,
}

#[derive(Serialize)]
struct Explanation<'a> {
    run: &'a TaskRun,
    /// Median of the earlier successful runs with the same arguments.
    usual_ms: Option<u64>,
    /// The same as `clx explain --json`, for this task and the steps inside it, with
    /// `waited_ms` and `waited_for`: what it waited for before it started.
    recording: Option<Value>,
}

impl TasksExplain {
    pub(super) async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let task = match &self.task {
            Some(name) => Some(task_name(&config, name).await?),
            None => None,
        };
        let runs = TaskHistory::for_config(&config).runs(task.as_deref())?;
        let Some((run, earlier)) = runs.split_last() else {
            match task {
                Some(task) => bail!("no recorded runs of {task}"),
                None => bail!("no recorded task runs in this project"),
            }
        };
        let usual_ms = usual_ms(earlier, run);
        let found = run.clx_run_id.is_some().then(|| recorded(earlier, run));
        if self.json {
            miseprintln!(
                "{}",
                serde_json::to_string_pretty(&Explanation {
                    run,
                    usual_ms,
                    recording: found.and_then(|found| found.ok()),
                })?
            );
            return Ok(());
        }
        let name = escape_control(&run.task);
        miseprintln!(
            "{name}  {}  {}  {}",
            status(run.status.as_str(), run.exit_code),
            format_ms(run.duration_ms),
            local_time(&run.started_at),
        );
        if let Some(usual) = usual_ms {
            miseprintln!("Usually takes {}", format_ms(usual));
        }
        match found {
            Some(Ok(recording)) => {
                miseprintln!();
                print_recording(&recording)?;
            }
            Some(Err(reason)) => hint(reason),
            None if cfg!(unix) => hint(&format!(
                "to see the steps inside it, record a run with `CLX_HISTORY=1 mise run {}`",
                shell_words::quote(&name)
            )),
            None => {}
        }
        Ok(())
    }
}

fn hint(text: &str) {
    safe_eprintln!("{}", crate::ui::style::edim(text));
}

#[cfg(unix)]
fn print_recording(recording: &Value) -> Result<()> {
    if let Some(waited) = recording["waited_ms"].as_u64().filter(|ms| *ms > 0) {
        let on: Vec<_> = recording["waited_for"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let on = match on.as_slice() {
            [] => "capacity".to_string(),
            names => names.join(", "),
        };
        miseprintln!("Waited {} for {}", format_ms(waited), escape_control(&on));
    }
    for line in clx::execution::explain::lines(recording) {
        miseprintln!("{}", escape_control(&line));
    }
    Ok(())
}

/// What its recording says about `run`, or why it says nothing.
#[cfg(unix)]
fn recorded(earlier: &[TaskRun], run: &TaskRun) -> std::result::Result<Value, &'static str> {
    use clx::execution::explain::explain;
    let label = run
        .clx_label
        .as_deref()
        .ok_or("its steps weren't recorded, as for a quiet, raw or interactive task")?;
    let all = snapshot_of(run).ok_or(
        "its recording isn't here: it was started in another directory, or newer recordings replaced it",
    )?;
    let task = only_task(&all, label)
        .ok_or("its recording can't tell its steps from others with the same name")?;
    let baseline = (run.status == RunStatus::Ok || run.status == RunStatus::Failed)
        .then(|| {
            earlier
                .iter()
                .rev()
                .filter(|old| comparable(old, run))
                .find_map(|old| only_task(&snapshot_of(old)?, old.clx_label.as_deref()?))
        })
        .flatten()
        .map(|old| executed_in_both(&task, without_wait(old)));
    let own = &task["activities"][0];
    let waited_ms = own["wait_ms"].as_u64().unwrap_or(0);
    let waited_for = labels(&all, &own["waited_on"]);
    let mut result = explain(&without_wait(task), baseline.as_ref());
    result["waited_ms"] = waited_ms.into();
    result["waited_for"] = waited_for.into();
    Ok(result)
}

#[cfg(unix)]
fn snapshot_of(run: &TaskRun) -> Option<Value> {
    use clx::execution::{recording, snapshot};
    let path = recording::resolve(run.clx_run_id.as_deref()?.as_ref()).ok()?;
    snapshot::latest(&path).ok()
}

/// Narrow the snapshot of a whole `mise run`, which can hold many tasks, to the one recorded
/// as `label` and the steps inside it. The task comes first. `None` if anything else has the
/// same label, such as a second run of the task or a step inside it: a CLX 4.4 recording
/// doesn't keep the ID that would say which of them is the task.
#[cfg(unix)]
fn only_task(all: &Value, label: &str) -> Option<Value> {
    let activities = all["activities"].as_array()?;
    let mut labelled = activities.iter().filter(|a| a["label"] == label);
    let (Some(task), None) = (labelled.next(), labelled.next()) else {
        return None;
    };
    let mut task = task.clone();
    let mut ids = std::collections::HashSet::from([task["id"].as_u64()?]);
    // A step always comes after the one it is part of.
    let steps: Vec<_> = activities
        .iter()
        .filter(|a| {
            let inside = a["parent"].as_u64().is_some_and(|id| ids.contains(&id));
            inside && a["id"].as_u64().is_some_and(|id| ids.insert(id))
        })
        .cloned()
        .collect();
    task["parent"] = 1.into();
    let mut only = all.clone();
    only["elapsed_ms"] = work_ms(&task).into();
    only["exit_code"] = i32::from(task["state"] == "failed").into();
    only["run"]["state"] = task["state"].clone();
    only["activities"] = std::iter::once(task).chain(steps).collect();
    Some(only)
}

/// How long a task took without waiting for its dependencies, as in the task history.
#[cfg(unix)]
fn work_ms(activity: &Value) -> u64 {
    let ms = |key: &str| activity[key].as_u64().unwrap_or(0);
    ms("elapsed_ms").saturating_sub(ms("wait_ms"))
}

/// The wait has a line of its own, and the tasks it was for are not in the snapshot.
#[cfg(unix)]
fn without_wait(mut only: Value) -> Value {
    let work = only["elapsed_ms"].clone();
    if let Some(task) = only["activities"][0].as_object_mut()
        && let Some(waited) = task.remove("wait_ms").and_then(|ms| ms.as_u64())
    {
        task.remove("waited_on");
        task.insert("elapsed_ms".into(), work);
        if let Some(start) = task.get("start_ms").and_then(Value::as_u64) {
            task.insert("start_ms".into(), start.saturating_add(waited).into());
        }
    }
    only
}

/// Whether an activity did its work, instead of being restored from a cache or skipped.
#[cfg(unix)]
fn executed(activity: &Value) -> bool {
    activity["result"] != "cached" && activity["result"] != "skipped"
}

/// Take the times out of `baseline` that say nothing about `run`, because the work was
/// cached or skipped in either of them. CLX then doesn't compare it.
#[cfg(unix)]
fn executed_in_both(run: &Value, mut baseline: Value) -> Value {
    use clx::execution::snapshot::path_components;
    let paths = path_components(run);
    let unexecuted: std::collections::HashSet<_> = activities(run)
        .filter(|a| !executed(a))
        .filter_map(|a| paths.get(&a["id"].as_u64()?))
        .collect();
    let old_paths = path_components(&baseline);
    for a in baseline["activities"].as_array_mut().into_iter().flatten() {
        let path = a["id"].as_u64().and_then(|id| old_paths.get(&id));
        if (!executed(a) || path.is_some_and(|path| unexecuted.contains(path)))
            && let Some(a) = a.as_object_mut()
        {
            a.remove("elapsed_ms");
            a.remove("elapsed_s");
        }
    }
    baseline
}

#[cfg(unix)]
fn activities(run: &Value) -> impl Iterator<Item = &Value> {
    run["activities"].as_array().into_iter().flatten()
}

#[cfg(unix)]
fn labels(all: &Value, ids: &Value) -> Vec<String> {
    let ids: Vec<_> = ids.as_array().into_iter().flatten().collect();
    activities(all)
        .filter(|a| ids.contains(&&a["id"]))
        .filter_map(|a| a["label"].as_str().map(String::from))
        .collect()
}

#[cfg(not(unix))]
fn print_recording(_: &Value) -> Result<()> {
    Ok(())
}

#[cfg(not(unix))]
fn recorded(_: &[TaskRun], _: &TaskRun) -> std::result::Result<Value, &'static str> {
    Err("recordings are made on Linux and macOS only")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_task_is_explained_without_the_other_tasks_of_its_run() {
        let all = json!({"elapsed_ms": 30_000, "run": {"label": "mise run", "state": "done"},
            "activities": [
            {"id": 2, "parent": 1, "label": "slow", "state": "done", "start_ms": 0, "elapsed_ms": 20_000},
            {"id": 3, "parent": 2, "label": "compile", "state": "done", "start_ms": 0, "elapsed_ms": 20_000},
            {"id": 4, "parent": 1, "label": "fast", "state": "done", "start_ms": 0, "elapsed_ms": 30_000,
             "wait_ms": 20_000, "waited_on": [2]},
            {"id": 5, "parent": 4, "label": "link", "state": "done", "start_ms": 21_000, "elapsed_ms": 9_000},
        ]});
        let only = without_wait(only_task(&all, "fast").unwrap());
        let result = clx::execution::explain::explain(&only, None);
        assert_eq!(result["elapsed_ms"], 10_000);
        assert_eq!(result["slowest_leaf"]["path"], "fast → link");
        assert!(!result.to_string().contains("compile"));
        assert_eq!(labels(&all, &json!([2])), ["slow"]);
        assert!(only_task(&all, "other").is_none());
    }

    #[test]
    fn a_label_that_is_not_unique_is_not_guessed() {
        let all = json!({"activities": [
            {"id": 2, "parent": 1, "label": "build"}, {"id": 3, "parent": 2, "label": "build"}]});
        assert!(only_task(&all, "build").is_none());
    }

    #[test]
    fn work_that_was_cached_in_either_run_is_not_compared() {
        let run = |ms, result| {
            json!({"activities": [
                {"id": 2, "parent": 1, "label": "ci", "elapsed_ms": 9_000},
                {"id": 3, "parent": 2, "label": "build", "elapsed_ms": ms, "result": result}]})
        };
        let changes = |new: &Value, old: Value| {
            clx::execution::explain::explain(new, Some(&executed_in_both(new, old)))["changes"]
                .clone()
        };
        let (long, short) = (run(9_000, "success"), run(10, "success"));
        assert_eq!(changes(&long, short)[0]["path"], "ci → build");
        for result in ["cached", "skipped"] {
            assert_eq!(changes(&long, run(10, result)), json!([]));
            assert_eq!(changes(&run(10, result), long.clone()), json!([]));
        }
    }
}
