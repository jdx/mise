//! `[bootstrap.repeat.<name>]`: entries declared once and applied once per item of `for_each`.
//!
//! The entries stay raw TOML here: their keys and strings are templates over `repeat.item`
//! and `repeat.index`, so they cannot be checked until mise renders one copy per item. For the
//! same reason the schema only says each entry is a table: a template such as
//! `group = "ci{{ repeat.item }}"` would fail the section's own patterns before it is rendered.

use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::Deserialize;

// The doc comments on these types are their descriptions in schema/mise.json.

/// entries declared once and applied once for each item of for_each; their keys and strings are templates that can use {{ repeat.item }} and {{ repeat.index }}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct RepeatTomlConfig {
    /// the items to repeat for: a number N (the items 1 to N), an array, or a template that renders to a number or a JSON array, such as "{{ bootstrap.host.vars.runners | default(value=1) }}"
    // Optional to serde so a block without it fails `mise bootstrap` when it expands, and only
    // warns in other commands, instead of rejecting the whole file for every command; required
    // in the schema. An `Option` is optional to serde without
    // `#[serde(default)]`, which would also stop schemars from marking it required.
    #[schemars(required, schema_with = "for_each_schema")]
    pub for_each: Option<toml::Value>,
    /// [bootstrap.files] entries keyed by target path, one set per item; keys and strings are templates
    #[serde(default)]
    #[schemars(schema_with = "entries")]
    pub files: IndexMap<String, toml::Value>,
    /// [bootstrap.directories] entries keyed by target path, one set per item; keys and strings are templates
    #[serde(default)]
    #[schemars(schema_with = "entries")]
    pub directories: IndexMap<String, toml::Value>,
    /// [bootstrap.services] entries keyed by service name, one set per item; keys and strings are templates
    #[serde(default)]
    #[schemars(schema_with = "entries")]
    pub services: IndexMap<String, toml::Value>,
    /// [bootstrap.compose] entries keyed by project name, one set per item; keys and strings are templates
    #[serde(default)]
    #[schemars(schema_with = "entries")]
    pub compose: IndexMap<String, toml::Value>,
    /// [bootstrap.repos] entries keyed by target path, one set per item; keys and strings are templates
    #[serde(default)]
    #[schemars(schema_with = "entries")]
    pub repos: IndexMap<String, toml::Value>,
    /// [bootstrap.groups] entries keyed by group name, one set per item; keys and strings are templates
    #[serde(default)]
    #[schemars(schema_with = "entries")]
    pub groups: IndexMap<String, toml::Value>,
    /// [bootstrap.users] entries keyed by user name, one set per item; keys and strings are templates
    #[serde(default)]
    #[schemars(schema_with = "entries")]
    pub users: IndexMap<String, toml::Value>,
    /// [bootstrap.tools] entries keyed by account name, one set per item; keys and strings are templates
    #[serde(default)]
    #[schemars(schema_with = "entries")]
    pub tools: IndexMap<String, toml::Value>,
    /// [bootstrap.settings] plugin tables, one set per item, with templates in keys and strings
    #[serde(default)]
    #[schemars(schema_with = "entries")]
    pub settings: IndexMap<String, toml::Value>,
    /// [bootstrap.packages] entries keyed by package name, with templates in keys and strings
    #[serde(default)]
    #[schemars(schema_with = "packages")]
    pub packages: IndexMap<String, toml::Value>,
    /// macOS launchd agents and daemons, one set per item
    #[serde(default)]
    pub macos: RepeatMacosTomlConfig,
    /// Linux systemd user units, one set per item
    #[serde(default)]
    pub linux: RepeatLinuxTomlConfig,
    // Blocks of the same name from included files, expanded after this one; their copies fill
    // in keys this block and the file do not declare, as included entries do.
    #[serde(skip)]
    #[schemars(skip)]
    pub included: Vec<RepeatTomlConfig>,
    // How far below the declaring file this block's include is: 0 for the file's own, and each
    // include merged below adds one. Blocks expand in this order, so a higher-priority file's
    // copies win.
    #[serde(skip)]
    #[schemars(skip)]
    pub rank: u32,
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
    /// [bootstrap.macos.launchd.agents] entries keyed by name, one set per item; keys and strings are templates
    #[serde(default)]
    #[schemars(schema_with = "entries")]
    pub agents: IndexMap<String, toml::Value>,
    /// [bootstrap.macos.launchd.daemons] entries keyed by name, one set per item; the label is dev.mise.<name>, and keys and strings are templates
    #[serde(default)]
    #[schemars(schema_with = "entries")]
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
    /// [bootstrap.linux.systemd.units] entries keyed by name, one set per item; keys and strings are templates
    #[serde(default)]
    #[schemars(schema_with = "entries")]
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
        put(&mut body, "settings", &self.settings);
        put(&mut body, "packages", &self.packages);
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

/// Entries keyed by a template, each a table of the section's keys.
fn entries(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "object",
        "additionalProperties": {"type": "object"}
    })
}

fn packages(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "object",
        "additionalProperties": {"anyOf": [{"type": "string"}, {"type": "object"}]}
    })
}

fn for_each_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "anyOf": [
            {"type": "integer", "minimum": 0, "maximum": 1000},
            {"type": "array", "maxItems": 1000},
            {"type": "string"}
        ]
    })
}
