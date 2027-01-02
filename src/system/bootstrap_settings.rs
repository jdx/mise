//! Bootstrap settings plugins: `[bootstrap.settings.<plugin>]` sections whose values a plugin
//! reads and writes, such as a desktop's appearance settings.
//!
//! mise owns the comparison. It asks the plugin's `SettingsRead` hook for the current value of
//! each selected key, and calls `SettingsWrite` only with the keys that differ, so a dry run or a
//! status check never runs plugin code that can change anything.
//!
//! `[bootstrap.settings.git]` is built in rather than a plugin: the same comparison runs over the
//! global Git configuration (see `git_settings`). So is `[bootstrap.settings.host]`, the machine's
//! hostname and timezone (see `mise_system::host_settings`), which `mise bootstrap` applies first.

use std::sync::Arc;

use indexmap::IndexMap;
use jdx_err::{Result, bail};
use serde_json::Value as Json;
use vfox::{SettingChange, SettingsReadContext, SettingsWriteContext};

use super::git_settings;
use super::host_settings;
use crate::config::Config;
use crate::plugins::PluginType;
use crate::plugins::mise_plugin_toml::MisePluginToml;
use crate::plugins::system_plugins;
use crate::plugins::vfox_plugin::VfoxPlugin;

/// The merged `[bootstrap.settings.<plugin>]` section of one plugin, flattened to dotted keys.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsSection {
    pub plugin: String,
    pub values: IndexMap<String, Json>,
    /// The complete section for Lua when the user selected a subset of keys.
    declared: Option<IndexMap<String, Json>>,
    /// A local hostname template may leave the hostname alone. The key still
    /// matches a selector, but must stay out of status and writes.
    unchanged_hostname: bool,
}

impl SettingsSection {
    /// Select exact dotted keys and descendants of prefixes ending in `.*`.
    /// Keep declaration order even when selectors overlap or are repeated.
    pub fn select_keys(&mut self, selectors: &[String]) -> Result<()> {
        if selectors.is_empty() {
            return Ok(());
        }
        let declared = self.declared.as_ref().unwrap_or(&self.values);
        let mut selected = std::collections::HashSet::new();
        for selector in selectors {
            let mut found = self.unchanged_hostname && selector == "hostname";
            for key in declared.keys() {
                let matches = match selector.strip_suffix(".*") {
                    Some(prefix) if !prefix.is_empty() => key
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.starts_with('.') && rest.len() > 1),
                    _ => key == selector,
                };
                if matches {
                    selected.insert(key);
                    found = true;
                }
            }
            if !found {
                bail!(
                    "--key {selector:?} matched no setting in [bootstrap.settings.{}]",
                    self.plugin
                );
            }
        }
        let values = declared
            .iter()
            .filter(|(key, _)| selected.contains(*key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let previous = std::mem::replace(&mut self.values, values);
        self.declared.get_or_insert(previous);
        Ok(())
    }

    /// Whether applying this section needs `experimental = true`: a plugin's section does, the
    /// built-in Git and host ones do not.
    pub fn is_experimental(&self) -> bool {
        self.plugin != git_settings::NAME && self.plugin != host_settings::NAME
    }
}

/// A section's values by the key they set: key identity -> (key as written, value).
type KeyedValues = IndexMap<String, (String, Json)>;

/// Every plugin's section, merged across config files: a more local file's value for a key
/// replaces the others, and tables merge key by key. `desk_plugin` and `desk-plugin` are one
/// plugin, so their sections merge under the kebab-case name. Independent `[bootstrap].config_roots` must
/// not set the same key to different values.
///
/// `[bootstrap.settings.host]` is read by `host_settings::from_config`, which renders its
/// templates, and comes last. `include_host = false` leaves it out without rendering it, as for
/// the settings step of `mise bootstrap`, which runs after the hostname may have changed.
///
/// Git keys merge by the key Git reads (see `git_settings::identity`), so `init.defaultBranch` in
/// one file and `init.defaultbranch` in a more local one are one key, spelled as the local file
/// spells it.
pub fn sections_from_config(config: &Config, include_host: bool) -> Result<Vec<SettingsSection>> {
    let mut hostname_declared = false;
    let mut sections: IndexMap<String, KeyedValues> = IndexMap::new();
    for config_files in config.bootstrap_config_maps() {
        let mut merged: IndexMap<String, toml::Table> = IndexMap::new();
        let mut git = KeyedValues::new();
        for cf in super::bootstrap_host::view_map_of(config, config_files)
            .values()
            .rev()
        {
            let Some(bootstrap) = cf.bootstrap_config() else {
                continue;
            };
            for (plugin, table) in bootstrap.settings {
                let plugin = system_plugins::identity(&plugin);
                if plugin == host_settings::NAME {
                    hostname_declared |= table.contains_key("hostname");
                    continue;
                }
                if plugin == git_settings::NAME {
                    // Checked here, before another root's value is compared with it: a date
                    // would otherwise reach Git as its string, and a float could match an
                    // integer.
                    if let Some(key) = find_datetime("", &table) {
                        bail!(
                            "[bootstrap.settings.git]: {key} is a date; a Git value is a \
                             string, a boolean, or an integer (quote it)"
                        );
                    }
                    let mut values = vec![];
                    git_paths(&mut vec![], table, &mut values);
                    for (path, value) in values {
                        let key = git_settings::key_from_path(&path)?;
                        git_settings::check(&key, &value)?;
                        git.insert(git_settings::identity(&key), (key, value));
                    }
                } else {
                    mise_system::merge_settings_table(merged.entry(plugin).or_default(), table);
                }
            }
        }
        let mut root: Vec<(String, KeyedValues)> = merged
            .into_iter()
            .map(|(plugin, table)| {
                let values = dotted_values(table)
                    .map(|(key, value)| (key.clone(), (key, value)))
                    .collect();
                (plugin, values)
            })
            .collect();
        if !git.is_empty() {
            root.push((git_settings::NAME.to_string(), git));
        }
        for (plugin, values) in root {
            let section = sections.entry(plugin.clone()).or_default();
            for (id, (key, value)) in values {
                match section.get(&id) {
                    Some((_, existing)) if !same_value(existing, &value) => bail!(
                        "[bootstrap.settings.{plugin}]: {key} is {existing} in one bootstrap \
                         config root and {value} in another",
                    ),
                    Some(_) => {}
                    None => {
                        section.insert(id, (key, value));
                    }
                }
            }
        }
    }
    let mut sections: Vec<SettingsSection> = sections
        .into_iter()
        .filter(|(_, values)| !values.is_empty())
        .map(|(plugin, values)| SettingsSection {
            plugin,
            declared: None,
            unchanged_hostname: false,
            values: values.into_values().collect(),
        })
        .collect();
    if !include_host {
        return Ok(sections);
    }
    let host = host_settings::from_config(config)?;
    // a section whose template leaves the hostname alone is still configured, with no keys
    if !host.is_empty() || host_settings::is_declared(config) {
        sections.push(SettingsSection {
            plugin: host_settings::NAME.to_string(),
            declared: None,
            unchanged_hostname: hostname_declared && host.hostname.is_none(),
            values: host
                .entries()
                .into_iter()
                .map(|(key, value)| (key.to_string(), Json::String(value.to_string())))
                .collect(),
        });
    }
    Ok(sections)
}

/// The values of a table `merge_settings_table` built, which is already keyed by dotted keys. An
/// empty table only hides a lower value, so it is not a setting.
fn dotted_values(table: toml::Table) -> impl Iterator<Item = (String, Json)> {
    table
        .into_iter()
        .filter(|(_, value)| !value.is_table())
        .map(|(key, value)| (key, toml_to_json(value)))
}

/// Each value in a `[bootstrap.settings.git]` table with its path of TOML keys, which
/// `git_settings::key_from_path` turns into a Git key. A plugin's keys are joined with dots
/// instead, but a Git subsection may itself hold dots, so the levels are kept apart here.
fn git_paths(path: &mut Vec<String>, table: toml::Table, out: &mut Vec<(Vec<String>, Json)>) {
    for (key, value) in table {
        path.push(key);
        match value {
            toml::Value::Table(table) => git_paths(path, table, out),
            value => out.push((path.clone(), toml_to_json(value))),
        }
        path.pop();
    }
}

/// The first key in `table` that holds a TOML date, alone or in an array.
fn find_datetime(prefix: &str, table: &toml::Table) -> Option<String> {
    fn has_datetime(value: &toml::Value) -> bool {
        match value {
            toml::Value::Datetime(_) => true,
            toml::Value::Array(items) => items.iter().any(has_datetime),
            _ => false,
        }
    }
    table.iter().find_map(|(key, value)| {
        let key = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match value {
            toml::Value::Table(table) => find_datetime(&key, table),
            value => has_datetime(value).then_some(key),
        }
    })
}

fn toml_to_json(value: toml::Value) -> Json {
    match value {
        toml::Value::String(s) => Json::String(s),
        toml::Value::Integer(i) => Json::from(i),
        toml::Value::Float(f) => Json::from(f),
        toml::Value::Boolean(b) => Json::Bool(b),
        toml::Value::Datetime(d) => Json::String(d.to_string()),
        toml::Value::Array(items) => Json::Array(items.into_iter().map(toml_to_json).collect()),
        toml::Value::Table(table) => Json::Object(
            table
                .into_iter()
                .map(|(k, v)| (k, toml_to_json(v)))
                .collect(),
        ),
    }
}

/// Whether two values are the same, comparing numbers by value: Lua often returns `4.0` for a
/// TOML `4`. Otherwise types must match, so `4` and `"4"` differ.
fn same_value(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::Number(a), Json::Number(b)) => same_number(a, b),
        (Json::Array(a), Json::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_value(a, b))
        }
        (Json::Object(a), Json::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| same_value(a, b)))
        }
        (a, b) => a == b,
    }
}

/// Integers compare exactly, so two integers too large for an `f64` stay distinct. An integer and
/// a float are equal only when the float is that integer exactly.
fn same_number(a: &serde_json::Number, b: &serde_json::Number) -> bool {
    fn int(n: &serde_json::Number) -> Option<i128> {
        n.as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
    }
    fn float_as_int(f: f64) -> Option<i128> {
        // 2^127 bounds i128; beyond it no integer from JSON can match.
        (f.fract() == 0.0 && f.abs() < 1.7e38).then_some(f as i128)
    }
    match (int(a), int(b)) {
        (Some(a), Some(b)) => a == b,
        (Some(i), None) => b.as_f64().and_then(float_as_int) == Some(i),
        (None, Some(i)) => a.as_f64().and_then(float_as_int) == Some(i),
        (None, None) => a.as_f64() == b.as_f64(),
    }
}

/// Whether a plugin's Lua sees `value` exactly: Lua 5.1 numbers are doubles, so integers beyond
/// 2^53 would reach the hook rounded.
fn fits_in_lua(value: &Json) -> bool {
    const MAX: u64 = 1 << 53;
    match value {
        Json::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => i.unsigned_abs() <= MAX,
            (None, Some(u)) => u <= MAX,
            _ => true,
        },
        Json::Array(values) => values.iter().all(fits_in_lua),
        Json::Object(values) => values.values().all(fits_in_lua),
        _ => true,
    }
}

/// The section a plugin's hooks get as `ctx.declared`. A value Lua would round is left out, so a
/// hook never sees a wrong one.
fn declared_for_lua(section: &SettingsSection) -> IndexMap<String, Json> {
    section
        .declared
        .as_ref()
        .unwrap_or(&section.values)
        .iter()
        .filter(|(_, value)| fits_in_lua(value))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn display(value: Option<&Json>) -> String {
    value.map_or_else(|| "(unset)".to_string(), Json::to_string)
}

/// A declared key and the value the plugin reports for it now.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyStatus {
    pub key: String,
    pub declared: Json,
    /// `None` when the key is unset.
    pub current: Option<Json>,
    /// The value is likely a credential, so the display methods hide it.
    pub secret: bool,
    /// Why mise cannot tell whether the key is set, or cannot set it: a zone that is not
    /// installed, or a platform the built-in `host` section does not support.
    pub unknown: Option<String>,
}

impl KeyStatus {
    /// The key is not known to hold its declared value, so it counts as missing.
    pub fn differs(&self) -> bool {
        self.unknown.is_some()
            || !self
                .current
                .as_ref()
                .is_some_and(|current| same_value(current, &self.declared))
    }

    /// `set`, `differs`, or `unknown (<reason>)`.
    pub fn state(&self) -> String {
        match &self.unknown {
            Some(reason) => format!("unknown ({reason})"),
            None if self.differs() => "differs".to_string(),
            None => "set".to_string(),
        }
    }

    pub fn current_display(&self) -> String {
        match &self.current {
            Some(_) if self.secret => "(hidden)".to_string(),
            current => display(current.as_ref()),
        }
    }

    pub fn declared_display(&self) -> String {
        if self.secret {
            "(hidden)".to_string()
        } else {
            self.declared.to_string()
        }
    }
}

#[derive(Debug, Default)]
pub struct ApplyReport {
    pub changed: Vec<KeyStatus>,
    pub follow_up: Vec<String>,
}

/// Why a bootstrap settings plugin cannot run here.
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

/// An installed bootstrap settings plugin that can run on this machine, or the built-in `git`.
pub struct BootstrapSettingsPlugin {
    name: String,
    backend: Backend,
}

enum Backend {
    Plugin {
        plugin: Arc<VfoxPlugin>,
        /// The environment its hooks run with, including the `PATH` its `requires` were found on.
        env: IndexMap<String, String>,
    },
    Git(git_settings::GitConfig),
    Host,
}

impl BootstrapSettingsPlugin {
    /// The plugin named `name`, or why it cannot run here.
    pub async fn load(name: &str) -> std::result::Result<Self, Unavailable> {
        if name == host_settings::NAME {
            // on a platform it does not support, each key reads as unknown and apply refuses
            return Ok(Self {
                name: name.to_string(),
                backend: Backend::Host,
            });
        }
        if name == git_settings::NAME {
            // The PATH a plugin would get, so a git from global [tools] counts.
            let env = crate::system::package_plugin::bootstrap_plugin_env()
                .await
                .map_err(|err| format!("{err:#}"))?;
            let git = git_settings::GitConfig::find(env.get("PATH").map(String::as_str))?;
            return Ok(Self {
                name: name.to_string(),
                backend: Backend::Git(git),
            });
        }
        let path = system_plugins::resolve(name, &mise_util::dirs::PLUGINS);
        match PluginType::from_plugin_path(&path) {
            Some(PluginType::BootstrapSettings) => {}
            Some(_) => {
                return Err(format!("plugin {name} is not a bootstrap settings plugin").into());
            }
            None => {
                return Err(
                    format!("no bootstrap settings plugin named {name} is installed").into(),
                );
            }
        }
        let config = MisePluginToml::from_file(&path.join("mise.plugin.toml"))
            .map_err(|err| format!("{err:#}"))?
            .bootstrap_settings;
        let os = crate::config::Settings::get().os().to_string();
        if let Some(oses) = &config.os
            && !oses.contains(&os)
        {
            return Err(Unavailable {
                reason: format!("{name} is not available on {os}"),
                other_platform: true,
            });
        }
        // Look for `requires` on the PATH the hooks will get, which includes global [tools].
        let env = crate::system::package_plugin::bootstrap_plugin_env()
            .await
            .map_err(|err| format!("{err:#}"))?;
        if let Some(binary) = crate::system::package_plugin::missing_in_env(&config.requires, &env)
        {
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
            name: name.to_string(),
            backend: Backend::Plugin {
                plugin: Arc::new(VfoxPlugin::new(dir_name, path)),
                env,
            },
        })
    }

    fn vfox(plugin: &VfoxPlugin, env: &IndexMap<String, String>) -> vfox::Vfox {
        let (mut vfox, _) = plugin.vfox();
        // A system plugin lives outside the user's plugins directory, and vfox finds a plugin by
        // name inside `plugin_dir`.
        if let Some(dir) = plugin.plugin_path.parent() {
            vfox.plugin_dir = dir.to_path_buf();
        }
        vfox.set_tool_lookup(crate::system::package_plugin::bootstrap_tool_versions);
        vfox.cmd_env = Some(env.clone());
        vfox
    }

    /// The current value of each of the `asked` keys of `section` that has one. A plugin also
    /// gets the rest of the section, since the keys can depend on each other, and may return
    /// values nobody asked for.
    async fn read(
        &self,
        asked: &IndexMap<String, Json>,
        section: &SettingsSection,
    ) -> Result<IndexMap<String, Json>> {
        match &self.backend {
            Backend::Plugin { plugin, env } => {
                let ctx = SettingsReadContext {
                    keys: asked.keys().cloned().collect(),
                    declared: declared_for_lua(section),
                };
                let response = Self::vfox(plugin, env)
                    .settings_read(&plugin.name, ctx)
                    .await?;
                Ok(response.values)
            }
            Backend::Git(git) => git.read(asked),
            Backend::Host => Ok(host_settings::status(&host_settings_of(asked))
                .into_iter()
                .filter(|status| !matches!(status.state, host_settings::KeyState::Unknown(_)))
                .map(|status| {
                    let current = if status.is_set() {
                        status.desired
                    } else {
                        status.current
                    };
                    (status.key.to_string(), Json::String(current))
                })
                .collect()),
        }
    }

    /// Writes `changes`, the keys of `section` that differ, and returns the steps the user must
    /// take for them to apply.
    async fn write(&self, changes: &[KeyStatus], section: &SettingsSection) -> Result<Vec<String>> {
        match &self.backend {
            Backend::Plugin { plugin, env } => {
                let response = Self::vfox(plugin, env)
                    .settings_write(
                        &plugin.name,
                        SettingsWriteContext {
                            changes: changes
                                .iter()
                                .map(|status| SettingChange {
                                    key: status.key.clone(),
                                    from: status.current.clone(),
                                    to: status.declared.clone(),
                                })
                                .collect(),
                            declared: declared_for_lua(section),
                        },
                    )
                    .await?;
                Ok(response.follow_up)
            }
            Backend::Git(git) => {
                git.write(
                    changes
                        .iter()
                        .map(|status| (status.key.as_str(), &status.declared)),
                )?;
                Ok(vec![])
            }
            Backend::Host => {
                let declared = changes
                    .iter()
                    .map(|status| (status.key.clone(), status.declared.clone()))
                    .collect();
                host_settings::write(&host_settings_of(&declared))?;
                Ok(vec![])
            }
        }
    }

    /// Each declared key with its current value.
    pub async fn status(&self, section: &SettingsSection) -> Result<Vec<KeyStatus>> {
        if matches!(self.backend, Backend::Host) {
            return Ok(host_settings::status(&host_settings_of(&section.values))
                .into_iter()
                .map(|status| {
                    let current = match &status.state {
                        host_settings::KeyState::Set => Some(status.desired.clone()),
                        _ if status.current.is_empty() => None,
                        _ => Some(status.current.clone()),
                    };
                    KeyStatus {
                        key: status.key.to_string(),
                        declared: Json::String(status.desired),
                        current: current.map(Json::String),
                        secret: false,
                        unknown: match status.state {
                            host_settings::KeyState::Unknown(reason) => Some(reason),
                            _ => None,
                        },
                    }
                })
                .collect());
        }
        let current = self.read(&section.values, section).await?;
        Ok(section
            .values
            .iter()
            .map(|(key, declared)| KeyStatus {
                key: key.clone(),
                declared: declared.clone(),
                current: current.get(key).cloned(),
                secret: matches!(self.backend, Backend::Git(_)) && git_settings::is_secret(key),
                unknown: None,
            })
            .collect())
    }

    /// Writes the keys that differ, then reads them again to confirm the plugin wrote them.
    pub async fn apply(&self, section: &SettingsSection, dry_run: bool) -> Result<ApplyReport> {
        let (unknown, changed): (Vec<KeyStatus>, Vec<KeyStatus>) = self
            .status(section)
            .await?
            .into_iter()
            .filter(KeyStatus::differs)
            .partition(|status| status.unknown.is_some());
        // refuse before writing any key, so one that cannot be set leaves the rest as they were
        for status in &unknown {
            let reason = status.unknown.as_deref().unwrap_or_default();
            if !dry_run {
                bail!("{}: {}: {reason}", self.name, status.key);
            }
            warn!(
                "{}: would not set {} to {}: {reason}",
                self.name,
                status.key,
                status.declared_display()
            );
        }
        for status in &changed {
            info!(
                "{}{}: {} {} -> {}",
                if dry_run { "would set " } else { "" },
                self.name,
                status.key,
                status.current_display(),
                status.declared_display()
            );
        }
        if matches!(self.backend, Backend::Plugin { .. })
            && let Some(status) = changed.iter().find(|status| !fits_in_lua(&status.declared))
        {
            bail!(
                "{}: {} is {}, an integer Lua cannot hold exactly; settings plugins see numbers \
                 only up to 2^53",
                self.name,
                status.key,
                status.declared
            );
        }
        if dry_run || changed.is_empty() {
            return Ok(ApplyReport {
                changed,
                follow_up: vec![],
            });
        }
        let follow_up_items = self.write(&changed, section).await?;
        // The write may already have taken effect, so a retry would find nothing to change and
        // return no follow-up steps: keep them in any error from here on.
        let follow_up = follow_up_items
            .iter()
            .map(|item| format!("\n  follow-up: {item}"))
            .collect::<String>();
        let written = changed
            .iter()
            .map(|status| (status.key.clone(), status.declared.clone()))
            .collect();
        let after = match self.read(&written, section).await {
            Ok(after) => after,
            Err(err) if follow_up.is_empty() => return Err(err),
            Err(err) => {
                return Err(err.wrap_err(format!(
                    "{}: reading the settings back after writing them failed{follow_up}",
                    self.name
                )));
            }
        };
        for status in &changed {
            let current = after.get(&status.key);
            if !current.is_some_and(|current| same_value(current, &status.declared)) {
                let after = KeyStatus {
                    current: current.cloned(),
                    ..status.clone()
                };
                // Some changes show only after a step such as logging out; keep those steps.
                bail!(
                    "{}: {} is {} after writing {}{follow_up}",
                    self.name,
                    status.key,
                    after.current_display(),
                    status.declared_display()
                );
            }
        }
        Ok(ApplyReport {
            changed,
            follow_up: follow_up_items,
        })
    }
}

/// The `[bootstrap.settings.host]` values among `declared`.
fn host_settings_of(declared: &IndexMap<String, Json>) -> host_settings::HostSettings {
    let value = |key: &str| declared.get(key).and_then(Json::as_str).map(str::to_string);
    host_settings::HostSettings {
        hostname: value("hostname"),
        timezone: value("timezone"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tables_merge_key_by_key_and_flatten_to_dotted_keys() {
        let mut base: toml::Table = toml::from_str(
            r#"
            [appearance]
            blur = false
            size = 2
            [monitors]
            list = ["a"]
            "#,
        )
        .unwrap();
        let higher: toml::Table = toml::from_str(
            r#"
            [appearance]
            blur = true
            [monitors]
            list = ["b", "c"]
            "#,
        )
        .unwrap();
        mise_system::merge_settings_table(&mut base, higher);
        let values: IndexMap<_, _> = dotted_values(base).collect();
        assert_eq!(values["appearance.blur"], json!(true));
        assert_eq!(values["appearance.size"], json!(2));
        assert_eq!(values["monitors.list"], json!(["b", "c"]));
    }

    #[test]
    fn a_higher_nested_value_beats_a_lower_dotted_key() {
        let mut base = toml::Table::new();
        let lower: toml::Table = toml::from_str(
            r#"
            appearance = { size = 2 }
            "appearance.blur" = false
            "#,
        )
        .unwrap();
        let higher: toml::Table = toml::from_str("appearance = { blur = true }").unwrap();
        mise_system::merge_settings_table(&mut base, lower);
        mise_system::merge_settings_table(&mut base, higher);
        let values: IndexMap<_, _> = dotted_values(base).collect();
        assert_eq!(values["appearance.blur"], json!(true));
        assert_eq!(values["appearance.size"], json!(2));
        assert_eq!(values.len(), 2);
    }

    #[test]
    fn a_key_and_its_dotted_continuation_are_both_kept() {
        for keys in [
            "\"com.example\" = true\n\"com.example.overlay\" = false",
            "\"com.example.overlay\" = false\n\"com.example\" = true",
        ] {
            let mut base = toml::Table::new();
            mise_system::merge_settings_table(&mut base, toml::from_str(keys).unwrap());
            let values: IndexMap<_, _> = dotted_values(base).collect();
            assert_eq!(values["com.example"], json!(true));
            assert_eq!(values["com.example.overlay"], json!(false));
            assert_eq!(values.len(), 2);
        }
    }

    #[test]
    fn a_higher_empty_table_replaces_a_lower_value() {
        let table = |s: &str| -> toml::Table { toml::from_str(s).unwrap() };
        // as an included file under the one naming it, then that result over a global file
        let mut included = toml::Table::new();
        mise_system::merge_settings_table(&mut included, table("appearance = {}"));
        let mut base = table("appearance = false\nsize = 2");
        mise_system::merge_settings_table(&mut base, included);
        let values: IndexMap<_, _> = dotted_values(base).collect();
        assert_eq!(values.len(), 1);
        assert_eq!(values["size"], json!(2));
    }

    #[test]
    fn large_integers_compare_exactly() {
        let a = json!(9_007_199_254_740_992_i64);
        let b = json!(9_007_199_254_740_993_i64);
        assert!(!same_value(&a, &b));
        assert!(same_value(&b, &b));
        assert!(same_value(&json!(9_007_199_254_740_992.0_f64), &a));
        assert!(!same_value(&json!(9_007_199_254_740_992.0_f64), &b));
        assert!(!same_value(&json!(4.5), &json!(4)));
        assert!(same_value(&json!(u64::MAX), &json!(u64::MAX)));
    }

    #[test]
    fn integers_beyond_2_53_do_not_fit_in_lua() {
        assert!(fits_in_lua(&json!(9_007_199_254_740_992_i64)));
        assert!(fits_in_lua(&json!(-9_007_199_254_740_992_i64)));
        assert!(!fits_in_lua(&json!(9_007_199_254_740_993_i64)));
        assert!(!fits_in_lua(&json!([1, 9_007_199_254_740_993_i64])));
        assert!(!fits_in_lua(&json!(u64::MAX)));
        assert!(fits_in_lua(&json!(1e300)));
    }

    #[test]
    fn values_compare_by_type_and_numbers_by_value() {
        let status = KeyStatus {
            key: "size".into(),
            declared: json!(4),
            current: Some(json!("4")),
            secret: false,
            unknown: None,
        };
        assert!(status.differs());
        assert_eq!(status.state(), "differs");
        let unset = KeyStatus {
            current: None,
            ..status.clone()
        };
        assert!(unset.differs());
        assert_eq!(unset.current_display(), "(unset)");
        let secret = KeyStatus {
            secret: true,
            ..unset.clone()
        };
        assert_eq!(secret.current_display(), "(unset)");
        assert_eq!(secret.declared_display(), "(hidden)");
        let same = KeyStatus {
            current: Some(json!(4.0)),
            ..status
        };
        assert!(!same.differs());
        assert_eq!(same.state(), "set");
        let unknown = KeyStatus {
            unknown: Some("no zone".into()),
            ..same
        };
        assert!(unknown.differs());
        assert_eq!(unknown.state(), "unknown (no zone)");
    }

    #[test]
    fn dates_are_found_in_tables_and_arrays() {
        let table: toml::Table = toml::from_str(
            "a = 1\n[user]\nname = \"x\"\n[safe]\ndirectory = [\"/a\", 2024-01-01]\n",
        )
        .unwrap();
        assert_eq!(find_datetime("", &table).as_deref(), Some("safe.directory"));
        let table: toml::Table = toml::from_str("[user]\nname = \"x\"\n").unwrap();
        assert_eq!(find_datetime("", &table), None);
    }
}
