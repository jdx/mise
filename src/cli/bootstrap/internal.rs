//! Hidden subcommands: the `__` commands a bootstrap starts as a privileged
//! child process to apply or inspect a plan it passes on stdin, and
//! `__service-exec`, which a Windows user service's task starts.

use jdx_err::Result;

use crate::system;

#[derive(Debug, usage_rs::Args)]
pub(super) struct BootstrapApplySystemPlan {}

#[derive(Debug, usage_rs::Args)]
pub(super) struct BootstrapApplyAccountPlan {}

#[derive(Debug, usage_rs::Args)]
pub(super) struct BootstrapApplyServicePlan {}

#[derive(Debug, usage_rs::Args)]
pub(super) struct BootstrapApplyFirewallPlan {}

#[derive(Debug, usage_rs::Args)]
pub(super) struct BootstrapInspectFirewallPlan {}

#[derive(Debug, usage_rs::Args)]
pub(super) struct BootstrapAccountToolsPlan {}

#[derive(Debug, usage_rs::Args)]
pub(super) struct BootstrapInstallCommandLineTools {}

#[derive(Debug, usage_rs::Args)]
pub(super) struct BootstrapInspectSystemFiles {}

#[derive(Debug, usage_rs::Args)]
pub(super) struct BootstrapReadAuthorizedKeys {}

#[derive(Debug, usage_rs::Args)]
pub(super) struct BootstrapSshHardwareKey {}

/// Run a user service that carries an environment (Windows, internal)
///
/// Task Scheduler's task XML has no environment block, so a service that
/// sets `environment` registers this as its action instead of naming its
/// program directly. It applies the stored environment, starts the service,
/// and stays for its lifetime as the process Task Scheduler tracks.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapServiceExec {
    /// The user service to run
    name: String,

    /// The stored launch to run it from
    #[usage(long, value_name = "PATH")]
    launch: String,

    /// The digest of the launch the task was registered with
    #[usage(long, value_name = "HASH")]
    digest: String,
}

impl BootstrapApplySystemPlan {
    pub(super) fn run(self) -> Result<()> {
        system::managed_files::apply_privileged_plan_from_stdin()
    }
}

impl BootstrapApplyAccountPlan {
    pub(super) fn run(self) -> Result<()> {
        system::accounts::apply_privileged_plan_from_stdin()
    }
}

impl BootstrapApplyServicePlan {
    pub(super) fn run(self) -> Result<()> {
        system::services::apply_privileged_plan_from_stdin()
    }
}

impl BootstrapApplyFirewallPlan {
    pub(super) fn run(self) -> Result<()> {
        system::firewall::apply_privileged_plan_from_stdin()
    }
}

impl BootstrapAccountToolsPlan {
    pub(super) fn run(self) -> Result<()> {
        system::account_tools::run_privileged_plan_from_stdin()
    }
}

impl BootstrapInspectFirewallPlan {
    pub(super) fn run(self) -> Result<()> {
        system::firewall::inspect_privileged_plan_from_stdin()
    }
}

impl BootstrapInstallCommandLineTools {
    pub(super) fn run(self) -> Result<()> {
        system::command_line_tools::install_privileged()
    }
}

impl BootstrapInspectSystemFiles {
    pub(super) fn run(self) -> Result<()> {
        system::managed_files::inspect_privileged_files_from_stdin()
    }
}

impl BootstrapReadAuthorizedKeys {
    pub(super) fn run(self) -> Result<()> {
        system::ssh::read_privileged_authorized_keys_from_stdin()
    }
}

impl BootstrapSshHardwareKey {
    pub(super) fn run(self) -> Result<()> {
        system::ssh::hardware_keys::run_privileged_plan_from_stdin()
    }
}

impl BootstrapServiceExec {
    pub(super) async fn run(self) -> Result<()> {
        // The service outlives every other thing this process has to do, so
        // it is waited for off the runtime's workers rather than on one.
        let code = tokio::task::spawn_blocking(move || {
            system::service_exec::run(&self.name, std::path::Path::new(&self.launch), &self.digest)
        })
        .await??;
        match code {
            0 => Ok(()),
            code => Err(crate::exit::request(code)),
        }
    }
}
