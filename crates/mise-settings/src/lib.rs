//! mise's settings: the types generated from `settings.toml` and the
//! process-wide cache that [`Settings::get`] reads.
//!
//! Loading settings means discovering config files, checking trust, and
//! rendering templates, all of which live in mise itself. mise registers that
//! loader once at startup with [`set_loader`]; [`Settings::try_get`] returns the
//! cached value or runs the loader. Keeping only the types and the cache here
//! lets lower-level crates read settings without depending on mise's config
//! system.

use confique::Config;
use confique::env::parse::{list_by_colon, list_by_comma};
use indexmap::{IndexMap, indexmap};
use itertools::Itertools;
use jdx_err::{Result, bail};
use serde::ser::Error;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeSet, HashSet};
use std::env::consts::{ARCH, OS};
use std::fmt::{Display, Formatter};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::LazyLock as Lazy;
use std::sync::{Arc, OnceLock, RwLock};

// settings are generated from settings.toml in the project root
// make sure you run `mise run render` after updating settings.toml
mod paranoid;
pub use paranoid::{Paranoid, ParanoidCategory};

include!(concat!(env!("OUT_DIR"), "/settings.rs"));

pub enum SettingsType {
    Bool,
    String,
    Integer,
    Duration,
    Path,
    Url,
    ListString,
    ListPath,
    SetString,
    IndexMap,
    BoolOrString,
    BoolOrList,
}

pub struct SettingsMeta {
    // pub key: String,
    pub type_: SettingsType,
    pub description: &'static str,
    pub env: Option<&'static str>,
    pub deprecated: Option<&'static str>,
    pub deprecated_warn_at: Option<&'static str>,
    pub deprecated_remove_at: Option<&'static str>,
    pub global_only: bool,
    /// Consumed before config files are read, so a value in one can never apply.
    pub env_only: bool,
    /// Early-init: read only from `miserc.toml` files and the environment, never from a config
    /// file, because it decides which config files load.
    pub rc: bool,
}

#[derive(
    Debug,
    Clone,
    Copy,
    Serialize,
    Deserialize,
    Default,
    strum::EnumString,
    strum::Display,
    strum::VariantNames,
    PartialEq,
    Eq,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SettingsStatusMissingTools {
    /// never show the warning
    Never,
    /// hide this warning if the user hasn't installed at least 1 version of the tool before
    #[default]
    IfOtherVersionsInstalled,
    /// always show the warning if tools are missing
    Always,
}

#[derive(
    Debug,
    Clone,
    Copy,
    Serialize,
    Deserialize,
    Default,
    strum::EnumString,
    strum::Display,
    PartialEq,
    Eq,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum NpmPackageManager {
    #[default]
    Auto,
    Npm,
    Aube,
    AubeCli,
    Bun,
    Pnpm,
}

#[derive(
    Debug,
    Clone,
    Copy,
    Serialize,
    Deserialize,
    Default,
    strum::EnumString,
    strum::Display,
    PartialEq,
    Eq,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SystemDepsMode {
    /// prompt to install missing plugin system dependencies (falls back to `warn` non-interactively)
    #[default]
    Prompt,
    /// install missing plugin system dependencies without prompting
    Auto,
    /// print missing plugin system dependencies and continue
    Warn,
    /// skip the plugin system dependency check
    Ignore,
}

/// What `[bootstrap.packages]` does with a `dnf:` package on an ostree-booted host.
#[derive(
    Debug,
    Clone,
    Copy,
    Serialize,
    Deserialize,
    Default,
    strum::EnumString,
    strum::Display,
    PartialEq,
    Eq,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SystemPackagesOstree {
    /// refuse to change packages and explain why
    #[default]
    Error,
    /// layer the packages with `rpm-ostree install`, which takes effect on the next boot
    Layer,
}

pub use mise_config::task::TaskOutput;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PythonUvVenvAuto {
    #[default]
    Off,
    Source,
    CreateSource,
    LegacyTrue,
}

impl PythonUvVenvAuto {
    pub fn should_source(self) -> bool {
        matches!(self, Self::Source | Self::CreateSource | Self::LegacyTrue)
    }

    pub fn should_create(self) -> bool {
        matches!(self, Self::CreateSource | Self::LegacyTrue)
    }

    /// `true`, which mise deprecated in favor of `"create|source"`. mise warns when a
    /// loaded setting still uses it.
    pub fn is_legacy_true(self) -> bool {
        matches!(self, Self::LegacyTrue)
    }
}

impl<'de> Deserialize<'de> for PythonUvVenvAuto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::{self, Visitor};
        use std::fmt;

        struct PythonUvVenvAutoVisitor;

        impl<'de> Visitor<'de> for PythonUvVenvAutoVisitor {
            type Value = PythonUvVenvAuto;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a boolean, \"source\", or \"create|source\"")
            }

            fn visit_bool<E>(self, value: bool) -> Result<PythonUvVenvAuto, E>
            where
                E: de::Error,
            {
                Ok(if value {
                    PythonUvVenvAuto::LegacyTrue
                } else {
                    PythonUvVenvAuto::Off
                })
            }

            fn visit_str<E>(self, value: &str) -> Result<PythonUvVenvAuto, E>
            where
                E: de::Error,
            {
                let normalized = value.trim().to_ascii_lowercase();
                match normalized.as_str() {
                    "source" => Ok(PythonUvVenvAuto::Source),
                    "create|source" => Ok(PythonUvVenvAuto::CreateSource),
                    "true" | "yes" | "1" => self.visit_bool(true),
                    "false" | "no" | "0" => self.visit_bool(false),
                    _ => Err(E::invalid_value(de::Unexpected::Str(value), &self)),
                }
            }

            fn visit_string<E>(self, value: String) -> Result<PythonUvVenvAuto, E>
            where
                E: de::Error,
            {
                self.visit_str(&value)
            }
        }

        deserializer.deserialize_any(PythonUvVenvAutoVisitor)
    }
}

impl serde::Serialize for PythonUvVenvAuto {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            PythonUvVenvAuto::Off => serializer.serialize_bool(false),
            PythonUvVenvAuto::LegacyTrue => serializer.serialize_bool(true),
            PythonUvVenvAuto::Source => serializer.serialize_str("source"),
            PythonUvVenvAuto::CreateSource => serializer.serialize_str("create|source"),
        }
    }
}

/// A setting that turns on automatic updates: `false`, `true` to check every
/// matching `check_duration`, or its own check interval such as `"6h"`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AutoUpdate {
    #[default]
    Off,
    On,
    Every(String),
}

impl AutoUpdate {
    pub fn is_on(&self) -> bool {
        !matches!(self, Self::Off)
    }

    /// The check interval it sets itself, which overrides `check_duration`.
    pub fn interval(&self) -> Option<&str> {
        match self {
            Self::Every(interval) => Some(interval),
            Self::Off | Self::On => None,
        }
    }
}

impl From<bool> for AutoUpdate {
    fn from(value: bool) -> Self {
        if value { Self::On } else { Self::Off }
    }
}

impl<'de> Deserialize<'de> for AutoUpdate {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::{self, Visitor};
        use std::fmt;

        struct AutoUpdateVisitor;

        impl<'de> Visitor<'de> for AutoUpdateVisitor {
            type Value = AutoUpdate;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a boolean or a duration such as \"6h\"")
            }

            fn visit_bool<E>(self, value: bool) -> Result<AutoUpdate, E>
            where
                E: de::Error,
            {
                Ok(value.into())
            }

            fn visit_str<E>(self, value: &str) -> Result<AutoUpdate, E>
            where
                E: de::Error,
            {
                let value = value.trim();
                match value.to_ascii_lowercase().as_str() {
                    "true" | "yes" | "y" | "on" | "1" => self.visit_bool(true),
                    "false" | "no" | "n" | "off" | "0" | "" => self.visit_bool(false),
                    _ => Ok(AutoUpdate::Every(value.to_string())),
                }
            }

            fn visit_string<E>(self, value: String) -> Result<AutoUpdate, E>
            where
                E: de::Error,
            {
                self.visit_str(&value)
            }
        }

        deserializer.deserialize_any(AutoUpdateVisitor)
    }
}

impl serde::Serialize for AutoUpdate {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            AutoUpdate::Off => serializer.serialize_bool(false),
            AutoUpdate::On => serializer.serialize_bool(true),
            AutoUpdate::Every(interval) => serializer.serialize_str(interval),
        }
    }
}

fn remove_empty_nested_settings(table: &mut toml::Table, prefix: &str) {
    table.retain(|key, value| {
        let path = if prefix.is_empty() {
            key.to_string()
        } else {
            format!("{prefix}.{key}")
        };
        let Some(child) = value.as_table_mut() else {
            return true;
        };
        remove_empty_nested_settings(child, &path);
        !child.is_empty() || SETTINGS_META.contains_key(path.as_str())
    });
}

/// Whether a setting or environment variable named `name` holds a credential,
/// judged by the shape of the name: it ends in `_token`, `_key`, `_secret` or
/// `_password`, in any case (`task.cache.remote_token`, `sops.age_key`,
/// `MISE_FORGEJO_TOKEN`). Deciding by shape rather than by a list keeps a
/// credential added later hidden by default. Names that hold a path, a flag or
/// a command (`age_key_file`, `gh_cli_tokens`) do not match.
pub fn is_secret_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["_token", "_key", "_secret", "_password"]
        .iter()
        .any(|suffix| name.ends_with(suffix))
}

/// Replace secret values in a serialized settings table: every string value,
/// at any depth, whose key [`is_secret_name`].
pub fn redact_settings_table(table: &mut toml::Table) {
    for (key, value) in table.iter_mut() {
        match value {
            toml::Value::Table(nested) => redact_settings_table(nested),
            toml::Value::String(s) if is_secret_name(key) => *s = "[redacted]".to_string(),
            _ => {}
        }
    }
}

pub type SettingsPartial = <Settings as Config>::Layer;

impl Display for Settings {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match toml::to_string_pretty(self) {
            Ok(s) => write!(f, "{s}"),
            Err(e) => Err(std::fmt::Error::custom(e)),
        }
    }
}

/// A credential for one host of [`http.credentials`](Settings): what to run or ask
/// for the secret, and how to send it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpCredential {
    /// Shell command that prints the secret on stdout.
    #[serde(default)]
    pub command: Option<String>,
    /// Ask `git credential fill` for the host.
    #[serde(default)]
    pub git_credentials: bool,
    /// How the secret is sent. `bearer` for a `command`, `basic` for `git_credentials`, by default.
    #[serde(default)]
    pub scheme: Option<HttpCredentialScheme>,
    /// With `basic` and a `command`: the user name, so the command prints only the password.
    #[serde(default)]
    pub username: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HttpCredentialScheme {
    Bearer,
    Basic,
}

/// String settings that accept only the choices their settings.toml `enum` lists.
///
/// mise matches these against fixed values, so an unknown one is rejected when
/// settings load ([`Settings::validate_string_choices`]) and before
/// `mise settings set` writes it ([`validate_setting_choice`]).
pub const STRICT_CHOICE_SETTINGS: &[&str] =
    &["lockfile_mode", "status.missing_tools", "windows_shim_mode"];

/// Reject `value` for `key` when `key` is one of [`STRICT_CHOICE_SETTINGS`] and
/// `value` is not one of its [`setting_choices`].
pub fn validate_setting_choice(key: &str, value: &str) -> Result<()> {
    if STRICT_CHOICE_SETTINGS.contains(&key) {
        validate_setting_enum_values(key, [value], setting_choices(key))?;
    }
    Ok(())
}

impl SettingsStatus {
    /// Loaded settings are checked by [`Settings::validate_string_choices`], so the
    /// default only covers settings that were built without loading.
    pub fn missing_tools(&self) -> SettingsStatusMissingTools {
        SettingsStatusMissingTools::from_str(&self.missing_tools).unwrap_or_default()
    }
}

/// Deserialize a string to a boolean, accepting "false", "no", "0"
/// and their case-insensitive variants as `false`. Any other value (incl. "") is considered `true`.
fn bool_string<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    match s.to_lowercase().as_str() {
        "" | "false" | "no" | "0" => Ok(false),
        _ => Ok(true),
    }
}

/// Deserialize one path or a list of paths, so a setting that took a single path can take several
/// without breaking the configs that already name one.
fn path_or_paths<'de, D>(deserializer: D) -> Result<Vec<PathBuf>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(PathBuf),
        Many(Vec<PathBuf>),
    }
    Ok(match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(path) => vec![path],
        OneOrMany::Many(paths) => paths,
    })
}

fn set_by_comma<T, C>(input: &str) -> Result<C, <T as FromStr>::Err>
where
    T: FromStr + Eq + Ord,
    C: FromIterator<T>,
{
    input
        .split(',')
        // Filter out empty strings
        .filter_map(|s| {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                Some(T::from_str(trimmed))
            } else {
                None
            }
        })
        // collect into BTreeSet to remove duplicates
        .collect::<Result<BTreeSet<_>, _>>()
        .map(|set| set.into_iter().collect())
}

fn validate_setting_enum_values<'a>(
    name: &str,
    values: impl IntoIterator<Item = &'a str>,
    allowed: &[&str],
) -> Result<()> {
    if let Some(invalid) = values.into_iter().find(|value| !allowed.contains(value)) {
        bail!(
            "invalid {name} value {invalid:?}; expected one of: {}",
            allowed.join(", ")
        );
    }
    Ok(())
}

fn normalize_tool_names(tools: &BTreeSet<String>) -> BTreeSet<String> {
    tools
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .map(|t| mise_config::tools::unalias_backend(t).into_owned())
        .collect()
}

/// Parse URL replacements from JSON string format
/// Expected format: {"source_domain": "replacement_domain", ...}
pub fn parse_url_replacements(input: &str) -> Result<IndexMap<String, String>, serde_json::Error> {
    serde_json::from_str(input)
}

/// Parse `task.lock_pools` from an environment variable: either the JSON object
/// `{"cpu":"8"}` or the shorter `cpu=8,gpu=1`.
pub fn parse_lock_pools(input: &str) -> Result<IndexMap<String, String>, std::io::Error> {
    let invalid = |msg: String| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg);
    let input = input.trim();
    if input.starts_with('{') {
        return serde_json::from_str(input).map_err(|e| invalid(e.to_string()));
    }
    let mut pools = IndexMap::new();
    for entry in input.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let Some((name, slots)) = entry.split_once('=') else {
            return Err(invalid(format!(
                "expected NAME=SLOTS, such as cpu=8, not {entry:?}"
            )));
        };
        pools.insert(name.trim().to_string(), slots.trim().to_string());
    }
    Ok(pools)
}

/// Parse a path list from an environment variable using the OS-native path
/// separator (`:` on Unix, `;` on Windows). This correctly handles Windows
/// absolute paths whose drive letters contain `:` (e.g. `C:\foo`).
fn list_by_os_path_separator<C>(input: &str) -> Result<C, std::convert::Infallible>
where
    C: FromIterator<PathBuf>,
{
    Ok(std::env::split_paths(input)
        .filter(|p| !p.as_os_str().is_empty())
        .collect())
}

/// A feature gated by the experimental setting.
#[derive(Debug)]
pub struct ExperimentalDisabled(pub String);

impl Display for ExperimentalDisabled {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} is experimental. Enable it with `mise settings experimental=true`",
            self.0
        )
    }
}

impl std::error::Error for ExperimentalDisabled {}

mod accessors;
mod cache;
pub use cache::{Loader, clear, is_loaded, last_cached, load_defaults, set_loader, store};

#[cfg(test)]
mod tests;
