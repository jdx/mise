//! `mise bootstrap packages` (the `mise system` package commands) and
//! `mise bootstrap plugins` (package manager plugins).

use std::collections::BTreeMap;
use std::sync::Arc;

use heck::ToKebabCase;
use jdx_err::{Result, WrapErr, bail};

use crate::cli::plugins::install::install_plugin;
use crate::cli::system::{export, import, install, outdated, prune, status, upgrade, r#use};
use crate::config::config_file::{self, ConfigFile, mise_toml::MiseToml};
use crate::config::{Config, Settings, SettingsExt, is_global_config};
use crate::dirs;
use crate::file::display_path;
use crate::lockfile;
use crate::plugins::bootstrap_lock::PluginPin;
use crate::plugins::versioned::{self, Release};
use crate::plugins::{
    PluginDrift, PluginTable, PluginType, SetAsidePlugin, check_manifest, lock_plugin,
    plugin_drift, with_plugin_lock,
};
use crate::system::history::OperationScope;
use crate::system::{self, DeclaredPlugin, PluginVersion};
use crate::toolset::{ConfigScope, ToolSource};
use crate::ui::table::MiseTable;
use mise_config::experimental::PLUGIN_VERSIONS;

/// Manage packages from `[bootstrap.packages]`
///
/// Declare packages as `"manager:package" = "version"`. `apply` installs what
/// is missing and removes what is declared absent, `use` adds an entry and
/// installs it, and `upgrade` updates configured packages that are installed.
/// `prune` uninstalls Homebrew formulae, casks, or package plugin packages that
/// no config declares. `import` records installed Homebrew formulae, `status`
/// shows what differs from the config, and `outdated` lists available updates. See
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
#[usage(
    example(
        "mise bootstrap plugins apply --dry-run",
        help = "Show which package manager plugins would be installed"
    ),
    example(
        "mise bootstrap plugins apply",
        help = "Install or reconcile declared package manager plugins"
    )
)]
struct BootstrapPluginsApply {
    /// Show which plugins would be installed or reinstalled without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,
}

/// Show whether declared package manager plugins are installed and whether their git checkouts match the config
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap plugins status",
        help = "Show the state of declared package manager plugins"
    ),
    example(
        "mise bootstrap plugins status --missing",
        help = "Exit with status 1 if any plugin is missing or differs"
    )
)]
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
    Outdated(outdated::SystemOutdated),
    Prune(prune::SystemPrune),
    Status(status::SystemStatus),
    Upgrade(upgrade::SystemUpgrade),
    Use(r#use::SystemUse),
    Where(crate::cli::system::r#where::SystemWhere),
}

impl BootstrapPackages {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapPackagesCommands::Apply(cmd) => cmd.dry_run = true,
            #[cfg(unix)]
            BootstrapPackagesCommands::Brew(cmd) => cmd.inherit_dry_run()?,
            BootstrapPackagesCommands::Import(cmd) => cmd.dry_run = true,
            BootstrapPackagesCommands::Prune(cmd) => cmd.dry_run = true,
            BootstrapPackagesCommands::Upgrade(cmd) => cmd.dry_run = true,
            BootstrapPackagesCommands::Use(cmd) => cmd.dry_run = true,
            BootstrapPackagesCommands::Export(_)
            | BootstrapPackagesCommands::Outdated(_)
            | BootstrapPackagesCommands::Status(_)
            | BootstrapPackagesCommands::Where(_) => {}
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapPackagesCommands::Apply(cmd) => cmd.run().await,
            #[cfg(unix)]
            BootstrapPackagesCommands::Brew(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Export(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Import(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Outdated(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Prune(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Status(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Upgrade(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Use(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Where(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapPlugins {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapPluginsCommands::Apply(cmd) => cmd.dry_run = true,
            BootstrapPluginsCommands::Status(_) => {}
        }
        Ok(())
    }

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
        mise_util::output::ignore_closed_if(self.missing);
        let config = Config::get().await?;
        let installed = crate::toolset::install_state::list_plugins();
        let drift = bootstrap_plugin_drift(&config);
        let mut any_missing = false;
        let mut table = MiseTable::new(false, &["Plugin", "URL", "State"]);
        for (name, declared) in system::plugin_declarations_from_config(&config) {
            let present = matches!(
                installed.get(&name),
                Some(
                    crate::plugins::PluginType::Package
                        | crate::plugins::PluginType::BootstrapSettings
                        | crate::plugins::PluginType::Service
                )
            );
            let state = match (present, drift.contains_key(&name)) {
                (false, _) => "missing",
                (true, true) => "differs",
                (true, false) => "installed",
            };
            any_missing |= state != "installed";
            let source = match &declared.version {
                Some(spec) => format!("{} (version {})", declared.url, spec.version),
                None => declared.url,
            };
            table.add_row(vec![name, source, state.into()]);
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
    for (name, declared) in plugins {
        if declared.version.is_some() {
            Settings::get().ensure_experimental(mise_config::experimental::PLUGIN_VERSIONS.what)?;
        }
        if dry_run {
            // Read for every plugin: a real apply fails on a lockfile it
            // can't read, so a dry run does too.
            let pin = PluginPin::new(config, &name, &declared)?;
            let installed = dirs::PLUGINS.join(name.to_kebab_case()).exists();
            if installed && declared.version.is_some() {
                check_versioned(config, &name, &declared, pin.as_ref())?;
            }
            match drift.get(&name) {
                Some(drift) => info!("would reinstall plugin {name}, which {}", drift.reason),
                None if installed => debug!("bootstrap: plugin {name} is already installed"),
                None => {
                    let (source, release) =
                        install_target(config, &name, &declared, pin.as_ref()).await?;
                    if let Some(release) = release {
                        info!("would install plugin {name} at {}", release.tag);
                    } else {
                        let full = format!("package:{name}");
                        install_plugin(config, &full, Some(source), false, true).await?;
                    }
                }
            }
            continue;
        }
        let (pin, release) = converge_bootstrap_plugin(config, &name, &declared, None).await?;
        if let Some(pin) = pin
            && pin.record(config, release.as_ref()).await?
        {
            // Another process locked a different commit first.
            converge_bootstrap_plugin(config, &name, &declared, None).await?;
        }
    }
    Ok(())
}

/// What to install for an entry, and for one with a `version` the release that
/// is: the locked one, else the one installed if `version` accepts it, else the
/// newest it selects.
async fn install_target(
    config: &Config,
    name: &str,
    declared: &DeclaredPlugin,
    pin: Option<&PluginPin>,
) -> Result<(String, Option<Release>)> {
    let Some(spec) = &declared.version else {
        // A locked entry installs its commit, not wherever its tag is now.
        let source = match pin {
            Some(pin) => pin.install_source()?,
            None => declared.url.clone(),
        };
        return Ok((source, None));
    };
    check_versioned(config, name, declared, pin)?;
    let release = match pin.and_then(|pin| pin.locked.clone()) {
        Some(release) => Some(release),
        None => {
            let installed = dirs::PLUGINS.join(name.to_kebab_case()).exists();
            if installed && versioned::drift(name, &declared.url, spec, None)?.is_none() {
                versioned::installed_release(name, spec)?
            } else {
                Some(versioned::resolve(&declared.url, spec).await?)
            }
        }
    };
    let source = match &release {
        Some(release) => versioned::pinned_url(&declared.url, &release.commit),
        None => declared.url.clone(),
    };
    Ok((source, release))
}

/// What has to hold for an entry with a `version`, installed or not.
fn check_versioned(
    config: &Config,
    name: &str,
    declared: &DeclaredPlugin,
    pin: Option<&PluginPin>,
) -> Result<()> {
    versioned::check_source(&declared.url)?;
    if pin.is_none_or(|pin| pin.locked.is_none()) && held_by_locked_mode(config, declared) {
        bail!(
            "plugin {name} is not locked in mise.lock; run `mise bootstrap plugins apply` without locked mode"
        );
    }
    Ok(())
}

fn held_by_locked_mode(config: &Config, declared: &DeclaredPlugin) -> bool {
    let source = ToolSource::MiseToml(declared.config.clone());
    Settings::get().locked && config.invocation_locked_for(&source, true)
}

/// Installs a `[bootstrap.plugins]` entry, or replaces an installed plugin that
/// differs from it, keeping the old one unless the new source installs as the
/// same kind of plugin. `upgrade` is the release an upgrade moves a `version`
/// entry to, whatever is locked, and the commit it found installed. Returns the entry's pin as read for this, and
/// the release installed for a `version` entry.
async fn converge_bootstrap_plugin(
    config: &Arc<Config>,
    name: &str,
    declared: &DeclaredPlugin,
    upgrade: Option<(&Release, &str)>,
) -> Result<(Option<PluginPin>, Option<Release>)> {
    // The lock the installer takes, held from the drift check until the old
    // plugin is discarded or restored.
    let plugin_path = dirs::PLUGINS.join(crate::backend::tool_directory_name(name));
    let _lock = lock_plugin(&plugin_path).await?;
    // Another process may have locked a commit, or replaced or removed the
    // plugin, while this one waited.
    lockfile::invalidate_caches();
    if let Some((release, found)) = upgrade {
        let installed = versioned::installed_commit(name)?;
        if !installed.is_some_and(|c| c == found || c.eq_ignore_ascii_case(&release.commit)) {
            bail!("plugin {name} was changed or removed while the upgrade waited");
        }
    }
    let upgrade = upgrade.map(|(release, _)| release);
    let pin = PluginPin::new(config, name, declared)?;
    if upgrade.is_some()
        && let Some(pin) = &pin
    {
        pin.ensure_replaceable(config)?;
    }
    let (source, release) = match upgrade {
        Some(release) => (
            versioned::pinned_url(&declared.url, &release.commit),
            Some(release.clone()),
        ),
        None => install_target(config, name, declared, pin.as_ref()).await?,
    };
    // `force` reinstalls over whatever is there.
    let full = format!("package:{name}");
    let install = || {
        with_plugin_lock(
            plugin_path.clone(),
            install_plugin(config, &full, Some(source.clone()), true, false),
        )
    };
    let drift = match (&declared.version, upgrade) {
        (Some(spec), Some(release)) => versioned::drift(name, &declared.url, spec, Some(release))?,
        _ => bootstrap_plugin_drift(config)
            .remove(name)
            .map(|drift| drift.reason),
    };
    let Some(reason) = drift else {
        if !plugin_path.exists() {
            install().await?;
        }
        if let Some(release) = &release {
            versioned::tag_installed(name, release)?;
        }
        return Ok((pin, release));
    };
    info!("reinstalling plugin {name}, which {reason}");
    // The package, settings and service loaders each take only their own type, so a
    // replacement of another type would leave the old one's entries unserved.
    let kind = match PluginType::from_plugin_path(&plugin_path) {
        Some(PluginType::Package) => Some((PluginType::Package, "package manager")),
        Some(PluginType::BootstrapSettings) => {
            Some((PluginType::BootstrapSettings, "bootstrap settings"))
        }
        Some(PluginType::Service) => Some((PluginType::Service, "service")),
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
        // Here, so that the old plugin is put back if this fails.
        if let Some(release) = &release {
            versioned::tag_installed(name, release)?;
        }
        Ok(())
    });
    match installed {
        Ok(()) => {
            old.discard();
            Ok((pin, release))
        }
        Err(err) => Err(match old.restore() {
            Ok(()) => err,
            Err(restore_err) => err.wrap_err(restore_err.to_string()),
        }),
    }
}

/// An installed versioned plugin that `mise upgrade` would move.
pub(in crate::cli) struct PluginUpdate {
    pub(in crate::cli) name: String,
    pub(in crate::cli) declared: DeclaredPlugin,
    pub(in crate::cli) requested: String,
    pub(in crate::cli) current: String,
    /// The commit `current` names.
    pub(in crate::cli) installed: String,
    pub(in crate::cli) bump: Option<String>,
    pub(in crate::cli) latest: Release,
}

#[derive(Default)]
pub(in crate::cli) struct PluginUpdates {
    pub(in crate::cli) updates: Vec<PluginUpdate>,
    /// The plugins whose tags could not be listed.
    pub(in crate::cli) unchecked: Vec<String>,
}

fn plugin_in_scope(plugin: &DeclaredPlugin, scope: ConfigScope) -> bool {
    match scope {
        ConfigScope::GlobalOnly | ConfigScope::SystemOnly => is_global_config(&plugin.config),
        ConfigScope::LocalOnly => !is_global_config(&plugin.config),
        ConfigScope::All => true,
    }
}

/// A plugin-only request must never become an empty tool list (an upgrade of everything).
pub(in crate::cli) fn named_plugins(
    config: &Arc<Config>,
    args: &[crate::args::ToolArg],
    builder: crate::toolset::ToolsetBuilder,
    scope: ConfigScope,
    inactive: bool,
    include_task_tools: bool,
) -> Result<Vec<String>> {
    let names: Vec<_> = args
        .iter()
        .filter_map(|arg| arg.short.strip_prefix("plugin:").map(str::to_owned))
        .collect();
    if names.is_empty() {
        return Ok(names);
    }
    // A backend named "plugin" can also supply tools, including aliases
    // and inactive installations. Leave those requests on the tool path.
    let declarations = system::plugin_declarations_from_config(config);
    if !names.iter().any(|name| {
        declarations
            .get(name)
            .is_some_and(|d| plugin_in_scope(d, scope))
    }) {
        return Ok(Vec::new());
    }
    if names.len() != args.len() {
        bail!("select bootstrap plugins separately from tools");
    }
    if inactive || include_task_tools {
        bail!("plugin selectors cannot be combined with --inactive or --include-task-tools");
    }
    let tools = builder.build_unresolved(config)?;
    let configured = tools
        .versions
        .keys()
        .map(|ba| ba.as_ref())
        .collect::<Vec<_>>();
    for arg in args {
        if arg.version.is_some() || arg.ba.opts.is_some() {
            bail!("use plugin:<name> without a version or options");
        }
        if !crate::cli::configured_args::matching_names(&configured, &arg.ba).is_empty() {
            bail!("{} names both a tool and a bootstrap plugin", arg.short);
        }
    }
    Ok(names)
}

/// The installed plugins with a `version` that declare `global` config or
/// not, as asked, and are behind the newest tag they select. With `bump`, the
/// newest tag of all counts, and moves `version`. Plugins that locked mode
/// holds are left out.
pub(in crate::cli) async fn plugin_updates(
    config: &Arc<Config>,
    scope: ConfigScope,
    bump: bool,
    names: &[String],
) -> Result<PluginUpdates> {
    let mut result = PluginUpdates::default();
    if !names.is_empty() {
        Settings::get().ensure_experimental(mise_config::experimental::PLUGIN_VERSIONS.what)?;
    } else if !Settings::get().experimental_enabled(&PLUGIN_VERSIONS) {
        return Ok(result);
    }
    let declarations = system::plugin_declarations_from_config(config);
    for name in names {
        if !declarations
            .get(name)
            .is_some_and(|d| d.version.is_some() && plugin_in_scope(d, scope))
        {
            bail!("plugin:{name} is not configured with a version in this scope");
        }
    }
    for (name, declared) in declarations {
        if !names.is_empty() && !names.contains(&name) {
            continue;
        }
        let Some(spec) = declared.version.clone() else {
            continue;
        };
        if !plugin_in_scope(&declared, scope) || held_by_locked_mode(config, &declared) {
            continue;
        }
        let checked = async {
            let Some(installed) = versioned::installed_commit(&name)? else {
                return Ok(None);
            };
            // Nothing is written under `locked`, so the next apply would put
            // back the commit the lockfile has.
            if Settings::get().locked
                && PluginPin::new(config, &name, &declared)?.is_some_and(|pin| pin.locked.is_some())
            {
                return Ok(None);
            }
            let tags = versioned::remote_tags(&declared.url).await?;
            jdx_err::Ok(Some((installed, tags)))
        };
        let (installed, tags) = match checked.await {
            Ok(Some(checked)) => checked,
            Ok(None) => continue,
            Err(err) => {
                warn!("could not check plugin {name} for updates: {err:#}");
                result.unchecked.push(format!("plugin:{name}"));
                continue;
            }
        };
        let newest = versioned::select(
            &tags,
            &PluginVersion {
                version: "latest".into(),
                version_prefix: spec.version_prefix.clone(),
            },
        );
        let bumped = newest.as_ref().filter(|_| bump).and_then(|newest| {
            versioned::bumped_version(&spec.version, &newest.tag, spec.version_prefix.as_deref())
        });
        let latest = match &bumped {
            Some(_) => newest,
            None => versioned::select(&tags, &spec),
        };
        let Some(latest) = latest.filter(|latest| latest.commit != installed) else {
            continue;
        };
        let prefix = spec.version_prefix.as_deref().unwrap_or_default();
        let current = tags
            .iter()
            .find(|r| r.commit == installed && r.tag.starts_with(prefix))
            .map(|r| r.tag.clone())
            .unwrap_or_else(|| installed.chars().take(7).collect());
        result.updates.push(PluginUpdate {
            name,
            requested: spec.version,
            declared,
            current,
            installed,
            bump: bumped,
            latest,
        });
    }
    Ok(result)
}

/// Moves one plugin to its update, writing a bumped `version` to the config
/// and the commit to the lockfile once it is installed.
pub(in crate::cli) async fn upgrade_plugin(
    config: &Arc<Config>,
    update: &PluginUpdate,
) -> Result<()> {
    let name = &update.name;
    let mut declared = update.declared.clone();
    // Checked before installing, so a config that can't be edited changes nothing.
    if let Some(version) = &update.bump {
        bumped_config(name, &declared, version)?;
    }
    let upgrade = Some((&update.latest, update.installed.as_str()));
    converge_bootstrap_plugin(config, name, &declared, upgrade).await?;
    if let Some(version) = &update.bump {
        // Read again under the lock: the file may have been edited meanwhile.
        let (_lock, _) = config_file::lock_and_parse_or_init(&declared.config).await?;
        bumped_config(name, &declared, version)?.save()?;
        if let Some(spec) = declared.version.as_mut() {
            spec.version = version.clone();
        }
    }
    if let Some(pin) = PluginPin::new(config, name, &declared)? {
        pin.replace(config, &update.latest).await?;
    }
    Ok(())
}

/// The config file of `declared` with `version` as the version of plugin
/// `name`, not yet saved. Fails if the file no longer declares it the same way.
fn bumped_config(name: &str, declared: &DeclaredPlugin, version: &str) -> Result<MiseToml> {
    let path = &declared.config;
    let mut config = MiseToml::from_file(path)?;
    let old = declared.version.as_ref().map_or("", |spec| &spec.version);
    let unchanged = config
        .bootstrap_config()
        .and_then(|mut bootstrap| bootstrap.plugins.shift_remove(name))
        .is_some_and(|now| now.url == declared.url && now.version == declared.version);
    if !unchanged || !config.set_bootstrap_plugin_version(name, old, version)? {
        bail!(
            "could not find version {old} of plugin {name} from {} in {}; edit it by hand",
            declared.url,
            display_path(path)
        );
    }
    Ok(config)
}

/// Declared plugins whose installed checkout differs from the config, by name.
fn bootstrap_plugin_drift(config: &Config) -> BTreeMap<String, PluginDrift> {
    plugin_drift(config)
        .into_iter()
        .filter(|drift| drift.table == PluginTable::BootstrapPlugins)
        .map(|drift| (drift.name.clone(), drift))
        .collect()
}
