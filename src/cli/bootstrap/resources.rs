//! Commands for the parts the resource plan covers: `accounts`, `files`,
//! `ssh`, `services`, `firewall`, `compose`, and `secrets`.

use std::collections::BTreeSet;
use std::path::PathBuf;

use jdx_err::{Result, bail};

use super::BootstrapFollowUp;

use crate::config::Config;
use crate::path::PathExt;
use crate::system;
use crate::system::history::OperationScope;
use crate::system::resources::ResourceAction;
use crate::ui::table::MiseTable;

/// Manage local users and groups
///
/// Creates, updates, or removes the local accounts declared in
/// `[bootstrap.users]` and `[bootstrap.groups]`. Run `status` or
/// `apply --dry-run` before changing user IDs, group memberships, or account
/// state.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapAccounts {
    #[usage(subcommand)]
    pub(super) command: BootstrapAccountsCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
pub(super) enum BootstrapAccountsCommands {
    Apply(BootstrapAccountsApply),
    Status(BootstrapAccountsStatus),
}

/// Create, update, or remove the configured users and groups
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap accounts apply --dry-run",
        help = "Preview user and group changes"
    ),
    example(
        "mise bootstrap accounts apply --yes",
        help = "Apply user and group changes without prompting"
    )
)]
pub(super) struct BootstrapAccountsApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    pub(super) dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Leave this user as it is: its `[bootstrap.users]` entry, and any group declared absent that it is in; repeat for more
    #[usage(long, value_name = "USER")]
    except_user: Vec<String>,
}

/// Show the state of the configured users and groups
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap accounts status",
        help = "Show the state of configured users and groups"
    ),
    example(
        "mise bootstrap accounts status --missing",
        help = "Exit with status 1 if any account differs from the config"
    )
)]
pub(super) struct BootstrapAccountsStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any account differs from the config (all are still listed)
    #[usage(long)]
    missing: bool,
}

/// Manage system files and directories declared in `[bootstrap]`
///
/// Applies `[bootstrap.files]` and `[bootstrap.directories]`: paths that need a
/// specific owner, group, or mode, or that must exist or be absent system-wide,
/// such as configuration under /etc. For files in your home directory that you
/// edit, use `[dotfiles]` and `mise dotfiles`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap files status --missing",
        help = "Exit with status 1 if any file or directory differs from the config"
    ),
    example(
        "mise bootstrap files apply --dry-run",
        help = "Show what would change"
    ),
    example("mise bootstrap files apply --yes", help = "Apply without a prompt")
)]
pub(super) struct BootstrapFiles {
    #[usage(subcommand)]
    command: BootstrapFilesCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapFilesCommands {
    Apply(BootstrapFilesApply),
    Status(BootstrapFilesStatus),
}

/// Create, update, or remove the configured system files and directories
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap files apply --dry-run",
        help = "Show which system files and directories would change"
    ),
    example(
        "mise bootstrap files apply --yes",
        help = "Apply changes without a confirmation prompt"
    )
)]
struct BootstrapFilesApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Prompt securely for missing bootstrap secret inputs
    #[usage(long)]
    prompt_secrets: bool,

    /// Pending commands as read before the command loaded any config
    #[usage(skip)]
    pending_on_change: Option<system::on_change::Snapshot>,
}

/// Show the state of the configured system files and directories
///
/// Also lists each `on_change` command that is due with the action `run`:
/// its file or directory would change, or an earlier apply changed it and not
/// all of its commands have succeeded since. They all run again then, also the
/// ones that did succeed.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap files status",
        help = "Show the state of configured system files and directories"
    ),
    example(
        "mise bootstrap files status --missing",
        help = "Exit with status 1 if any file or directory differs"
    )
)]
struct BootstrapFilesStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any file or directory differs from the config or an `on_change` command is due (all are still listed)
    #[usage(long)]
    missing: bool,

    /// Prompt securely for missing bootstrap secret inputs
    #[usage(long)]
    prompt_secrets: bool,
}

/// Manage SSH trust from `[bootstrap.ssh]`
///
/// `[bootstrap.ssh.authorized_keys.<user>]` sets the public keys that may log
/// in as a user, in `~<user>/.ssh/authorized_keys`. `mode = "ensure"` adds the
/// declared keys and keeps the others; `mode = "exact"` removes every key the
/// config does not declare, after saving the old file next to it.
/// `[bootstrap.ssh.config]` keeps `Host` entries in a marked region of your
/// `~/.ssh/config` and leaves the rest of the file alone.
/// `[bootstrap.ssh.hardware_keys.<user>]` creates a key for a user in the
/// Mac's Secure Enclave or in the TPM on Linux, unless it exists, and prints
/// its public half.
///
/// Over SSH, or under sudo, an exact entry for the user you log in as is
/// refused when none of its keys is authorized now (or, when sshd exposes it,
/// when the key this session used is not declared), since applying it could
/// lock you out. `--force` applies it anyway.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap ssh status --missing",
        help = "Exit with status 1 if any SSH entry differs from the config"
    ),
    example(
        "mise bootstrap ssh apply --dry-run",
        help = "Show the changes, including every key an exact entry removes"
    ),
    example("mise bootstrap ssh apply --yes", help = "Apply without a prompt")
)]
pub(super) struct BootstrapSsh {
    #[usage(subcommand)]
    pub(super) command: BootstrapSshCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
pub(super) enum BootstrapSshCommands {
    Agent(BootstrapSshAgent),
    Apply(BootstrapSshApply),
    Status(BootstrapSshStatus),
}

/// Serve this machine's TPM keys to ssh
///
/// ssh can only use a key that a TPM holds through an agent. This one serves
/// every key in your `~/.ssh` that `[bootstrap.ssh.hardware_keys]` created on
/// Linux, until you stop it. Point ssh at its socket with
/// `identity_agent = "~/.ssh/tpm-agent.sock"` in `[bootstrap.ssh.config]`.
///
/// It reads the keys anew for each request, so a key that is added later needs
/// no restart. It holds no secrets and refuses to add or remove keys.
///
/// On macOS ssh reaches the Secure Enclave without an agent.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap ssh agent",
        help = "Listen on ~/.ssh/tpm-agent.sock until stopped"
    )
)]
pub(super) struct BootstrapSshAgent {
    /// The socket to listen on, ~/.ssh/tpm-agent.sock by default
    #[usage(long, value_name = "PATH", value_hint = usage_rs::ValueHint::FilePath)]
    socket: Option<PathBuf>,

    /// Set by `mise bootstrap --dry-run`
    #[usage(skip)]
    pub(super) dry_run: bool,
}

/// Write the configured authorized keys and ~/.ssh/config Host entries, and create missing hardware keys
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap ssh apply --dry-run",
        help = "Preview SSH authorized_keys and config changes"
    ),
    example(
        "mise bootstrap ssh apply --yes",
        help = "Apply SSH changes without prompting"
    )
)]
pub(super) struct BootstrapSshApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    pub(super) dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Apply an exact authorized_keys entry even when it could lock you out
    #[usage(long)]
    force: bool,

    /// Apply only `[bootstrap.ssh.authorized_keys]`, not the ~/.ssh/config Host entries or hardware keys
    #[usage(long)]
    authorized_keys: bool,

    /// Leave this user's authorized keys as they are; repeat for more
    #[usage(long, value_name = "USER")]
    except_user: Vec<String>,
}

/// Show the state of the configured authorized keys, ~/.ssh/config Host entries, and hardware keys
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap ssh status",
        help = "Show the state of configured SSH entries"
    ),
    example(
        "mise bootstrap ssh status --missing",
        help = "Exit with status 1 if any SSH entry differs"
    )
)]
pub(super) struct BootstrapSshStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any entry differs from the config (all are still listed)
    #[usage(long)]
    missing: bool,
}

/// Manage services from `[bootstrap.services]`
///
/// System-scope entries, the default for entries without `builtin`, start,
/// stop, enable, disable, or mask systemd units on Linux and services on
/// Windows that already exist.
/// User-scope entries (`scope = "user"`, or any `builtin` service) define a
/// service for the current user on every platform: a systemd user unit on
/// Linux, a LaunchAgent on macOS, or a Scheduled Task on Windows. For options
/// that only one platform has, see `mise bootstrap linux systemd-units` and
/// `mise bootstrap macos launchd-agents`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap services status",
        help = "Show the state of every declared service"
    ),
    example(
        "mise bootstrap services apply --dry-run",
        help = "Show what would change"
    ),
    example(
        "mise bootstrap services remove mise-history",
        help = "Uninstall a user service"
    )
)]
pub(super) struct BootstrapServices {
    #[usage(subcommand)]
    command: BootstrapServicesCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapServicesCommands {
    Apply(BootstrapServicesApply),
    Remove(BootstrapServicesRemove),
    Status(BootstrapServicesStatus),
}

/// Apply the service state declared in `[bootstrap.services]`
///
/// With no name, applies every declared service. With names, applies only
/// those and leaves every other declared service as it is.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap services apply --dry-run",
        help = "Show what would change"
    ),
    example(
        "mise bootstrap services apply mise-history --yes",
        help = "Apply one service and leave the others as they are"
    )
)]
struct BootstrapServicesApply {
    /// Names of the services to apply, as declared in `[bootstrap.services]` (default: all)
    #[usage(value_name = "NAME")]
    names: Vec<String>,

    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Skip `restart_when` checks: restart services that need it without waiting
    #[usage(long)]
    force_restart: bool,
}

/// Uninstall a user-scope service
///
/// Removing a user-scope entry from config does not uninstall its systemd
/// unit, LaunchAgent, or Scheduled Task. Use this command to uninstall it,
/// whether or not it is still declared. If the entry is still declared, the
/// next `mise bootstrap` installs it again.
///
/// It removes the dev.mise.NAME.service unit or dev.mise.NAME.plist agent, so it
/// also removes one that [bootstrap.linux.systemd.units] or
/// [bootstrap.macos.launchd.agents] wrote under that name. It does not remove
/// .timer units.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap services remove mise-history --dry-run",
        help = "Preview uninstalling the user service named mise-history"
    )
)]
struct BootstrapServicesRemove {
    /// Name of the installed user service
    name: String,

    /// Show what would be removed without removing it
    #[usage(long, short = 'n')]
    dry_run: bool,
}

/// Show the state of services from `[bootstrap.services]`
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap services status",
        help = "Show the state of every declared service"
    ),
    example(
        "mise bootstrap services status --missing",
        help = "Exit with status 1 if any service differs from the config"
    )
)]
struct BootstrapServicesStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any service differs from the config (all are still listed)
    #[usage(long)]
    missing: bool,
}

/// Manage the host firewall from `[bootstrap.linux.firewall]`, `[bootstrap.macos.firewall]`, or `[bootstrap.windows.firewall]`
///
/// On Linux it works with nftables, firewalld, or UFW, and keeps mise's rules
/// separate from other host rules. On macOS it drives the Application Firewall
/// with `socketfilterfw`. On Windows it manages its own rules in the Windows
/// firewall and leaves the rest as it is. Over SSH, mise refuses a policy that
/// would block the current connection unless the config sets
/// `allow_lockout = true`. Check `apply --dry-run` before applying a policy to a
/// remote machine.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise bootstrap firewall status", help = "Show the firewall's state"),
    example(
        "mise bootstrap firewall apply --dry-run",
        help = "Show the policy and rules that would change"
    )
)]
pub(super) struct BootstrapFirewall {
    #[usage(subcommand)]
    command: BootstrapFirewallCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapFirewallCommands {
    Apply(BootstrapFirewallApply),
    Status(BootstrapFirewallStatus),
}

/// Apply the firewall config for this platform
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap firewall apply --dry-run",
        help = "Preview firewall policy and rule changes"
    ),
    example(
        "mise bootstrap firewall apply",
        help = "Apply the configured firewall rules (prompts when stderr is a terminal)"
    )
)]
struct BootstrapFirewallApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,
}

/// Show the state of the firewall that the config declares for this platform
#[derive(Debug, usage_rs::Args)]
#[usage(
    example("mise bootstrap firewall status", help = "Show the firewall's state"),
    example(
        "mise bootstrap firewall status --missing",
        help = "Exit with status 1 if the firewall differs from the config"
    )
)]
struct BootstrapFirewallStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if the firewall differs from the config
    #[usage(long)]
    missing: bool,
}

/// Manage Docker Compose projects from `[bootstrap.compose]`
///
/// Needs a running Docker engine and the Docker Compose command on this
/// machine.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap compose status",
        help = "Show the state of every declared project"
    ),
    example(
        "mise bootstrap compose apply --dry-run",
        help = "Show what would change"
    ),
    example(
        "mise bootstrap compose run app -- logs -f",
        help = "Run a Compose command for one project"
    )
)]
pub(super) struct BootstrapCompose {
    #[usage(subcommand)]
    command: BootstrapComposeCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapComposeCommands {
    Apply(BootstrapComposeApply),
    Run(BootstrapComposeRun),
    Status(BootstrapComposeStatus),
}

/// Apply Docker Compose projects from `[bootstrap.compose]`
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap compose apply --dry-run",
        help = "Preview Docker Compose project changes"
    ),
    example(
        "mise bootstrap compose apply --yes",
        help = "Apply Docker Compose projects without prompting"
    )
)]
struct BootstrapComposeApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Prompt securely for missing bootstrap secret inputs
    #[usage(long)]
    prompt_secrets: bool,
}

/// Run a Compose command for one project from `[bootstrap.compose]`
///
/// Runs Compose with the project's `project_dir`, `project_name`, `files`,
/// `env_files`, `profiles`, `command`, `sudo`, and secrets, whatever its `state`
/// is, and exits with Compose's status. The command gets this terminal. Secrets
/// are redacted in output that goes to a file or pipe, and not on a terminal.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap compose run app -- logs -f web",
        help = "Follow the logs of one service"
    ),
    example(
        "mise bootstrap compose run app -- exec -it web sh",
        help = "Open a shell in a running container"
    )
)]
struct BootstrapComposeRun {
    /// Name of the project in `[bootstrap.compose]`
    project: String,

    /// Compose command and its arguments
    #[usage(double_dash = "required", required = true)]
    args: Vec<String>,

    /// Prompt securely for missing bootstrap secret inputs
    #[usage(long)]
    prompt_secrets: bool,
}

/// Show the state of Docker Compose projects from `[bootstrap.compose]`
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap compose status",
        help = "Show the state of configured Docker Compose projects"
    ),
    example(
        "mise bootstrap compose status --missing",
        help = "Exit with status 1 if any Compose project differs"
    )
)]
struct BootstrapComposeStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any Compose project differs from the config (all are still listed)
    #[usage(long)]
    missing: bool,

    /// Prompt securely for missing bootstrap secret inputs
    #[usage(long)]
    prompt_secrets: bool,
}

/// Inspect bootstrap secret inputs without revealing their values
///
/// Secret inputs are values declared in `[bootstrap.secrets]` that file and
/// dotfile templates read with `secret()`, and Compose projects list in
/// `secrets`. mise reads them from environment variables or fnox, or prompts
/// for missing ones with `--prompt-secrets`.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapSecrets {
    #[usage(subcommand)]
    command: BootstrapSecretsCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapSecretsCommands {
    Status(BootstrapSecretsStatus),
}

/// Show whether declared bootstrap secret inputs are available
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap secrets status",
        help = "Show whether declared secret inputs are set"
    ),
    example(
        "mise bootstrap secrets status --missing",
        help = "Exit with status 1 if any secret input is missing"
    )
)]
struct BootstrapSecretsStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if a declared secret input is unset, empty, or not valid Unicode
    #[usage(long)]
    missing: bool,
}

impl BootstrapSsh {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapSshCommands::Agent(cmd) => cmd.dry_run = true,
            BootstrapSshCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapSshCommands::Status(_) => {}
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapSshCommands::Agent(command) => command.run().await,
            BootstrapSshCommands::Apply(command) => command.run().await,
            BootstrapSshCommands::Status(command) => command.run().await,
        }
    }
}

impl BootstrapSshAgent {
    async fn run(self) -> Result<()> {
        // it only ever waits for connections, each on its own thread
        tokio::task::spawn_blocking(move || {
            system::ssh::hardware_keys::serve_agent(self.socket, self.dry_run)
        })
        .await?
    }
}

impl BootstrapSshApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap ssh apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let requests = system::ssh::selected_requests_from_config(
            &config,
            &system::ssh::SshSelection {
                authorized_keys_only: self.authorized_keys,
                except_users: self.except_user.clone(),
            },
        )?;
        if requests.is_empty() {
            info!("no [bootstrap.ssh] entries configured");
            return Ok(());
        }
        system::ssh::apply(&requests, self.dry_run, self.yes, self.force)
    }
}

impl BootstrapSshStatus {
    async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        let requests = system::ssh::requests_from_config(&config)?;
        system::ssh::warn_about_current(&requests);
        let resources = system::ssh::plans(&requests)?;
        let missing = resources
            .iter()
            .any(|resource| resource.action != ResourceAction::Noop);
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&resources)?);
        } else if resources.is_empty() {
            info!("no [bootstrap.ssh] entries configured");
        } else {
            let mut table = MiseTable::new(
                false,
                &["Action", "Resource", "Current", "Desired", "Config"],
            );
            for resource in resources {
                table.add_row(vec![
                    resource.action.to_string(),
                    resource.id.to_string(),
                    resource.current,
                    resource.desired,
                    resource
                        .origin
                        .map(|origin| origin.config.display_user())
                        .unwrap_or_default(),
                ]);
            }
            table.print()?;
        }
        if self.missing && missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapAccounts {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapAccountsCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapAccountsCommands::Status(_) => {}
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapAccountsCommands::Apply(command) => command.run().await,
            BootstrapAccountsCommands::Status(command) => command.run().await,
        }
    }
}

impl BootstrapAccountsApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap accounts apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let mut requests = system::accounts::requests_from_config(&config)?;
        requests.leave_users(&self.except_user);
        system::accounts::apply(&requests, self.dry_run, self.yes)?;
        Ok(())
    }
}

impl BootstrapAccountsStatus {
    async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        let requests = system::accounts::requests_from_config(&config)?;
        let resources = system::accounts::plans(&requests);
        let missing = resources
            .iter()
            .any(|resource| resource.action != system::resources::ResourceAction::Noop);
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&resources)?);
        } else if resources.is_empty() {
            info!("no bootstrap users or groups configured");
        } else {
            let mut table = MiseTable::new(false, &["Action", "Resource", "Current", "Desired"]);
            for resource in resources {
                table.add_row(vec![
                    resource.action.to_string(),
                    resource.id.to_string(),
                    resource.current,
                    resource.desired,
                ]);
            }
            table.print()?;
        }
        if self.missing && missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapFiles {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapFilesCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapFilesCommands::Status(_) => {}
        }
        Ok(())
    }

    pub(super) fn set_pending_on_change(&mut self, snapshot: system::on_change::Snapshot) {
        if let BootstrapFilesCommands::Apply(apply) = &mut self.command {
            apply.pending_on_change = Some(snapshot);
        }
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapFilesCommands::Apply(command) => command.run().await,
            BootstrapFilesCommands::Status(command) => command.run().await,
        }
    }
}

impl BootstrapFilesApply {
    async fn run(mut self) -> Result<()> {
        // read before anything loads the config, which opening the scope does
        let pending_on_change = self
            .pending_on_change
            .take()
            .unwrap_or_else(system::on_change::snapshot);
        OperationScope::wrap(
            "bootstrap files apply",
            self.dry_run,
            self.run_inner(pending_on_change),
        )
        .await
    }

    async fn run_inner(self, pending_on_change: system::on_change::Snapshot) -> Result<()> {
        let config = Config::get().await?;
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        let (files, directories, not_inspected) = if self.dry_run {
            system::managed_files::status_requests_from_config(&config, &secrets)?
        } else {
            let (files, directories) =
                system::managed_files::requests_from_config(&config, &secrets)?;
            (files, directories, vec![])
        };
        let notifies = files.iter().any(|file| !file.notify.is_empty())
            || directories
                .iter()
                .any(|directory| !directory.notify.is_empty());
        let plugin_services = if notifies {
            let services = system::plugin_services::requests_from_config(&config)?;
            let notified = |service: &system::plugin_services::PluginServiceRequest| {
                let name = &service.name;
                files.iter().any(|file| file.notify.contains(name))
                    || directories
                        .iter()
                        .any(|directory| directory.notify.contains(name))
            };
            if services.iter().any(notified) {
                system::plugin_services::ensure_enabled(&services)?;
            }
            services
        } else if system::plugin_services::pending_reload_services().is_empty() {
            vec![]
        } else {
            // as for the machine's services below
            system::plugin_services::requests_from_config(&config)
                .and_then(|services| {
                    system::plugin_services::ensure_enabled(&services)?;
                    Ok(services)
                })
                .unwrap_or_else(|err| {
                    warn!(
                        "services: not making the pending restarts of plugins' services: {err:#}"
                    );
                    vec![]
                })
        };
        let mut services = if notifies {
            let services = system::services::prepare_requests_from_config(&config)?;
            let user_services = system::services_common::user_service_names(&config)?;
            system::services::validate_notifications(
                &files,
                &directories,
                &services,
                &plugin_services,
                &user_services,
            )?;
            Some(services)
        } else {
            // A reload an earlier run recorded and did not make is made here
            // too, even once no file notifies its service. The record is
            // shared by every config, so only the declared services it names
            // are applied, and a problem with them does not stop the files apply.
            let pending = system::services::pending_reload_services();
            if pending.is_empty() {
                None
            } else {
                match pending_requests(&config, &pending) {
                    Ok(services) => (!services.is_empty()).then_some(services),
                    Err(err) => {
                        warn!("services: not making the pending reloads: {err:#}");
                        None
                    }
                }
            }
        };
        let accounts = if system::accounts::SUPPORTED {
            Some(system::accounts::prepare_requests_from_config(&config)?)
        } else {
            None
        };
        let report = system::managed_files::apply_with_accounts(
            &files,
            &directories,
            accounts.as_ref(),
            false,
            system::managed_files::MissingPrincipals::Fail,
            system::managed_files::ApplyMode::new(self.dry_run, &not_inspected),
            self.yes,
        )?;
        system::on_change::run(
            &config,
            &files,
            &directories,
            &report,
            self.dry_run,
            super::bootstrap_hooks_enabled(),
            &pending_on_change,
        )
        .await?;
        let mut applied = Ok(());
        let mut gated = system::services::GatedServices::default();
        if let Some(services) = &mut services {
            system::services::inspect_requests(services);
            match system::services::apply_with_notifications(
                services,
                &report.notified_services,
                self.dry_run,
                self.yes,
            ) {
                Ok(host) => gated = host,
                Err(err) => applied = Err(err),
            }
        }
        // only those that a file notifies, now or in an earlier run: the rest are
        // `services apply`'s, and asking for their state can take a while
        let mut plugin_services =
            system::plugin_services::select_notified(plugin_services, &report.notified_services);
        system::plugin_services::inspect_requests(&mut plugin_services).await;
        apply_plugin_services(
            &plugin_services,
            &report.notified_services,
            self.dry_run,
            self.yes,
            gated,
            applied,
        )
    }
}

impl BootstrapFilesStatus {
    async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        let (files, directories, mut unavailable) =
            system::managed_files::status_requests_from_config(&config, &secrets)?;
        let accounts = system::accounts::prepare_requests_from_config(&config)?;
        system::managed_files::validate_principals(
            &files,
            &directories,
            system::accounts::SUPPORTED.then_some(&accounts),
            // Report a file owned by an account bootstrap declares but has
            // not created yet as pending, as a dry run does.
            true,
        )?;
        let (file_plans, mut resources) = system::managed_files::plans(
            &files,
            &directories,
            system::managed_files::ApplyBatches::One,
        )?;
        resources.extend(file_plans);
        resources.append(&mut unavailable);
        resources.extend(system::on_change::plans(
            &config,
            &files,
            &directories,
            system::managed_files::ApplyBatches::One,
            super::bootstrap_hooks_enabled(),
        )?);
        let missing = resources
            .iter()
            .any(|resource| resource.action != system::resources::ResourceAction::Noop);
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&resources)?);
        } else if resources.is_empty() {
            info!("no system files or directories configured");
        } else {
            let mut table = MiseTable::new(
                false,
                &["Action", "Resource", "Current", "Desired", "Config"],
            );
            for resource in resources {
                table.add_row(vec![
                    resource.action_label(),
                    resource.id.to_string(),
                    resource.current,
                    resource.desired,
                    resource
                        .origin
                        .map(|origin| origin.config.display_user())
                        .unwrap_or_default(),
                ]);
            }
            table.print()?;
        }
        if self.missing && missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapServices {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapServicesCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapServicesCommands::Remove(cmd) => cmd.dry_run = true,
            BootstrapServicesCommands::Status(_) => {}
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapServicesCommands::Apply(command) => command.run().await,
            BootstrapServicesCommands::Remove(command) => command.run().await,
            BootstrapServicesCommands::Status(command) => command.run().await,
        }
    }
}

impl BootstrapServicesRemove {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap services remove", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        if system::plugin_services::requests_from_config(&config)
            .is_ok_and(|requests| requests.iter().any(|request| request.name == self.name))
        {
            bail!(
                "'{}' is a service of a plugin, which mise can start and stop but not remove; \
                 set `state = \"stopped\"` or delete its entry",
                self.name
            );
        }
        // best effort: a broken declaration must not block removal, which is
        // the recovery path for exactly that state
        let declared = system::user_services::requests_from_config(&config)
            .map(|requests| requests.iter().any(|request| request.name == self.name))
            .unwrap_or(false);
        let removed = system::user_services::remove_named(&self.name, self.dry_run).await?;
        let manager = system::user_services::manager_name();
        if !removed {
            info!("user service {}: no {manager} installed", self.name);
        } else if self.dry_run {
            info!("user service {}: would remove its {manager}", self.name);
        } else {
            info!("user service {}: removed its {manager}", self.name);
        }
        if declared {
            info!(
                "user service {} is still declared in [bootstrap.services]; the next `mise bootstrap` recreates it",
                self.name
            );
        }
        Ok(())
    }
}

impl BootstrapServicesApply {
    async fn run(self) -> Result<()> {
        system::restart_gate::set_force(self.force_restart);
        OperationScope::wrap("bootstrap services apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let (requests, mut plugin_requests, user_requests) = if self.names.is_empty() {
            (
                system::services::requests_from_config(&config)?,
                system::plugin_services::requests_from_config(&config)?,
                system::user_services::requests_from_config(&config)?,
            )
        } else {
            self.named_requests(&config)?
        };
        system::plugin_services::ensure_enabled(&plugin_requests)?;
        let only_others = !self.names.is_empty() || !plugin_requests.is_empty();
        let gated = if requests.is_empty() && only_others {
            // nothing applied is a system service: "already converged" would
            // speak for the ones left out
            system::services::GatedServices::default()
        } else {
            system::services::apply(&requests, self.dry_run, self.yes)?
        };
        // System services that wait for `restart_when` are applied after the
        // user services, so that a busy one holds none of them up.
        let user = apply_user_services(&user_requests, self.dry_run, self.yes, None).await;
        system::plugin_services::inspect_requests(&mut plugin_requests).await;
        apply_plugin_services(
            &plugin_requests,
            &system::services::ServiceNotifications::default(),
            self.dry_run,
            self.yes,
            gated,
            user,
        )
    }

    /// The declared services `self.names` selects. Only those are inspected,
    /// and where systemd units are unsupported only a named one is rejected:
    /// the ones left out are not applied.
    fn named_requests(
        &self,
        config: &Config,
    ) -> Result<(
        Vec<system::services::ServiceRequest>,
        Vec<system::plugin_services::PluginServiceRequest>,
        Vec<system::user_services::UserServiceRequest>,
    )> {
        let requests = system::services::declared_requests_from_config(config)?;
        let mut plugin_requests = system::plugin_services::requests_from_config(config)?;
        let mut user_requests = system::user_services::requests_from_config(config)?;
        let declared = requests
            .iter()
            .map(|request| request.name.as_str())
            .chain(plugin_requests.iter().map(|request| request.name.as_str()))
            .chain(user_requests.iter().map(|request| request.name.as_str()));
        check_declared_services(&self.names, declared)?;
        let requests = system::services::select_requests(requests, &self.names, &user_requests)?;
        plugin_requests.retain(|request| self.names.contains(&request.name));
        user_requests.retain(|request| self.names.contains(&request.name));
        Ok((requests, plugin_requests, user_requests))
    }
}

/// The declared system services with a reload recorded in `pending`, with
/// every other entry for the same unit.
fn pending_requests(
    config: &Config,
    pending: &BTreeSet<String>,
) -> Result<Vec<system::services::ServiceRequest>> {
    let declared = system::services::declared_requests_from_config(config)?;
    Ok(system::services::select_pending(declared, pending))
}

/// Fails when `names` holds one that `[bootstrap.services]` does not declare:
/// a typo must not read as "nothing to apply".
fn check_declared_services<'a>(
    names: &[String],
    declared: impl Iterator<Item = &'a str>,
) -> Result<()> {
    let declared = declared.collect::<BTreeSet<_>>();
    let unknown = names
        .iter()
        .filter(|name| !declared.contains(name.as_str()))
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>();
    if unknown.is_empty() {
        return Ok(());
    }
    let available = if declared.is_empty() {
        "no service is declared".to_string()
    } else {
        format!(
            "declared: {}",
            declared.into_iter().collect::<Vec<_>>().join(", ")
        )
    };
    bail!(
        "{} {} not declared in [bootstrap.services]; {available}",
        unknown.join(", "),
        if unknown.len() == 1 { "is" } else { "are" },
    )
}

/// Apply the inspected services of plugins, then wait for those of them and of `gated`, the
/// machine's own, that wait for `restart_when`. `before` is the result of what was applied
/// earlier, whose error comes first.
fn apply_plugin_services(
    requests: &[system::plugin_services::PluginServiceRequest],
    notifications: &system::services::ServiceNotifications,
    dry_run: bool,
    yes: bool,
    gated: system::services::GatedServices,
    before: Result<()>,
) -> Result<()> {
    if !requests.is_empty() {
        info!("bootstrap: services of plugins");
    }
    match system::plugin_services::apply(requests, notifications, dry_run, yes) {
        Ok(plugins) => gated.and(plugins).wait_after(before),
        Err(err) => gated.wait_after(match before {
            Err(before) => Err(jdx_err::err!("{before:#}\n{err:#}")),
            Ok(()) => Err(err),
        }),
    }
}

impl super::Bootstrap {
    /// The step of `mise bootstrap` for the services of plugins.
    pub(super) async fn apply_plugin_services(
        &self,
        config: &Config,
        notifications: &system::services::ServiceNotifications,
    ) -> Result<()> {
        let mut requests = system::plugin_services::requests_from_config(config)?;
        if requests.is_empty() {
            return Ok(());
        }
        // a dotfile that this run wrote can have declared the first one
        system::plugin_services::ensure_enabled(&requests)?;
        let activity = mise_ui::activity::Activity::start("Services of plugins", None);
        system::plugin_services::inspect_requests(&mut requests).await;
        let result = apply_plugin_services(
            &requests,
            notifications,
            self.dry_run,
            self.yes,
            system::services::GatedServices::default(),
            Ok(()),
        );
        if let Some(activity) = activity {
            activity.finish(result.is_ok());
        }
        result
    }
}

/// Converge user-scope services, reporting an unavailable service manager as
/// a skipped follow-up instead of a failure.
pub(super) async fn apply_user_services(
    requests: &[system::user_services::UserServiceRequest],
    dry_run: bool,
    yes: bool,
    follow_up: Option<&mut BootstrapFollowUp>,
) -> Result<()> {
    if requests.is_empty() {
        return Ok(());
    }
    info!("bootstrap: user services");
    let activity = mise_ui::activity::Activity::start("User services", None);
    let result = system::user_services::apply(requests, dry_run, yes).await;
    if let Some(activity) = activity {
        activity.finish(result.is_ok());
    }
    let report = result?;
    for name in report.unchecked {
        super::restart_report::unchecked(&format!("user services: {name}"));
    }
    if let Some(reason) = report.skipped_reason {
        let message = format!(
            "user services: {} service(s) skipped ({reason})",
            requests.len()
        );
        match follow_up {
            Some(follow_up) => follow_up.add_skipped(message),
            None => warn!("{message}"),
        }
    }
    Ok(())
}

impl BootstrapServicesStatus {
    async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        let requests = system::services::requests_from_config(&config)?;
        let mut resources = system::services::plans_with_notifications(
            &requests,
            &system::services::ServiceNotifications::default(),
        );
        let mut plugin_requests = system::plugin_services::requests_from_config(&config)?;
        system::plugin_services::inspect_requests(&mut plugin_requests).await;
        resources.extend(system::plugin_services::plans_with_notifications(
            &plugin_requests,
            &system::services::ServiceNotifications::default(),
        ));
        let user_requests = system::user_services::requests_from_config(&config)?;
        resources.extend(
            system::user_services::status(&user_requests)
                .await?
                .iter()
                .map(|status| status.plan()),
        );
        let missing = resources
            .iter()
            .any(|resource| resource.action != system::resources::ResourceAction::Noop);
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&resources)?);
        } else if resources.is_empty() {
            info!("no bootstrap services configured");
        } else {
            let mut table = MiseTable::new(false, &["Action", "Resource", "Current", "Desired"]);
            for resource in resources {
                table.add_row(vec![
                    resource.action.to_string(),
                    resource.id.to_string(),
                    resource.current,
                    resource.desired,
                ]);
            }
            table.print()?;
        }
        if self.missing && missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapFirewall {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapFirewallCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapFirewallCommands::Status(_) => {}
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapFirewallCommands::Apply(command) => command.run().await,
            BootstrapFirewallCommands::Status(command) => command.run().await,
        }
    }
}

impl BootstrapFirewallApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap firewall apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let Some(request) = system::firewall::request_from_config(&config)? else {
            info!("no bootstrap firewall configured");
            return Ok(());
        };
        system::firewall::apply(&request, self.dry_run, self.yes)
    }
}

impl BootstrapFirewallStatus {
    async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        // without a firewall section, a firewall still on record gets a row
        let resources = match system::firewall::status_request_from_config(&config)? {
            Some(request) => request.plans(),
            None => system::firewall::recorded_without_config_plans(),
        };
        if resources.is_empty() {
            info!("no bootstrap firewall configured");
            return Ok(());
        }
        let missing = resources
            .iter()
            .any(|resource| resource.action != system::resources::ResourceAction::Noop);
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&resources)?);
        } else {
            let mut table = MiseTable::new(false, &["Action", "Resource", "Current", "Desired"]);
            for resource in resources {
                table.add_row(vec![
                    resource.action.to_string(),
                    resource.id.to_string(),
                    resource.current,
                    resource.desired,
                ]);
            }
            table.print()?;
        }
        if self.missing && missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapCompose {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapComposeCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapComposeCommands::Run(_) => super::no_dry_run("bootstrap compose run")?,
            BootstrapComposeCommands::Status(_) => {}
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapComposeCommands::Apply(command) => command.run().await,
            BootstrapComposeCommands::Run(command) => command.run().await,
            BootstrapComposeCommands::Status(command) => command.run().await,
        }
    }
}

impl BootstrapComposeApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap compose apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        let mut requests = system::compose::prepare_requests_from_config(&config)?;
        if !self.dry_run {
            system::compose::preflight_secrets(&config, &secrets, &requests)?;
        }
        system::compose::inspect_requests(&config, &secrets, &mut requests);
        system::compose::apply(&requests, self.dry_run, self.yes)
    }
}

impl BootstrapComposeRun {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        // off this task, so that mise still handles signals while the command runs
        let status = tokio::task::spawn_blocking(move || {
            system::compose::run(&config, &secrets, &self.project, &self.args)
        })
        .await??;
        if status.success() {
            return Ok(());
        }
        #[cfg(unix)]
        let signal = std::os::unix::process::ExitStatusExt::signal(&status);
        #[cfg(not(unix))]
        let signal: Option<i32> = None;
        let code = status
            .code()
            .or(signal.map(|signal| 128 + signal))
            .unwrap_or(1);
        Err(crate::request_exit(code))
    }
}

impl BootstrapComposeStatus {
    async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        let requests = system::compose::requests_from_config(&config, &secrets)?;
        let resources = system::compose::plans(&requests, false);
        let missing = resources
            .iter()
            .any(|resource| resource.action != system::resources::ResourceAction::Noop);
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&resources)?);
        } else if resources.is_empty() {
            info!("no bootstrap compose projects configured");
        } else {
            let mut table = MiseTable::new(false, &["Action", "Resource", "Current", "Desired"]);
            for resource in resources {
                table.add_row(vec![
                    resource.action.to_string(),
                    resource.id.to_string(),
                    resource.current,
                    resource.desired,
                ]);
            }
            table.print()?;
        }
        if self.missing && missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapSecrets {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapSecretsCommands::Status(_) => {}
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapSecretsCommands::Status(command) => command.run().await,
        }
    }
}

impl BootstrapSecretsStatus {
    async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        let statuses = system::secrets::statuses(&config)?;
        let unavailable = statuses.iter().any(|status| !status.state.is_usable());
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&statuses)?);
        } else if statuses.is_empty() {
            info!("no bootstrap secret inputs configured");
        } else {
            let mut table = MiseTable::new(false, &["Secret", "Environment", "State"]);
            for status in statuses {
                table.add_row(vec![status.name, status.env, status.state.to_string()]);
            }
            table.print()?;
        }
        if self.missing && unavailable {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn named_services_must_be_declared() {
        use super::check_declared_services;
        let names = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        let declared = ["mise-history", "agent"];
        assert!(check_declared_services(&names(&["agent"]), declared.into_iter()).is_ok());
        assert_eq!(
            check_declared_services(&names(&["agent", "nope"]), declared.into_iter())
                .unwrap_err()
                .to_string(),
            "'nope' is not declared in [bootstrap.services]; declared: agent, mise-history"
        );
        assert_eq!(
            check_declared_services(&names(&["a", "b"]), std::iter::empty())
                .unwrap_err()
                .to_string(),
            "'a', 'b' are not declared in [bootstrap.services]; no service is declared"
        );
    }
}
