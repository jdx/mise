//! `mise bootstrap linux`: systemd user units, and the legacy
//! `mise bootstrap systemd` spelling.

use jdx_err::Result;
use serde_json::json;

use crate::cli::system::install;
use crate::config::Config;
use crate::system;
use crate::system::history::OperationScope;
use crate::ui::table::MiseTable;

/// Manage systemd user units from `[bootstrap.linux.systemd.units]`
///
/// The host firewall in `[bootstrap.linux.firewall]` is managed by
/// `mise bootstrap firewall`.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapLinux {
    #[usage(subcommand)]
    command: BootstrapLinuxCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapLinuxCommands {
    #[usage(name = "systemd-units", alias = "systemd")]
    SystemdUnits(BootstrapSystemd),
}

/// Manage systemd user units from `[bootstrap.linux.systemd.units]`
///
/// Writes unit files to ~/.config/systemd/user, then enables and starts them
/// as configured. An entry with `state = "absent"` is stopped, disabled, and
/// deleted instead. Units run with your permissions and need a reachable
/// systemd user manager. For system units, or a user service that also works
/// on macOS and Windows, use `[bootstrap.services]`.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapSystemd {
    #[usage(subcommand)]
    command: BootstrapSystemdCommands,
}

/// Manage systemd user units (use `mise bootstrap linux systemd-units`)
///
/// This older spelling keeps working.
#[derive(Debug, usage_rs::Args)]
pub(super) struct BootstrapSystemdCompat {
    #[usage(subcommand)]
    command: BootstrapSystemdCompatCommands,
}

// The children of a hidden compatibility command are hidden too, so their
// reference pages are not generated a second time.
#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapSystemdCompatCommands {
    #[usage(hide = true)]
    Apply(BootstrapSystemdApply),
    #[usage(hide = true)]
    Status(BootstrapSystemdStatus),
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapSystemdCommands {
    Apply(BootstrapSystemdApply),
    Status(BootstrapSystemdStatus),
}

/// Install and start the configured systemd user units
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap linux systemd-units apply --dry-run",
        help = "Preview systemd user unit changes"
    ),
    example(
        "mise bootstrap linux systemd-units apply --yes",
        help = "Install and start units without prompting"
    )
)]
struct BootstrapSystemdApply {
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

/// Show the state of the configured systemd user units
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap linux systemd-units status",
        help = "Show the state of configured systemd user units"
    ),
    example(
        "mise bootstrap linux systemd-units status --missing",
        help = "Exit with status 1 if any unit differs from the config"
    )
)]
struct BootstrapSystemdStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any unit differs from the config (all are still listed)
    #[usage(long, verbatim_doc_comment)]
    missing: bool,
}

impl BootstrapLinux {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapLinuxCommands::SystemdUnits(cmd) => cmd.inherit_dry_run()?,
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapLinuxCommands::SystemdUnits(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapSystemd {
    /// `mise bootstrap --dry-run` before this command
    fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapSystemdCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapSystemdCommands::Status(_) => {}
        }
        Ok(())
    }

    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapSystemdCommands::Apply(cmd) => cmd.run().await,
            BootstrapSystemdCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapSystemdCompat {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapSystemdCompatCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapSystemdCompatCommands::Status(_) => {}
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapSystemdCompatCommands::Apply(cmd) => cmd.run().await,
            BootstrapSystemdCompatCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapSystemdApply {
    async fn run(self) -> Result<()> {
        system::restart_gate::set_force(self.force_restart);
        OperationScope::wrap(
            "bootstrap linux systemd-units apply",
            self.dry_run,
            self.run_inner(),
        )
        .await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        install::apply_systemd(
            system::systemd_from_config(&config)?,
            self.dry_run,
            self.yes,
        )
        .await
    }
}

impl BootstrapSystemdStatus {
    async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        let units = system::systemd_from_config(&config)?;
        let mut any_missing = false;
        let mut rows: Vec<Vec<String>> = vec![];
        let mut json_out = serde_json::Map::new();
        if !units.is_empty() {
            if !system::systemd::is_available() {
                let reason = system::systemd::unavailable_reason();
                if self.json {
                    json_out.insert(
                        "systemd".to_string(),
                        json!({ "available": false, "reason": reason }),
                    );
                } else {
                    for req in &system::systemd::resolve_absent(&units) {
                        rows.push(vec![
                            req.name.clone(),
                            req.unit.clone(),
                            "".to_string(),
                            format!("skipped ({reason})"),
                        ]);
                    }
                }
            } else {
                let statuses = system::systemd::status(&units).await?;
                let mut json_entries = vec![];
                for s in statuses {
                    let desired = s.is_desired();
                    let state = s.label();
                    if !desired {
                        any_missing = true;
                    }
                    if self.json {
                        json_entries.push(json!({
                            "name": s.request.name,
                            "unit": s.request.unit,
                            "path": s.path,
                            "active": s.active,
                            "enabled": s.enabled,
                            "desired": desired,
                            "state": state,
                        }));
                    } else {
                        rows.push(vec![
                            s.request.name.clone(),
                            s.request.unit.clone(),
                            s.path.display().to_string(),
                            state.to_string(),
                        ]);
                    }
                }
                if self.json {
                    json_out.insert(
                        "systemd".to_string(),
                        json!({ "available": true, "units": json_entries }),
                    );
                }
            }
        }
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&json_out)?);
        } else if rows.is_empty() {
            info!("nothing configured in [bootstrap.linux.systemd.units]");
        } else {
            let mut table = MiseTable::new(false, &["Name", "Unit", "Path", "State"]);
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
