use jdx_err::{Result, bail};
use serde::Serialize;
use serde_json::Value;

use super::history::{escape_control, format_ms, local_time, status, task_name};
use crate::config::Config;
use crate::task::task_history::{TaskHistory, TaskRun, usual_ms};

/// Explain where a task's last run spent its time
///
/// Compares the run with how long the task usually takes, from the history
/// that `mise run` keeps. If the run was also recorded with `CLX_HISTORY=1`,
/// this shows what the task waited for, the slow steps inside it, and what changed
/// since the last successful recording of the same `mise run`.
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
        let found = run.clx_run_id.as_deref().and_then(|id| recorded(id, run));
        let without_task = matches!(found, Some(None));
        let recording = found.flatten();
        if self.json {
            miseprintln!(
                "{}",
                serde_json::to_string_pretty(&Explanation {
                    run,
                    usual_ms,
                    recording,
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
        if let Some(recording) = recording {
            miseprintln!();
            print_recording(&recording)?;
        } else if without_task {
            hint("its recording says nothing about this task, as for a quiet one");
        } else if run.clx_run_id.is_some() {
            hint(
                "its recording isn't here: it was started in another directory, or newer recordings replaced it",
            );
        } else if cfg!(unix) {
            hint(&format!(
                "to see the steps inside it, record a run with `CLX_HISTORY=1 mise run {}`",
                shell_words::quote(&name)
            ));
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

/// What the recording says about `run`. `None` if the recording was made elsewhere or has
/// been replaced, and `Some(None)` if it has no activity for the task.
#[cfg(unix)]
fn recorded(id: &str, run: &TaskRun) -> Option<Option<Value>> {
    use clx::execution::{explain::explain, recording, snapshot};
    use mise_ui::run_summary::{executed, executed_in_both};
    let path = recording::resolve(id.as_ref()).ok()?;
    let all = snapshot::latest(&path).ok()?;
    let times = named(&all, &run.task);
    // If the task ran several times, this is the one that took closest to as long as `run`.
    let Some(task) = times
        .iter()
        .min_by_key(|a| work_ms(a).abs_diff(run.duration_ms))
        .and_then(|task| only_task(&all, task))
    else {
        return Some(None);
    };
    // Nothing says which of several times corresponds to which in another recording.
    let baseline = (times.len() == 1 && executed(&task["activities"][0]))
        .then(|| recording::baseline(&path, &all))
        .flatten()
        .and_then(|old| match named(&old, &run.task).as_slice() {
            [task] if executed(task) => only_task(&old, task),
            _ => None,
        })
        .map(|old| executed_in_both(&task, without_wait(old)));
    let own = &task["activities"][0];
    let waited_ms = own["wait_ms"].as_u64().unwrap_or(0);
    let waited_for = labels(&all, &own["waited_on"]);
    let mut result = explain(&without_wait(task), baseline.as_ref());
    result["waited_ms"] = waited_ms.into();
    result["waited_for"] = waited_for.into();
    Some(Some(result))
}

/// The activities of the task `name`, one for each time it ran. Recorded labels are
/// redacted, so a name that contains a secret matches what is left of it, unless that
/// could be more than one task.
#[cfg(unix)]
fn named<'a>(all: &'a Value, name: &str) -> Vec<&'a Value> {
    let activities = || all["activities"].as_array().into_iter().flatten();
    let exact: Vec<_> = activities().filter(|a| a["label"] == name).collect();
    if !exact.is_empty() {
        return exact;
    }
    let redacted: Vec<_> = activities()
        .filter(|a| {
            a["label"]
                .as_str()
                .is_some_and(|label| is_redacted(label, name))
        })
        .collect();
    if redacted.iter().any(|a| a["label"] != redacted[0]["label"]) {
        return vec![];
    }
    redacted
}

/// Whether `label` is `name` with parts replaced by `[redacted]`.
#[cfg(unix)]
fn is_redacted(label: &str, name: &str) -> bool {
    let parts: Vec<_> = label.split("[redacted]").collect();
    let [first, middle @ .., last] = parts.as_slice() else {
        return false;
    };
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    for part in middle {
        let Some((_, after)) = rest.split_once(part) else {
            return false;
        };
        rest = after;
    }
    rest.ends_with(last)
}

/// Narrow the snapshot of a whole `mise run`, which can hold many tasks, to one of them and
/// the steps inside it. The task comes first.
#[cfg(unix)]
fn only_task(all: &Value, task: &Value) -> Option<Value> {
    let activities = all["activities"].as_array()?;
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

#[cfg(unix)]
fn labels(all: &Value, ids: &Value) -> Vec<String> {
    let activities = all["activities"].as_array().into_iter().flatten();
    let ids: Vec<_> = ids.as_array().into_iter().flatten().collect();
    activities
        .filter(|a| ids.contains(&&a["id"]))
        .filter_map(|a| a["label"].as_str().map(String::from))
        .collect()
}

#[cfg(not(unix))]
fn print_recording(_: &Value) -> Result<()> {
    Ok(())
}

#[cfg(not(unix))]
fn recorded(_: &str, _: &TaskRun) -> Option<Option<Value>> {
    None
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
        let only = without_wait(only_task(&all, named(&all, "fast")[0]).unwrap());
        let result = clx::execution::explain::explain(&only, None);
        assert_eq!(result["elapsed_ms"], 10_000);
        assert_eq!(result["slowest_leaf"]["path"], "fast → link");
        assert!(!result.to_string().contains("compile"));
        assert_eq!(labels(&all, &json!([2])), ["slow"]);
        assert!(named(&all, "other").is_empty());
    }

    #[test]
    fn a_task_is_found_by_its_redacted_name() {
        let all = json!({"activities": [
            {"id": 2, "label": "deploy-[redacted]"}, {"id": 3, "label": "[redacted]-a-[redacted]"},
            {"id": 4, "label": "x[redacted]"}, {"id": 5, "label": "[redacted]y"}]});
        assert_eq!(named(&all, "deploy-dev")[0]["id"], 2);
        assert_eq!(named(&all, "one-a-two")[0]["id"], 3);
        assert!(named(&all, "build").is_empty());
        assert!(named(&all, "x-y").is_empty(), "could be either");
    }
}
