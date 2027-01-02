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
/// this shows the slow steps inside it, what they waited for, and what changed
/// since the last successful recording of the same work.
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
    /// What `clx explain --json` says about the recording, if there is one here.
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
        let recording = run.clx_run_id.as_deref().and_then(recorded);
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
    for line in clx::execution::explain::lines(recording) {
        miseprintln!("{line}");
    }
    Ok(())
}

#[cfg(unix)]
fn recorded(id: &str) -> Option<Value> {
    use clx::execution::{explain::explain, recording, snapshot};
    let path = recording::resolve(id.as_ref()).ok()?;
    let run = snapshot::latest(&path).ok()?;
    let baseline = recording::baseline(&path, &run);
    Some(explain(&run, baseline.as_ref()))
}

#[cfg(not(unix))]
fn print_recording(_: &Value) -> Result<()> {
    Ok(())
}

#[cfg(not(unix))]
fn recorded(_: &str) -> Option<Value> {
    None
}
