use crate::config::config_file::mise_toml::MiseToml;
use crate::config::settings::{SETTINGS_META, SettingsType};
use crate::file::display_path;
use crate::toml::dedup_toml_array;
use jdx_err::bail;
use std::path::PathBuf;

/// Set a value in one mise TOML file
///
/// Edits the highest-precedence loaded TOML file by default, which may be an
/// environment-specific override. Use `--file` to select an existing project file,
/// or `--global`/`--system` to edit or create those config files.
///
/// This edits configuration without installing tools. Use `mise use` to install and
/// select a version together. For environment variables and settings, `mise set`
/// and `mise settings set` are shorter, but they choose their file differently:
/// `mise set` writes the nearest `mise.toml`, and `mise settings set` writes the
/// global config unless you pass `--local`.
///
/// Known settings use their declared type; boolean settings accept `true`,
/// `false`, `yes`, `no`, `1`, and `0`. For other keys, `true` and `false` become
/// booleans and every other value is stored as a string. Use `--type bool` to
/// store `yes`, `no`, `1` or `0` as a boolean, `--type string` to store `true`
/// or `false` as text, and `--type integer` for a number.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example("mise config set tools.python 3.13", help = "Request python 3.13"),
    example(
        "mise config set env.NODE_ENV production",
        help = "Set an environment variable"
    ),
    example(
        "mise config set settings.jobs 4",
        help = "Settings get their declared type, here an integer"
    ),
    example(
        "mise config set settings.disable_tools node,rust",
        help = "List settings take comma-separated values"
    ),
    example(
        "mise config set --append env._.path ~/.local/bin",
        help = "Add a PATH entry unless it is already there"
    ),
    example(
        "mise config set --remove env._.path ~/.local/bin",
        help = "Remove that PATH entry"
    ),
    example(
        "mise config set -g settings.experimental true",
        help = "Edit the global config"
    ),
    verbatim_doc_comment
)]
pub(super) struct ConfigSet {
    /// Dotted key path to set, such as `tools.python`
    ///
    /// Quote a key with a dot in its name as TOML does, inside shell quotes:
    /// `'tasks."build.sh"'`. Unquoted, `tasks.build.sh` still finds the task `build.sh` when
    /// there is no key `build` in the way.
    #[usage(complete = complete_key)]
    pub key: String,

    /// The value to set the key to (optional if provided as KEY=VALUE)
    pub value: Option<String>,

    /// Config file to edit, or a directory whose config file to edit
    ///
    /// For a directory, mise edits the TOML config file already there, such as
    /// `.mise.toml`, or `mise.toml` when there is none. Defaults to the
    /// highest-precedence loaded TOML file other than the global override files.
    #[usage(short, long, visible_alias = "path", value_hint = usage_rs::ValueHint::AnyPath)]
    pub file: Option<PathBuf>,

    /// Edit the global config file
    #[usage(long, short = 'g', conflicts = ["file", "system"])]
    pub global: bool,

    /// Edit the global override file, `config.override.toml`
    #[usage(long = "override", conflicts = ["file", "global", "system"])]
    pub override_file: bool,

    /// Edit the system config file
    #[usage(long, conflicts = ["file", "global"])]
    pub system: bool,

    /// Append the value to a list without duplicating an existing entry
    #[usage(long, conflicts = "remove")]
    pub append: bool,

    /// Remove the value from an existing list
    #[usage(long, conflicts = "append")]
    pub remove: bool,

    /// TOML type to store the value as; inferred from the value by default
    #[usage(value_enum, short, long, default = "infer")]
    pub type_: TomlValueTypes,
}

#[derive(usage_rs::ValueEnum, Default, Clone, Debug)]
pub(super) enum TomlValueTypes {
    #[default]
    Infer,
    #[usage()]
    String,
    #[usage()]
    Integer,
    #[usage()]
    Float,
    #[usage()]
    Bool,
    #[usage()]
    List,
    #[usage()]
    Set,
}

fn complete_key(
    partial: &<ConfigSet as usage_rs::spec::CommandArgs>::Partial,
    ctx: &usage_rs::complete::CompleteCtx<'_>,
) -> Vec<usage_rs::complete::Candidate<'static>> {
    super::keys::complete(
        ctx,
        partial.file.as_deref(),
        partial.global,
        partial.system,
        partial.override_file,
    )
}

impl ConfigSet {
    pub(super) fn run(self) -> jdx_err::Result<()> {
        let (full_key, value) = match self.value {
            Some(v) => (self.key, v),
            None => {
                let (k, v) = self.key.split_once('=').ok_or_else(|| {
                    jdx_err::err!(
                        "Usage: mise config set <KEY>=<VALUE> or mise config set <KEY> <VALUE>"
                    )
                })?;
                (k.to_string(), v.to_string())
            }
        };
        let file = super::target_file(
            self.file,
            self.global,
            self.system,
            self.override_file,
            false,
        )?;
        let Some(file) = file else {
            bail!("No mise.toml file found");
        };
        if !file.to_string_lossy().ends_with(".toml") {
            bail!(
                "config set requires a TOML config file, but {} is not TOML",
                display_path(&file)
            );
        }
        let may_create = self.global || self.system || self.override_file;
        if !file.exists() && !may_create {
            bail!("config file not found: {}", display_path(&file));
        }
        let _lock = crate::config::config_file::lock_for_edit(&file)?;
        let raw = match crate::file::read_config_to_string_if_exists(&file)? {
            Some(raw) => raw,
            None if may_create => String::new(),
            None => bail!("config file not found: {}", display_path(&file)),
        };
        let mut config: toml_edit::DocumentMut = raw
            .parse::<toml_edit::DocumentMut>()
            .map_err(|err| crate::config::config_file::diagnostic::hide_in_safe_mode(err, &file))?;
        let parts = super::keys::rejoin(super::keys::split_keys(&full_key), |path| {
            path.iter()
                .try_fold(config.as_item(), |item, k| item.get(k))
                .is_some()
        });
        // The decoded keys, not the key as typed, say what is being set: `settings."jobs"` is
        // the `jobs` setting.
        let setting =
            (parts.first().map(String::as_str) == Some("settings")).then(|| parts[1..].join("."));
        let is_paranoid = setting.as_deref() == Some("paranoid");
        let in_tools = parts.first().map(String::as_str) == Some("tools");
        let mut container = config.as_item_mut();
        let last_key = parts.last().unwrap();
        for (idx, part) in parts.iter().take(parts.len() - 1).enumerate() {
            container = container
                .as_table_like_mut()
                .ok_or_else(|| {
                    jdx_err::err!(
                        "cannot set '{full_key}': '{}' is already set to a non-table value",
                        parts[..idx].join(".")
                    )
                })?
                .entry(part.as_str())
                .or_insert({
                    let mut t = toml_edit::Table::new();
                    t.set_implicit(true);
                    toml_edit::Item::Table(t)
                });
            // if the key is a tool with a simple value, we want to convert it to an inline table preserving the version
            let is_simple_tool_version = in_tools && idx == 1 && !container.is_table_like();
            if is_simple_tool_version {
                let mut inline_table = toml_edit::InlineTable::new();
                inline_table.insert("version", container.as_value().unwrap().clone());
                *container = toml_edit::Item::Value(toml_edit::Value::InlineTable(inline_table));
            }
        }

        // A setting that takes a bool or a string reads yes/no/1/0 as booleans itself, so
        // storing them as booleans keeps their meaning.
        let infer_bool_or_string = |value: &str| match value {
            "true" | "yes" | "1" => TomlValueTypes::Bool,
            "false" | "no" | "0" => TomlValueTypes::Bool,
            _ => TomlValueTypes::String,
        };
        let infer_bool_or_list = |value: &str| match mise_settings::Paranoid::bool_spelling(value) {
            Some(_) => TomlValueTypes::Bool,
            None => TomlValueTypes::Set,
        };
        let type_to_use = match self.type_ {
            TomlValueTypes::Infer => {
                let expected_type = setting.as_deref().and_then(|key| SETTINGS_META.get(key));
                match expected_type {
                    Some(meta) => match meta.type_ {
                        SettingsType::Bool => TomlValueTypes::Bool,
                        SettingsType::BoolOrString => infer_bool_or_string(&value),
                        SettingsType::BoolOrList => infer_bool_or_list(&value),
                        SettingsType::String => TomlValueTypes::String,
                        SettingsType::Integer => TomlValueTypes::Integer,
                        SettingsType::Duration => TomlValueTypes::String,
                        SettingsType::Path => TomlValueTypes::String,
                        SettingsType::Url => TomlValueTypes::String,
                        SettingsType::ListString => TomlValueTypes::List,
                        SettingsType::ListPath => TomlValueTypes::List,
                        SettingsType::SetString => TomlValueTypes::Set,
                        SettingsType::IndexMap => TomlValueTypes::String,
                    },
                    None => infer_unknown_key(&value),
                }
            }
            _ => self.type_,
        };

        // Settings load rejects an unknown category, which would fail every later command.
        if is_paranoid {
            value
                .replace("[]", "")
                .parse::<mise_settings::Paranoid>()
                .map_err(|err| jdx_err::err!(err))?;
        }
        let value = match type_to_use {
            TomlValueTypes::String => toml_edit::value(value),
            TomlValueTypes::Integer => toml_edit::value(value.parse::<i64>()?),
            TomlValueTypes::Float => toml_edit::value(value.parse::<f64>()?),
            TomlValueTypes::Bool => toml_edit::value(match parse_bool(&value) {
                Ok(value) => value,
                Err(err) if is_paranoid => {
                    mise_settings::Paranoid::bool_spelling(&value).ok_or(err)?
                }
                Err(err) => return Err(err),
            }),
            TomlValueTypes::List => {
                let mut list = toml_edit::Array::new();
                for item in value.split(',').map(|s| s.trim()) {
                    list.push(item);
                }
                toml_edit::Item::Value(toml_edit::Value::Array(list))
            }
            TomlValueTypes::Set => {
                let mut set = toml_edit::Array::new();
                let value = value.trim();
                if value != "[]" {
                    for item in value.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
                        set.push(item);
                    }
                }
                toml_edit::Item::Value(toml_edit::Value::Array(dedup_toml_array(&set)))
            }
            TomlValueTypes::Infer => bail!("Type not found"),
        };

        let table = container.as_table_like_mut().ok_or_else(|| {
            jdx_err::err!(
                "cannot set '{full_key}': '{}' is already set to a non-table value",
                parts[..parts.len() - 1].join(".")
            )
        })?;
        if self.append {
            append_value(table, last_key, value)?;
        } else if self.remove {
            remove_value(table, last_key, &value)?;
        } else {
            table.insert(last_key, value);
        }

        let raw = config.to_string();
        ensure_within_limit(&file, &raw)?;
        MiseToml::from_str(&raw, &file)?;
        let destination = crate::config::config_file::checked_write_destination(&file)?;
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&destination, raw)?;
        Ok(())
    }
}

/// Refuse an edit that would leave `file` larger than mise reads from a config file, which
/// would fail every later command that loads it, `mise config set` included.
fn ensure_within_limit(file: &std::path::Path, raw: &str) -> jdx_err::Result<()> {
    if raw.len() as u64 > crate::file::CONFIG_FILE_LIMIT {
        bail!(
            "not writing {}: it would be larger than {} MiB, the most mise reads from a config file",
            display_path(file),
            crate::file::CONFIG_FILE_LIMIT / 1024 / 1024
        );
    }
    Ok(())
}

/// Infer the type of a key that is not a setting, such as `env.PORT` or a task's env.
///
/// Only the TOML literals `true` and `false` become booleans. Anything else, including `yes`,
/// `no`, `1`, and `0`, stays a string: `env.DEBUG = false` unsets `DEBUG` and `env.PORT = true`
/// exports `PORT=true`, so reading those spellings as booleans would change what they mean.
fn infer_unknown_key(value: &str) -> TomlValueTypes {
    match value {
        "true" | "false" => TomlValueTypes::Bool,
        _ => TomlValueTypes::String,
    }
}

/// Parse a boolean the way settings read one from the environment: `true`/`yes`/`1` and
/// `false`/`no`/`0`, ignoring case and surrounding whitespace.
fn parse_bool(value: &str) -> jdx_err::Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" => Ok(true),
        "false" | "no" | "0" => Ok(false),
        _ => bail!("invalid boolean '{value}': expected true, false, yes, no, 1, or 0"),
    }
}

fn values(item: toml_edit::Item) -> jdx_err::Result<Vec<toml_edit::Value>> {
    match item {
        toml_edit::Item::Value(toml_edit::Value::Array(array)) => Ok(array.into_iter().collect()),
        toml_edit::Item::Value(value) => Ok(vec![value]),
        _ => bail!("collection updates require scalar or array values"),
    }
}

fn values_equal(left: &toml_edit::Value, right: &toml_edit::Value) -> bool {
    if let (Some(left), Some(right)) = (left.as_str(), right.as_str()) {
        return left == right;
    }
    if let (Some(left), Some(right)) = (left.as_integer(), right.as_integer()) {
        return left == right;
    }
    if let (Some(left), Some(right)) = (left.as_float(), right.as_float()) {
        return left == right;
    }
    if let (Some(left), Some(right)) = (left.as_bool(), right.as_bool()) {
        return left == right;
    }
    if let (Some(left), Some(right)) = (left.as_datetime(), right.as_datetime()) {
        return left == right;
    }
    left.to_string().trim() == right.to_string().trim()
}

fn append_value(
    table: &mut dyn toml_edit::TableLike,
    key: &str,
    value: toml_edit::Item,
) -> jdx_err::Result<()> {
    let additions = values(value)?;
    let Some(existing) = table.get_mut(key) else {
        let mut array = toml_edit::Array::new();
        for value in additions {
            array.push(value);
        }
        table.insert(key, toml_edit::value(array));
        return Ok(());
    };
    if !existing.is_array() {
        let original = existing.as_value().cloned().ok_or_else(|| {
            jdx_err::err!("cannot append to '{key}': value is not scalar or array")
        })?;
        let mut array = toml_edit::Array::new();
        array.push(original);
        *existing = toml_edit::value(array);
    }
    let array = existing
        .as_array_mut()
        .expect("scalar values were converted to arrays");
    for value in additions {
        if !array.iter().any(|existing| values_equal(existing, &value)) {
            array.push(value);
        }
    }
    Ok(())
}

fn remove_value(
    table: &mut dyn toml_edit::TableLike,
    key: &str,
    value: &toml_edit::Item,
) -> jdx_err::Result<()> {
    let removals = values(value.clone())?;
    let Some(existing) = table.get_mut(key) else {
        return Ok(());
    };
    if let Some(array) = existing.as_array_mut() {
        array.retain(|existing| !removals.iter().any(|value| values_equal(value, existing)));
        if array.is_empty() {
            table.remove(key);
        }
    } else if existing
        .as_value()
        .is_some_and(|existing| removals.iter().any(|value| values_equal(value, existing)))
    {
        table.remove(key);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{TomlValueTypes, ensure_within_limit, infer_unknown_key, parse_bool};
    use crate::file::CONFIG_FILE_LIMIT;

    #[test]
    fn edits_that_outgrow_the_config_file_limit_are_refused() {
        let file = std::path::Path::new("mise.toml");
        let at_limit = "a".repeat(CONFIG_FILE_LIMIT as usize);
        ensure_within_limit(file, &at_limit).unwrap();
        let err = ensure_within_limit(file, &format!("{at_limit}a")).unwrap_err();
        assert!(err.to_string().contains("larger than 16 MiB"), "{err}");
    }

    #[test]
    fn parse_bool_accepts_the_spellings_settings_accept() {
        for value in ["true", "yes", "1", "TRUE", " Yes "] {
            assert!(parse_bool(value).unwrap(), "{value}");
        }
        for value in ["false", "no", "0", "False", "NO "] {
            assert!(!parse_bool(value).unwrap(), "{value}");
        }
        for value in ["", "on", "2", "maybe"] {
            assert!(parse_bool(value).is_err(), "{value}");
        }
    }

    #[test]
    fn unknown_keys_only_infer_literal_booleans() {
        for value in ["true", "false"] {
            assert!(
                matches!(infer_unknown_key(value), TomlValueTypes::Bool),
                "{value}"
            );
        }
        for value in ["yes", "no", "1", "0", "TRUE", "False"] {
            assert!(
                matches!(infer_unknown_key(value), TomlValueTypes::String),
                "{value}"
            );
        }
    }
}
