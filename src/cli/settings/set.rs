use std::path::{Component, Path, PathBuf};

use jdx_err::{Result, bail, err};
use toml_edit::DocumentMut;

use crate::config::settings::{
    SETTINGS_META, SettingsFile, SettingsType, parse_url_replacements, validate_setting_choice,
};
use crate::toml::dedup_toml_array;
use crate::{config, dirs, duration, file};

/// Set a setting
///
/// Writes ~/.config/mise/config.toml, or the nearest project config with
/// `--local`. Settings that mise reads before loading config files cannot be set
/// here: set `global_config_file` and similar through their environment
/// variables, and `ceiling_paths` and similar in a `miserc.toml` file or their
/// environment variables. `--local` refuses settings that only the global config
/// can set, such as `yes`.
/// See https://mise.jdx.dev/configuration/settings.html
#[derive(Debug, usage_rs::Args)]
#[usage(
    visible_aliases = ["create"],
    example(r###"mise settings set jobs 4"###, help = "Run up to 4 jobs in parallel"),
    example(
        r###"mise settings set --local experimental=true"###,
        help = "Enable experimental features in the project config"
    ),
    verbatim_doc_comment
)]
pub(super) struct SettingsSet {
    /// The setting to set
    #[usage()]
    pub setting: String,
    /// The value to set (or pass SETTING=VALUE)
    pub value: Option<String>,
    /// Write to the nearest project config instead of the global config
    ///
    /// The nearest project config is the lowest-precedence TOML file in the
    /// nearest directory that has one, or ./mise.toml.
    #[usage(long, short)]
    pub local: bool,

    /// Write to the global override file, `config.override.toml`
    ///
    /// The override file outranks all project config, so the setting wins over
    /// the same setting in a project's `mise.toml`.
    #[usage(long = "override", conflicts = "local")]
    pub override_file: bool,
}

impl SettingsSet {
    pub(super) fn run(self) -> Result<()> {
        match self.value {
            Some(value) => set(&self.setting, &value, false, self.local, self.override_file),
            None => {
                let (key, value) = self.setting.split_once('=').ok_or_else(|| {
                    err!(
                        "Usage: mise settings set <KEY>=<VALUE> or mise settings set <KEY> <VALUE>"
                    )
                })?;
                set(key, value, false, self.local, self.override_file)
            }
        }
    }
}

pub(crate) fn set(
    mut key: &str,
    value: &str,
    add: bool,
    local: bool,
    override_file: bool,
) -> Result<()> {
    key = super::canonical_setting(key);
    // `task.lock_pools.cpu` is one entry of the `task.lock_pools` map.
    let mut entry = None;
    if !SETTINGS_META.contains_key(key)
        && let Some((map_key, name)) = super::map_entry(key)
    {
        key = map_key;
        entry = Some(name);
    }
    let meta = match SETTINGS_META.get(key) {
        Some(meta) => meta,
        None => {
            bail!("Unknown setting: {}", key);
        }
    };

    // Writing it would succeed and then be ignored, and `mise settings get` would report the
    // stored value as if it were live. See https://github.com/jdx/mise/discussions/5791.
    // `mise settings unset` is deliberately still allowed, so anyone who already has one of
    // these in a config can remove it.
    if meta.env_only {
        bail!(
            "{key} cannot be set in a config file: mise reads it before config files load. Use the {} environment variable instead.",
            meta.env.unwrap_or("matching MISE_*")
        );
    }
    // Early-init settings decide which config files load, so mise reads them only from
    // `miserc.toml` files and the environment.
    if meta.rc {
        let miserc = if local {
            ".miserc.toml".to_string()
        } else {
            file::display_path(dirs::CONFIG.join("miserc.toml"))
        };
        bail!(
            "{key} cannot be set in a config file: mise reads it before config files load. Set it in {miserc} or the {} environment variable instead.",
            meta.env.unwrap_or("matching MISE_*")
        );
    }

    // Loading settings rejects any other value, so writing one would break every command.
    validate_setting_choice(key, value)?;

    let value = match meta.type_ {
        // The entries of this map are tables, so one is given as a JSON object.
        _ if entry.is_some() && key == "http.credentials" => parse_credential_entry(value)?,
        _ if entry.is_some() => value.into(),
        SettingsType::IndexMap if key == "http.credentials" => parse_credentials_by_json(value)?,
        SettingsType::Bool => parse_bool(value)?,
        SettingsType::Integer => parse_i64(value)?,
        SettingsType::Duration => parse_duration(value)?,
        SettingsType::Url | SettingsType::Path | SettingsType::String => value.into(),
        SettingsType::ListString => parse_list_by_comma(value)?,
        SettingsType::ListPath => parse_list_by_os_path_separator(value)?,
        SettingsType::SetString => parse_set_by_comma(value)?,
        SettingsType::IndexMap => parse_indexmap_by_json(value)?,
        SettingsType::BoolOrString => parse_bool(value).unwrap_or_else(|_| value.into()),
        SettingsType::BoolOrList => parse_bool_or_list(key, value)?,
    };
    let value = if key == "trusted_config_paths" && entry.is_none() {
        absolutize_paths(value)?
    } else {
        value
    };

    let path = if override_file {
        config::override_config_path(None)?
    } else if local {
        config::local_toml_config_path()
    } else if key == "history.sync" && crate::env::MISE_GLOBAL_CONFIG_FILE.is_none() {
        crate::cli::dotfiles::track::declaration_file(true)?
    } else {
        config::global_config_path()
    };
    // The loader strips these from every non-global config, so writing one there is a no-op.
    if meta.global_only && local && !config::is_global_config(&path) {
        let env = meta
            .env
            .map(|env| format!(", or use the {env} environment variable"))
            .unwrap_or_default();
        bail!(
            "{key} cannot be set in {}: mise ignores it outside the global config for security reasons. Drop --local to set it in the global config{env}.",
            file::display_path(&path)
        );
    }
    file::create_dir_all(path.parent().unwrap())?;
    let _lock = config::config_file::lock_for_edit(&path)?;
    let raw = file::read_to_string(&path).unwrap_or_default();
    let mut config: DocumentMut = raw
        .parse::<DocumentMut>()
        .map_err(|err| crate::config::config_file::diagnostic::hide_in_safe_mode(err, &path))?;
    if !config.contains_key("settings") {
        let mut settings = toml_edit::Table::new();
        settings.set_implicit(true);
        config["settings"] = toml_edit::Item::Table(settings);
    }
    let Some(settings) = config["settings"].as_table_like_mut() else {
        bail!("[settings] in {} is not a table", file::display_path(&path));
    };
    super::remove_legacy_pypi_setting(settings, key);
    let settings: &mut dyn toml_edit::TableLike =
        if let Some((parent_key, child_key)) = key.split_once('.') {
            key = child_key;
            settings
                .entry(parent_key)
                .or_insert({
                    let mut t = toml_edit::Table::new();
                    t.set_implicit(true);
                    toml_edit::Item::Table(t)
                })
                .as_table_like_mut()
                .ok_or_else(|| err!("Setting [{parent_key}] is not a table"))?
        } else {
            settings
        };

    let value = match settings.get(key) {
        // `true` already selects every category, so adding some must not narrow it.
        Some(current)
            if add
                && matches!(meta.type_, SettingsType::BoolOrList)
                && current.as_bool() == Some(true)
                && value.as_array().is_some() =>
        {
            current.as_value().cloned().unwrap_or(value)
        }
        Some(current) if add && current.as_array().is_some() && value.as_array().is_none() => {
            bail!("{key} is a list of categories here, so `add` needs category names, not {value}")
        }
        Some(current) if add && current.as_array().is_some() => {
            let array = current.as_array().unwrap();
            let mut new_array = array.clone();
            new_array.extend(value.as_array().unwrap().iter().cloned());
            match meta.type_ {
                SettingsType::SetString => dedup_toml_array(&new_array).into(),
                _ => new_array.into(),
            }
        }
        _ => value,
    };
    if let Some(entry) = entry {
        // Keep the map's other entries: write into it, creating it when absent.
        let map = settings
            .entry(key)
            .or_insert(toml_edit::Item::Value(toml_edit::Value::InlineTable(
                toml_edit::InlineTable::new(),
            )))
            .as_table_like_mut()
            .ok_or_else(|| err!("Setting {key} is not a table"))?;
        map.insert(entry, value.into());
    } else {
        settings.insert(key, value.into());
    }

    // validate
    let _: SettingsFile = toml::from_str(&config.to_string())
        .map_err(|err| crate::config::config_file::diagnostic::hide_in_safe_mode(err, &path))?;

    super::write_settings_file(&path, &config.to_string())?;
    Ok(())
}

fn parse_list_by_comma(value: &str) -> Result<toml_edit::Value> {
    if value.is_empty() || value == "[]" {
        return Ok(toml_edit::Array::new().into());
    }
    Ok(value.split(',').map(|s| s.trim().to_string()).collect())
}

/// Split a path list the way the host does: `;` on Windows, `:` on Unix.
///
/// Splitting on `:` unconditionally made `mise settings set trusted_config_paths 'C:\proj'`
/// store `["C", "\proj"]`. A Windows drive letter's colon is not a separator, so even a lone
/// path with no list separator in it came apart, leaving no way to write one from the CLI.
/// #9058 gave the environment-variable route the OS separator; this is the CLI route it missed.
///
/// Deliberately the same `std::env::split_paths` that `list_by_os_path_separator` in
/// `config::settings` uses for `parse_env = "list_by_os_path_separator"`, so the two entry
/// points to the same settings cannot drift apart again. On Windows it also strips surrounding
/// double quotes, matching how the OS itself reads a path list.
fn parse_list_by_os_path_separator(value: &str) -> Result<toml_edit::Value> {
    if value.is_empty() || value == "[]" {
        return Ok(toml_edit::Array::new().into());
    }
    // `std::env` rather than `crate::env`, which is what `env` resolves to elsewhere in mise.
    Ok(std::env::split_paths(value)
        .map(|p| p.to_string_lossy().trim().to_string())
        .filter(|s| !s.is_empty())
        .collect())
}

/// Writes each relative entry as the directory it was typed in, since mise ignores a relative
/// `trusted_config_paths` entry. Entries starting with `~` are kept as written.
fn absolutize_paths(value: toml_edit::Value) -> Result<toml_edit::Value> {
    let Some(array) = value.as_array() else {
        return Ok(value);
    };
    let cwd = std::env::current_dir()?;
    Ok(array
        .iter()
        .filter_map(|v| v.as_str())
        .map(|s| {
            if file::replace_path(Path::new(s)).is_absolute() {
                s.to_string()
            } else {
                cwd.join(s)
                    .components()
                    .filter(|c| !matches!(c, Component::CurDir))
                    .collect::<PathBuf>()
                    .to_string_lossy()
                    .to_string()
            }
        })
        .collect::<toml_edit::Array>()
        .into())
}

fn parse_set_by_comma(value: &str) -> Result<toml_edit::Value> {
    let value = value.trim();
    if value.is_empty() || value == "[]" {
        return Ok(toml_edit::Array::new().into());
    }
    let array: toml_edit::Array = value
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    Ok(dedup_toml_array(&array).into())
}

/// A setting that takes `true`/`false` or a comma separated list. `paranoid` checks its
/// categories here, since loading settings would reject an unknown one in every later command.
fn parse_bool_or_list(key: &str, value: &str) -> Result<toml_edit::Value> {
    if key == "paranoid" {
        value
            .replace("[]", "")
            .replace("[]", "")
            .parse::<mise_settings::Paranoid>()
            .map_err(|err| err!(err))?;
    }
    match mise_settings::Paranoid::bool_spelling(value) {
        Some(value) => Ok(value.into()),
        None => parse_set_by_comma(value),
    }
}

fn parse_bool(value: &str) -> Result<toml_edit::Value> {
    match value.to_lowercase().as_str() {
        "1" | "true" | "yes" | "y" => Ok(true.into()),
        "0" | "false" | "no" | "n" => Ok(false.into()),
        _ => Err(err!("{} must be true or false", value)),
    }
}

fn parse_i64(value: &str) -> Result<toml_edit::Value> {
    match value.parse::<i64>() {
        Ok(value) => Ok(value.into()),
        Err(_) => Err(err!("{} must be a number", value)),
    }
}

fn parse_duration(value: &str) -> Result<toml_edit::Value> {
    duration::parse_duration(value)?;
    Ok(value.into())
}

/// One `http.credentials` entry, a table such as `{"command":"my-token-helper"}`.
fn parse_credential_entry(value: &str) -> Result<toml_edit::Value> {
    let table: toml::Table = serde_json::from_str(value).map_err(|e| {
        err!(
            r#"an http.credentials entry is a JSON object, like {{"command":"my-token-helper"}}: {e}"#
        )
    })?;
    Ok(toml::Value::Table(table).to_string().parse()?)
}

/// `http.credentials` as a JSON object of entries, each an object of its own.
fn parse_credentials_by_json(value: &str) -> Result<toml_edit::Value> {
    let map: toml::Table = serde_json::from_str(value).map_err(|e| {
        err!(
            r#"http.credentials is a JSON object of entries, like {{"host":{{"command":"my-token-helper"}}}}: {e}"#
        )
    })?;
    Ok(toml::Value::Table(map).to_string().parse()?)
}

fn parse_indexmap_by_json(value: &str) -> Result<toml_edit::Value> {
    let index_map = parse_url_replacements(value)
        .map_err(|e| err!("Failed to parse JSON for IndexMap: {}", e))?;
    Ok(toml_edit::Value::InlineTable({
        let mut table = toml_edit::InlineTable::new();
        for (k, v) in index_map {
            table.insert(&k, toml_edit::Value::String(toml_edit::Formatted::new(v)));
        }
        table
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn credentials_are_parsed_from_json_objects() {
        let entry = parse_credential_entry(r#"{"command":"helper","scheme":"basic"}"#).unwrap();
        assert_eq!(
            entry.to_string(),
            r#"{ command = "helper", scheme = "basic" }"#
        );
        let map =
            parse_credentials_by_json(r#"{"a.example.com":{"git_credentials":true}}"#).unwrap();
        assert_eq!(
            map.to_string(),
            r#"{ "a.example.com" = { git_credentials = true } }"#
        );
        assert!(parse_credential_entry("helper").is_err());
        assert!(parse_credentials_by_json("[]").is_err());
    }

    fn entries(value: toml_edit::Value) -> Vec<String> {
        value
            .as_array()
            .expect("a path list parses to an array")
            .iter()
            .map(|v| v.as_str().expect("array of strings").to_string())
            .collect()
    }

    fn parse(value: &str) -> Vec<String> {
        entries(parse_list_by_os_path_separator(value).unwrap())
    }

    fn expect(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// The defect this function exists for: a drive letter's colon is not a separator, so a
    /// path list splits on `;` here. Asserted only on Windows -- `\` and `;` are ordinary
    /// filename characters on unix, where `C:\a` really is one relative path named `C:\a`.
    #[cfg(windows)]
    #[test]
    fn windows_drive_letter_is_not_a_separator() {
        // The sharpest form: no list separator anywhere, and it still came apart before.
        assert_eq!(parse(r"C:\a"), expect(&[r"C:\a"]));
        assert_eq!(
            parse(r"C:\a\one;C:\b\two"),
            expect(&[r"C:\a\one", r"C:\b\two"])
        );
    }

    /// `split_paths` unquotes on Windows, the way the OS reads a path list -- which is the only
    /// way to spell a path containing the separator. Asserted so that swapping the split for a
    /// hand-rolled one would fail here rather than quietly drop the quotes into the config.
    #[cfg(windows)]
    #[test]
    fn windows_quoted_paths_are_unquoted() {
        assert_eq!(
            parse(r#""C:\Program Files\one";"C:\Program Files\two""#),
            expect(&[r"C:\Program Files\one", r"C:\Program Files\two"])
        );
        // Quoting is per entry, not all-or-nothing.
        assert_eq!(parse(r#""C:\a b";C:\c"#), expect(&[r"C:\a b", r"C:\c"]));
    }

    /// Unix keeps the colon it always had. This is the control for the change above: the
    /// separator moved with the platform rather than everywhere.
    #[cfg(not(windows))]
    #[test]
    fn unix_still_splits_on_colon() {
        assert_eq!(parse("/a/one:/b/two"), expect(&["/a/one", "/b/two"]));
        assert_eq!(parse("/a"), expect(&["/a"]));
    }

    #[test]
    fn empty_input_parses_to_an_empty_array() {
        assert!(parse("").is_empty());
        assert!(parse("[]").is_empty());
    }

    #[test]
    fn surrounding_whitespace_is_trimmed() {
        #[cfg(windows)]
        let (input, expected) = (r"  C:\a ; C:\b  ", expect(&[r"C:\a", r"C:\b"]));
        #[cfg(not(windows))]
        let (input, expected) = ("  /a : /b  ", expect(&["/a", "/b"]));
        assert_eq!(parse(input), expected);
    }

    /// An empty segment is not a path. `list_by_os_path_separator` and `env::split_colon_list`
    /// both drop them; writing one into the config would only be dropped again on read.
    #[test]
    fn empty_segments_are_dropped() {
        #[cfg(windows)]
        let (input, expected) = (r";C:\a;;C:\b;", expect(&[r"C:\a", r"C:\b"]));
        #[cfg(not(windows))]
        let (input, expected) = (":/a::/b:", expect(&["/a", "/b"]));
        assert_eq!(parse(input), expected);
    }
}
