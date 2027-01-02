use jdx_err::{Result, bail};

use crate::cli::run;
use crate::config::Config;

mod add;
mod deps;
mod edit;
mod explain;
mod graph;
mod history;
mod info;
mod log;
mod ls;
mod plan;
mod rm;
mod set;
mod validate;
mod write;
pub(super) use write::write_config;

/// Manage tasks
///
/// With no subcommand, lists tasks like `mise tasks ls` and accepts the same
/// flags. With a task name, shows that task like `mise tasks info`. To run a
/// task, use `mise run`.
#[derive(usage_rs::Args)]
#[usage(
    visible_alias = "t",
    alias = "task",
    example("mise tasks", help = "List tasks"),
    example("mise tasks build", help = "Show the build task"),
    example(
        "mise tasks --hidden --sort source",
        help = "Include hidden tasks, sorted by source"
    )
)]
pub(crate) struct Tasks {
    #[usage(subcommand)]
    command: Option<Commands>,

    /// Task to show, as `mise tasks info` does
    task: Option<String>,

    #[usage(flatten)]
    ls: ls::TasksLs,
}

#[derive(usage_rs::Subcommands)]
enum Commands {
    Add(Box<add::TasksAdd>),
    Deps(deps::TasksDeps),
    Edit(edit::TasksEdit),
    Explain(explain::TasksExplain),
    Graph(graph::TasksGraph),
    History(history::TasksHistory),
    Info(info::TasksInfo),
    Log(log::TasksLog),
    Ls(ls::TasksLs),
    Plan(plan::TasksPlan),
    /// Run tasks; an alias for `mise run`
    ///
    /// Takes the same arguments and flags as `mise run`. See `mise run --help`
    /// or https://mise.jdx.dev/cli/run.html for the full reference.
    #[usage(hide = true)]
    Run(Box<run::Run>),
    Rm(rm::TasksRm),
    Set(Box<set::TasksSet>),
    Validate(validate::TasksValidate),
}

impl Commands {
    pub(crate) async fn run(self) -> Result<()> {
        match self {
            Self::Add(cmd) => (*cmd).run().await,
            Self::Deps(cmd) => cmd.run().await,
            Self::Edit(cmd) => cmd.run().await,
            Self::Explain(cmd) => cmd.run().await,
            Self::Graph(cmd) => cmd.run().await,
            Self::History(cmd) => cmd.run().await,
            Self::Info(cmd) => cmd.run().await,
            Self::Log(cmd) => cmd.run().await,
            Self::Ls(cmd) => cmd.run().await,
            Self::Plan(cmd) => cmd.run().await,
            Self::Run(cmd) => (*cmd).run().await,
            Self::Rm(cmd) => cmd.run().await,
            Self::Set(cmd) => (*cmd).run().await,
            Self::Validate(cmd) => cmd.run().await,
        }
    }
}

impl Tasks {
    /// The environment variables given on the command line.
    pub(crate) fn stored_values(&self) -> Vec<(&str, &str)> {
        let fields = match &self.command {
            Some(Commands::Add(cmd)) => &cmd.fields,
            Some(Commands::Set(cmd)) => &cmd.fields,
            _ => return vec![],
        };
        fields
            .env_var
            .iter()
            .filter_map(|var| super::stored_value(var, None))
            .collect()
    }

    pub(crate) async fn run(self) -> Result<()> {
        let Self { command, task, ls } = self;
        let cmd = match command {
            Some(Commands::Ls(cmd)) => Commands::Ls(ls.merge(cmd)?),
            Some(cmd) => {
                if ls.has_options() {
                    bail!("task list options cannot be used with subcommands");
                }
                cmd
            }
            None => match task {
                // `mise tasks list` reads like `mise tasks ls`, but a task named
                // `list` still wins so it stays reachable.
                Some(task) if task == "list" && !task_exists(&task).await? => Commands::Ls(ls),
                Some(task) => {
                    if ls.has_non_json_options() {
                        bail!("task list options cannot be used with task info");
                    }
                    Commands::Info(info::TasksInfo {
                        task,
                        json: ls.json,
                    })
                }
                None => Commands::Ls(ls),
            },
        };

        cmd.run().await
    }
}

async fn task_exists(name: &str) -> Result<bool> {
    let config = Config::get().await?;
    Ok(info::find_task(&config, name).await?.is_some())
}
