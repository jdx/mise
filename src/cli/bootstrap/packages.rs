//! `mise bootstrap packages` (the `mise system` package commands) and
//! `mise bootstrap plugins` (package manager plugins).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use eyre::{Result, WrapErr, bail};
use heck::ToKebabCase;

use crate::cli::plugins::install::install_plugin;
use crate::cli::system::{export, import, install, prune, status, upgrade, r#use};
use crate::config::{Config, Settings, SettingsExt};
use crate::dirs;
use crate::lockfile;
use crate::plugins::bootstrap_lock::PluginPin;
use crate::plugins::{
    PluginDrift, PluginTable, PluginType, SetAsidePlugin, check_manifest, lock_plugin,
    plugin_drift, with_plugin_lock,
};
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
/// An installed git plugin whose URL, subdirectory, or ref no longer matches
/// its entry is reinstalled from it. It does not ask for confirmation.
#[derive(Debug, usage_rs::Args)]
struct BootstrapPluginsApply {
    /// Show which plugins would be installed or reinstalled without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,
}

/// Show whether declared package manager plugins are installed and whether their git checkouts match the config
#[derive(Debug, usage_rs::Args)]
struct BootstrapPluginsStatus {
    /// Exit with status 1 if a declared plugin is not installed or its git checkout differs from the config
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
        let drift = bootstrap_plugin_drift(&config);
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
            let state = match (present, drift.contains_key(&name)) {
                (false, _) => "missing",
                (true, true) => "differs",
                (true, false) => "installed",
            };
            any_missing |= state != "installed";
            table.add_row(vec![name, url, state.into()]);
        }
        table.print()?;
        for drift in drift.values() {
            warn!("{drift}");
        }
        if self.missing && any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

pub(super) async fn apply_bootstrap_plugins(config: &Arc<Config>, dry_run: bool) -> Result<()> {
    let plugins = system::plugin_declarations_from_config(config);
    if plugins.is_empty() {
        debug!("bootstrap: no [bootstrap.plugins] configured, skipping");
        return Ok(());
    }
    info!("bootstrap: package plugins");
    let drift = bootstrap_plugin_drift(config);
    for (name, (url, path)) in plugins {
        if dry_run {
            // Read for every plugin: a real apply fails on a lockfile it
            // can't read, so a dry run does too.
            let pin = PluginPin::new(config, &name, &url, &path)?;
            let installed = dirs::PLUGINS.join(name.to_kebab_case()).exists();
            match drift.get(&name) {
                Some(drift) => info!("would reinstall plugin {name}, which {}", drift.reason),
                None if installed => debug!("bootstrap: plugin {name} is already installed"),
                None => {
                    let source = match pin {
                        Some(pin) => pin.install_source()?,
                        None => url,
                    };
                    let full = format!("package:{name}");
                    install_plugin(config, &full, Some(source), false, true).await?;
                }
            }
            continue;
        }
        if let Some(pin) = converge_bootstrap_plugin(config, &name, &url, &path).await?
            && pin.record(config).await?
        {
            // Another process locked a different commit first.
            converge_bootstrap_plugin(config, &name, &url, &path).await?;
        }
    }
    Ok(())
}

/// Installs a `[bootstrap.plugins]` entry, or replaces an installed plugin that
/// differs from it, keeping the old one unless the new source installs as the
/// same kind of plugin. Returns the entry's pin as read for this.
async fn converge_bootstrap_plugin(
    config: &Arc<Config>,
    name: &str,
    url: &str,
    config_path: &Path,
) -> Result<Option<PluginPin>> {
    // The lock the installer takes, held from the drift check until the old
    // plugin is discarded or restored.
    let plugin_path = dirs::PLUGINS.join(crate::backend::tool_directory_name(name));
    let _lock = lock_plugin(&plugin_path).await?;
    // Another process may have locked a commit, or replaced or removed the
    // plugin, while this one waited.
    lockfile::invalidate_caches();
    let pin = PluginPin::new(config, name, url, config_path)?;
    // A locked entry installs its commit, not wherever its tag is now.
    let source = match &pin {
        Some(pin) => pin.install_source()?,
        None => url.to_string(),
    };
    // `force` reinstalls over whatever is there.
    let full = format!("package:{name}");
    let install = || {
        with_plugin_lock(
            plugin_path.clone(),
            install_plugin(config, &full, Some(source.clone()), true, false),
        )
    };
    let Some(drift) = bootstrap_plugin_drift(config).remove(name) else {
        if !plugin_path.exists() {
            install().await?;
        }
        return Ok(pin);
    };
    info!("reinstalling plugin {name}, which {}", drift.reason);
    // The package and settings loaders each take only their own type, so a
    // replacement of another type would leave the old one's entries unserved.
    let kind = match PluginType::from_plugin_path(&plugin_path) {
        Some(PluginType::Package) => Some((PluginType::Package, "package manager")),
        Some(PluginType::BootstrapSettings) => {
            Some((PluginType::BootstrapSettings, "bootstrap settings"))
        }
        _ => None,
    };
    // The installer refuses in safe mode; don't move the plugin just for that.
    Settings::ensure_not_safe("installing plugins")?;
    let old = SetAsidePlugin::new(name)?;
    let installed = install().await.and_then(|()| {
        if let Some((kind, label)) = kind {
            if PluginType::from_plugin_path(&plugin_path) != Some(kind) {
                bail!("the new source of plugin {name} is not a {label} plugin");
            }
            check_manifest(&plugin_path)
                .wrap_err_with(|| format!("the new source of plugin {name} can't be loaded"))?;
        }
        Ok(())
    });
    match installed {
        Ok(()) => {
            old.discard();
            Ok(pin)
        }
        Err(err) => Err(match old.restore() {
            Ok(()) => err,
            Err(restore_err) => err.wrap_err(restore_err.to_string()),
        }),
    }
}

/// Declared plugins whose installed checkout differs from the config, by name.
fn bootstrap_plugin_drift(config: &Config) -> BTreeMap<String, PluginDrift> {
    plugin_drift(config)
        .into_iter()
        .filter(|drift| drift.table == PluginTable::BootstrapPlugins)
        .map(|drift| (drift.name.clone(), drift))
        .collect()
}
