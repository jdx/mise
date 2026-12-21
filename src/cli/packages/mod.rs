use crate::config::{Config, Settings};
use crate::packages::{self, Mode, Plan, Scope};
use crate::task::{Task, TaskLoadContext, expand_colon_task_syntax};
use eyre::{Result, ensure, eyre};

mod edit;
pub(super) use edit::remove_replaced;
mod report;
pub(super) use report::preview;

/// [experimental] Manage native libraries for a project or task
///
/// `mise pkg add` writes [packages] in mise.toml, resolves dependencies
/// together and installs a private prefix. Use `mise use` for commands on
/// PATH and `mise deps add` for language package managers.
/// This preview supports native Conda packages on Unix.
#[derive(Debug, usage_rs::Args)]
#[usage(
    visible_alias = "pkg",
    example(
        "mise pkg add openssl zlib",
        help = "Install two libraries for this project"
    ),
    example(
        "mise pkg add --task test sqlite",
        help = "Make SQLite available to the test task"
    ),
    example(
        "mise pkg upgrade openssl --dry-run",
        help = "Preview changes to the group"
    )
)]
pub(crate) struct Packages {
    #[usage(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, usage_rs::Subcommands)]
enum Command {
    Add(Add),
    Remove(Remove),
    Upgrade(Upgrade),
    Ls(List),
    Why(Why),
}

/// Add or change native package requirements and install the group
#[derive(Debug, usage_rs::Args)]
struct Add {
    /// Package names, optionally qualified by provider and version, e.g. 'conda:zlib@>=1.3'
    #[usage(required = true)]
    packages: Vec<String>,
    #[usage(flatten)]
    options: Options,
}

/// Remove declarations from the selected scope
#[derive(Debug, usage_rs::Args)]
#[usage(visible_alias = "rm")]
struct Remove {
    /// Package names to remove
    #[usage(required = true)]
    packages: Vec<String>,
    #[usage(flatten)]
    options: Options,
}

/// Resolve the group again within its declared version requirements
///
/// A named library and its dependencies share one solution. Other members
/// of the same group can also change. Preview these changes with --dry-run.
#[derive(Debug, usage_rs::Args)]
struct Upgrade {
    /// Require these direct dependencies to be present in the selected group
    packages: Vec<String>,
    #[usage(flatten)]
    options: Options,
}

#[derive(Debug, usage_rs::Args)]
struct Options {
    /// Change just this TOML task
    #[usage(long)]
    task: Option<String>,
    /// Show the proposed declarations and resolution without writing or installing
    #[usage(long, short = 'n')]
    dry_run: bool,
}

/// Show the requested and locked libraries in this scope
#[derive(Debug, Default, usage_rs::Args)]
#[usage(visible_alias = "list")]
struct List {
    /// Include packages visible to this task
    #[usage(long)]
    task: Option<String>,
}

/// Show where a library was requested and how the group was resolved
#[derive(Debug, usage_rs::Args)]
struct Why {
    /// Library to explain
    name: String,
    /// Inspect a task's effective requirements
    #[usage(long)]
    task: Option<String>,
}

impl Packages {
    pub(super) fn is_dry_run(&self) -> bool {
        match &self.command {
            Some(Command::Add(args)) => args.options.dry_run,
            Some(Command::Remove(args)) => args.options.dry_run,
            Some(Command::Upgrade(args)) => args.options.dry_run,
            _ => false,
        }
    }

    pub(super) fn inherit_dry_run(&mut self, dry_run: bool) {
        match &mut self.command {
            Some(Command::Add(args)) => args.options.dry_run |= dry_run,
            Some(Command::Remove(args)) => args.options.dry_run |= dry_run,
            Some(Command::Upgrade(args)) => args.options.dry_run |= dry_run,
            _ => {}
        }
    }

    pub(super) async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        packages::ensure_enabled()?;
        let (options, specs, action) = match self.command.unwrap_or_default() {
            Command::Ls(args) => return report::list(&config, args.task.as_deref(), None).await,
            Command::Why(args) => {
                return report::list(&config, args.task.as_deref(), Some(&args.name)).await;
            }
            Command::Add(args) => (args.options, args.packages, edit::Action::Add),
            Command::Remove(args) => (args.options, args.packages, edit::Action::Remove),
            Command::Upgrade(args) => (args.options, args.packages, edit::Action::Upgrade),
        };
        ensure!(
            !Settings::get().locked,
            "cannot change native packages in locked mode"
        );
        let mut inputs = std::collections::BTreeMap::new();
        // A project edit can change the package groups of all children.
        if options.task.is_none()
            && action != edit::Action::Upgrade
            && config.monorepo_lockfile_root().is_some()
        {
            for path in config.monorepo_union().await?.config_files.keys() {
                inputs.insert(path.clone(), super::lock::read_optional_file(path)?);
            }
        }
        let edit = edit::Edit::prepare(&config, &options, action, &specs, &mut inputs).await?;
        let mode = match action {
            edit::Action::Upgrade => Mode::Upgrade,
            edit::Action::Add => Mode::Sync,
            edit::Action::Remove => Mode::Remove,
        };
        let plan = Plan::prepare(&config, edit.scopes, mode).await?;
        report::preview(&plan, options.dry_run)?;
        if !options.dry_run {
            plan.install().await?;
            plan.publish(&config, || {
                super::lock::verify_generation_snapshots(inputs.iter())?;
                edit.document.map_or(Ok(()), edit::Document::save)
            })?;
        }
        Ok(())
    }
}

impl Default for Command {
    fn default() -> Self {
        Self::Ls(List::default())
    }
}

/// Use the same project expansion as mise run. The default task map only
/// includes the current project's ancestors, so request the named child too.
async fn resolve_task(config: &Config, name: Option<&str>) -> Result<Option<Box<Task>>> {
    let Some(name) = name else {
        return Ok(None);
    };
    let expanded = expand_colon_task_syntax(name, config)?;
    let context = if expanded.starts_with("//") {
        Some(TaskLoadContext::from_pattern(&expanded))
    } else {
        crate::task::is_workspace_project_task(&expanded).then(TaskLoadContext::all)
    };
    let tasks = config.tasks_with_context(context.as_ref()).await?;
    // Resolve exact names and aliases only. A pattern must not select an
    // arbitrary task for an edit. Canonical names take priority over aliases.
    let tasks = crate::task::build_task_ref_map(tasks.iter());
    let task = tasks
        .get(&expanded)
        .or_else(|| (!name.starts_with(':')).then(|| tasks.get(name)).flatten())
        .copied()
        .ok_or_else(|| eyre!("task {name} not found"))?;
    Ok(Some(Box::new(task.clone())))
}

fn selected(config: &Config, task: Option<&Task>) -> Result<Option<Scope>> {
    let project = Scope::project_for_task(config, task)?;
    if let Some(task) = task.filter(|t| !t.packages.is_empty()) {
        return Scope::from_task(config, project.as_ref(), task).map(Some);
    }
    Ok(project)
}
