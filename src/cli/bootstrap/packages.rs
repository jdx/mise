//! `mise bootstrap packages` (the `mise system` package commands) and
//! `mise bootstrap plugins` (package manager plugins).

use std::sync::Arc;

use eyre::Result;

use crate::cli::plugins::install::install_plugin;
use crate::cli::system::{export, import, install, prune, status, upgrade, r#use};
use crate::config::Config;
use crate::system;
use crate::system::history::OperationScope;
use crate::ui::table::MiseTable;

/// Manage packages from `[bootstrap.packages]`
///
/// Declare packages as `"manager:package" = "version"`. `apply` installs what
/// is missing and removes what is declared absent, `use` adds an entry and
/// installs it, and `upgrade` updates configured packages that are installed.
/// `prune` uninstalls Homebrew formulae, casks, or package plugin packages that
/// no config declares. `import` records installed Homebrew formulae, and
/// `status` shows what differs from the config. See
/// https://mise.jdx.dev/bootstrap/packages/ for each package manager.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapPackages {
    #[usage(subcommand)]
    pub(super) command: BootstrapPackagesCommands,
}

/// Manage package manager plugins declared in `[bootstrap.plugins]`
///
/// A package plugin adds a package manager, such as one for VS Code extensions,
/// that `[bootstrap.packages]` entries can use. `mise bootstrap` installs
/// plugins before packages; when you run the narrower commands, run
/// `plugins apply` before `packages apply`. Installing a plugin does not
/// install its packages.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapPlugins {
    #[usage(subcommand)]
    command: BootstrapPluginsCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapPluginsCommands {
    Apply(BootstrapPluginsApply),
    Status(BootstrapPluginsStatus),
}

/// Install package manager plugins declared in `[bootstrap.plugins]`
///
/// It does not ask for confirmation.
#[derive(Debug, usage_rs::Args)]
struct BootstrapPluginsApply {
    /// Show which plugins would be installed without installing them
    #[usage(long, short = 'n')]
    dry_run: bool,
}

/// Show whether declared package manager plugins are installed
#[derive(Debug, usage_rs::Args)]
struct BootstrapPluginsStatus {
    /// Exit with status 1 if a declared plugin is not installed
    #[usage(long)]
    missing: bool,
}

#[derive(Debug, usage_rs::Subcommands)]
pub(super) enum BootstrapPackagesCommands {
    #[usage(alias = "install")]
    Apply(install::SystemInstall),
    #[cfg(unix)]
    Brew(crate::cli::system::brew::SystemBrew),
    Export(export::SystemExport),
    Import(import::SystemImport),
    Prune(prune::SystemPrune),
    Status(status::SystemStatus),
    Upgrade(upgrade::SystemUpgrade),
    Use(r#use::SystemUse),
    Where(crate::cli::system::r#where::SystemWhere),
}

impl BootstrapPackages {
    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapPackagesCommands::Apply(cmd) => cmd.run().await,
            #[cfg(unix)]
            BootstrapPackagesCommands::Brew(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Export(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Import(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Prune(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Status(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Upgrade(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Use(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Where(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapPlugins {
    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapPluginsCommands::Apply(cmd) => cmd.run().await,
            BootstrapPluginsCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapPluginsApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap plugins apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        apply_bootstrap_plugins(&config, self.dry_run).await
    }
}

impl BootstrapPluginsStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let installed = crate::toolset::install_state::list_plugins();
        let mut any_missing = false;
        let mut table = MiseTable::new(false, &["Plugin", "URL", "State"]);
        for (name, url) in system::plugins_from_config(&config) {
            let present = matches!(
                installed.get(&name),
                Some(
                    crate::plugins::PluginType::Package
                        | crate::plugins::PluginType::BootstrapSettings
                )
            );
            any_missing |= !present;
            table.add_row(vec![
                name,
                url,
                if present { "installed" } else { "missing" }.into(),
            ]);
        }
        table.print()?;
        if self.missing && any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

pub(super) async fn apply_bootstrap_plugins(config: &Arc<Config>, dry_run: bool) -> Result<()> {
    let plugins = system::plugins_from_config(config);
    if plugins.is_empty() {
        debug!("bootstrap: no [bootstrap.plugins] configured, skipping");
        return Ok(());
    }
    info!("bootstrap: package plugins");
    for (name, url) in plugins {
        install_plugin(
            config,
            &format!("package:{name}"),
            Some(url),
            false,
            dry_run,
        )
        .await?;
    }
    Ok(())
}
