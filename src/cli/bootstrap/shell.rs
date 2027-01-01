//! `mise bootstrap mise-shell-activate` and `mise bootstrap user`: mise
//! activation in shell startup files, and the login shell.

use jdx_err::Result;
use serde_json::json;

use super::status::{file_state_display, file_state_json};

use crate::cli::system::install;
use crate::config::Config;
use crate::system;
use crate::system::files::FileState;
use crate::system::history::OperationScope;
use crate::system::login_shell::LoginShellState;
use crate::ui::table::MiseTable;

/// Manage mise shell activation from `[bootstrap.mise_shell_activate]`
///
/// Writes a managed activation block into each configured shell startup file.
/// It does not activate mise in the shell you run it from; open a new shell
/// afterward.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapShell {
    #[usage(subcommand)]
    command: BootstrapShellCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapShellCommands {
    Apply(BootstrapShellApply),
    Status(BootstrapShellStatus),
}

/// Write mise activation into the configured shell startup files
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap mise-shell-activate apply --dry-run",
        help = "Preview changes to shell startup files"
    ),
    example(
        "mise bootstrap mise-shell-activate apply --yes",
        help = "Write activation blocks without prompting"
    )
)]
struct BootstrapShellApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,
}

/// Show the state of the configured shell activation
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap mise-shell-activate status",
        help = "Show the state of configured shell activations"
    ),
    example(
        "mise bootstrap mise-shell-activate status --missing",
        help = "Exit with status 1 if any activation differs"
    )
)]
struct BootstrapShellStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any shell activation differs from the config (all are still listed)
    #[usage(long, verbatim_doc_comment)]
    missing: bool,
}

/// Manage your login shell from `[bootstrap.user]`
///
/// Run it as the user whose shell should change. The new shell applies to
/// future logins, not to the shell running this command.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapUser {
    #[usage(subcommand)]
    command: BootstrapUserCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapUserCommands {
    Apply(BootstrapUserApply),
    Status(BootstrapUserStatus),
}

/// Set your login shell from `[bootstrap.user]`
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap user apply --dry-run",
        help = "Preview login shell changes"
    ),
    example(
        "mise bootstrap user apply --yes",
        help = "Skip the mise confirmation prompt (chsh or sudo may still ask for authentication)"
    )
)]
struct BootstrapUserApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,
}

/// Show whether your login shell matches `[bootstrap.user]`
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap user status",
        help = "Show whether your login shell matches the config"
    ),
    example(
        "mise bootstrap user status --missing",
        help = "Exit with status 1 if your login shell differs"
    )
)]
struct BootstrapUserStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if your login shell differs from the config
    #[usage(long, verbatim_doc_comment)]
    missing: bool,
}

impl BootstrapShell {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapShellCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapShellCommands::Status(_) => {}
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapShellCommands::Apply(cmd) => cmd.run().await,
            BootstrapShellCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapShellApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap(
            "bootstrap mise-shell-activate apply",
            self.dry_run,
            self.run_inner(),
        )
        .await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        install::apply_shell_activation(
            &config,
            system::shell_activation_from_config(&config),
            self.dry_run,
            self.yes,
        )
    }
}

impl BootstrapShellStatus {
    async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        let activations = system::shell_activation_from_config(&config);
        let mut any_missing = false;
        let mut rows: Vec<Vec<String>> = vec![];
        let mut json_entries = vec![];
        for request in &activations {
            let state = match system::edits::check(&config, &request.edit) {
                Ok(state) => state,
                Err(err) => FileState::Differs(format!("{err}")),
            };
            any_missing |= !matches!(state, FileState::Applied | FileState::Tracked);
            if self.json {
                let mut entry = json!({
                    "target": request.target.name(),
                    "shell": request.shell.name(),
                    "path": request.edit.path_raw,
                    "mode": request.mode.name(),
                    "state": file_state_json(&state),
                });
                if let FileState::Differs(reason) = &state {
                    entry["reason"] = json!(reason);
                }
                json_entries.push(entry);
            } else {
                rows.push(vec![
                    request.target.name().to_string(),
                    request.shell.name().to_string(),
                    request.edit.path_raw.clone(),
                    request.mode.name().to_string(),
                    file_state_display(&state),
                ]);
            }
        }
        if self.json {
            miseprintln!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "mise_shell_activate": json_entries,
                }))?
            );
        } else if rows.is_empty() {
            info!("nothing configured in [bootstrap.mise_shell_activate]");
        } else {
            let mut table = MiseTable::new(false, &["Target", "Shell", "Path", "Mode", "State"]);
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

impl BootstrapUser {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapUserCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapUserCommands::Status(_) => {}
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapUserCommands::Apply(cmd) => cmd.run().await,
            BootstrapUserCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapUserApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap user apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        install::apply_login_shell(
            system::login_shell_from_config(&config),
            self.dry_run,
            self.yes,
        )
    }
}

impl BootstrapUserStatus {
    async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        let login_shell = system::login_shell_from_config(&config);
        let mut any_missing = false;
        let mut rows: Vec<Vec<String>> = vec![];
        let mut json_out = serde_json::Map::new();
        if let Some(req) = login_shell {
            if !system::login_shell::is_available() {
                let reason = system::login_shell::unavailable_reason();
                if self.json {
                    json_out.insert(
                        "login_shell".to_string(),
                        json!({
                            "available": false,
                            "reason": reason,
                            "shell": req.shell,
                        }),
                    );
                } else {
                    rows.push(vec![
                        req.shell,
                        "".to_string(),
                        format!("skipped ({reason})"),
                    ]);
                }
            } else {
                let status = system::login_shell::status(&req)?;
                let state = match &status.state {
                    LoginShellState::Set => "set",
                    LoginShellState::Unresolved => {
                        any_missing = true;
                        "not installed"
                    }
                    LoginShellState::Differs { .. } => {
                        any_missing = true;
                        "differs"
                    }
                    LoginShellState::MissingFromShells { .. } => {
                        any_missing = true;
                        "missing from /etc/shells"
                    }
                };
                if self.json {
                    json_out.insert(
                        "login_shell".to_string(),
                        json!({
                            "available": true,
                            "shell": status.request.shell,
                            "resolved": status.resolved,
                            "user": status.user,
                            "current": status.current,
                            "shell_listed": status.shell_listed,
                            "state": state,
                        }),
                    );
                } else {
                    rows.push(vec![
                        status.resolved.unwrap_or(status.request.shell),
                        status.current,
                        state.to_string(),
                    ]);
                }
            }
        }
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&json_out)?);
        } else if rows.is_empty() {
            info!("nothing configured in [bootstrap.user]");
        } else {
            let mut table = MiseTable::new(false, &["Shell", "Current", "State"]);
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
