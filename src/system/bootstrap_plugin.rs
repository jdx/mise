//! Loading a plugin whose hooks `mise bootstrap` runs, with the checks that every kind shares.

use std::sync::Arc;

use indexmap::IndexMap;

use super::package_plugin::{bootstrap_plugin_env, bootstrap_tool_versions, missing_in_env};
use crate::plugins::PluginType;
use crate::plugins::mise_plugin_toml::MisePluginToml;
use crate::plugins::system_plugins;
use crate::plugins::vfox_plugin::VfoxPlugin;

/// Why a bootstrap plugin cannot run here.
#[derive(Debug)]
pub struct Unavailable {
    pub reason: String,
    /// The plugin is for another OS: one config can hold every platform's sections, so this is
    /// not drift on this machine.
    pub other_platform: bool,
}

impl From<String> for Unavailable {
    fn from(reason: String) -> Self {
        Self {
            reason,
            other_platform: false,
        }
    }
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

/// What a plugin's manifest says it needs to run.
pub(crate) struct Needs<'a> {
    pub(crate) requires: &'a [String],
    pub(crate) os: Option<&'a [String]>,
}

/// An installed plugin that can run on this machine.
#[derive(Clone, Debug)]
pub(crate) struct BootstrapPlugin {
    pub(crate) plugin: Arc<VfoxPlugin>,
    /// The environment its hooks run with, including the `PATH` its `requires` were found on.
    env: IndexMap<String, String>,
    pub(crate) manifest: MisePluginToml,
}

impl BootstrapPlugin {
    /// The plugin `name` of type `plugin_type`, which messages call `kind`. `needs` reads
    /// them from the type's table in the manifest.
    pub(crate) async fn load(
        name: &str,
        plugin_type: PluginType,
        kind: &str,
        needs: fn(&MisePluginToml) -> Needs<'_>,
    ) -> Result<Self, Unavailable> {
        let path = system_plugins::resolve(name, &mise_util::dirs::PLUGINS);
        match PluginType::from_plugin_path(&path) {
            Some(found) if found == plugin_type => {}
            Some(_) => return Err(format!("plugin {name} is not a {kind} plugin").into()),
            None => return Err(format!("no {kind} plugin named {name} is installed").into()),
        }
        let manifest = MisePluginToml::from_file(&path.join("mise.plugin.toml"))
            .map_err(|err| format!("{err:#}"))?;
        let Needs { requires, os: oses } = needs(&manifest);
        let os = crate::config::Settings::get().os().to_string();
        if oses.is_some_and(|oses| !oses.contains(&os)) {
            return Err(Unavailable {
                reason: format!("{name} is not available on {os}"),
                other_platform: true,
            });
        }
        // Look for `requires` on the PATH the hooks will get, which includes global [tools].
        let env = bootstrap_plugin_env()
            .await
            .map_err(|err| format!("{err:#}"))?;
        if let Some(binary) = missing_in_env(requires, &env) {
            return Err(format!(
                "{name} needs '{binary}', which was not found; add it to [tools] or install it"
            )
            .into());
        }
        // vfox loads a plugin by the name of its directory, which can differ from `name` in case
        // style (`foo_bar` in config, `foo-bar` on disk).
        let dir_name = path
            .file_name()
            .map_or_else(|| name.to_string(), |n| n.to_string_lossy().into_owned());
        Ok(Self {
            plugin: Arc::new(VfoxPlugin::new(dir_name, path)),
            env,
            manifest,
        })
    }

    pub(crate) fn vfox(&self) -> vfox::Vfox {
        let (mut vfox, _) = self.plugin.vfox();
        // A system plugin lives outside the user's plugins directory, and vfox finds a plugin by
        // name inside `plugin_dir`.
        if let Some(dir) = self.plugin.plugin_path.parent() {
            vfox.plugin_dir = dir.to_path_buf();
        }
        vfox.set_tool_lookup(bootstrap_tool_versions);
        vfox.cmd_env = Some(self.env.clone());
        vfox
    }
}
