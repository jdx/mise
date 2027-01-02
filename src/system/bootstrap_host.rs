//! Registers mise's config layer with the system modules: the loaded `Config`, config files, and
//! the few config-layer functions they call back into.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use indexmap::IndexSet;
use jdx_err::Result;
use mise_config::bootstrap::BootstrapTomlConfig;
use mise_config::dotfiles::{DotfileGroupsTomlConfig, DotfilesTomlConfig};
use mise_config::history::HistoryTomlConfig;
use mise_util::env_diff::EnvMap;
use tokio::runtime::{Handle, RuntimeFlavor};

use crate::config::config_file::mise_toml::MiseToml;
use crate::config::config_file::{self, ConfigFile};
use crate::config::{self, Config, Settings, SettingsExt};
use crate::system::host::{self, BootstrapConfig, ConfigFileView, Host, InstalledTools};
use crate::toolset::{ResolveOptions, Toolset, install_state};

/// A loaded config file, seen through the narrow interface the system modules use.
///
/// `expand_repeat` is off for a body decoded without trusting or evaluating it: expanding
/// `[bootstrap.repeat]` renders templates. `ctx` is the bootstrap template context of the
/// config the file was read from when that is not the loaded config, such as one a bootstrap
/// dry run simulates, so its blocks and dotfile path templates render with that config's vars.
#[derive(Debug)]
struct FileView {
    file: Arc<dyn ConfigFile>,
    expand_repeat: bool,
    ctx: Option<Arc<tera::Context>>,
}

impl ConfigFileView for FileView {
    fn get_path(&self) -> &Path {
        self.file.get_path()
    }
    fn project_root(&self) -> Option<PathBuf> {
        self.file.project_root()
    }
    fn config_root(&self) -> PathBuf {
        self.file.config_root()
    }
    fn bootstrap_config(&self) -> Option<BootstrapTomlConfig> {
        let bootstrap = self.file.bootstrap_config()?;
        Some(if self.expand_repeat {
            crate::system::repeat::expand(bootstrap, self.file.get_path(), self.ctx.as_deref())
        } else {
            bootstrap
        })
    }
    fn check_bootstrap_config(&self) -> Result<()> {
        match self.file.bootstrap_config() {
            Some(bootstrap) if self.expand_repeat => crate::system::repeat::check_file(
                &bootstrap,
                self.file.get_path(),
                self.ctx.as_deref(),
            ),
            _ => Ok(()),
        }
    }
    fn dotfiles_config(&self) -> Option<DotfilesTomlConfig> {
        self.file.dotfiles_config()
    }
    fn dotfile_groups_config(&self) -> Option<DotfileGroupsTomlConfig> {
        self.file.dotfile_groups_config()
    }
    fn history_config(&self) -> Option<HistoryTomlConfig> {
        self.file.history_config()
    }
    fn template_context(&self) -> Option<&tera::Context> {
        self.ctx.as_deref()
    }
}

fn view(file: Arc<dyn ConfigFile>, ctx: Option<Arc<tera::Context>>) -> Arc<dyn ConfigFileView> {
    Arc::new(FileView {
        file,
        expand_repeat: true,
        ctx,
    })
}

pub fn view_map(map: &config::ConfigMap) -> host::ConfigMap {
    map.iter()
        .map(|(path, file)| (path.clone(), view(file.clone(), None)))
        .collect()
}

/// [`view_map`] with `ctx` as the template context of every file.
pub fn view_map_with_ctx(map: &config::ConfigMap, ctx: tera::Context) -> host::ConfigMap {
    let ctx = Arc::new(ctx);
    map.iter()
        .map(|(path, file)| (path.clone(), view(file.clone(), Some(ctx.clone()))))
        .collect()
}

/// [`view_map`] for files of `config`. When `config` is not the loaded config, such as one a
/// bootstrap dry run simulates, each view keeps `config`'s template context for its file, so
/// a `[bootstrap.repeat]` block renders with the vars `config` declares.
pub fn view_map_of(config: &Config, map: &config::ConfigMap) -> host::ConfigMap {
    if config::is_loaded() && std::ptr::eq(config, &*Config::get_()) {
        return view_map(map);
    }
    // files of one hierarchy share one context, so clone it once
    let mut shared: Vec<(*const tera::Context, Arc<tera::Context>)> = vec![];
    map.iter()
        .map(|(path, file)| {
            let ctx = config.bootstrap_tera_ctx(path);
            let ctx = match shared.iter().find(|(seen, _)| std::ptr::eq(*seen, ctx)) {
                Some((_, ctx)) => ctx.clone(),
                None => {
                    let owned = Arc::new(ctx.clone());
                    shared.push((ctx, owned.clone()));
                    owned
                }
            };
            (path.clone(), view(file.clone(), Some(ctx)))
        })
        .collect()
}

/// Find generated keys in the same view bootstrap reads, including fragments.
/// An inactive edit target contributes its own vars without running commands.
pub async fn package_blocks_for_edit(
    config: &Config,
    file: &MiseToml,
) -> Result<indexmap::IndexMap<String, String>> {
    let path = file.get_path();
    if let Some(loaded) = config.config_files.get(path)
        && loaded.loaded_text() == file.loaded_text()
    {
        return loaded_package_blocks(config, loaded.as_ref());
    }
    let merged = config::apply_includes(Arc::new(file.clone()), None).await?;
    let Some(bootstrap) = merged.bootstrap_config() else {
        return Ok(Default::default());
    };
    if bootstrap.repeat.is_empty() {
        return Ok(Default::default());
    }
    let mut files = config.config_files.clone();
    files.shift_remove(path);
    files.shift_insert(0, path.to_owned(), merged);
    let simulated = config.with_bootstrap_dry_run_config_files(files, &Default::default())?;
    super::repeat::package_blocks(&bootstrap, path, simulated.bootstrap_tera_ctx(path))
}

pub fn loaded_package_blocks(
    config: &Config,
    file: &dyn ConfigFile,
) -> Result<indexmap::IndexMap<String, String>> {
    let Some(bootstrap) = file.bootstrap_config() else {
        return Ok(Default::default());
    };
    let path = file.get_path();
    super::repeat::package_blocks(&bootstrap, path, config.bootstrap_tera_ctx(path))
}

#[async_trait(?Send)]
impl BootstrapConfig for Config {
    fn config_files(&self) -> host::ConfigMap {
        view_map_of(self, &self.config_files)
    }

    fn vars(&self) -> indexmap::IndexMap<String, String> {
        self.vars.clone()
    }

    fn bootstrap_config_maps(&self) -> Vec<host::ConfigMap> {
        Config::bootstrap_config_maps(self)
            .map(|map| view_map_of(self, map))
            .collect()
    }

    fn selected_bootstrap_config_maps(&self) -> Vec<(PathBuf, host::ConfigMap)> {
        Config::selected_bootstrap_config_maps(self)
            .map(|(root, files)| (root.to_path_buf(), view_map_of(self, files)))
            .collect()
    }

    fn is_in_selected_bootstrap_root(&self, config_path: &Path) -> bool {
        Config::selected_bootstrap_config_maps(self)
            .any(|(_, files)| files.contains_key(config_path))
    }

    fn bootstrap_tera_ctx(&self, config_path: &Path) -> &tera::Context {
        Config::bootstrap_tera_ctx(self, config_path)
    }

    fn env(&self) -> EnvMap {
        let mut env = crate::env::PRISTINE_ENV.clone();
        // resolved when the config loads; views made from it have none, and render no dotfiles
        if let Some(results) = self.env_results_cached() {
            let set = results.env.iter().map(|(key, (value, _))| (key, value));
            mise_util::env::overlay(&mut env, &results.env_remove, set);
            crate::config::env_directive::add_caller_spellings(&mut env, &results.caller_env_keys);
        }
        env
    }

    fn bootstrap_dry_run_unresolved_vars(&self, config_path: &Path) -> &IndexSet<String> {
        Config::bootstrap_dry_run_unresolved_vars(self, config_path)
    }

    fn add_redactions_excluding(
        &self,
        redactions: Vec<String>,
        env: &EnvMap,
        exclusions: &BTreeSet<String>,
    ) {
        Config::add_redactions_excluding(self, redactions, env, exclusions)
    }

    fn redact(&self, input: &str) -> String {
        Config::redact(self, input)
    }

    async fn get_tracked_config_files(&self) -> Result<host::ConfigMap> {
        Ok(view_map(&Config::get_tracked_config_files(self).await?))
    }

    async fn get_tracked_config_files_and_unread(&self) -> Result<(host::ConfigMap, Vec<PathBuf>)> {
        let tracked = Config::get_tracked_config_files_and_unread(self).await?;
        Ok((
            view_map(&tracked.files),
            tracked.unread.into_keys().collect(),
        ))
    }

    fn without_environments(&self, environments: &[String]) -> Arc<dyn BootstrapConfig> {
        Config::without_environments(self, environments)
    }
}

/// What [`installed_tools`] found, and what it was found for.
struct FoundTools {
    config: Weak<Config>,
    generation: u64,
    tools: InstalledTools,
}

/// The environment of the installed tools the loaded config selects, looked up once per
/// loaded config until a tool is installed. A tool that is not installed is left out, and nothing
/// is fetched to find out what a selector like `latest` means now.
fn installed_tools() -> InstalledTools {
    static FOUND: Mutex<Option<FoundTools>> = Mutex::new(None);
    let Some(config) = Config::maybe_get() else {
        return Default::default();
    };
    let generation = install_state::generation();
    if let Some(found) = FOUND.lock().unwrap().as_ref()
        && found.config.as_ptr() == Arc::as_ptr(&config)
        && found.generation == generation
    {
        return found.tools.clone();
    }
    // the dotfiles modules are synchronous; `block_in_place` needs the multi-threaded runtime
    // that `main` starts
    let Ok(runtime) = Handle::try_current() else {
        return Default::default();
    };
    if runtime.runtime_flavor() != RuntimeFlavor::MultiThread {
        return Default::default();
    }
    // `ResolveOptions::offline` does not reach the aliases a backend looks up, such as `lts`
    let _offline = mise_util::network::hold_offline();
    let tools = tokio::task::block_in_place(|| {
        runtime.block_on(Box::pin(async {
            let mut toolset = match config.get_tool_request_set().await {
                Ok(requests) => Toolset::from(requests.clone()),
                Err(err) => {
                    warn!("dotfiles: failed to load [tools] for PATH: {err:#}");
                    return Default::default();
                }
            };
            let opts = ResolveOptions {
                offline: true,
                ..ResolveOptions::without_lockfile_warnings()
            };
            if let Err(err) = toolset.resolve_with_opts(&config, &opts).await {
                warn!("dotfiles: failed to resolve [tools] for PATH: {err:#}");
            }
            match toolset.env_of_tools(&config).await {
                Ok((env, paths)) => InstalledTools { paths, env },
                Err(err) => {
                    warn!("dotfiles: failed to load the environment of [tools]: {err:#}");
                    Default::default()
                }
            }
        }))
    });
    *FOUND.lock().unwrap() = Some(FoundTools {
        config: Arc::downgrade(&config),
        generation,
        tools: tools.clone(),
    });
    tools
}

pub fn register() {
    host::register(Host {
        config: || Box::pin(async { Ok(Config::get().await? as Arc<dyn BootstrapConfig>) }),
        reload_config: || {
            Box::pin(async {
                config::forget_tracked_parses();
                Ok(Config::reset().await? as Arc<dyn BootstrapConfig>)
            })
        },
        loaded_config: || config::is_loaded().then(|| Config::get_() as Arc<dyn BootstrapConfig>),
        environments_for_config_path: config::environments_for_config_path,
        config_root: config_file::config_root::config_root,
        is_global_config: config::is_global_config,
        is_trusted: config_file::is_trusted,
        is_ignored_config: |path| config::config_path_is_ignored(path, false),
        system_config_files: config::system_config_files,
        global_config_files: config::global_config_files,
        override_config_files: config::override_config_files,
        global_shared_config_path: config::global_shared_config_path,
        config_files_with_incoming: config::config_files_with_incoming,
        safe_mode_ignores_bootstrap: config::safe_mode_ignores_bootstrap,
        describe_command_setting: |path| {
            Ok(<Settings as SettingsExt>::parse_settings_file(path)?
                .history
                .describe_command)
        },
        mise_env_with_auto: || &crate::env::MISE_ENV_WITH_AUTO,
        mise_env_for_child: crate::env::mise_env_for_child,
        installed_tools,
        service_plugins: |names| Box::pin(crate::system::service_plugin::load_all(names)),
        leads_to_shim: crate::shims::leads_to_shim,
        verify_release_signature: |data, signature| {
            crate::minisign::verify(&crate::minisign::MISE_PUB_KEY, data, signature)
        },
        parse_config_file: |path| Ok(view(Arc::new(MiseToml::from_file(path)?), None)),
        parse_config_body: |body, path| {
            Ok(Arc::new(FileView {
                file: Arc::new(MiseToml::for_history_preflight(body, path)?),
                expand_repeat: false,
                ctx: None,
            }))
        },
    });
}
