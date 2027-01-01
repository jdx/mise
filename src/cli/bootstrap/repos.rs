//! `mise bootstrap repos`: Git repositories from `[bootstrap.repos]`.

use jdx_err::{Result, bail};
use serde_json::json;

use crate::cli::system::install;
use crate::config::Config;
use crate::system;
use crate::system::history::OperationScope;
use crate::system::repos::{RepoRequest, RepoState};
use crate::ui::table::MiseTable;

/// Manage Git repositories from `[bootstrap.repos]`
///
/// A repository with uncommitted changes, a different origin, or something
/// other than a Git checkout at its path stops `apply` and `update` before
/// anything changes. Pass `--skip-dirty` to skip repositories with uncommitted
/// changes and continue with the rest.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapRepos {
    #[usage(subcommand)]
    command: BootstrapReposCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapReposCommands {
    Apply(BootstrapReposApply),
    Exec(BootstrapReposExec),
    Status(BootstrapReposStatus),
    Update(BootstrapReposUpdate),
}

/// Clone missing Git repositories and check out configured refs
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap repos apply --dry-run",
        help = "Preview cloning and checkout commands"
    ),
    example(
        "mise bootstrap repos apply --skip-dirty",
        help = "Skip repositories with uncommitted changes"
    ),
    example(
        "mise bootstrap repos apply --no-global",
        help = "Leave out the repositories of your global config"
    )
)]
struct BootstrapReposApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Skip repositories with local changes instead of failing
    #[usage(long)]
    skip_dirty: bool,

    /// Skip repositories from global and system configs
    ///
    /// A path that a project config declares too is kept, with the project's
    /// settings.
    #[usage(long, verbatim_doc_comment)]
    no_global: bool,
}

/// Clone missing Git repositories and fast-forward the rest
///
/// For a repository without a `ref`, fetches and fast-forwards the current
/// branch; one with a detached HEAD is skipped with a warning. A repository
/// with a `ref` is checked out at that ref.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap repos update --dry-run",
        help = "Show the Git commands that would run"
    ),
    example(
        "mise bootstrap repos update ~/src/mise",
        help = "Update one repository"
    ),
    example(
        "mise bootstrap repos update --no-global --yes",
        help = "Update only the project's repositories, as in a project task"
    )
)]
struct BootstrapReposUpdate {
    /// Only update repositories at these paths, as written in config or expanded (for example ~/src/mise)
    #[usage(value_name = "PATH")]
    paths: Vec<String>,

    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Skip repositories with local changes instead of failing
    #[usage(long)]
    skip_dirty: bool,

    /// Skip repositories from global and system configs
    ///
    /// A path that a project config declares too is kept, with the project's
    /// settings. Naming a path that only global or system config declares is an
    /// error.
    #[usage(long, verbatim_doc_comment)]
    no_global: bool,
}

/// Run a command in each configured Git repository
///
/// Put the command and its arguments after `--`. Paths before `--` select
/// repositories. The command runs directly, without a shell, so pipes and `&&`
/// do not work. Missing or conflicting repositories are skipped with a
/// warning. Use `--continue-on-error` to visit the rest after a failure.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap repos exec -- git status --short",
        help = "Show uncommitted changes in every repository"
    ),
    example(
        "mise bootstrap repos exec ~/src/mise -- git log -1",
        help = "Run a command in one repository"
    ),
    example(
        "mise bootstrap repos exec --continue-on-error -- git fetch",
        help = "Fetch every repository, even after one fails"
    )
)]
struct BootstrapReposExec {
    /// Run only in repositories at these paths, as written in config or expanded
    #[usage(value_name = "PATH")]
    paths: Vec<String>,

    /// Continue running in other repositories after a command fails
    #[usage(long, short = 'c')]
    continue_on_error: bool,

    /// Print the commands that would run without running them
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip repositories from global and system configs
    ///
    /// A path that a project config declares too is kept, with the project's
    /// settings. Naming a path that only global or system config declares is an
    /// error.
    #[usage(long, verbatim_doc_comment)]
    no_global: bool,

    /// Command and arguments to run in each repository
    #[usage(double_dash = "required", required = true)]
    command: Vec<String>,
}

/// Show the state of Git repositories from `[bootstrap.repos]`
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap repos status",
        help = "Show the state of configured Git repositories"
    ),
    example(
        "mise bootstrap repos status --missing",
        help = "Exit with status 1 if any repository differs"
    )
)]
struct BootstrapReposStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any repository differs from the config (all are still listed)
    #[usage(long, verbatim_doc_comment)]
    missing: bool,

    /// Skip repositories from global and system configs
    ///
    /// A path that a project config declares too is kept, with the project's
    /// settings.
    #[usage(long, verbatim_doc_comment)]
    no_global: bool,
}

impl BootstrapRepos {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapReposCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapReposCommands::Exec(cmd) => cmd.dry_run = true,
            BootstrapReposCommands::Update(cmd) => cmd.dry_run = true,
            BootstrapReposCommands::Status(_) => {}
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapReposCommands::Apply(cmd) => cmd.run().await,
            BootstrapReposCommands::Exec(cmd) => cmd.run().await,
            BootstrapReposCommands::Status(cmd) => cmd.run().await,
            BootstrapReposCommands::Update(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapReposApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap repos apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        install::apply_repos(
            configured_repos(&config, self.no_global),
            self.dry_run,
            self.yes,
            self.skip_dirty,
        )
        .await
    }
}

impl BootstrapReposUpdate {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap repos update", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let repos = selected_repos(&config, self.no_global, &self.paths)?;
        install::update_repos(repos, self.dry_run, self.yes, self.skip_dirty).await
    }
}

impl BootstrapReposExec {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let repos = selected_repos(&config, self.no_global, &self.paths)?;
        system::repos::exec(&repos, &self.command, self.dry_run, self.continue_on_error).await
    }
}

/// The repositories of the config, without those of global and system configs
/// when `no_global` is set.
fn configured_repos(config: &Config, no_global: bool) -> Vec<RepoRequest> {
    if no_global {
        system::project_repos_from_config(config)
    } else {
        system::repos_from_config(config)
    }
}

/// [`configured_repos`] at `paths`, or all of them when `paths` is empty.
fn selected_repos(config: &Config, no_global: bool, paths: &[String]) -> Result<Vec<RepoRequest>> {
    let mut repos = configured_repos(config, no_global);
    if paths.is_empty() {
        return Ok(repos);
    }
    for path in paths {
        if repos.iter().any(|repo| is_at(repo, path)) {
            continue;
        }
        if no_global
            && system::repos_from_config(config)
                .iter()
                .any(|repo| is_at(repo, path))
        {
            bail!("{path} is declared in global or system config, which --no-global leaves out");
        }
        bail!("no configured repo matched path: {path}");
    }
    repos.retain(|repo| paths.iter().any(|path| is_at(repo, path)));
    Ok(repos)
}

/// Whether `path` names `repo`, as written in config or expanded.
fn is_at(repo: &RepoRequest, path: &str) -> bool {
    repo.path_raw == path || repo.path == crate::file::replace_path(path)
}

impl BootstrapReposStatus {
    async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        let repos = configured_repos(&config, self.no_global);
        let mut any_missing = false;
        let mut rows: Vec<Vec<String>> = vec![];
        let mut json_entries = vec![];
        for s in system::repos::status(&repos).await? {
            if !s.state.is_current() {
                any_missing = true;
            }
            let state = s.state.as_str();
            let reason = match &s.state {
                RepoState::Conflict(reason) => reason.clone(),
                RepoState::Dirty => "local changes".to_string(),
                RepoState::Current | RepoState::Missing | RepoState::Differs => "".to_string(),
            };
            if self.json {
                json_entries.push(json!({
                    "path": s.request.path,
                    "path_raw": s.request.path_raw,
                    "url": s.request.url,
                    "ref": s.request.git_ref,
                    "origin": s.origin,
                    "current_ref": s.current_ref,
                    "current_sha": s.current_sha,
                    "state": state,
                    "reason": reason,
                }));
            } else {
                rows.push(vec![
                    s.request.path_raw,
                    s.request.url,
                    s.request.git_ref.unwrap_or_default(),
                    state.to_string(),
                    reason,
                ]);
            }
        }
        if self.json {
            let mut json_out = serde_json::Map::new();
            json_out.insert("repos".to_string(), json!(json_entries));
            miseprintln!("{}", serde_json::to_string_pretty(&json_out)?);
        } else if rows.is_empty() {
            info!("nothing configured in [bootstrap.repos]");
        } else {
            let mut table = MiseTable::new(false, &["Path", "URL", "Ref", "State", "Reason"]);
            for row in rows {
                table.add_row(row);
            }
            table.print()?;
        }
        if self.missing && any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}
