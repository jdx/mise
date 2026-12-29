use std::sync::Arc;

use itertools::Itertools;
use jdx_err::Result;

use crate::cli::unescape_task_args;
use crate::config::{Config, Settings};
use crate::file::display_path;
use crate::task::TaskEdgeKind;
use crate::task::task_list::{GlobalTasks, get_task_lists};
use crate::task::task_plan::{NO_COMMANDS, OutputsKind, PlannedTask, TaskPlan};

/// [experimental] Show what `mise run` would do for a task, without running it
///
/// Takes a task and its arguments the way `mise run` does and prints every
/// task call the run would make: the task itself, the tasks it depends on and
/// the tasks its `run` starts, each with the arguments it would get. Templates
/// that use the task's `usage` arguments are rendered with those arguments.
///
/// For each call the plan gives the directory it runs in, its `sources`
/// patterns and the files they match now, and its `outputs` patterns, whether
/// or not anything matches them yet. A declaration mise cannot work out before
/// the task runs is listed as unresolved instead of being left out silently.
///
/// No task runs and no tool is installed. Config files are loaded as they are
/// for any mise command, so `[env]` and templates in them are evaluated. The
/// plan does not check which tasks are up to date: it lists a task the run
/// would skip, and the tasks its `run` starts, like any other.
///
/// See https://mise.jdx.dev/tasks/architecture.html#plan-a-run
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise tasks plan build",
        help = "Show the tasks \"build\" would run, with their sources and outputs"
    ),
    example(
        "mise tasks plan --json deploy staging",
        help = "Print the plan of \"deploy staging\" as JSON"
    ),
    example("mise tasks plan lint ::: test", help = "Plan a run of two tasks"),
    unknown_flags = "value"
)]
pub(super) struct TasksPlan {
    /// Task to plan; separate several tasks with `:::`
    #[usage(double_dash = "automatic")]
    pub task: String,

    /// Arguments for the task; `:::` starts the next task
    #[usage()]
    pub args: Vec<String>,

    /// Arguments after `--`, passed to every task named
    #[usage(hide = true, double_dash = "required")]
    pub args_last: Vec<String>,

    /// Output the plan as JSON
    #[usage(short = 'J', long, verbatim_doc_comment)]
    pub json: bool,
}

impl TasksPlan {
    pub(super) async fn run(self) -> Result<()> {
        Settings::get().ensure_experimental("mise tasks plan")?;
        let config = Config::get().await?;
        // Resolving the tasks to run renders their templates and reads their usage specs, in
        // many places. None of them runs a command here. Task definitions still load as they
        // do for any mise command.
        let plan = Box::pin(crate::tera::without_exec(NO_COMMANDS, self.plan(&config))).await?;
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&plan)?);
        } else {
            display(&plan)?;
        }
        Ok(())
    }

    async fn plan(&self, config: &Arc<Config>) -> Result<TaskPlan> {
        let args = std::iter::once(self.task.clone())
            .chain(unescape_task_args(&self.args))
            .collect_vec();
        // Like `mise run`, which starts the tasks without their dependencies under
        // `task.skip_depends`.
        let skip_deps = Settings::get().task.skip_depends;
        let mut roots = get_task_lists(
            config,
            &args,
            false,
            skip_deps,
            None,
            GlobalTasks::default(),
        )
        .await?;
        // Arguments after `--` go to every task, as `mise run` gives them.
        let args_last = unescape_task_args(&self.args_last);
        for task in &mut roots {
            task.args.extend(args_last.iter().cloned());
            task.trailing_args = args_last.clone();
        }
        TaskPlan::build(config, roots, skip_deps).await
    }
}

/// The call as it could be typed, quoted so that an argument with a space or an empty one
/// stays one argument. An env value is quoted after its `KEY=`, which a shell would not read
/// as an assignment inside the quotes.
fn call(task: &PlannedTask) -> String {
    let env = task
        .env
        .iter()
        .map(|(k, v)| format!("{k}={}", shell_words::quote(v)));
    let words = shell_words::join(std::iter::once(&task.name).chain(&task.args));
    env.chain([words]).join(" ")
}

fn display(plan: &TaskPlan) -> Result<()> {
    for task in &plan.tasks {
        if task.skipped {
            miseprintln!("{} (skipped by task.skip)", call(task));
        } else {
            miseprintln!("{}", call(task));
        }
        miseprintln!("  dir: {}", display_path(&task.dir));
        for kind in [
            TaskEdgeKind::Depends,
            TaskEdgeKind::DependsPost,
            TaskEdgeKind::WaitFor,
            TaskEdgeKind::Run,
        ] {
            let targets = plan
                .edges
                .iter()
                .filter(|edge| edge.from == task.id && edge.kind == kind)
                .map(|edge| call(&plan.tasks[edge.to]))
                .join(", ");
            if !targets.is_empty() {
                let field = match kind {
                    TaskEdgeKind::Depends => "depends",
                    TaskEdgeKind::DependsPost => "depends_post",
                    TaskEdgeKind::WaitFor => "wait_for",
                    TaskEdgeKind::Run => "run",
                };
                miseprintln!("  {field}: {targets}");
            }
        }
        if !task.sources.patterns.is_empty() {
            miseprintln!("  sources: {}", task.sources.patterns.join(", "));
            for file in &task.sources.files {
                miseprintln!("    {}", file.display());
            }
        }
        match task.outputs.kind {
            OutputsKind::Files if task.outputs.patterns.is_empty() => {}
            OutputsKind::Files => {
                miseprintln!("  outputs: {}", task.outputs.patterns.join(", "));
            }
            OutputsKind::Auto => miseprintln!("  outputs: auto"),
            OutputsKind::None => miseprintln!("  outputs: none"),
        }
        for unresolved in &task.unresolved {
            miseprintln!(
                "  unresolved {}: {} ({})",
                unresolved.field,
                unresolved.value,
                unresolved.reason
            );
        }
    }
    Ok(())
}
