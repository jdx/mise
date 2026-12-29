use crate::config::{Config, Settings};
use crate::packages::{self, Mode, Plan, Scope};
use crate::task::{Task, TaskLoadContext, expand_colon_task_syntax};
use jdx_err::{Result, ensure, err};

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

/// Add or update native package requirements in `[packages]` and install the group
///
/// Writes package requirements to `[packages]` in `mise.toml` (or to a task's
/// `packages` table with `--task`), resolves the group together, and installs
/// it into a private prefix.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise packages add openssl zlib",
        help = "Add OpenSSL and zlib to [packages] and install them"
    ),
    example(
        "mise packages add 'conda:zlib@>=1.3'",
        help = "Pin a provider and version constraint"
    ),
    example(
        "mise packages add --task test sqlite",
        help = "Add SQLite only to the test task"
    ),
    example(
        "mise packages add --dry-run openssl",
        help = "Preview changes without writing mise.toml or installing"
    )
)]
struct Add {
    /// Package names, optionally qualified by provider and version, e.g. 'conda:zlib@>=1.3'
    #[usage(required = true)]
    packages: Vec<String>,
    #[usage(flatten)]
    options: Options,
}

/// Remove native package declarations from `[packages]` in `mise.toml`
///
/// Removes the named entries from `[packages]` (or from a task's `packages`
/// table with `--task`) and re-resolves the remaining group.
#[derive(Debug, usage_rs::Args)]
#[usage(
    visible_alias = "rm",
    example(
        "mise packages remove zlib",
        help = "Remove zlib from [packages] in mise.toml"
    ),
    example(
        "mise packages remove --task test sqlite",
        help = "Remove sqlite from the test task's packages"
    ),
    example(
        "mise packages remove --dry-run zlib",
        help = "Preview the removal without modifying mise.toml"
    )
)]
struct Remove {
    /// Package names to remove from `[packages]`
    #[usage(required = true)]
    packages: Vec<String>,
    #[usage(flatten)]
    options: Options,
}

/// Re-resolve and upgrade native packages within their declared version requirements
///
/// A named library and its dependencies share one solution, so other members
/// of the same group can also change. Preview these changes with `--dry-run`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise packages upgrade",
        help = "Re-resolve and upgrade all packages in the project group"
    ),
    example(
        "mise packages upgrade openssl --dry-run",
        help = "Preview upgrading openssl and its group"
    ),
    example(
        "mise packages upgrade --task test",
        help = "Upgrade packages for the test task"
    )
)]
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

/// List requested and locked native libraries in `[packages]`
///
/// Shows each package in the selected scope, its locked version (or `unlocked`),
/// and its requirement scope (`[packages]`, `[tasks.<name>.packages]`, or the
/// task's effective requirements).
#[derive(Debug, Default, usage_rs::Args)]
#[usage(
    visible_alias = "list",
    example("mise packages ls", help = "List the project's native packages"),
    example(
        "mise packages ls --task test",
        help = "Include packages declared for the test task"
    )
)]
struct List {
    /// Include packages visible to this task
    #[usage(long)]
    task: Option<String>,
}

/// Explain why a native library is in the resolved package group
///
/// Shows whether the library is a direct declaration in `[packages]` or a
/// transitive dependency, along with the lockfile that pins it.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise packages why openssl",
        help = "Show whether openssl is a direct request or a transitive dependency of the group"
    ),
    example(
        "mise packages why --task test sqlite",
        help = "Explain sqlite in the test task's package group"
    )
)]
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
        .ok_or_else(|| err!("task {name} not found"))?;
    Ok(Some(Box::new(task.clone())))
}

fn selected(config: &Config, task: Option<&Task>) -> Result<Option<Scope>> {
    let project = Scope::project_for_task(config, task)?;
    if let Some(task) = task.filter(|t| !t.packages.is_empty()) {
        return Scope::from_task(config, project.as_ref(), task).map(Some);
    }
    Ok(project)
}
