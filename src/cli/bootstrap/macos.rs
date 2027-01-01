//! `mise bootstrap macos`: Command Line Tools, defaults, LaunchAgents and
//! LaunchDaemons, and the legacy `mise bootstrap macos-defaults` and
//! `mise bootstrap launchd` spellings.

use std::sync::Arc;

use jdx_err::{Result, bail};
use serde_json::json;

use crate::cli::system::install;
use crate::config::Config;
use crate::system;
use crate::system::defaults::DefaultsState;
use crate::system::history::OperationScope;
use crate::system::launchd::LaunchdState;
use crate::ui::table::MiseTable;

/// Manage macOS preferences, LaunchAgents, LaunchDaemons, and the Xcode Command Line Tools
///
/// Preferences come from `[bootstrap.settings.macos]`, LaunchAgents and
/// LaunchDaemons from `[bootstrap.macos.launchd]`, and the Command Line Tools
/// from `[bootstrap.macos] command_line_tools`.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapMacos {
    #[usage(subcommand)]
    pub(super) command: BootstrapMacosCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
pub(super) enum BootstrapMacosCommands {
    CommandLineTools(BootstrapCommandLineTools),
    Defaults(BootstrapMacosDefaults),
    #[usage(name = "launchd-agents", alias = "launchd")]
    LaunchdAgents(BootstrapLaunchd),
    #[usage(name = "launchd-daemons")]
    LaunchdDaemons(BootstrapLaunchdDaemons),
}

/// Manage macOS preferences such as Dock, Finder, and keyboard settings
///
/// Applies `[bootstrap.settings.macos]`: its `defaults`, `dock`, `finder`,
/// `keyboard`, `trackpad`, and `login_items` tables, and its
/// `[[bootstrap.settings.macos.defaults_entries]]` array of tables.
/// Preferences are written the way `defaults write` writes them. mise does not
/// restart apps: Dock, Finder, and some others show a change only after they
/// relaunch. It also sets `[bootstrap.settings.macos.power]` with `pmset` and
/// `scope = "system"` preferences in /Library/Preferences, both with sudo,
/// turns Spotlight indexing on or off, as `[bootstrap.settings.macos.spotlight]`
/// declares, with `sudo mdutil -a`, for the volumes mounted when it runs that
/// Spotlight can index, and fails when a `[bootstrap.settings.macos.expect]`
/// check does not hold. Other `[bootstrap.settings.<plugin>]` sections are applied by
/// bootstrap settings plugins through `mise bootstrap settings`.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapMacosDefaults {
    #[usage(subcommand)]
    pub(super) command: BootstrapMacosDefaultsCommands,
}

/// Manage macOS preferences (use `mise bootstrap macos defaults`)
///
/// This older spelling keeps working.
#[derive(Debug, usage_rs::Args)]
pub(super) struct BootstrapMacosDefaultsCompat {
    #[usage(subcommand)]
    pub(super) command: BootstrapMacosDefaultsCompatCommands,
}

// The children of a hidden compatibility command are hidden too, so their
// reference pages are not generated a second time.
#[derive(Debug, usage_rs::Subcommands)]
pub(super) enum BootstrapMacosDefaultsCompatCommands {
    #[usage(hide = true)]
    Apply(BootstrapMacosDefaultsApply),
    #[usage(hide = true)]
    Status(BootstrapMacosDefaultsStatus),
}

#[derive(Debug, usage_rs::Subcommands)]
pub(super) enum BootstrapMacosDefaultsCommands {
    Apply(BootstrapMacosDefaultsApply),
    Status(BootstrapMacosDefaultsStatus),
}

/// Write the configured macOS preferences
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap macos defaults apply --dry-run",
        help = "Preview macOS preference changes"
    ),
    example(
        "mise bootstrap macos defaults apply --yes",
        help = "Write macOS preferences without prompting"
    )
)]
pub(super) struct BootstrapMacosDefaultsApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    pub(super) dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,
}

/// Show the state of the configured macOS preferences
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap macos defaults status",
        help = "Show the state of configured macOS preferences"
    ),
    example(
        "mise bootstrap macos defaults status --missing",
        help = "Exit with status 1 if any preference differs"
    )
)]
pub(super) struct BootstrapMacosDefaultsStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any preference differs from the config (all are still listed)
    #[usage(long, verbatim_doc_comment)]
    missing: bool,
}

/// Install the Xcode Command Line Tools without the GUI dialog
///
/// With `command_line_tools = true` in `[bootstrap.macos]`, `mise bootstrap`
/// installs the tools before system packages when they are missing. These
/// commands check or install them on their own, whatever the config says.
///
/// The tools count as installed when `xcode-select -p` succeeds and
/// /Library/Developer/CommandLineTools/usr/bin/git exists. mise installs them
/// with `softwareupdate`, as root, so it works over SSH where
/// `xcode-select --install` would open a dialog nobody can click.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapCommandLineTools {
    #[usage(subcommand)]
    pub(super) command: BootstrapCommandLineToolsCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
pub(super) enum BootstrapCommandLineToolsCommands {
    Apply(BootstrapCommandLineToolsApply),
    Status(BootstrapCommandLineToolsStatus),
}

/// Install the Xcode Command Line Tools if they are missing
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap macos command-line-tools apply --dry-run",
        help = "Say whether the tools would be installed"
    ),
    example("mise bootstrap macos command-line-tools apply")
)]
pub(super) struct BootstrapCommandLineToolsApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    pub(super) dry_run: bool,
}

/// Show whether the Xcode Command Line Tools are installed
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap macos command-line-tools status",
        help = "Show whether Xcode Command Line Tools are installed"
    ),
    example(
        "mise bootstrap macos command-line-tools status --missing",
        help = "Exit with status 1 if the tools are not installed"
    )
)]
pub(super) struct BootstrapCommandLineToolsStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if the tools are not installed
    #[usage(long, verbatim_doc_comment)]
    missing: bool,
}

/// Manage macOS LaunchAgents from `[bootstrap.macos.launchd.agents]`
///
/// Writes each agent to ~/Library/LaunchAgents/dev.mise.<name>.plist and loads
/// it into your GUI login session. Run it as the user who owns the agents; an
/// SSH session without a GUI login may not be able to load them. For a user
/// service that also works on Linux and Windows, use `[bootstrap.services]`
/// with `scope = "user"`.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapLaunchd {
    #[usage(subcommand)]
    command: BootstrapLaunchdCommands,
}

/// Manage macOS LaunchAgents (use `mise bootstrap macos launchd-agents`)
///
/// This older spelling keeps working.
#[derive(Debug, usage_rs::Args)]
pub(super) struct BootstrapLaunchdCompat {
    #[usage(subcommand)]
    command: BootstrapLaunchdCompatCommands,
}

// The children of a hidden compatibility command are hidden too, so their
// reference pages are not generated a second time.
#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapLaunchdCompatCommands {
    #[usage(hide = true)]
    Apply(BootstrapLaunchdApply),
    #[usage(hide = true)]
    Status(BootstrapLaunchdStatus),
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapLaunchdCommands {
    Apply(BootstrapLaunchdApply),
    Status(BootstrapLaunchdStatus),
}

/// Install and load LaunchAgents from `[bootstrap.macos.launchd.agents]`
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap macos launchd-agents apply --dry-run",
        help = "Preview LaunchAgent changes"
    ),
    example(
        "mise bootstrap macos launchd-agents apply --yes",
        help = "Install and load LaunchAgents without prompting"
    )
)]
struct BootstrapLaunchdApply {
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

/// Show the state of the configured LaunchAgents
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap macos launchd-agents status",
        help = "Show the state of configured LaunchAgents"
    ),
    example(
        "mise bootstrap macos launchd-agents status --missing",
        help = "Exit with status 1 if any LaunchAgent differs"
    )
)]
struct BootstrapLaunchdStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any LaunchAgent differs from the config (all are still listed)
    #[usage(long, verbatim_doc_comment)]
    missing: bool,
}

/// Manage macOS LaunchDaemons from `[bootstrap.macos.launchd.daemons]`
///
/// Writes each daemon to /Library/LaunchDaemons/dev.mise.<name>.plist, owned
/// by root:wheel with mode 0644, and loads it into the system domain, so it
/// runs at boot without anyone logged in. Writing the plist and running
/// `launchctl` need root, so mise asks for sudo, but only when a daemon has to
/// change. A loaded daemon whose plist matches is left alone.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapLaunchdDaemons {
    #[usage(subcommand)]
    pub(super) command: BootstrapLaunchdDaemonsCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
pub(super) enum BootstrapLaunchdDaemonsCommands {
    Apply(BootstrapLaunchdDaemonsApply),
    Status(BootstrapLaunchdDaemonsStatus),
}

/// Install and load LaunchDaemons from `[bootstrap.macos.launchd.daemons]`
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap macos launchd-daemons apply --dry-run",
        help = "Preview LaunchDaemon changes"
    ),
    example(
        "mise bootstrap macos launchd-daemons apply --yes",
        help = "Install and load LaunchDaemons without prompting"
    )
)]
pub(super) struct BootstrapLaunchdDaemonsApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    pub(super) dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Skip `restart_when` checks: restart services that need it without waiting
    #[usage(long)]
    force_restart: bool,
}

/// Show the state of the configured LaunchDaemons
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap macos launchd-daemons status",
        help = "Show the state of configured LaunchDaemons"
    ),
    example(
        "mise bootstrap macos launchd-daemons status --missing",
        help = "Exit with status 1 if any LaunchDaemon differs"
    )
)]
pub(super) struct BootstrapLaunchdDaemonsStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any LaunchDaemon differs from the config (all are still listed)
    #[usage(long, verbatim_doc_comment)]
    missing: bool,
}

impl BootstrapMacos {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapMacosCommands::CommandLineTools(cmd) => cmd.inherit_dry_run()?,
            BootstrapMacosCommands::Defaults(cmd) => cmd.inherit_dry_run()?,
            BootstrapMacosCommands::LaunchdAgents(cmd) => cmd.inherit_dry_run()?,
            BootstrapMacosCommands::LaunchdDaemons(cmd) => cmd.inherit_dry_run()?,
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapMacosCommands::CommandLineTools(cmd) => cmd.run().await,
            BootstrapMacosCommands::Defaults(cmd) => cmd.run().await,
            BootstrapMacosCommands::LaunchdAgents(cmd) => cmd.run().await,
            BootstrapMacosCommands::LaunchdDaemons(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapCommandLineTools {
    /// `mise bootstrap --dry-run` before this command
    fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapCommandLineToolsCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapCommandLineToolsCommands::Status(_) => {}
        }
        Ok(())
    }

    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapCommandLineToolsCommands::Apply(cmd) => cmd.run().await,
            BootstrapCommandLineToolsCommands::Status(cmd) => cmd.run(),
        }
    }
}

impl BootstrapCommandLineToolsApply {
    async fn run(self) -> Result<()> {
        if !cfg!(target_os = "macos") {
            bail!("the Xcode Command Line Tools can only be installed on macOS");
        }
        let dry_run = self.dry_run;
        OperationScope::wrap(
            "bootstrap macos command-line-tools apply",
            dry_run,
            async move { system::command_line_tools::apply(dry_run) },
        )
        .await
    }
}

impl BootstrapCommandLineToolsStatus {
    fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let installed = system::command_line_tools::is_installed();
        if self.json {
            miseprintln!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "installed": installed,
                    "path": system::command_line_tools::INSTALL_DIR,
                }))?
            );
        } else if installed {
            miseprintln!(
                "Xcode Command Line Tools: installed ({})",
                system::command_line_tools::INSTALL_DIR
            );
        } else {
            miseprintln!("Xcode Command Line Tools: not installed");
        }
        if self.missing && !installed {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapMacosDefaults {
    /// `mise bootstrap --dry-run` before this command
    fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapMacosDefaultsCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapMacosDefaultsCommands::Status(_) => {}
        }
        Ok(())
    }

    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapMacosDefaultsCommands::Apply(cmd) => cmd.run().await,
            BootstrapMacosDefaultsCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapMacosDefaultsCompat {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapMacosDefaultsCompatCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapMacosDefaultsCompatCommands::Status(_) => {}
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapMacosDefaultsCompatCommands::Apply(cmd) => cmd.run().await,
            BootstrapMacosDefaultsCompatCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapLaunchd {
    /// `mise bootstrap --dry-run` before this command
    fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapLaunchdCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapLaunchdCommands::Status(_) => {}
        }
        Ok(())
    }

    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapLaunchdCommands::Apply(cmd) => cmd.run().await,
            BootstrapLaunchdCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapLaunchdCompat {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapLaunchdCompatCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapLaunchdCompatCommands::Status(_) => {}
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapLaunchdCompatCommands::Apply(cmd) => cmd.run().await,
            BootstrapLaunchdCompatCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapLaunchdApply {
    async fn run(self) -> Result<()> {
        system::restart_gate::set_force(self.force_restart);
        OperationScope::wrap(
            "bootstrap macos launchd-agents apply",
            self.dry_run,
            self.run_inner(),
        )
        .await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        install::apply_launchd(system::launchd_from_config(&config), self.dry_run, self.yes).await
    }
}

impl BootstrapLaunchdStatus {
    async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        let agents = system::launchd_from_config(&config);
        let mut any_missing = false;
        let mut rows: Vec<Vec<String>> = vec![];
        let mut json_out = serde_json::Map::new();
        if !agents.is_empty() {
            if !system::launchd::is_available() {
                let reason = system::launchd::unavailable_reason();
                if self.json {
                    json_out.insert(
                        "launchd".to_string(),
                        json!({ "available": false, "reason": reason }),
                    );
                } else {
                    for req in &agents {
                        rows.push(vec![
                            req.name.clone(),
                            req.label.clone(),
                            "".to_string(),
                            format!("skipped ({reason})"),
                        ]);
                    }
                }
            } else {
                let statuses = system::launchd::status(&agents).await?;
                let mut json_entries = vec![];
                for s in statuses {
                    let state = match &s.state {
                        LaunchdState::Loaded => "loaded",
                        LaunchdState::Unloaded => {
                            any_missing = true;
                            "unloaded"
                        }
                        LaunchdState::Differs => {
                            any_missing = true;
                            "differs"
                        }
                        LaunchdState::Missing => {
                            any_missing = true;
                            "missing"
                        }
                    };
                    if self.json {
                        json_entries.push(json!({
                            "name": s.request.name,
                            "label": s.request.label,
                            "path": s.path,
                            "loaded": s.loaded,
                            "state": state,
                        }));
                    } else {
                        rows.push(vec![
                            s.request.name.clone(),
                            s.request.label.clone(),
                            s.path.display().to_string(),
                            state.to_string(),
                        ]);
                    }
                }
                if self.json {
                    json_out.insert(
                        "launchd".to_string(),
                        json!({ "available": true, "agents": json_entries }),
                    );
                }
            }
        }
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&json_out)?);
        } else if rows.is_empty() {
            info!("nothing configured in [bootstrap.macos.launchd.agents]");
        } else {
            let mut table = MiseTable::new(false, &["Name", "Label", "Path", "State"]);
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

impl BootstrapLaunchdDaemons {
    /// `mise bootstrap --dry-run` before this command
    fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapLaunchdDaemonsCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapLaunchdDaemonsCommands::Status(_) => {}
        }
        Ok(())
    }

    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapLaunchdDaemonsCommands::Apply(cmd) => cmd.run().await,
            BootstrapLaunchdDaemonsCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapLaunchdDaemonsApply {
    async fn run(self) -> Result<()> {
        system::restart_gate::set_force(self.force_restart);
        OperationScope::wrap(
            "bootstrap macos launchd-daemons apply",
            self.dry_run,
            self.run_inner(),
        )
        .await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let daemons = system::launchd_daemons_from_config(&config);
        // This command does not create accounts, so a daemon's user must exist.
        let accounts = system::accounts::prepare_requests_from_config(&config)?;
        install::apply_launchd_daemons_with_report(
            daemons,
            Some(&accounts),
            false,
            self.dry_run,
            self.yes,
        )
        .await
        .map(|_| ())
    }
}

impl BootstrapLaunchdDaemonsStatus {
    async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        let daemons = system::launchd_daemons_from_config(&config);
        let mut any_missing = false;
        let mut rows: Vec<Vec<String>> = vec![];
        let mut json_out = serde_json::Map::new();
        if !daemons.is_empty() {
            if !system::launchd::is_available() {
                let reason = system::launchd::unavailable_reason();
                if self.json {
                    json_out.insert(
                        "launchd_daemons".to_string(),
                        json!({ "available": false, "reason": reason }),
                    );
                } else {
                    for req in &daemons {
                        rows.push(vec![
                            req.name().to_string(),
                            req.label().to_string(),
                            "".to_string(),
                            format!("skipped ({reason})"),
                        ]);
                    }
                }
            } else {
                let mut json_entries = vec![];
                for s in system::launchd_daemons::status(&daemons).await? {
                    any_missing |= s.state.is_pending();
                    if self.json {
                        json_entries.push(launchd_daemon_json(&s));
                    } else {
                        rows.push(vec![
                            s.request.name().to_string(),
                            s.request.label().to_string(),
                            s.path.display().to_string(),
                            s.state.to_string(),
                        ]);
                    }
                }
                if self.json {
                    json_out.insert(
                        "launchd_daemons".to_string(),
                        json!({ "available": true, "daemons": json_entries }),
                    );
                }
            }
        }
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&json_out)?);
        } else if rows.is_empty() {
            info!("nothing configured in [bootstrap.macos.launchd.daemons]");
        } else {
            let mut table = MiseTable::new(false, &["Name", "Label", "Path", "State"]);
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

pub(super) fn launchd_daemon_json(
    status: &system::launchd_daemons::LaunchdDaemonStatus,
) -> serde_json::Value {
    let waiting_for = match &status.state {
        system::launchd_daemons::LaunchdDaemonState::Waiting(path) => Some(path),
        _ => None,
    };
    json!({
        "name": status.request.name(),
        "label": status.request.label(),
        "path": status.path,
        "loaded": status.loaded,
        "state": status.state.as_str(),
        "waiting_for": waiting_for,
    })
}

impl BootstrapMacosDefaultsApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap(
            "bootstrap macos defaults apply",
            self.dry_run,
            self.run_inner(),
        )
        .await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let write_error = install::apply_defaults(
            system::defaults_from_config(&config),
            self.dry_run,
            self.yes,
        )
        .await?;
        install::apply_login_items(
            system::login_items_from_config(&config),
            self.dry_run,
            self.yes,
        )
        .await?;
        install::apply_spotlight(&config, self.dry_run, self.yes)?;
        let host = install::apply_macos_host(&config, self.dry_run, self.yes)?;
        match install::join_errors(write_error, host.check_error) {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

/// The `[bootstrap.settings.macos.spotlight]` row of a status table.
pub(super) struct SpotlightRow {
    pub(super) desired: String,
    pub(super) current: String,
    pub(super) state: String,
    pub(super) missing: bool,
}

/// The state of `[bootstrap.settings.macos.spotlight]`: a table row when it
/// is declared, and the `macos_spotlight` JSON object.
pub(super) fn spotlight_status(
    config: &Arc<Config>,
) -> Result<(Option<SpotlightRow>, serde_json::Value)> {
    use crate::system::spotlight;
    if !spotlight::is_declared(config) {
        return Ok((None, json!({})));
    }
    if !spotlight::is_available() {
        // skipped here, so roots that disagree are not an error; show the
        // value only when they agree
        let indexing = spotlight::indexing_from_config(config).ok().flatten();
        let reason = spotlight::unavailable_reason();
        let row = SpotlightRow {
            desired: indexing
                .map(spotlight::on_off)
                .unwrap_or_default()
                .to_string(),
            current: String::new(),
            state: format!("skipped ({reason})"),
            missing: false,
        };
        let json = json!({
            "available": false,
            "reason": reason,
            "indexing": indexing,
            "state": "skipped",
        });
        return Ok((Some(row), json));
    }
    let Some(indexing) = spotlight::indexing_from_config(config)? else {
        return Ok((None, json!({})));
    };
    let status = spotlight::status(indexing)?;
    let row = SpotlightRow {
        desired: status.desired(),
        current: status.current(),
        state: status.state_str().to_string(),
        missing: !status.is_set(),
    };
    let json = json!({
        "available": true,
        "indexing": indexing,
        "current": status.current(),
        "state": status.state_str(),
        "volumes": status.volumes.iter().map(|volume| json!({
            "volume": volume.volume,
            "indexing": volume.indexing.describe(),
        })).collect::<Vec<_>>(),
    });
    Ok((Some(row), json))
}

pub(super) fn unavailable_defaults_json(
    defaults: &[system::defaults::DefaultsRequest],
    reason: &str,
) -> serde_json::Value {
    json!({
        "available": false,
        "reason": reason,
        "entries": defaults.iter().map(|req| {
            json!({
                "domain": req.domain,
                "host": req.host,
                "scope": req.scope,
                "path": req.path,
                "key": req.key,
                "value": req.value.to_json(),
                "state": "skipped",
            })
        }).collect::<Vec<_>>(),
    })
}

/// One row of `[bootstrap.settings.macos.power]` or `.expect` status.
pub(super) struct MacosHostRow {
    /// "power" or "expect"
    pub(super) section: &'static str,
    pub(super) key: String,
    pub(super) desired: String,
    pub(super) current: String,
    pub(super) state: String,
    pub(super) missing: bool,
}

/// The state of `[bootstrap.settings.macos.power]` and
/// `[bootstrap.settings.macos.expect]`: table rows, and the `macos_power` and
/// `macos_expect` JSON objects.
pub(super) fn macos_host_status(
    config: &Arc<Config>,
) -> Result<(Vec<MacosHostRow>, serde_json::Value, serde_json::Value)> {
    use crate::system::{expect, power};
    let mut rows = vec![];
    let settings = power::requests_from_config(config)?;
    let power_json = if settings.is_empty() {
        json!({ "entries": [] })
    } else if !power::is_available() {
        let reason = power::unavailable_reason();
        for setting in &settings {
            rows.push(MacosHostRow {
                section: "power",
                key: setting.name.clone(),
                desired: setting.value.to_string(),
                current: String::new(),
                state: format!("skipped ({reason})"),
                missing: false,
            });
        }
        json!({
            "available": false,
            "reason": reason,
            "entries": settings.iter().map(|setting| json!({
                "name": setting.name,
                "value": setting.value,
                "state": "skipped",
            })).collect::<Vec<_>>(),
        })
    } else {
        match power::status(&settings) {
            Ok(statuses) => {
                let mut entries = vec![];
                for status in statuses {
                    let current = status.current();
                    rows.push(MacosHostRow {
                        section: "power",
                        key: status.setting.name.clone(),
                        desired: status.setting.value.to_string(),
                        current: current.clone(),
                        state: status.state_str().to_string(),
                        missing: status.needs_apply(),
                    });
                    entries.push(json!({
                        "name": status.setting.name,
                        "value": status.setting.value,
                        "current": current,
                        "state": status.state_str(),
                    }));
                }
                json!({ "available": true, "entries": entries })
            }
            // a failed `pmset` read leaves each setting unknown; the host
            // checks below still report
            Err(err) => {
                let current = format!("unknown ({err})");
                for setting in &settings {
                    rows.push(MacosHostRow {
                        section: "power",
                        key: setting.name.clone(),
                        desired: setting.value.to_string(),
                        current: current.clone(),
                        state: "unknown".to_string(),
                        missing: true,
                    });
                }
                json!({
                    "available": true,
                    "error": err.to_string(),
                    "entries": settings.iter().map(|setting| json!({
                        "name": setting.name,
                        "value": setting.value,
                        "current": current,
                        "state": "unknown",
                    })).collect::<Vec<_>>(),
                })
            }
        }
    };
    let checks = expect::from_config(config)?;
    let expect_json = if checks.is_empty() {
        json!({ "entries": [] })
    } else if !expect::is_available() {
        let reason = expect::unavailable_reason();
        for name in expect::names(&checks) {
            rows.push(MacosHostRow {
                section: "expect",
                key: name.to_string(),
                desired: String::new(),
                current: String::new(),
                state: format!("skipped ({reason})"),
                missing: false,
            });
        }
        json!({
            "available": false,
            "reason": reason,
            "entries": expect::names(&checks).iter().map(|name| json!({
                "name": name,
                "state": "skipped",
            })).collect::<Vec<_>>(),
        })
    } else {
        let mut entries = vec![];
        for status in expect::status(&checks)? {
            rows.push(MacosHostRow {
                section: "expect",
                key: status.name.to_string(),
                desired: status.expected.clone(),
                current: status.current.clone(),
                state: status.state_str().to_string(),
                missing: !status.ok,
            });
            let mut entry = json!({
                "name": status.name,
                "expected": status.expected,
                "current": status.current,
                "state": status.state_str(),
            });
            if !status.ok {
                entry["fix"] = json!(status.fix);
            }
            entries.push(entry);
        }
        json!({ "available": true, "entries": entries })
    };
    Ok((rows, power_json, expect_json))
}

impl BootstrapMacosDefaultsStatus {
    async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        let defaults = system::defaults_from_config(&config);
        let mut any_missing = false;
        let mut rows: Vec<Vec<String>> = vec![];
        let mut json_out = serde_json::Map::new();
        if !defaults.is_empty() {
            if !system::defaults::is_available() {
                let reason = system::defaults::unavailable_reason();
                if self.json {
                    json_out.insert(
                        "macos_defaults".to_string(),
                        unavailable_defaults_json(&defaults, &reason),
                    );
                } else {
                    for req in &defaults {
                        rows.push(vec![
                            req.display_domain(),
                            req.display_key(),
                            req.value.to_string(),
                            "".to_string(),
                            format!("skipped ({reason})"),
                        ]);
                    }
                }
            } else {
                let statuses = system::defaults::status(&defaults).await?;
                let mut json_entries = vec![];
                for s in statuses {
                    let (current, state) = match &s.state {
                        DefaultsState::Set => (s.request.value.to_string(), "set"),
                        DefaultsState::Differs { current } => {
                            any_missing = true;
                            (current.clone(), "differs")
                        }
                        DefaultsState::Unset => {
                            any_missing = true;
                            ("".to_string(), "unset")
                        }
                    };
                    if self.json {
                        json_entries.push(json!({
                                    "domain": s.request.domain,
                                    "host": s.request.host,
                        "scope": s.request.scope,
                                    "path": s.request.path,
                                    "key": s.request.key,
                                    "value": s.request.value.to_json(),
                                    "current": current,
                                    "state": state,
                                }));
                    } else {
                        rows.push(vec![
                            s.request.display_domain(),
                            s.request.display_key(),
                            s.request.value.to_string(),
                            current,
                            state.to_string(),
                        ]);
                    }
                }
                if self.json {
                    json_out.insert(
                        "macos_defaults".to_string(),
                        json!({ "available": true, "entries": json_entries }),
                    );
                }
            }
        }
        let (host_rows, power_json, expect_json) = macos_host_status(&config)?;
        for row in host_rows {
            any_missing |= row.missing;
            rows.push(vec![
                row.section.to_string(),
                row.key,
                row.desired,
                row.current,
                row.state,
            ]);
        }
        let (spotlight_row, spotlight_json) = spotlight_status(&config)?;
        if let Some(row) = spotlight_row {
            any_missing |= row.missing;
            rows.push(vec![
                "spotlight".to_string(),
                "indexing".to_string(),
                row.desired,
                row.current,
                row.state,
            ]);
            json_out.insert("macos_spotlight".to_string(), spotlight_json);
        }
        if self.json {
            json_out.insert("macos_power".to_string(), power_json);
            json_out.insert("macos_expect".to_string(), expect_json);
            miseprintln!("{}", serde_json::to_string_pretty(&json_out)?);
        } else if rows.is_empty() {
            info!(
                "no macOS defaults configured in [bootstrap.settings.macos]; `mise bootstrap status` shows login items"
            );
        } else {
            let mut table = MiseTable::new(false, &["Domain", "Key", "Value", "Current", "State"]);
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

#[cfg(test)]
mod tests {
    #[test]
    fn unavailable_defaults_json_retains_configured_entries() {
        use crate::system::defaults::{DefaultsRequest, DefaultsScope, DefaultsValue, HostScope};
        let request = DefaultsRequest {
            dock_apps: false,
            domain: "com.mise.test".into(),
            key: "Settings".into(),
            host: HostScope::Current,
            scope: DefaultsScope::User,
            path: Some(vec!["nested".into(), "enabled".into()]),
            value: DefaultsValue::Bool(false),
        };
        let output = super::unavailable_defaults_json(&[request], "macOS only");
        assert_eq!(
            output,
            serde_json::json!({
                "available": false,
                "reason": "macOS only",
                "entries": [{
                    "domain": "com.mise.test",
                    "key": "Settings",
                    "host": "current",
                    "scope": "user",
                    "path": ["nested", "enabled"],
                    "value": false,
                    "state": "skipped",
                }],
            })
        );
    }
}
