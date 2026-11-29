//! `[bootstrap.repeat.<name>]`: entries declared once and applied once per item of `for_each`.
//!
//! The entries stay raw TOML here: their keys and strings are templates over `repeat.item`
//! and `repeat.index`, so they cannot be checked until mise renders one copy per item. The
//! schema still describes each entry as the section it expands into.

use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::launchd::{LaunchdDaemonTomlConfig, LaunchdTomlConfig};
use crate::systemd::SystemdTomlConfig;
use crate::{account_tools, accounts, compose, managed_files, repos, services_common as services};

// The doc comments on these types are their descriptions in schema/mise.json.

/// entries declared once and applied once for each item of for_each; their keys and strings are templates that can use {{ repeat.item }} and {{ repeat.index }}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct RepeatTomlConfig {
    /// the items to repeat for: a number N (the items 1 to N), an array, or a template that renders to a number or a JSON array, such as "{{ bootstrap.host.vars.runners | default(value=1) }}"
    #[schemars(schema_with = "for_each_schema")]
    pub for_each: toml::Value,
    /// Managed system files keyed by absolute target path, one set per item
    #[serde(default)]
    #[schemars(with = "IndexMap<String, managed_files::ManagedFileTomlConfig>")]
    pub files: IndexMap<String, toml::Value>,
    /// Managed system directories keyed by absolute target path, one set per item
    #[serde(default)]
    #[schemars(with = "IndexMap<String, managed_files::ManagedDirectoryTomlConfig>")]
    pub directories: IndexMap<String, toml::Value>,
    /// System services keyed by service name, one set per item
    #[serde(default)]
    #[schemars(with = "IndexMap<String, services::ServiceTomlConfig>")]
    pub services: IndexMap<String, toml::Value>,
    /// Docker Compose projects keyed by project name, one set per item
    #[serde(default)]
    #[schemars(with = "IndexMap<String, compose::ComposeTomlConfig>")]
    pub compose: IndexMap<String, toml::Value>,
    /// git repositories keyed by target path, one set per item
    #[serde(default)]
    #[schemars(with = "IndexMap<String, repos::RepoTomlConfig>")]
    pub repos: IndexMap<String, toml::Value>,
    /// groups keyed by group name, one set per item
    #[serde(default)]
    #[schemars(with = "IndexMap<String, accounts::GroupTomlConfig>")]
    pub groups: IndexMap<String, toml::Value>,
    /// users keyed by user name, one set per item
    #[serde(default)]
    #[schemars(with = "IndexMap<String, accounts::UserTomlConfig>")]
    pub users: IndexMap<String, toml::Value>,
    /// tools installed as another account, keyed by account name, one set per item
    #[serde(default)]
    #[schemars(with = "IndexMap<String, account_tools::AccountToolsTomlConfig>")]
    pub tools: IndexMap<String, toml::Value>,
    /// macOS launchd agents and daemons, one set per item
    #[serde(default)]
    pub macos: RepeatMacosTomlConfig,
    /// Linux systemd user units, one set per item
    #[serde(default)]
    pub linux: RepeatLinuxTomlConfig,
}

/// macOS entries of a repeat block
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
pub struct RepeatMacosTomlConfig {
    /// macOS launchd agents and daemons, one set per item
    #[serde(default)]
    pub launchd: RepeatLaunchdTomlConfig,
}

/// launchd entries of a repeat block
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
pub struct RepeatLaunchdTomlConfig {
    /// macOS user LaunchAgents keyed by name, one set per item
    #[serde(default)]
    #[schemars(with = "IndexMap<String, LaunchdTomlConfig>")]
    pub agents: IndexMap<String, toml::Value>,
    /// macOS system LaunchDaemons keyed by name, one set per item; the label is dev.mise.<name>
    #[serde(default)]
    #[schemars(with = "IndexMap<String, LaunchdDaemonTomlConfig>")]
    pub daemons: IndexMap<String, toml::Value>,
}

/// Linux entries of a repeat block
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
pub struct RepeatLinuxTomlConfig {
    /// systemd user units, one set per item
    #[serde(default)]
    pub systemd: RepeatSystemdTomlConfig,
}

/// systemd entries of a repeat block
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
pub struct RepeatSystemdTomlConfig {
    /// systemd user services and timers keyed by name, one set per item
    #[serde(default)]
    #[schemars(with = "IndexMap<String, SystemdTomlConfig>")]
    pub units: IndexMap<String, toml::Value>,
}

impl RepeatTomlConfig {
    /// The entries as a `[bootstrap]` table, ready to render and parse once per item.
    pub fn body(&self) -> toml::Table {
        fn put(table: &mut toml::Table, key: &str, entries: &IndexMap<String, toml::Value>) {
            if !entries.is_empty() {
                let entries = entries
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                table.insert(key.into(), toml::Value::Table(entries));
            }
        }
        let mut body = toml::Table::new();
        put(&mut body, "files", &self.files);
        put(&mut body, "directories", &self.directories);
        put(&mut body, "services", &self.services);
        put(&mut body, "compose", &self.compose);
        put(&mut body, "repos", &self.repos);
        put(&mut body, "groups", &self.groups);
        put(&mut body, "users", &self.users);
        put(&mut body, "tools", &self.tools);
        let mut launchd = toml::Table::new();
        put(&mut launchd, "agents", &self.macos.launchd.agents);
        put(&mut launchd, "daemons", &self.macos.launchd.daemons);
        if !launchd.is_empty() {
            let mut macos = toml::Table::new();
            macos.insert("launchd".into(), toml::Value::Table(launchd));
            body.insert("macos".into(), toml::Value::Table(macos));
        }
        let mut systemd = toml::Table::new();
        put(&mut systemd, "units", &self.linux.systemd.units);
        if !systemd.is_empty() {
            let mut linux = toml::Table::new();
            linux.insert("systemd".into(), toml::Value::Table(systemd));
            body.insert("linux".into(), toml::Value::Table(linux));
        }
        body
    }
}

fn for_each_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "anyOf": [
            {"type": "integer", "minimum": 0},
            {"type": "array"},
            {"type": "string"}
        ]
    })
}
