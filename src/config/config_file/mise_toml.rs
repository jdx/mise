use crate::system::BootstrapMerge;
use eyre::{WrapErr, bail, eyre};
use indexmap::IndexMap;
use itertools::Itertools;
use once_cell::sync::OnceCell;
use path_absolutize::Absolutize;
use serde::Deserialize;
use serde::de;
use serde::de::Visitor;
use std::fmt::{Debug, Formatter};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Mutex, MutexGuard},
};
use tera::Context as TeraContext;
use toml_edit::{
    Array, DocumentMut, Entry, InlineTable, Item, Key, TableLike, Value, table, value,
};

use crate::args::BackendArg;
use crate::backend::unalias_backend;
use crate::config::EnvResults;
use crate::config::config_file::config_root;
use crate::config::config_file::{
    ConfigFile, TaskConfig, ToolConfig, ToolOptionTemplate, config_trust_root,
    ensure_versions_are_not_templates, is_config_ignored_via_setting, is_persisted_ignored,
    trust_after_write, trust_check, trust_check_before_write,
};
use crate::config::env_directive::{AgeFormat, EnvDirective, EnvValue};
use crate::config::settings::SettingsPartial;
use crate::config::{
    Alias, AliasMap, CommandWrapper, Config, Settings, SettingsExt, is_global_config,
    safe_mode_ignores_bootstrap,
};
use crate::deps::{DepsConfig, DepsTemplateContext};
use crate::env_diff::EnvMap;
use crate::file::{create_dir_all, display_path};
use crate::hooks::{Hook, HookDef, Hooks};
use crate::oci::OciConfig;
use crate::redactions::Redactions;
use crate::registry::REGISTRY;
use crate::task::{Task, TaskTemplate};
use crate::tera::{BASE_CONTEXT, contains_template_syntax, get_tera, render_config_str};
use crate::toolset::{ToolRequest, ToolRequestSet, ToolSource, ToolVersionOptions};
use crate::watch_files::WatchFile;
use crate::{env, file};
use mise_config::bootstrap::BootstrapTomlConfig;
use mise_config::dotfiles::DotfilesTomlConfig;
use mise_config::mise_toml::MiseTomlDecl;
use mise_config::packages::PackageTomlConfig;
use mise_config::task::TaskDecls;

use super::diagnostic::toml_parse_error;
use super::min_version::MinVersionSpec;
use super::{
    ensure_tool_request_count, is_path_version, tool_key_requires_trust, version_requires_trust,
};

const LEGACY_ENV_KEYS_DEPRECATED_WARN_AT: &str = "2026.4.17";
const LEGACY_ENV_KEYS_DEPRECATED_REMOVE_AT: &str = "2027.4.0";

/// Non-string scalars (`uvx = true`) one tool entry already holds, by option name.
///
/// Backend options are stored as strings, so writing them back unchanged would turn
/// `uvx = true` into `uvx = "true"`.
type WrittenScalars = HashMap<String, Value>;

fn scalars_of<'a>(entries: impl Iterator<Item = (&'a str, &'a Value)>) -> WrittenScalars {
    entries
        .filter(|(_, v)| matches!(v, Value::Boolean(_) | Value::Integer(_) | Value::Float(_)))
        .map(|(k, v)| {
            let mut v = v.clone();
            v.decor_mut().clear();
            (k.to_string(), v)
        })
        .collect()
}

/// The scalars of each entry of an existing tool item, with the version it was written for.
/// An array has one entry per element; keeping them apart stops one element's types from being
/// applied to another's.
fn written_scalar_options(item: Option<&Item>) -> Vec<(Option<String>, WrittenScalars)> {
    let inline = |t: &InlineTable| {
        (
            t.get("version").and_then(Value::as_str).map(str::to_string),
            scalars_of(t.iter()),
        )
    };
    match item {
        Some(Item::Table(t)) => vec![(
            None,
            scalars_of(t.iter().filter_map(|(k, v)| Some((k, v.as_value()?)))),
        )],
        Some(Item::Value(Value::InlineTable(t))) => vec![inline(t)],
        Some(Item::Value(Value::Array(a))) => a
            .iter()
            // Every element keeps its slot, plain strings included, so positions line up with
            // the array being replaced.
            .map(|v| match v.as_inline_table() {
                Some(t) => inline(t),
                None => (v.as_str().map(str::to_string), WrittenScalars::new()),
            })
            .collect(),
        _ => vec![],
    }
}

/// The scalars to reuse for the `index`th of `count` new versions: the existing element written
/// for the same version, else the one at the same position when the count is unchanged. A
/// single-entry item applies to the one new version.
fn scalars_for<'a>(
    written: &'a [(Option<String>, WrittenScalars)],
    index: usize,
    count: usize,
    version: &str,
    repeated: bool,
) -> Option<&'a WrittenScalars> {
    if written.len() == 1 && count == 1 {
        return Some(&written[0].1);
    }
    let mut same_version = written
        .iter()
        .filter(|(v, _)| v.as_deref() == Some(version));
    // Elements sharing a version, on either side, cannot be told apart by it, so use position.
    match (same_version.next(), same_version.next()) {
        (Some((_, s)), None) if !repeated => Some(s),
        _ => (written.len() == count).then(|| &written[index].1),
    }
}

/// Whether a written scalar is the value `stored`, the string a backend option holds.
fn scalar_matches(original: &Value, stored: &str) -> bool {
    match original {
        Value::Boolean(b) => b.value().to_string() == stored,
        Value::Integer(i) => i.value().to_string() == stored,
        Value::Float(f) => toml::Value::Float(*f.value()).to_string() == stored,
        _ => false,
    }
}

/// The value to write for an option: the scalar the document already had when it is the same
/// value, otherwise the stored value.
fn option_value_to_edit(key: &str, value: &toml::Value, written: Option<&WrittenScalars>) -> Value {
    if let toml::Value::String(s) = value
        && let Some(original) = written.and_then(|w| w.get(key))
        && scalar_matches(original, s)
    {
        return original.clone();
    }
    toml_value_to_edit(value.clone())
}

/// Convert a `toml::Value` to a `toml_edit::Value` for serialization.
fn toml_value_to_edit(v: toml::Value) -> Value {
    match v {
        toml::Value::String(s) => Value::from(s),
        toml::Value::Integer(i) => Value::from(i),
        toml::Value::Float(f) => Value::from(f),
        toml::Value::Boolean(b) => Value::from(b),
        toml::Value::Datetime(dt) => {
            // Parse the datetime string back into a toml_edit datetime
            dt.to_string()
                .parse::<toml_edit::Datetime>()
                .map(Value::from)
                .unwrap_or_else(|_| Value::from(dt.to_string()))
        }
        toml::Value::Array(arr) => {
            let mut edit_arr = Array::new();
            for item in arr {
                edit_arr.push(toml_value_to_edit(item));
            }
            Value::Array(edit_arr)
        }
        toml::Value::Table(table) => {
            let mut edit_table = InlineTable::new();
            for (k, v) in table {
                edit_table.insert(k, toml_value_to_edit(v));
            }
            Value::InlineTable(edit_table)
        }
    }
}

fn normalize_option_template_value(value: toml::Value) -> toml::Value {
    match value {
        toml::Value::String(s) => toml::Value::String(s.replace("{{version}}", "{version}")),
        value => value,
    }
}

fn should_normalize_option_template(key: &str) -> bool {
    !ToolVersionOptions::is_typed_core_option(key)
}

fn insert_tool_option<E>(
    options: &mut ToolVersionOptions,
    key: String,
    value: toml::Value,
) -> std::result::Result<(), E>
where
    E: de::Error,
{
    let value = if should_normalize_option_template(&key) {
        normalize_option_template_value(value)
    } else {
        value
    };
    options.insert_option(key, value).map_err(de::Error::custom)
}

fn insert_core_options(table: &mut InlineTable, options: ToolVersionOptions) {
    let core = options.core;
    if let Some(os) = core.os
        && !os.is_empty()
    {
        let mut arr = Array::new();
        for o in os {
            arr.push(Value::from(o));
        }
        table.insert("os", Value::Array(arr));
    }
    if let Some(depends) = core.depends
        && !depends.is_empty()
    {
        let mut arr = Array::new();
        for dep in depends {
            arr.push(Value::from(dep));
        }
        table.insert("depends", Value::Array(arr));
    }
    if !core.install_env.is_empty() {
        let mut env = InlineTable::new();
        for (k, v) in core.install_env {
            env.insert(k, v.into());
        }
        table.insert("install_env", env.into());
    }
    if let Some(lazy) = core.lazy {
        table.insert("lazy", Value::from(lazy));
    }
    if !core.lazy_bins.is_empty() {
        let mut bins = Array::new();
        for bin in core.lazy_bins {
            bins.push(Value::from(bin));
        }
        table.insert("lazy_bins", Value::Array(bins));
    }
    if let Some(auto_update) = core.auto_update {
        table.insert("auto_update", auto_update_value(&auto_update));
    }
}

/// `auto_update` as written: `true`/`false` as booleans, an interval as a string.
fn auto_update_value(auto_update: &str) -> Value {
    match auto_update {
        "true" => Value::from(true),
        "false" => Value::from(false),
        _ => Value::from(auto_update),
    }
}

/// Replace each option of `request` that a template renders to with the template as it is
/// written. Entries with the request's version and `os` come first, so a value two entries'
/// templates both render to gets the template of the entry the request came from.
fn restore_option_templates(request: &mut ToolRequest, templates: &[ToolOptionTemplate]) {
    let version = request.version();
    let os = request.os().clone();
    let own: Vec<&ToolOptionTemplate> = templates
        .iter()
        .filter(|t| t.version == version && t.written.os == os)
        .collect();
    let candidates = if own.is_empty() {
        templates.iter().collect()
    } else {
        own
    };
    let options = request.options_mut();
    for (k, v) in options.opts.iter_mut() {
        if let Some(w) = candidates.iter().find_map(|t| {
            (t.rendered.opts.get(k) == Some(&*v))
                .then(|| t.written.opts.get(k))
                .flatten()
        }) {
            v.clone_from(w);
        }
    }
    for (k, v) in options.core.install_env.iter_mut() {
        if let Some(w) = candidates.iter().find_map(|t| {
            (t.rendered.install_env.get(k) == Some(&*v))
                .then(|| t.written.install_env.get(k))
                .flatten()
        }) {
            v.clone_from(w);
        }
    }
}

/// Drop each option of `request` that still holds template syntax and is neither given on the
/// command line (`explicit`) nor written as a template in `templates`. Safe mode keeps project
/// config other than the file being written out of `templates`, but an option such a project
/// declares can still be a template after loading: an expression that reads `version` is left
/// unrendered until the version is known. Written into another file, a later run without safe
/// mode would render it there. In a table option such as `platforms`, only the entries that
/// hold such a template are dropped.
///
/// A dropped checksum would leave its `url` to download unchecked, so a `url` beside it goes
/// too, unless another checksum is pinned there: see [`drops_unverified_url`]. What counts as a
/// checksum is what the tool's backend checks a download against
/// ([`crate::backend::options::checksum_sources`]): the s3 backend reads no `checksum_url`, so
/// one left beside its url does not keep the url.
fn drop_unlent_templates(
    request: &mut ToolRequest,
    templates: &[ToolOptionTemplate],
    explicit: &ToolVersionOptions,
) {
    let tool = request.ba().short.clone();
    let sources = crate::backend::options::checksum_sources(&request.ba().backend_type());
    let options = request.options_mut();
    let mut dropped = vec![];
    let mut unverified = vec![];
    options.opts.retain(|k, v| {
        let written: Vec<_> = templates
            .iter()
            .filter_map(|t| t.written.opts.get(k))
            .collect();
        let keep = explicit.opts.contains_key(k)
            || keep_lent_parts(
                v,
                &written,
                std::slice::from_ref(k),
                sources,
                &mut unverified,
            );
        if !keep {
            dropped.push(k.clone());
        }
        keep
    });
    let top_checksum_dropped = drops_unverified_url(&dropped, options.opts.iter(), sources);
    if !explicit.opts.contains_key("url")
        && top_checksum_dropped
        && options.opts.shift_remove("url").is_some()
    {
        warn_unverified_url(&tool, "url");
    }
    // A platform with no checksum of its own is checked against the top-level one, as the
    // http backend looks a platform's option up there when the platform does not set it. So a
    // platform that lost its own checksum keeps its url while a top-level one is left.
    if !crate::backend::options::has_top_level_checksum(options, sources) {
        for at in drop_unverified_platform_urls(
            &mut options.opts,
            &explicit.opts,
            &dropped,
            unverified,
            top_checksum_dropped,
            sources,
        ) {
            warn_unverified_url(&tool, &at);
        }
    }
    options.core.install_env.retain(|k, v| {
        !matches!(v, EnvValue::String(s) if contains_template_syntax(s))
            || explicit.core.install_env.contains_key(k)
            || templates
                .iter()
                .any(|t| t.written.install_env.get(k) == Some(&*v))
    });
}

/// Whether to keep option value `value`, after dropping from it the table entries that hold
/// template syntax and are not written as they are in one of `written`, the same option's value
/// in each config that lent its templates. A table none of whose entries is left is dropped.
/// `at` is the path to `value` in the tool's options. A table that loses its last checksum, one
/// of `sources`, this way (see [`drops_unverified_url`]) has its path added to `unverified`, also
/// with no `url` of its own: a platform's url can be a flat key beside its table.
fn keep_lent_parts(
    value: &mut toml::Value,
    written: &[&toml::Value],
    at: &[String],
    sources: &[&str],
    unverified: &mut Vec<Vec<String>>,
) -> bool {
    if !toml_value_has_template(value) || written.contains(&&*value) {
        return true;
    }
    let toml::Value::Table(table) = value else {
        return false;
    };
    let mut dropped = vec![];
    table.retain(|k, entry| {
        let written: Vec<_> = written
            .iter()
            .filter_map(|w| w.as_table()?.get(k))
            .collect();
        let mut entry_at = at.to_vec();
        entry_at.push(k.to_string());
        let keep = keep_lent_parts(entry, &written, &entry_at, sources, unverified);
        if !keep {
            dropped.push(k.to_string());
        }
        keep
    });
    if drops_unverified_url(&dropped, table.iter(), sources) {
        unverified.push(at.to_vec());
    }
    !table.is_empty()
}

/// The tables of per-platform options, and the prefixes of their flat spellings, that the http
/// backend reads.
const PLATFORM_TABLES: [&str; 2] = ["platforms", "platform"];

/// Removes the per-platform urls in `opts`, once no top-level checksum is left, that safe mode
/// leaves with no checksum, and returns where each was. A platform is written either as a table
/// in `platforms` (or `platform`) or as flat keys such as `platforms_linux_x64_url` (see
/// [`flat_platform_option`]); the http backend reads both. A platform keeps its url while the
/// backend's own lookup still finds one of `sources` for it
/// ([`crate::backend::options::download_is_checked`]), in either spelling and with a value it
/// reads. Otherwise it loses the url when it lost its own checksum (a flat key of `sources` in
/// `dropped`, or a table path in `unverified`), or when
/// `top_checksum_dropped`, as the url would have been checked against the top-level one. The
/// other paths in `unverified` lose their url as they are.
///
/// The http backend looks up a platform's url and its checksum each under every spelling of the
/// platform (`macos-x64`, `darwin-amd64`, ...), so the spellings are one platform here too: a
/// `darwin-arm64` url is checked against a `macos-arm64` checksum.
///
/// A url given on the command line, in `explicit`, is kept: it was not lent by another config.
fn drop_unverified_platform_urls(
    opts: &mut IndexMap<String, toml::Value>,
    explicit: &IndexMap<String, toml::Value>,
    dropped: &[String],
    unverified: Vec<Vec<String>>,
    top_checksum_dropped: bool,
    sources: &[&str],
) -> Vec<String> {
    use crate::backend::static_helpers::preferred_platform_spelling as spelling;
    let mut removed = vec![];
    let mut lost: Vec<String> = dropped
        .iter()
        .filter_map(|k| flat_platform_option(k))
        .filter(|(_, field)| sources.contains(field))
        .map(|(platform, _)| spelling(&platform))
        .collect();
    for at in unverified {
        match at.as_slice() {
            [table, platform] if PLATFORM_TABLES.contains(&table.as_str()) => {
                lost.push(spelling(platform));
            }
            _ => {
                if remove_url_at(opts, &at) {
                    removed.push(format!("{}.url", at.join(".")));
                }
            }
        }
    }
    let with_url = platforms_with_url(opts);
    // Whether a platform's download is still checked is the http backend's own lookup, so the
    // spellings it reads and the values it ignores (a `checksum` array, say) count the same.
    let left = ToolVersionOptions {
        opts: opts.clone().into(),
        ..Default::default()
    };
    let checked = |platform: &str| {
        crate::platform::Platform::parse(platform).is_ok_and(|p| {
            let target = crate::backend::platform_target::PlatformTarget::new(p);
            crate::backend::options::download_is_checked(&left, &target, sources)
        })
    };
    let unchecked: Vec<String> = with_url
        .iter()
        .filter(|platform| (top_checksum_dropped || lost.contains(platform)) && !checked(platform))
        .cloned()
        .collect();
    for table in PLATFORM_TABLES {
        let written: Vec<String> = opts
            .get(table)
            .and_then(toml::Value::as_table)
            .into_iter()
            .flat_map(|entries| entries.keys())
            .filter(|platform| unchecked.contains(&spelling(platform)))
            .cloned()
            .collect();
        for platform in written {
            let given = explicit
                .get(table)
                .and_then(|entries| entries.get(&platform)?.get("url"))
                .is_some();
            if !given && remove_url_at(opts, &[table.to_string(), platform.clone()]) {
                removed.push(format!("{table}.{platform}.url"));
            }
        }
    }
    opts.retain(|k, _| {
        let unchecked_url = flat_platform_option(k).is_some_and(|(platform, field)| {
            field == "url" && unchecked.contains(&spelling(&platform))
        }) && !explicit.contains_key(k);
        if unchecked_url {
            removed.push(k.clone());
        }
        !unchecked_url
    });
    // A platform with no url of its own downloads from the top-level one, as the http backend
    // falls back to it. When such a platform lost the checksum that checked it, the top-level url
    // would download it unchecked, so that url goes, unless it was given on the command line.
    // This is decided after the removals above: a platform whose own url just went falls back
    // to the top-level one too. Whether a platform has a url of its own is the backend's lookup
    // without that fallback, so a url it passes over (an array or a table, say) counts as none.
    let after = ToolVersionOptions {
        opts: opts.clone().into(),
        ..Default::default()
    };
    let has_own_url = |platform: &str| {
        crate::platform::Platform::parse(platform).is_ok_and(|p| {
            let target = crate::backend::platform_target::PlatformTarget::new(p);
            crate::backend::static_helpers::lookup_platform_key_for_target(&after, "url", &target)
                .is_some()
        })
    };
    let inherits_unchecked = lost
        .iter()
        .any(|platform| !has_own_url(platform) && !checked(platform));
    if inherits_unchecked && !explicit.contains_key("url") && opts.shift_remove("url").is_some() {
        removed.push("url".to_string());
    }
    removed
}

/// The platforms in `opts` that have a url of their own, in either spelling, each spelled as
/// [`crate::backend::static_helpers::preferred_platform_spelling`] spells it.
fn platforms_with_url(opts: &IndexMap<String, toml::Value>) -> Vec<String> {
    use crate::backend::static_helpers::preferred_platform_spelling as spelling;
    let tables = PLATFORM_TABLES
        .into_iter()
        .filter_map(|table| opts.get(table)?.as_table());
    let mut with_url: Vec<String> = tables
        .flatten()
        .filter(|(_, entry)| entry.as_table().is_some_and(|e| e.contains_key("url")))
        .map(|(platform, _)| spelling(platform))
        .collect();
    with_url.extend(
        opts.keys()
            .filter_map(|k| flat_platform_option(k))
            .filter(|(_, field)| *field == "url")
            .map(|(platform, _)| spelling(&platform)),
    );
    with_url
}

/// The platform and field of flat per-platform option `key`, which the http backend reads as
/// `platforms_<os>_<arch>_<field>` (or `platform_...`) beside the `platforms` table:
/// `("linux-x64", "url")` for `platforms_linux_x64_url`. The platform is spelled as a key of the
/// `platforms` table is; only the fields that decide whether a download is checked are read.
fn flat_platform_option(key: &str) -> Option<(String, &'static str)> {
    let rest = PLATFORM_TABLES
        .into_iter()
        .find_map(|table| key.strip_prefix(table)?.strip_prefix('_'))?;
    let (platform, field) = ["checksum_url", "checksum", "url"]
        .into_iter()
        .find_map(|field| Some((rest.strip_suffix(field)?.strip_suffix('_')?, field)))?;
    let (os, arch) = platform.split_once('_')?;
    (!os.is_empty() && !arch.is_empty()).then(|| (format!("{os}-{arch}"), field))
}

/// Removes the `url` of the table at path `at` in `opts`, and each table on the way that is
/// left empty. Whether there was one.
fn remove_url_at(opts: &mut indexmap::IndexMap<String, toml::Value>, at: &[String]) -> bool {
    fn remove_below(value: &mut toml::Value, at: &[String]) -> bool {
        let Some(table) = value.as_table_mut() else {
            return false;
        };
        let Some((key, rest)) = at.split_first() else {
            return table.remove("url").is_some();
        };
        let Some(entry) = table.get_mut(key) else {
            return false;
        };
        let removed = remove_below(entry, rest);
        if removed && entry.as_table().is_some_and(toml::Table::is_empty) {
            table.remove(key);
        }
        removed
    }
    let Some((key, rest)) = at.split_first() else {
        return false;
    };
    let Some(value) = opts.get_mut(key) else {
        return false;
    };
    let removed = remove_below(value, rest);
    if removed && value.as_table().is_some_and(toml::Table::is_empty) {
        opts.shift_remove(key);
    }
    removed
}

/// Whether a `url` beside the `dropped` options would be left with no checksum: one of them is
/// one of `sources`, the options the tool's backend checks a download against
/// ([`crate::backend::options::checksum_sources`]), and none of the options left, `kept`, is.
/// `checksum_expr` is not one: without a `checksum_url` it has no file to read, and the http
/// backend only checks a download against its publisher's checksum when `checksum_url` is set.
fn drops_unverified_url<'a>(
    dropped: &[String],
    mut kept: impl Iterator<Item = (&'a String, &'a toml::Value)>,
    sources: &[&str],
) -> bool {
    let is_checksum_option = |k: &String| sources.contains(&k.as_str());
    dropped.iter().any(is_checksum_option)
        && !kept.any(|(k, v)| is_checksum_option(k) && is_read_as_checksum(v))
}

/// Whether the backend reads option value `value` as a checksum: it reads a string (or another
/// scalar), and passes over an array or a table as if the option were not set.
fn is_read_as_checksum(value: &toml::Value) -> bool {
    crate::toolset::scalar_value_to_string(value).is_some()
}

fn warn_unverified_url(tool: &str, at: &str) {
    warn!(
        "not saving {tool}'s {at}: safe mode leaves out its checksum, which is a template, and without it the download would not be checked"
    );
}

const TOOL_SELECTOR_KEYS: [&str; 4] = ["version", "prefix", "ref", "path"];

fn tool_request_selector(request: &ToolRequest) -> (&'static str, String) {
    match request {
        ToolRequest::Version { version, .. } => ("version", version.clone()),
        ToolRequest::Prefix { prefix, .. } => ("prefix", prefix.clone()),
        ToolRequest::Ref { ref_, ref_type, .. } if ref_type == "ref" => ("ref", ref_.clone()),
        ToolRequest::Path { .. } => (
            "path",
            request.version().strip_prefix("path:").unwrap().to_string(),
        ),
        // `tag:`, `branch:`, `rev:`, `sub-N:` and `system` have no dedicated
        // key in table syntax, so preserve their complete request string in
        // the general `version` selector.
        _ => ("version", request.version()),
    }
}

fn insert_table_item_preserving_decor(table: &mut toml_edit::Table, key: &str, mut item: Item) {
    let key = get_key_with_decor(table, key);
    let value_decor = get_value_decor(table, key.get());
    set_value_decor(&mut item, &value_decor);
    table.insert_formatted(&key, item);
}

fn insert_inline_value_preserving_decor(table: &mut InlineTable, key: &str, mut value: Value) {
    let key = table
        .get_key_value(key)
        .map(|(key, _)| key.clone())
        .unwrap_or_else(|| Key::from(key));
    if let Some(existing) = table.get(key.get()) {
        *value.decor_mut() = existing.decor().clone();
    }
    table.insert_formatted(&key, value);
}

fn update_install_env_table(table: &mut toml_edit::Table, options: &ToolVersionOptions) {
    if options.install_env.is_empty() {
        return;
    }

    match table.get_mut("install_env") {
        Some(Item::Table(env)) => {
            for (key, env_value) in &options.install_env {
                insert_table_item_preserving_decor(env, key, value(env_value.clone()));
            }
        }
        Some(Item::Value(Value::InlineTable(env))) => {
            for (key, env_value) in &options.install_env {
                insert_inline_value_preserving_decor(env, key, env_value.clone().into());
            }
        }
        _ => {
            let mut env = InlineTable::new();
            for (key, env_value) in &options.install_env {
                env.insert(key, env_value.clone().into());
            }
            insert_table_item_preserving_decor(
                table,
                "install_env",
                Item::Value(Value::InlineTable(env)),
            );
        }
    }
}

fn update_explicit_tool_options(table: &mut toml_edit::Table, options: &ToolVersionOptions) {
    let written = scalars_of(table.iter().filter_map(|(k, v)| Some((k, v.as_value()?))));
    for (key, value) in &options.opts {
        insert_table_item_preserving_decor(
            table,
            key,
            Item::Value(option_value_to_edit(key, value, Some(&written))),
        );
    }
    if let Some(os) = options.os.as_ref().filter(|os| !os.is_empty()) {
        let mut arr = Array::new();
        for os in os {
            arr.push(os.as_str());
        }
        insert_table_item_preserving_decor(table, "os", Item::Value(Value::Array(arr)));
    }
    if let Some(depends) = options
        .depends
        .as_ref()
        .filter(|depends| !depends.is_empty())
    {
        let mut arr = Array::new();
        for dependency in depends {
            arr.push(dependency.as_str());
        }
        insert_table_item_preserving_decor(table, "depends", Item::Value(Value::Array(arr)));
    }
    if let Some(lazy) = options.lazy {
        insert_table_item_preserving_decor(table, "lazy", value(lazy));
    }
    if !options.lazy_bins.is_empty() {
        let mut bins = Array::new();
        for bin in &options.lazy_bins {
            bins.push(bin.as_str());
        }
        insert_table_item_preserving_decor(table, "lazy_bins", Item::Value(Value::Array(bins)));
    }
    if let Some(auto_update) = &options.auto_update {
        insert_table_item_preserving_decor(
            table,
            "auto_update",
            Item::Value(auto_update_value(auto_update)),
        );
    }
    update_install_env_table(table, options);
}

fn update_standard_tool_table(
    table: &mut toml_edit::Table,
    request: &ToolRequest,
    explicit_options: Option<&ToolVersionOptions>,
) {
    let (selector, selector_value) = tool_request_selector(request);
    let existing_selector = TOOL_SELECTOR_KEYS
        .iter()
        .find(|key| table.contains_key(key))
        .copied();
    let selector_key = existing_selector
        .map(|existing| get_key_with_decor_from(table, selector, existing))
        .unwrap_or_else(|| Key::from(selector));
    let selector_decor = existing_selector.and_then(|key| get_value_decor(table, key));
    let mut selector_item = value(selector_value);
    set_value_decor(&mut selector_item, &selector_decor);

    if let Some(existing) = existing_selector {
        let names = table.iter().map(|(key, _)| key.to_string()).collect_vec();
        let entries = names
            .into_iter()
            .filter_map(|key| table.remove_entry(&key).map(|entry| (key, entry)))
            .collect_vec();
        for (key, (formatted_key, item)) in entries {
            if key == existing {
                table.insert_formatted(&selector_key, selector_item.clone());
            } else if !TOOL_SELECTOR_KEYS.contains(&key.as_str()) {
                table.insert_formatted(&formatted_key, item);
            }
        }
    } else {
        table.insert_formatted(&selector_key, selector_item);
    }

    // Options omitted from the CLI are inherited from this table, not removed. Only rewrite
    // options the user supplied explicitly so their existing representation and decor survive.
    if let Some(options) = explicit_options {
        update_explicit_tool_options(table, options);
    }
}

fn replace_tool_entries_preserving_position(
    tools: &mut toml_edit::Table,
    keys: &[String],
    key: Key,
    item: Item,
) {
    let Some(first) = keys.first() else {
        tools.insert_formatted(&key, item);
        return;
    };
    let names = tools.iter().map(|(key, _)| key.to_string()).collect_vec();
    let entries = names
        .into_iter()
        .filter_map(|name| tools.remove_entry(&name).map(|entry| (name, entry)))
        .collect_vec();
    for (name, (formatted_key, existing_item)) in entries {
        if &name == first {
            tools.insert_formatted(&key, item.clone());
        } else if !keys.contains(&name) {
            tools.insert_formatted(&formatted_key, existing_item);
        }
    }
}

/// A loaded `mise.toml`: what it declares, deserialized through [`MiseTomlDecl`], plus the
/// state loading adds (its path, template context, hash and editable document).
#[derive(Default)]
pub struct MiseToml {
    custom: Option<toml::Value>,
    min_version: Option<MinVersionSpec>,
    context: TeraContext,
    /// See [`ConfigFile::set_template_view`].
    template_view: std::sync::OnceLock<(PathBuf, IndexMap<String, String>)>,
    /// See [`ConfigFile::set_template_env`].
    template_env: std::sync::OnceLock<EnvResults>,
    path: PathBuf,
    /// Hash of the text this config was parsed from, so a command can tell that the
    /// file changed after it was loaded.
    loaded_hash: String,
    include: Vec<String>,
    /// The cache files of the remote `include` fragments merged into this
    /// config, so `hook-env` notices when one is refreshed.
    included_paths: Vec<PathBuf>,
    env_file: Vec<String>,
    dotenv: Vec<String>,
    env: EnvList,
    env_path: Vec<String>,
    alias: AliasMap,
    tool_alias: AliasMap,
    shell_alias: IndexMap<String, String>,
    daemons: IndexMap<String, crate::daemons::Declaration>,
    daemons_settings: Option<crate::daemons::DaemonSettings>,
    daemon_providers: IndexMap<String, toml::Table>,
    daemon_groups: IndexMap<String, crate::daemons::GroupDeclaration>,
    wrappers: IndexMap<String, CommandWrapper>,
    completions: IndexMap<String, mise_config::completions::CompletionDecl>,
    doc: Mutex<OnceCell<DocumentMut>>,
    hooks: IndexMap<Hooks, HookDef>,
    tools: Mutex<IndexMap<BackendArg, MiseTomlToolList>>,
    /// The names in `tools` as the file was parsed. Kept apart so that lockfile
    /// lookups, which happen while `tools` is locked, can read them.
    declared_tools: Vec<String>,
    plugins: HashMap<String, String>,
    redactions: Redactions,
    /// Raw on purpose: a malformed `[secrets]` must not fail the whole file.
    secrets: Option<toml::Value>,
    task_config: TaskConfig,
    tool_config: ToolConfig,
    tasks: Tasks,
    task_templates: TaskTemplates,
    watch_files: Vec<WatchFile>,
    skills: IndexMap<String, mise_config::skills::SkillDecl>,
    deps: Option<crate::deps::DepsDecl>,
    oci: Option<OciConfig>,
    bootstrap: Option<BootstrapTomlConfig>,
    doctor: crate::config::doctor::DoctorConfig,
    dotfiles: Option<DotfilesTomlConfig>,
    dotfile_groups: Option<mise_config::dotfiles::DotfileGroupsTomlConfig>,
    history: Option<mise_config::history::HistoryTomlConfig>,
    vars: EnvList,
    settings: SettingsPartial,
    /// Marks this config as a monorepo root, enabling target path syntax for tasks
    monorepo_root: Option<bool>,
    /// Legacy name for monorepo_root, retained during its deprecation period
    experimental_monorepo_root: Option<bool>,
    /// Configuration for monorepo and workspace discovery
    monorepo: Option<MonorepoConfig>,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct MiseTomlToolList(Vec<MiseTomlTool>);

#[derive(Debug, Clone)]
pub(crate) struct MiseTomlTool {
    /// The version request exactly as written, still un-rendered.
    ///
    /// Deliberately not parsed into a [`ToolVersionType`] here: a `:` inside a template belongs to
    /// the template, not to a version selector, and templates are not rendered until
    /// [`MiseToml::to_tool_request_set`]. Parsing at deserialize time made
    /// `{{ exec(command='echo VER: 1.2.3') | split(pat=': ') | last }}` fail as
    /// `invalid prefix: {{ exec(command='echo VER`. `ToolRequest::new` parses the rendered string,
    /// so selectors like `prefix:` and `ref:` are still honoured — just later. This matches what
    /// `[tasks.*.tools]` and `.tool-versions` already do.
    ///
    /// See: <https://github.com/jdx/mise/discussions/5531>
    pub request: String,
    pub options: Option<ToolVersionOptions>,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Tasks(pub BTreeMap<String, Task>);

#[derive(Debug, Default, Clone)]
pub(crate) struct TaskTemplates(pub IndexMap<String, TaskTemplate>);

pub use mise_config::env::EnvList;

pub use mise_config::monorepo::MonorepoConfig;

impl MiseToml {
    fn enforce_min_version_fallback(body: &str) -> eyre::Result<()> {
        if let Ok(val) = toml::from_str::<toml::Value>(body)
            && let Some(min_val) = val.get("min_version")
        {
            let mut hard_req: Option<versions::Versioning> = None;
            let mut soft_req: Option<versions::Versioning> = None;
            match min_val {
                toml::Value::String(s) => {
                    hard_req = versions::Versioning::new(s);
                }
                toml::Value::Table(t) => {
                    if let Some(toml::Value::String(s)) = t.get("hard") {
                        hard_req = versions::Versioning::new(s);
                    }
                    if let Some(toml::Value::String(s)) = t.get("soft") {
                        soft_req = versions::Versioning::new(s);
                    }
                }
                _ => {}
            }
            if let Some(spec) =
                crate::config::config_file::min_version::MinVersionSpec::new(hard_req, soft_req)
            {
                crate::config::Config::enforce_min_version_spec(&spec)?;
            }
        }
        Ok(())
    }
    pub fn init(path: &Path) -> Self {
        let mut context = BASE_CONTEXT.clone();
        context.insert(
            "config_root",
            &config_root::config_root(path).to_string_lossy(),
        );
        context.insert("config_source", &config_root::config_source(path));
        let mut rf = Self {
            path: path.to_path_buf(),
            context,
            ..Default::default()
        };
        rf.update_context_env(env::PRISTINE_ENV.clone());
        rf
    }

    pub fn from_file(path: &Path) -> eyre::Result<Self> {
        let body = file::read_config_to_string(path)?;
        Self::from_str(&body, path)
    }

    /// Merge the remote `include` fragments (`(cache file, body)`, in the order
    /// they were listed) into a copy of this config. A fragment becomes part of
    /// the including file, so trust, config root, lockfile and every path that
    /// is resolved from this file apply to it unchanged, and it is never
    /// written back. Later fragments outrank earlier ones, and this file
    /// outranks them all.
    pub(crate) fn with_remote_fragments(
        &self,
        fragments: Vec<(PathBuf, String)>,
    ) -> eyre::Result<Self> {
        let mut merged = self.clone();
        for (cache, body) in fragments.iter().rev() {
            let fragment = Self::parse_remote_fragment(body, &self.path, Some(cache))?;
            merged.merge_fragment_below(fragment);
            merged.included_paths.push(cache.clone());
        }
        Ok(merged)
    }

    /// Decode one remote fragment, which must be usable with this mise: a
    /// `min_version` it does not meet counts like any other reason it cannot
    /// load. Trust is not checked: the including file was loaded first, and
    /// `include` is not something a config can use without trust.
    ///
    /// `source` is the file the body was read from, for the line an unknown
    /// key warns with. Without one the body is only checked, quietly: it is
    /// checked before it is cached, and warns when it loads.
    pub(crate) fn parse_remote_fragment(
        body: &str,
        including: &Path,
        source: Option<&Path>,
    ) -> eyre::Result<Self> {
        if let Ok(toml::Value::Table(table)) = toml::from_str::<toml::Value>(body) {
            // Only what is resolved from the merged config. `[settings]` and the
            // monorepo keys are read before any include exists, tasks are
            // discovered from files, and the other system sections (dotfiles,
            // daemons, ...) are loaded per file.
            const ALLOWED: &[&str] = &[
                "_",
                "min_version",
                "tools",
                "tool_alias",
                "alias",
                "shell_alias",
                "plugins",
                "wrappers",
                "hooks",
                "env",
                "env_path",
                "vars",
                "bootstrap",
            ];
            for key in table.keys() {
                if !ALLOWED.contains(&key.as_str()) {
                    eyre::bail!(
                        "`{key}` is not supported in a config include (supported: {}; share \
                         tasks with `task_config.includes`)",
                        ALLOWED[1..].join(", ")
                    );
                }
            }
        }
        let fragment = Self::parse_body(body, including, source, false)?;
        if let Some(spec) = &fragment.min_version {
            crate::config::Config::enforce_min_version_spec(spec)?;
        }
        Ok(fragment)
    }

    /// Add the entries of `fragment` below this file's own.
    fn merge_fragment_below(&mut self, fragment: Self) {
        fn below<T>(own: &mut Vec<T>, mut lower: Vec<T>) {
            lower.append(own);
            *own = lower;
        }
        fn fill<K: std::hash::Hash + Eq, V>(own: &mut IndexMap<K, V>, lower: IndexMap<K, V>) {
            for (key, value) in lower {
                own.entry(key).or_insert(value);
            }
        }
        // Values rank by position, the later the stronger, so shared ones go
        // first. A PATH entry is the opposite: the earlier one is found first,
        // so shared directories go after this file's own.
        // `env_path` is emitted ahead of every `[env]` entry, so a shared one
        // would beat this file's `_.path`; it joins the shared directives after
        // this file's own instead, exactly as `env_entries` would emit it.
        let (shared_paths, shared_rest): (Vec<_>, Vec<_>) = fragment
            .env_path
            .into_iter()
            .map(|path| EnvDirective::Path(path, Default::default()))
            .chain(fragment.env.0)
            .partition(|directive| matches!(directive, EnvDirective::Path(..)));
        below(&mut self.env.0, shared_rest);
        self.env.0.extend(shared_paths);
        below(&mut self.vars.0, fragment.vars.0);
        fill_aliases(&mut self.alias, fragment.alias);
        fill_aliases(&mut self.tool_alias, fragment.tool_alias);
        fill(&mut self.shell_alias, fragment.shell_alias);
        fill(&mut self.wrappers, fragment.wrappers);
        // both run: the shared hooks first, then this file's
        for (hook, shared) in fragment.hooks {
            match self.hooks.entry(hook) {
                indexmap::map::Entry::Occupied(mut own) => {
                    let mine = own.get().clone();
                    own.insert(shared.then(mine));
                }
                indexmap::map::Entry::Vacant(slot) => {
                    slot.insert(shared);
                }
            }
        }
        for (name, url) in fragment.plugins {
            self.plugins.entry(name).or_insert(url);
        }
        if let Some(shared) = fragment.bootstrap {
            self.bootstrap
                .get_or_insert_with(Default::default)
                .merge_below(shared);
        }
        let mut tools = self.tools.lock().unwrap();
        fill(&mut tools, fragment.tools.into_inner().unwrap());
        self.declared_tools = declared_tool_names(&tools);
    }

    /// Decode a proposed configuration without trusting, evaluating, or
    /// activating it. Only static declarations may be inspected on this
    /// value; normal loading still goes through `from_str` and its trust gate.
    pub(crate) fn for_history_preflight(body: &str, path: &Path) -> eyre::Result<Self> {
        let mut parsed: Self = toml::from_str(body)?;
        // read `[bootstrap.settings.macos]` as normal loading does, rejecting what it would
        if let Some(bootstrap) = parsed.bootstrap.as_mut() {
            Self::reject_unreadable_macos_settings(&bootstrap.move_macos_settings(), path)?;
        }
        parsed.path = path.to_path_buf();
        Ok(parsed)
    }

    /// Decode only the static monorepo declarations of a config, without
    /// trusting or evaluating it, applying the same legacy
    /// `experimental_monorepo_root` alias as normal loading. The deprecation
    /// warning is left to normal loading.
    pub(crate) fn for_monorepo_inspection(body: &str, path: &Path) -> eyre::Result<Self> {
        let mut parsed = Self::for_history_preflight(body, path)?;
        if let Some(legacy_monorepo_root) = parsed.experimental_monorepo_root.take() {
            parsed.monorepo_root.get_or_insert(legacy_monorepo_root);
        }
        Ok(parsed)
    }

    pub fn from_str(body: &str, path: &Path) -> eyre::Result<Self> {
        Self::parse_body(body, path, Some(path), true)
    }

    /// `path` is the config the body belongs to, and `source` the file it was read from, which
    /// differs for an include. Without a `source`, unknown keys are not reported.
    fn parse_body(
        body: &str,
        path: &Path,
        source: Option<&Path>,
        check_trust: bool,
    ) -> eyre::Result<Self> {
        let Some(source) = source else {
            return Self::parse_body_reporting(
                body,
                path,
                check_trust,
                &mut |_| {},
                &mut |moved| Self::reject_unreadable_macos_settings(&moved, path),
            );
        };
        let unknown = super::unknown_key::UnknownKeys::new(source, Some(body));
        Self::parse_body_reporting(
            body,
            path,
            check_trust,
            &mut |field| {
                warn!("{}", unknown.message(&super::unknown_key::segments(field)));
            },
            // name the file the section is in, which for an include is not `path`
            &mut |moved| Self::report_macos_settings_move(moved, source),
        )
    }

    /// Fail like a malformed `[bootstrap.macos]` does: applying the rest of the config without
    /// this section could undo what it declares, such as exclusive login items.
    fn reject_unreadable_macos_settings(
        moved: &mise_config::bootstrap::MacosSettingsMove,
        path: &Path,
    ) -> eyre::Result<()> {
        match &moved.error {
            Some(err) => Err(eyre!(
                "invalid [bootstrap.settings.macos] in {}: {err}",
                display_path(path)
            )),
            None => Ok(()),
        }
    }

    fn report_macos_settings_move(
        moved: mise_config::bootstrap::MacosSettingsMove,
        path: &Path,
    ) -> eyre::Result<()> {
        Self::reject_unreadable_macos_settings(&moved, path)?;
        if moved.legacy {
            // The new spelling is ignored by mise versions before it, so warn only once
            // releases that read it have been out for six months.
            deprecated_at!(
                "2027.5.0",
                "2028.5.0",
                "bootstrap.macos.preferences",
                "macOS preferences under [bootstrap.macos] in {} are deprecated. Move dock, finder, keyboard, trackpad, defaults, defaults_entries, and login_items to [bootstrap.settings.macos].",
                display_path(path)
            );
        }
        for key in moved.unknown {
            warn!(
                "unknown key in {}: bootstrap.settings.macos.{key}",
                display_path(path)
            );
        }
        Ok(())
    }

    /// [`Self::parse_body`], handing each field the deserializer skipped to
    /// `on_unknown` instead of warning about it, and what moving `[bootstrap.settings.macos]`
    /// found to `on_macos_move`.
    fn parse_body_reporting(
        body: &str,
        path: &Path,
        check_trust: bool,
        on_unknown: &mut dyn FnMut(&serde_ignored::Path),
        on_macos_move: &mut dyn FnMut(
            mise_config::bootstrap::MacosSettingsMove,
        ) -> eyre::Result<()>,
    ) -> eyre::Result<Self> {
        if check_trust && !Self::is_trust_exempt(body, path) {
            trust_check(path)?;
        }
        trace!("parsing: {}", display_path(path));
        let des = toml::Deserializer::parse(body).map_err(|e| toml_parse_error(&e, body, path))?;
        let de_res = serde_ignored::deserialize(des, |p| on_unknown(&p));
        let mut rf: MiseToml = match de_res {
            Ok(rf) => rf,
            Err(err) => {
                Self::enforce_min_version_fallback(body)?;
                return Err(toml_parse_error(&err, body, path));
            }
        };
        if let Some(legacy_monorepo_root) = rf.experimental_monorepo_root.take() {
            deprecated_at!(
                "2026.7.7",
                "2027.12.0",
                "config.experimental_monorepo_root",
                "`experimental_monorepo_root` in {} is deprecated. Use `monorepo_root` instead.",
                display_path(path)
            );
            rf.monorepo_root.get_or_insert(legacy_monorepo_root);
        }
        if let Some(bootstrap) = rf.bootstrap.as_mut() {
            // the callback rejects a section it cannot read, naming the file it is in
            on_macos_move(bootstrap.move_macos_settings())?;
        }
        rf.loaded_hash = crate::install_layout::snapshots::bytes_hash_of(body.as_bytes());
        rf.context = BASE_CONTEXT.clone();
        rf.context.insert(
            "config_root",
            &config_root::config_root(path).to_string_lossy(),
        );
        rf.context
            .insert("config_source", &config_root::config_source(path));
        rf.update_context_env(env::PRISTINE_ENV.clone());
        rf.path = path.to_path_buf();
        let project_root = rf.project_root().map(|p| p.to_path_buf());
        for task in rf.tasks.0.values_mut() {
            task.config_source.clone_from(&rf.path);
            task.config_root = project_root.clone();
            task.record_late_secret_env(path)?;
        }
        // `{{ secrets.X }}` is allowed only in a task's own env values. Checked on the decoded
        // document, so an escaped delimiter is caught too; a body that cannot name `secrets`
        // (no such word, no escape that could spell it) is not parsed a second time.
        if crate::secrets::may_name_secrets(body)
            && let Ok(table) = toml::from_str::<toml::Table>(body)
        {
            crate::secrets::check_toml_locations(
                crate::secrets::TomlShape::MiseToml,
                &table,
                path,
            )?;
        }
        // trace!("{}", rf.dump()?);
        Ok(rf)
    }

    /// Whether the config file at `path` loads without trust (see
    /// [`Self::is_trust_exempt`]). Returns false for unreadable files and for
    /// non-mise.toml files (e.g. `.tool-versions`), which have their own flow.
    pub(crate) fn path_is_trust_exempt(path: &Path) -> bool {
        file::read_config_to_string(path).is_ok_and(|body| Self::is_trust_exempt(&body, path))
    }

    /// Whether this config body can be loaded without trusting the file.
    ///
    /// Safe configs cannot execute code or change mise's behavior beyond
    /// requesting tool versions and defining tasks, so there is nothing to
    /// gate behind a trust prompt. Anything else — env vars, hooks, settings,
    /// aliases, templates, tool options like `postinstall`/`install_env` —
    /// still requires trust.
    fn is_trust_exempt(body: &str, path: &Path) -> bool {
        if Settings::try_get().is_ok_and(|settings| settings.paranoid.config()) {
            return false;
        }
        // configs the user chose to ignore should stay unloaded rather than
        // becoming loadable because their content happens to be safe
        if is_config_ignored_via_setting(path)
            || is_persisted_ignored(&config_trust_root(path))
            || is_persisted_ignored(path)
        {
            return false;
        }
        is_safe_config_body(body)
    }

    fn doc(&self) -> eyre::Result<DocumentMut> {
        self.doc
            .lock()
            .unwrap()
            .get_or_try_init(|| {
                // A missing file is a new config. Any other failure, such as the
                // file having grown past the size limit, must not turn into an
                // empty document that a later `save` would write over the file.
                let body = match file::read_config_to_string(&self.path) {
                    Ok(body) => body,
                    Err(err)
                        if err.chain().any(|cause| {
                            cause
                                .downcast_ref::<std::io::Error>()
                                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                        }) =>
                    {
                        String::new()
                    }
                    Err(err) => return Err(err),
                };
                Ok(body.parse()?)
            })
            .cloned()
    }

    fn warn_deprecated_env_keys(&self) {
        if !self.env_file.is_empty() {
            deprecated_at!(
                LEGACY_ENV_KEYS_DEPRECATED_WARN_AT,
                LEGACY_ENV_KEYS_DEPRECATED_REMOVE_AT,
                "config.env_file",
                "`env_file` in {} is deprecated. Use `env._.file` instead.",
                display_path(&self.path)
            );
        }
        if !self.dotenv.is_empty() {
            deprecated_at!(
                LEGACY_ENV_KEYS_DEPRECATED_WARN_AT,
                LEGACY_ENV_KEYS_DEPRECATED_REMOVE_AT,
                "config.dotenv",
                "`dotenv` in {} is deprecated. Use `env._.file` instead.",
                display_path(&self.path)
            );
        }
        if !self.env_path.is_empty() {
            deprecated_at!(
                LEGACY_ENV_KEYS_DEPRECATED_WARN_AT,
                LEGACY_ENV_KEYS_DEPRECATED_REMOVE_AT,
                "config.env_path",
                "`env_path` in {} is deprecated. Use `env._.path` instead.",
                display_path(&self.path)
            );
        }
    }

    fn doc_mut(&self) -> eyre::Result<MutexGuard<'_, OnceCell<DocumentMut>>> {
        self.doc()?;
        Ok(self.doc.lock().unwrap())
    }

    pub fn set_backend_alias(&mut self, fa: &BackendArg, to: &str) -> eyre::Result<()> {
        self.doc_mut()?
            .get_mut()
            .unwrap()
            .entry("tool_alias")
            .or_insert_with(table)
            .as_table_like_mut()
            .unwrap()
            .insert(&fa.short, value(to));
        Ok(())
    }

    pub fn set_alias(&mut self, fa: &BackendArg, from: &str, to: &str) -> eyre::Result<()> {
        self.tool_alias
            .entry(fa.short.to_string())
            .or_default()
            .versions
            .insert(from.into(), to.into());
        let mut doc = self.doc_mut()?;
        let versions = doc
            .get_mut()
            .unwrap()
            .entry("tool_alias")
            .or_insert_with(table)
            .as_table_like_mut()
            .unwrap()
            .entry(&fa.to_string())
            .or_insert_with(table)
            .as_table_like_mut()
            .unwrap()
            .entry("versions")
            .or_insert_with(table);
        insert_preserving_decor(versions, from, value(to));
        Ok(())
    }

    pub fn remove_backend_alias(&mut self, fa: &BackendArg) -> eyre::Result<()> {
        let mut doc = self.doc_mut()?;
        let doc = doc.get_mut().unwrap();
        // Remove from both tool_alias and deprecated alias sections
        for section in ["tool_alias", "alias"] {
            if let Some(aliases) = doc.get_mut(section).and_then(|v| v.as_table_mut()) {
                aliases.remove(&fa.short);
                if aliases.is_empty() {
                    doc.as_table_mut().remove(section);
                }
            }
        }
        Ok(())
    }

    pub fn remove_alias(&mut self, fa: &BackendArg, from: &str) -> eyre::Result<()> {
        // Remove from both tool_alias and deprecated alias in memory
        for alias_map in [&mut self.tool_alias, &mut self.alias] {
            if let Some(aliases) = alias_map.get_mut(&fa.short) {
                aliases.versions.shift_remove(from);
                if aliases.versions.is_empty() && aliases.backend.is_none() {
                    alias_map.shift_remove(&fa.short);
                }
            }
        }
        let mut doc = self.doc_mut()?;
        let doc = doc.get_mut().unwrap();
        // Remove from both tool_alias and deprecated alias sections in doc
        for section in ["tool_alias", "alias"] {
            if let Some(aliases) = doc.get_mut(section).and_then(|v| v.as_table_mut()) {
                if let Some(alias) = aliases
                    .get_mut(&fa.to_string())
                    .and_then(|v| v.as_table_mut())
                {
                    if let Some(versions) = alias.get_mut("versions").and_then(|v| v.as_table_mut())
                    {
                        versions.remove(from);
                        if versions.is_empty() {
                            alias.remove("versions");
                        }
                    }
                    if alias.is_empty() {
                        aliases.remove(&fa.to_string());
                    }
                }
                if aliases.is_empty() {
                    doc.as_table_mut().remove(section);
                }
            }
        }
        Ok(())
    }

    pub fn set_shell_alias(&mut self, name: &str, command: &str) -> eyre::Result<()> {
        self.shell_alias.insert(name.into(), command.into());
        let mut doc = self.doc_mut()?;
        let shell_alias = doc
            .get_mut()
            .unwrap()
            .entry("shell_alias")
            .or_insert_with(table);
        insert_preserving_decor(shell_alias, name, value(command));
        Ok(())
    }

    /// Set `[skills.<name>]` to `decl`, keeping what is written around an
    /// entry that is already there.
    pub fn set_skill(
        &mut self,
        name: &str,
        decl: &mise_config::skills::SkillDecl,
    ) -> eyre::Result<()> {
        self.skills.insert(name.into(), decl.clone());
        let name = name.to_string();
        let decl = decl.clone();
        self.edit_doc(move |doc| {
            let skills = doc.entry("skills").or_insert_with(|| {
                let mut skills = toml_edit::Table::new();
                skills.set_implicit(true);
                Item::Table(skills)
            });
            let inline = skills.is_inline_table();
            let skills = skills
                .as_table_like_mut()
                .ok_or_else(|| eyre!("`skills` is not a table"))?;
            let entry = skills.entry(&name).or_insert_with(|| {
                if inline {
                    value(InlineTable::new())
                } else {
                    table()
                }
            });
            let entry = entry
                .as_table_like_mut()
                .ok_or_else(|| eyre!("`skills.{name}` is not a table"))?;
            for (key, new) in [
                ("source", Some(decl.source)),
                ("path", decl.path),
                ("ref", decl.git_ref),
                ("version", decl.version),
            ] {
                match new {
                    Some(new) => match entry.get_mut(key).and_then(Item::as_value_mut) {
                        // the comment after the value stays with it
                        Some(old) => {
                            let decor = old.decor().clone();
                            *old = new.into();
                            *old.decor_mut() = decor;
                        }
                        None => {
                            entry.insert(key, value(new));
                        }
                    },
                    None => {
                        entry.remove(key);
                    }
                }
            }
            Ok(())
        })
    }

    pub fn remove_shell_alias(&mut self, name: &str) -> eyre::Result<()> {
        self.shell_alias.shift_remove(name);
        let mut doc = self.doc_mut()?;
        let doc = doc.get_mut().unwrap();
        if let Some(shell_alias) = doc.get_mut("shell_alias").and_then(|v| v.as_table_mut()) {
            shell_alias.remove(name);
            if shell_alias.is_empty() {
                doc.as_table_mut().remove("shell_alias");
            }
        }
        Ok(())
    }

    pub fn update_env<V: Into<Value>>(&mut self, key: &str, value: V) -> eyre::Result<()> {
        self.set_env_item(key, toml_edit::value(value))
    }

    /// Writes `item` as the value of `key` in this file's `env`.
    ///
    /// When `env` is a list of tables (`[[env]]`), mise reads the groups in file order and a
    /// later one overrides an earlier one. So the group rewritten is the last one that sets
    /// `key`, and a key no group sets goes into the last group: either way the new value is
    /// the one that reading the groups in order ends with, as it is with a single `[env]`.
    ///
    /// Entries with `tools = true` are the exception to file order: mise applies them after
    /// every plain entry, in file order among themselves. When any group sets `key` that way,
    /// the last one that does is rewritten instead, and the entry stays `tools = true`, since
    /// a plain value would lose to the `tools = true` entries of other groups and other config
    /// files.
    ///
    /// A `.` in `key` descends into a nested table, unless a group has an entry named exactly
    /// `key`. Fails, leaving the document as it was, when mise could not load the result.
    fn set_env_item(&mut self, key: &str, item: Item) -> eyre::Result<()> {
        let path = &self.path;
        self.edit_doc(|doc| {
            let mut groups = env_tables_mut(doc, path)?;
            // an entry named exactly `key` is that variable, whatever dots its name has
            if let Some(last) = groups.iter().rposition(|group| group.names(key)) {
                let after_tools = groups.iter().rposition(|group| group.after_tools(key));
                let item = match after_tools {
                    Some(_) => with_tools(item),
                    None => item,
                };
                groups
                    .swap_remove(after_tools.unwrap_or(last))
                    .set_named(key, item);
                return Ok(());
            }
            let mut group = match groups.iter().rposition(|group| group.sets(key)) {
                Some(i) => groups.swap_remove(i),
                None => match groups.pop() {
                    Some(last) => last,
                    None => bail!(
                        "cannot set {key} in {}: `env` is an empty list, so there is no table to add it to",
                        display_path(path)
                    ),
                },
            };
            group.set(key, item).map_err(|part| {
                eyre!(
                    "cannot set {key} in {}: `{part}` is not a table",
                    display_path(path)
                )
            })?;
            if key.contains('.') {
                load_env(doc).wrap_err_with(|| {
                    format!(
                        "cannot set {key} in {}: mise could not load `env` with it set",
                        display_path(path)
                    )
                })?;
            }
            Ok(())
        })
    }

    /// Runs `edit` on a copy of the document and keeps the copy only when `edit` succeeds, so
    /// an edit that fails part way changes nothing.
    fn edit_doc(
        &self,
        edit: impl FnOnce(&mut DocumentMut) -> eyre::Result<()>,
    ) -> eyre::Result<()> {
        let mut doc = self.doc_mut()?;
        let doc = doc.get_mut().unwrap();
        let mut edited = doc.clone();
        edit(&mut edited)?;
        *doc = edited;
        Ok(())
    }

    /// Set `[bootstrap.packages]."<manager>:<package>" = "<version>"`,
    /// creating the tables as needed ("latest" means no pin)
    pub fn update_bootstrap_package(&mut self, spec: &str, version: &str) -> eyre::Result<()> {
        let packages = &mut self.bootstrap.get_or_insert_with(Default::default).packages;
        let (preserve_options, reset_absent) = match packages.get_mut(spec) {
            Some(PackageTomlConfig::Options(options)) => {
                options.version = version.to_string();
                let reset_absent =
                    options.state == mise_config::packages::PackageDesiredStateTomlConfig::Absent;
                options.state = mise_config::packages::PackageDesiredStateTomlConfig::Present;
                (true, reset_absent)
            }
            _ => {
                packages.insert(
                    spec.to_string(),
                    PackageTomlConfig::Version(version.to_string()),
                );
                (false, false)
            }
        };
        let mut doc = self.doc_mut()?;
        let bootstrap = doc
            .get_mut()
            .unwrap()
            .entry("bootstrap")
            .or_insert_with(table)
            .as_table_mut()
            .unwrap();
        // don't render an empty [bootstrap] header above [bootstrap.packages]
        bootstrap.set_implicit(true);
        let packages = bootstrap
            .entry("packages")
            .or_insert_with(table)
            .as_table_mut()
            .unwrap();
        if preserve_options && let Some(item) = packages.get_mut(spec) {
            if let Some(options) = item.as_value_mut().and_then(Value::as_inline_table_mut) {
                options.insert("version", Value::from(version));
                if reset_absent {
                    options.insert("state", Value::from("present"));
                }
                return Ok(());
            }
            if item.as_table().is_some() {
                insert_preserving_decor(item, "version", value(version));
                if reset_absent {
                    insert_preserving_decor(item, "state", value("present"));
                }
                return Ok(());
            }
        }
        let key = get_key_with_decor(packages, spec);
        let value_decor = get_value_decor(packages, spec);
        let mut item = toml_edit::value(version);
        set_value_decor(&mut item, &value_decor);
        packages.insert_formatted(&key, item);
        Ok(())
    }

    /// Update a package while inheriting table-form options when this file does not declare it.
    #[cfg(unix)]
    pub fn update_bootstrap_package_with_fallback(
        &mut self,
        spec: &str,
        version: &str,
        fallback: Option<&PackageTomlConfig>,
    ) -> eyre::Result<()> {
        let is_missing = self
            .bootstrap
            .as_ref()
            .is_none_or(|bootstrap| !bootstrap.packages.contains_key(spec));
        if is_missing
            && let Some(PackageTomlConfig::Options(options)) = fallback
            && (!options.os.is_empty()
                || !options.env.is_empty()
                || options.adopt.is_some()
                || options.appdir.is_some()
                || !options.options.is_empty())
        {
            let mut options = options.clone();
            options.version = version.to_string();
            options.state = mise_config::packages::PackageDesiredStateTomlConfig::Present;
            self.bootstrap
                .get_or_insert_with(Default::default)
                .packages
                .insert(
                    spec.to_string(),
                    PackageTomlConfig::Options(options.clone()),
                );

            let mut doc = self.doc_mut()?;
            let bootstrap = doc
                .get_mut()
                .unwrap()
                .entry("bootstrap")
                .or_insert_with(table)
                .as_table_mut()
                .unwrap();
            bootstrap.set_implicit(true);
            let packages = bootstrap
                .entry("packages")
                .or_insert_with(table)
                .as_table_mut()
                .unwrap();
            let mut value = InlineTable::new();
            value.insert("version", Value::from(version));
            if !options.os.is_empty() {
                let mut os = Array::new();
                os.extend(options.os);
                value.insert("os", Value::Array(os));
            }
            if !options.env.is_empty() {
                let mut env = Array::new();
                env.extend(options.env);
                value.insert("env", Value::Array(env));
            }
            if let Some(adopt) = options.adopt {
                value.insert("adopt", Value::from(adopt));
            }
            if let Some(appdir) = &options.appdir {
                value.insert("appdir", Value::from(appdir));
            }
            if !options.options.is_empty() {
                let mut formula_options = Array::new();
                formula_options.extend(options.options);
                value.insert("options", Value::Array(formula_options));
            }
            packages.insert(spec, Item::Value(Value::InlineTable(value)));
            return Ok(());
        }
        self.update_bootstrap_package(spec, version)
    }

    /// Set `[bootstrap.brew.taps]."<owner>/<tap>" = "<url>"`, creating the
    /// tables as needed. Only used by the `#[cfg(unix)]` brew CLI commands.
    #[cfg(unix)]
    pub fn update_bootstrap_brew_tap(&mut self, tap: &str, url: &str) -> eyre::Result<()> {
        self.bootstrap
            .get_or_insert_with(Default::default)
            .brew
            .taps
            .insert(tap.to_string(), url.to_string());
        let mut doc = self.doc_mut()?;
        let bootstrap = doc
            .get_mut()
            .unwrap()
            .entry("bootstrap")
            .or_insert_with(table)
            .as_table_mut()
            .unwrap();
        bootstrap.set_implicit(true);
        let brew = bootstrap
            .entry("brew")
            .or_insert_with(table)
            .as_table_mut()
            .unwrap();
        brew.set_implicit(true);
        let taps = brew
            .entry("taps")
            .or_insert_with(table)
            .as_table_mut()
            .unwrap();
        let key = get_key_with_decor(taps, tap);
        let value_decor = get_value_decor(taps, tap);
        let mut item = toml_edit::value(url);
        set_value_decor(&mut item, &value_decor);
        taps.insert_formatted(&key, item);
        Ok(())
    }

    #[cfg(unix)]
    pub fn remove_bootstrap_brew_tap(&mut self, tap: &str) -> eyre::Result<()> {
        if let Some(bootstrap) = &mut self.bootstrap {
            bootstrap.brew.taps.shift_remove(tap);
        }
        let mut doc = self.doc_mut()?;
        let doc = doc.get_mut().unwrap();
        if let Some(bootstrap) = doc.get_mut("bootstrap").and_then(|v| v.as_table_mut())
            && let Some(brew) = bootstrap.get_mut("brew").and_then(|v| v.as_table_mut())
            && let Some(taps) = brew.get_mut("taps").and_then(|v| v.as_table_mut())
        {
            taps.remove(tap);
            if taps.is_empty() {
                brew.remove("taps");
                if brew.is_empty() {
                    bootstrap.remove("brew");
                    if bootstrap.is_empty() {
                        doc.remove("bootstrap");
                    }
                }
            }
        }
        Ok(())
    }

    pub fn update_env_age(
        &mut self,
        key: &str,
        value: &str,
        format: Option<AgeFormat>,
    ) -> eyre::Result<()> {
        // Create the age inline table
        let mut outer_table = InlineTable::new();

        // Check if we need the complex format or can use simplified form
        match format {
            Some(AgeFormat::Zstd) => {
                // Non-default format, use full form: {age = {value = "...", format = "zstd"}}
                let mut age_table = InlineTable::new();
                age_table.insert("value", value.into());
                age_table.insert("format", "zstd".into());
                outer_table.insert("age", Value::InlineTable(age_table));
            }
            Some(AgeFormat::Raw) | None => {
                // Default format or no format, use simplified form: {age = "..."}
                outer_table.insert("age", value.into());
            }
        }

        self.set_env_item(key, Item::Value(Value::InlineTable(outer_table)))
    }

    /// Removes `key` from this file's `env`: from every group when `env` is a list of tables
    /// (`[[env]]`), since an earlier group's value would otherwise take over.
    ///
    /// `key` is read the way [`Self::update_env`] reads it: when a group has an entry named
    /// exactly `key`, those entries are what is removed, and an entry a `.` in `key` could also
    /// descend to is left alone. Only otherwise does a `.` descend into a nested table.
    ///
    /// Taking a key out of a nested table can leave something mise refuses to load, such as a
    /// variable with options and no value. That fails, leaving the document as it was.
    pub fn remove_env(&mut self, key: &str) -> eyre::Result<()> {
        let path = &self.path;
        self.edit_doc(|doc| {
            let mut groups = env_tables_mut(doc, path)?;
            let named = groups.iter().any(|group| group.names(key));
            for group in &mut groups {
                if named {
                    group.remove_named(key);
                } else {
                    group.remove(key);
                }
            }
            if !named && key.contains('.') {
                load_env(doc).wrap_err_with(|| {
                    format!(
                        "cannot unset {key} in {}: mise could not load `env` without it",
                        display_path(path)
                    )
                })?;
            }
            Ok(())
        })
    }

    // Merge base OS env vars with env sections from this file,
    // so they are available for templating.
    // Note this only merges regular key-value variables; referenced files are not resolved.
    fn update_context_env(&mut self, mut base_env: EnvMap) {
        for e in &self.env.0 {
            match e {
                EnvDirective::Val(key, value, _) => {
                    base_env.insert(key.clone(), value.clone());
                }
                EnvDirective::Default(key, value, _)
                    if base_env.get(key).is_none_or(|v| v.is_empty()) =>
                {
                    base_env.insert(key.clone(), value.clone());
                }
                _ => {}
            }
        }
        self.context.insert("env", &base_env);
    }

    fn parse_template(&self, input: &str) -> eyre::Result<String> {
        self.parse_template_with_context(&self.template_context(), input)
    }

    /// Context for a version request that only became invalid after its template was rendered.
    ///
    /// Deserialization no longer validates the version, so this is the first place such a failure
    /// can surface — and it is far from the file that caused it. Name the file, and show the
    /// template alongside what it produced, since neither alone explains the error.
    fn tool_request_error_context(
        &self,
        short: &str,
        tool: &MiseTomlTool,
        rendered: &str,
    ) -> String {
        let where_ = format!("{short} in {}", display_path(&self.path));
        if tool.request == rendered {
            format!("invalid version for {where_}")
        } else {
            format!(
                "invalid version for {where_}: {} rendered to {rendered:?}",
                tool.request
            )
        }
    }

    /// The context a tool's version and options are rendered with.
    fn tool_template_context(&self) -> TeraContext {
        let mut context = self.context.clone();
        // A file that sees another directory's config takes that directory's
        // env, never the current one's.
        let current = Config::maybe_get();
        let env_results = if self.template_view.get().is_some() {
            self.template_env.get()
        } else {
            current
                .as_ref()
                .and_then(|config| config.env_results_cached())
        };
        if let Some(env_results) = env_results {
            let mut env_vars: EnvMap =
                if let Some(existing_env) = context.get("env").and_then(|v| v.as_map()) {
                    existing_env
                        .iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.to_string(), s.to_string())))
                        .collect()
                } else {
                    env::PRISTINE_ENV.clone()
                };
            for key in &env_results.env_remove {
                env_vars.remove(key);
            }
            env_vars.extend(
                env_results
                    .env
                    .iter()
                    .map(|(k, (v, _))| (k.clone(), v.clone())),
            );
            context.insert("env", &env_vars);
        }
        self.insert_resolved_vars(&mut context);
        context
    }

    /// Render the templates in a tool's backend options and `install_env`.
    fn render_tool_options(
        &self,
        context: &TeraContext,
        ba: &BackendArg,
        options: &mut ToolVersionOptions,
    ) -> eyre::Result<()> {
        // Add placeholder for version since it's not available at config load time
        // This preserves {{ version }} in the output for install-time rendering
        let mut opts_context = context.clone();
        opts_context.insert("version", &crate::tera::mark_deferred("{{ version }}"));
        // The http and s3 backends re-render their url/checksum_url per
        // target platform (host at install, any target during `mise
        // lock`), so only those two options defer os()/arch() instead of
        // resolving them now. Every other option (here and for other
        // backends) is consumed verbatim, so it keeps host resolution at
        // config load — deferring it would leak raw `{{ os() }}`
        // fragments into consumers that never render again (e.g.
        // checksum_expr).
        let defer_os_arch = matches!(
            ba.backend_type(),
            crate::backend::backend_type::BackendType::Http
                | crate::backend::backend_type::BackendType::S3
        );
        // `install_env` is a typed core option, so it never reaches the
        // `opts` loop below and its values went to the installer
        // unrendered — `{{ env.HOME }}` arrived literally, unlike every
        // other tool option (#13306). Render it here, with `version`
        // bound to itself so the placeholder still round-trips: core
        // options are deliberately exempt from the backend `{version}`
        // normalization, and nothing renders `install_env` again later.
        let mut install_env_context = context.clone();
        install_env_context.insert("version", "{{version}}");
        for value in options.core.install_env.values_mut() {
            if let EnvValue::String(s) = value {
                *s = self.parse_template_with_context(&install_env_context, s)?;
            }
        }
        for (k, v) in options.opts.iter_mut() {
            self.parse_tool_option_value_template(&opts_context, Some(k), v, defer_os_arch)?;
        }
        Ok(())
    }

    /// The templates `replace_versions` can write back for `ba`: this file's, and those of the
    /// other loaded configs, which `mise use` copies options from. Each is rendered by the config
    /// that declares it. An inherited template is kept only for the options it renders the same
    /// way here: one that depends on its own file, such as `{{ config_root }}/bin`, means another
    /// path in this file, so its value is written rendered, keeping what it pointed to.
    ///
    /// Safe mode loads project config without trust, so there only global and system config
    /// lend their templates. Copied into another file, a project's template would render again
    /// in a later run without safe mode, which trusts that file.
    fn templates_for_rewrite(&self, ba: &BackendArg) -> Vec<ToolOptionTemplate> {
        let mut templates = self.tool_option_templates(ba);
        let Some(config) = Config::maybe_get() else {
            return templates;
        };
        let safe_mode = Settings::safe_mode();
        let mut context = None;
        for cf in config.config_files.values() {
            if cf.get_path() == self.path || (safe_mode && !is_global_config(cf.get_path())) {
                continue;
            }
            for mut template in cf.tool_option_templates(ba) {
                let context = context.get_or_insert_with(|| self.tool_template_context());
                let mut here = template.written.clone();
                if self.render_tool_options(context, ba, &mut here).is_err() {
                    continue;
                }
                template
                    .rendered
                    .opts
                    .retain(|k, v| here.opts.get(k) == Some(v));
                template
                    .rendered
                    .core
                    .install_env
                    .retain(|k, v| here.install_env.get(k) == Some(v));
                templates.push(template);
            }
        }
        templates
    }

    fn build_tool_request_set(&self, skip_templated: bool) -> eyre::Result<ToolRequestSet> {
        let source = ToolSource::MiseToml(self.path.clone());
        let mut trs = ToolRequestSet::new();
        let tools = self.tools.lock().unwrap();
        let count = tools.values().map(|tvp| tvp.0.len()).sum();
        ensure_tool_request_count(&self.path, count)?;
        let context = self.tool_template_context();
        for (ba, tvp) in tools.iter() {
            for tool in &tvp.0 {
                if skip_templated && tool_has_template(tool) {
                    continue;
                }
                let version = self.parse_template_with_context(&context, &tool.request)?;
                // taken before `ba` is consumed below
                let short = ba.short.clone();
                let tvr = if let Some(mut options) = tool.options.clone() {
                    self.render_tool_options(&context, ba, &mut options)
                        .wrap_err_with(|| {
                            let p = display_path(&self.path);
                            format!("in the options of tool {short} in {p}")
                        })?;
                    let mut ba = ba.clone();
                    // The registry entry this version is routed to supplies the defaults:
                    // a backend can carry other options for another version range, and a
                    // version range can select another backend.
                    let registry_ba = ba.with_registry_version(&version);
                    let registry_ba = registry_ba.as_ref().unwrap_or(&ba);
                    // Start with cached options but filter out install-time-only options
                    // when config provides its own options. This allows:
                    // - Changing url/asset_pattern/checksum without reinstall issues
                    // - Replacing stale layout options like bin_path with current config values
                    let mut ba_opts = registry_ba.opts().clone();
                    let backend_type = registry_ba.backend_type();
                    ba_opts.opts.retain(|k, _| {
                        !crate::backend::is_install_time_option_key_for_type(&backend_type, k)
                    });
                    ba_opts.apply_overrides(&options);
                    // Re-apply registry defaults for install-time keys not overridden by user.
                    // The filtering above strips both stale install-state cache AND registry
                    // defaults. We want to keep registry defaults while discarding stale cache.
                    if let Some(rt) = crate::registry::REGISTRY.get(ba.short.as_str()) {
                        let full = registry_ba.full();
                        // Get structured options from registry (table-format backends)
                        let mut registry_opts =
                            rt.backend_options(&full, registry_ba.registry_version());
                        // Also parse inline options from [key=val,...] in the full string
                        if let Some(start) = full.rfind('[')
                            && full.ends_with(']')
                        {
                            let inline = crate::toolset::parse_tool_options(
                                &full[start + 1..full.len() - 1],
                            );
                            for (k, v) in inline.opts {
                                registry_opts.opts.entry(k).or_insert(v);
                            }
                        }
                        crate::toolset::fill_registry_defaults(&mut ba_opts, registry_opts);
                    }
                    // Replace config-owned fields rather than merging them with cached values.
                    // This intentionally supersedes apply_overrides above so omitted values clear
                    // stale cache and install_env does not retain cached entries.
                    ba_opts.os = options.os.clone();
                    ba_opts.depends = options.depends.clone();
                    ba_opts.install_env = options.install_env.clone();
                    ba.set_opts(Some(ba_opts.clone()));
                    ToolRequest::new_with_options(ba.into(), &version, ba_opts, source.clone())
                        .wrap_err_with(|| self.tool_request_error_context(&short, tool, &version))?
                } else {
                    ToolRequest::new(ba.clone().into(), &version, source.clone())
                        .wrap_err_with(|| self.tool_request_error_context(&short, tool, &version))?
                };
                trs.add_version(tvr, &source);
            }
        }
        Ok(trs)
    }

    fn parse_template_with_context(
        &self,
        context: &TeraContext,
        input: &str,
    ) -> eyre::Result<String> {
        if !contains_template_syntax(input) {
            return Ok(input.to_string());
        }
        let dir = self.path.parent();
        let mut tera = get_tera(dir);
        let output =
            render_config_str(&mut tera, input, context, &self.path).wrap_err_with(|| {
                let p = display_path(&self.path);
                eyre!("failed to parse template {input} in {p}")
            })?;
        Ok(output)
    }

    fn template_context(&self) -> TeraContext {
        let mut context = self.context.clone();
        self.insert_resolved_vars(&mut context);
        context
    }

    fn insert_resolved_vars(&self, context: &mut TeraContext) {
        if let Some((cwd, vars)) = self.template_view.get() {
            context.insert("cwd", &cwd.to_string_lossy());
            context.insert("vars", vars);
            return;
        }
        if context.get("vars").is_some() {
            return;
        }
        let Some(config) = Config::maybe_get() else {
            return;
        };
        if let Some(vars_results) = config.vars_results_cached() {
            let vars = vars_results
                .vars
                .iter()
                .map(|(k, (v, _))| (k.clone(), v.clone()))
                .collect::<IndexMap<_, _>>();
            context.insert("vars", &vars);
        } else if !config.vars.is_empty() {
            context.insert("vars", &config.vars);
        }
    }

    /// Render a tool-option template at config-load time, resolving env/vars but
    /// deferring `os()`/`arch()` (re-emitted as `{{ os() }}`/`{{ arch() }}`) so
    /// backends can render them for the host at install time or for an arbitrary
    /// target during cross-platform `mise lock`.
    fn parse_tool_option_template(
        &self,
        context: &TeraContext,
        input: &str,
    ) -> eyre::Result<String> {
        if !contains_template_syntax(input) {
            return Ok(input.to_string());
        }
        let dir = self.path.parent();
        let mut tera = crate::tera::get_tera_preserving_os_arch(dir);
        let output =
            render_config_str(&mut tera, input, context, &self.path).wrap_err_with(|| {
                let p = display_path(&self.path);
                eyre!("failed to parse template {input} in {p}")
            })?;
        Ok(output)
    }

    fn parse_tool_option_value_template(
        &self,
        context: &TeraContext,
        key: Option<&str>,
        value: &mut toml::Value,
        defer_os_arch: bool,
    ) -> eyre::Result<()> {
        match value {
            toml::Value::String(s) => {
                let preserve_os_arch = defer_os_arch && matches!(key, Some("url" | "checksum_url"));
                *s = render_option_for_backend(shield_version_expressions(s), |shielded| {
                    if preserve_os_arch {
                        self.parse_tool_option_template(context, shielded)
                    } else {
                        self.parse_template_with_context(context, shielded)
                    }
                })
                .wrap_err_with(|| format!("in tool option {}", key.unwrap_or("value")))?;
            }
            toml::Value::Array(values) => {
                for value in values {
                    self.parse_tool_option_value_template(context, key, value, defer_os_arch)?;
                }
            }
            toml::Value::Table(table) => {
                for (key, value) in table.iter_mut() {
                    self.parse_tool_option_value_template(
                        context,
                        Some(key),
                        value,
                        defer_os_arch,
                    )?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

static VERSION_WORD: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"(^|[^.\w])version\b").unwrap());

static QUOTED_LITERAL: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r#""[^"]*"|'[^']*'|`[^`]*`"#).unwrap());

/// A `{% raw %}` block at the start of the text. Anchored, so trying it at a tag that is no
/// block reads that tag alone and not the rest of the option.
static RAW_BLOCK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?s)^\{%(-?)\s*raw\s*(-?)%\}(.*?)\{%(-?)\s*endraw\s*(-?)%\}").unwrap()
});
/// A `{% raw %}` tag at the start of the text.
static RAW_OPEN: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"^\{%-?\s*raw\s*-?%\}").unwrap());

/// Template code taken out of a tool option for the backend's render, and the marker its
/// placeholders carry. The marker holds a random number drawn for each option, so text an env
/// var or a command puts into the config-load render cannot forge a placeholder and be put back
/// as code.
#[derive(Debug, Default)]
pub(crate) struct Deferred {
    mark: String,
    exprs: Vec<String>,
}

impl Deferred {
    /// Keep `expr` for the backend's render and return the placeholder that stands for it.
    fn defer(&mut self, expr: String) -> String {
        if self.mark.is_empty() {
            self.mark = format!(
                "__mise_deferred_version_expression_{}_",
                ::rand::random::<u64>()
            );
        }
        self.exprs.push(expr);
        format!("{}{}__", self.mark, self.exprs.len() - 1)
    }

    /// Put the deferred code back in `rendered`, the escaped output of the config-load render. A
    /// `{` on either side of the seam between code put back and the text next to it is escaped
    /// too: substituted text that ends in `{` would otherwise join the `{{` of the code after it
    /// into `{{{`, and code that ends in `{`, such as a raw block of a single `{`, would join a
    /// substituted `{ x }}` after it into a live `{{ x }}`.
    ///
    /// This is one pass over `rendered` that looks up each placeholder where it finds it, so an
    /// option with many blocks costs no more than its length.
    fn restore(&self, rendered: String) -> String {
        if self.exprs.is_empty() {
            return rendered;
        }
        /// Append `text` to `out`, escaping a `{` that `out` ends with when `text` would complete
        /// it into an opener.
        fn push_after(out: &mut String, text: &str) {
            if out.ends_with('{') && text.starts_with(['{', '%', '#']) {
                out.pop();
                out.push_str("{{ \"{\" }}");
            }
            out.push_str(text);
        }
        let mut out = String::with_capacity(rendered.len());
        let mut rest = rendered.as_str();
        while let Some(at) = rest.find(&self.mark) {
            let after = &rest[at + self.mark.len()..];
            let digits = after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            let number = &after[..digits];
            // the number as `defer` writes it, then the closing `__`
            let expr = number
                .parse::<usize>()
                .ok()
                .filter(|i| i.to_string() == number && after[digits..].starts_with("__"))
                .and_then(|i| self.exprs.get(i));
            let Some(expr) = expr else {
                push_after(&mut out, &rest[..at + self.mark.len()]);
                rest = after;
                continue;
            };
            push_after(&mut out, &rest[..at]);
            if out.ends_with('{') {
                out.pop();
                out.push_str("{{ \"{\" }}");
            }
            out.push_str(expr);
            rest = &after[digits + 2..];
        }
        push_after(&mut out, rest);
        out
    }
}

/// Render a tool option that a backend renders again once the version and platform are known.
/// `shielded` is the option with the code deferred to the backend swapped for markers (from
/// [`shield_raw_blocks`] or [`shield_version_expressions`]). `render` renders the rest, and
/// everything it substituted (an env var, a directory name, a command's output) is escaped, so
/// in the backend's render only the deferred code and the spans marked with
/// [`crate::tera::mark_deferred`] are template code.
pub(crate) fn render_option_for_backend(
    shield: eyre::Result<(String, Deferred)>,
    render: impl FnOnce(&str) -> eyre::Result<String>,
) -> eyre::Result<String> {
    let (shielded, deferred) = shield?;
    let rendered = crate::tera::escape_rendered_data(&render(&shielded)?)?;
    Ok(deferred.restore(rendered))
}

/// What [`scan_template`] finds in an option. Each item says whether it sits in the body of a
/// `{% filter %}`, `{% macro %}` or block `{% set %}` section. The template changes or moves what
/// such a body renders to before it reaches the option, so code taken out of one for the
/// backend's render could not be put back where it belongs.
#[derive(Default)]
struct TemplateScan<'a> {
    /// The `{% raw %}` blocks: each block's start, its regex captures and whether it is in a
    /// section.
    blocks: Vec<(usize, regex::Captures<'a>, bool)>,
    /// The `{{ }}` expressions: each one's span and whether it is in a section. An expression
    /// in a comment, a string literal or a raw block is text, not one of these.
    exprs: Vec<(std::ops::Range<usize>, bool)>,
}

/// Whether a `{% %}` tag opens a section whose body the template renders somewhere other than
/// in place (`Some(true)`), closes one (`Some(false)`), or neither.
fn section_tag(tag: &str) -> Option<bool> {
    let inner = tag
        .trim_start_matches("{%")
        .trim_end_matches("%}")
        .trim_matches(|c: char| c == '-' || c.is_whitespace());
    let (name, rest) = inner.split_once(char::is_whitespace).unwrap_or((inner, ""));
    match name {
        "filter" | "macro" => Some(true),
        // `{% set x = .. %}` is a statement; `{% set x %}..{% endset %}` captures a body
        "set" | "set_global" => (!rest.contains('=')).then_some(true),
        "endfilter" | "endmacro" | "endset" => Some(false),
        _ => None,
    }
}

/// The `{% raw %}` blocks and `{{ }}` expressions of `input` that are template syntax, not text
/// inside a string literal of a `{{ }}` or `{% %}` tag or inside a comment, each with whether it
/// is in a section. One pass, so the work grows with the length of `input` alone.
fn scan_template(input: &str) -> TemplateScan<'_> {
    let mut scan = TemplateScan::default();
    // How many sections are open here. Tera rejects a section left open; until then it runs to
    // the end.
    let mut open_sections = 0usize;
    let mut at = 0;
    while let Some(offset) = input[at..].find('{') {
        let start = at + offset;
        let rest = &input[start..];
        let close = if rest.starts_with("{%") {
            if let Some(caps) = RAW_BLOCK.captures(rest) {
                at = start + caps[0].len();
                scan.blocks.push((start, caps, open_sections > 0));
                continue;
            }
            if RAW_OPEN.is_match(rest) {
                // No `{% endraw %}` follows this tag, so none follows a later one either.
                break;
            }
            "%}"
        } else if rest.starts_with("{{") {
            "}}"
        } else if rest.starts_with("{#") {
            "#}"
        } else {
            at = start + 1;
            continue;
        };
        match crate::tera::template_tag_end(rest, close) {
            Some(end) => {
                match close {
                    "%}" => match section_tag(&rest[..end]) {
                        Some(true) => open_sections += 1,
                        Some(false) => open_sections = open_sections.saturating_sub(1),
                        None => {}
                    },
                    "}}" => scan.exprs.push((start..start + end, open_sections > 0)),
                    _ => {}
                }
                at = start + end;
            }
            // Tera rejects a tag with no closer; nothing after it is a block.
            None => break,
        }
    }
    scan
}

/// The error for code to keep for the backend's render that sits in a section (see
/// [`TemplateScan`]).
fn deferred_code_in_section(code: &str) -> eyre::Report {
    eyre!(
        "`{code}` is inside a `{{% filter %}}`, `{{% macro %}}` or `{{% set %}}` section, \
         which would change it before the backend renders it; move it out of the section"
    )
}

/// The body of a `{% raw %}` block is written to be rendered by the backend, so it is swapped
/// for a marker and put back as template code after the config-load render. The block's `-`
/// markers trim whitespace as they do when the block is rendered: the inner ones trim the body
/// here, and the outer ones stay on the tags left around the marker, so the render trims the
/// text next to the block. Raw tags inside a string literal or a comment are text, not a block.
///
/// A block in a `{% filter %}`, `{% macro %}` or block `{% set %}` section renders here as
/// the text it holds, so the section acts on it, when that text has no template syntax; one
/// that holds code for the backend is an error, since the section would act on the marker.
pub(crate) fn shield_raw_blocks(input: &str) -> eyre::Result<(String, Deferred)> {
    let mut deferred = Deferred::default();
    // Most option values hold no block, and the first use of the regex
    // compiles it, which costs more than everything else a command does here.
    if !input.contains("{%") {
        return Ok((input.to_string(), deferred));
    }
    let scan = scan_template(input);
    let mut shielded = String::with_capacity(input.len());
    let mut copied = 0;
    for (start, caps, in_section) in &scan.blocks {
        let start = *start;
        let mut body = &caps[3];
        if !caps[2].is_empty() {
            body = body.trim_start();
        }
        if !caps[4].is_empty() {
            body = body.trim_end();
        }
        if *in_section {
            if contains_template_syntax(body) {
                return Err(deferred_code_in_section(&caps[0]));
            }
            continue;
        }
        let marker = deferred.defer(body.to_string());
        shielded.push_str(&input[copied..start]);
        shielded.push_str(&format!(
            "{{%{} raw %}}{marker}{{% endraw {}%}}",
            &caps[1], &caps[5]
        ));
        copied = start + caps[0].len();
    }
    shielded.push_str(&input[copied..]);
    Ok((shielded, deferred))
}

/// `version` is not known at config load, so a bare `{{ version }}` renders to itself through a
/// placeholder. A filter or function on it (`{{ version | replace(..) }}`) would instead act on
/// that placeholder text, so every other `{{ }}` expression that reads `version` is swapped for
/// a marker here and put back verbatim afterwards, to be rendered once the version is known.
/// Raw blocks are deferred as [`shield_raw_blocks`] does, and an expression to defer that sits in
/// a section is an error for the same reason. A bare `{{ version }}` in a section is left to the
/// render: it may read a local `version`, and a section that changes the placeholder makes
/// [`crate::tera::escape_rendered_data`] fail.
fn shield_version_expressions(input: &str) -> eyre::Result<(String, Deferred)> {
    let (input, mut deferred) = shield_raw_blocks(input)?;
    if !input.contains("{{") {
        return Ok((input, deferred));
    }
    let scan = scan_template(&input);
    let mut shielded = String::with_capacity(input.len());
    let mut copied = 0;
    for (span, in_section) in &scan.exprs {
        let expr = &input[span.clone()];
        let inner = expr
            .trim_start_matches("{{")
            .trim_end_matches("}}")
            .trim_matches(['-', ' ']);
        let code = QUOTED_LITERAL.replace_all(inner, "");
        if inner == "version" || !VERSION_WORD.is_match(&code) {
            continue;
        }
        if *in_section {
            return Err(deferred_code_in_section(expr));
        }
        shielded.push_str(&input[copied..span.start]);
        shielded.push_str(&deferred.defer(expr.to_string()));
        copied = span.end;
    }
    shielded.push_str(&input[copied..]);
    Ok((shielded, deferred))
}

/// Whether anything that selects or configures a tool is a template: its version,
/// a backend option, or an `install_env` value.
fn tool_has_template(tool: &MiseTomlTool) -> bool {
    contains_template_syntax(&tool.request)
        || tool.options.as_ref().is_some_and(|options| {
            options.opts.values.values().any(toml_value_has_template)
                || options.core.install_env.values().any(
                    |value| matches!(value, EnvValue::String(s) if contains_template_syntax(s)),
                )
        })
}

/// The tools with a version to request: an empty list declares nothing.
fn declared_tool_names(tools: &IndexMap<BackendArg, MiseTomlToolList>) -> Vec<String> {
    tools
        .iter()
        .filter(|(_, list)| !list.0.is_empty())
        .map(|(ba, _)| ba.short.clone())
        .collect()
}

impl ConfigFile for MiseToml {
    fn get_path(&self) -> &Path {
        self.path.as_path()
    }

    fn min_version(&self) -> Option<&MinVersionSpec> {
        self.min_version.as_ref()
    }

    fn settings(&self) -> Option<&SettingsPartial> {
        Some(&self.settings)
    }

    fn plugins(&self) -> eyre::Result<HashMap<String, String>> {
        self.plugins
            .clone()
            .into_iter()
            .map(|(k, v)| {
                let v = self.parse_template(&v)?;
                Ok((k, resolve_plugin_source_path(&self.path, v)?))
            })
            .collect()
    }

    fn daemon_declarations(&self) -> IndexMap<String, crate::daemons::Declaration> {
        self.daemons.clone()
    }

    fn daemon_providers(&self) -> IndexMap<String, toml::Table> {
        self.daemon_providers.clone()
    }

    fn daemon_settings(&self) -> Option<crate::daemons::DaemonSettings> {
        self.daemons_settings.clone()
    }
    fn daemon_group_declarations(&self) -> IndexMap<String, crate::daemons::GroupDeclaration> {
        self.daemon_groups.clone()
    }

    fn env_entries(&self) -> eyre::Result<Vec<EnvDirective>> {
        self.warn_deprecated_env_keys();
        let env_entries = self.env.0.iter().cloned();
        let path_entries = self
            .env_path
            .iter()
            .map(|p| EnvDirective::Path(p.clone(), Default::default()))
            .collect_vec();
        let env_files = self
            .env_file
            .iter()
            .chain(&self.dotenv)
            .map(|p| EnvDirective::File(p.clone(), Default::default()))
            .collect_vec();
        let all = path_entries
            .into_iter()
            .chain(env_files)
            .chain(env_entries)
            .collect::<Vec<_>>();
        Ok(all)
    }

    fn vars_entries(&self) -> eyre::Result<Vec<EnvDirective>> {
        Ok(self.vars.0.clone())
    }

    fn tasks(&self) -> Vec<&Task> {
        self.tasks.0.values().collect()
    }

    fn task_templates(&self) -> IndexMap<String, TaskTemplate> {
        self.task_templates.0.clone()
    }

    fn remove_tool(&self, fa: &BackendArg) -> eyre::Result<()> {
        let mut tools = self.tools.lock().unwrap();
        tools.shift_remove(fa);
        let mut doc = self.doc_mut()?;
        let doc = doc.get_mut().unwrap();
        if let Some(tools) = doc.get_mut("tools")
            && let Some(tools) = tools.as_table_like_mut()
        {
            // the tool may be written as an alias ("nodejs"), a qualified name ("core:node") or the
            // fully-qualified backend rather than as fa.short; removing only the short name leaves
            // the entry in the document and save() writes it straight back out
            let keys = tool_keys_for(&*tools, fa);
            for key in &keys {
                tools.remove(key);
            }
            if tools.is_empty() {
                doc.as_table_mut().remove("tools");
            }
        }
        Ok(())
    }

    fn replace_versions(
        &self,
        ba: &BackendArg,
        mut versions: Vec<ToolRequest>,
    ) -> eyre::Result<()> {
        trace!("replacing versions {ba:?} {versions:?}");
        ensure_versions_are_not_templates(&self.path, ba, &versions)?;
        // A request only has its options rendered, whether it inherited them from a config entry
        // (`mise use`) or is a copy of one (`mise upgrade --bump`). Writing those back would
        // replace `{{ env.TOKEN }}` with the token, so a value that a template renders to is
        // written as that template.
        let templates = self.templates_for_rewrite(ba);
        let safe_mode = Settings::safe_mode();
        // The registry's defaults for a tool are not the file's to record: they apply on their
        // own, and writing them would pin today's registry choices (such as packslip's
        // `workflow`) into the user's config. An option the file already spells out stays.
        let written_keys: std::collections::HashSet<String> = self
            .tools
            .lock()
            .unwrap()
            .get(ba)
            .into_iter()
            .flat_map(|tools| tools.0.iter())
            .filter_map(|tool| tool.options.as_ref())
            .flat_map(|opts| opts.opts.keys().cloned())
            .collect();
        for tr in &mut versions {
            // Options given on the command line or inline are explicit even when they match
            // the registry default. The request's own registry lookup follows aliases.
            let explicit = tr.explicit_options();
            let defaults = tr.ba().registry_opts();
            tr.options_mut().opts.retain(|k, v| {
                written_keys.contains(k)
                    || explicit.opts.contains_key(k)
                    || defaults.opts.get(k) != Some(v)
            });
            restore_option_templates(tr, &templates);
            if safe_mode {
                drop_unlent_templates(tr, &templates, &explicit);
            }
        }
        let mut tools = self.tools.lock().unwrap();
        let is_tools_sorted = is_tools_sorted(&tools); // was it previously sorted (if so we'll keep it sorted)
        let existing = tools.entry(ba.clone()).or_default();
        let output_empty_opts = |opts: &ToolVersionOptions| {
            if opts.os.as_ref().is_some_and(|o| !o.is_empty())
                || opts.depends.as_ref().is_some_and(|d| !d.is_empty())
                || !opts.install_env.is_empty()
                || opts.lazy.is_some()
                || !opts.lazy_bins.is_empty()
            {
                return false;
            }
            if let Some(reg_ba) = REGISTRY.get(ba.short.as_str()).and_then(|b| b.ba())
                && reg_ba.opts.as_ref().is_some_and(|o| o == opts)
            {
                // in this case the options specified are the same as in the registry so output no options and rely on the defaults
                return true;
            }
            opts.is_empty()
        };
        existing.0 = versions
            .iter()
            .map(|tr| MiseTomlTool::from(tr.clone()))
            .collect();
        if is_tools_sorted {
            // Keep the parsed representation in sync with the document ordering. Sorting only the
            // document leaves this map in insertion order, so a later replacement in the same
            // `mise use` command can mistake an originally sorted table for an unsorted one.
            tools.sort_keys();
        }
        trace!("done replacing versions");
        let mut doc = self.doc_mut()?;
        trace!("got doc");
        let tools = doc
            .get_mut()
            .unwrap()
            .entry("tools")
            .or_insert_with(table)
            .as_table_mut()
            .unwrap();

        // the entry may be written under any spelling of this tool — an alias like "nodejs", a
        // qualified "core:node", or the fully-qualified backend — so collect every key in the
        // document that refers to it. The first one is the entry the file appears to define, so it
        // supplies the decorations; the last one is the effective entry after deserialization.
        // The rest are duplicates and are dropped below.
        let keys = tool_keys_for(&*tools, ba);
        let existing = keys.first().cloned().unwrap_or_else(|| ba.short.clone());
        let effective = keys.last().cloned().unwrap_or_else(|| ba.short.clone());
        if keys.len() > 1 {
            let dupes = keys.iter().map(|k| format!("`{k}`")).join(", ");
            warn!(
                "{}: {dupes} are the same tool; collapsing them into a single `{}` entry",
                display_path(&self.path),
                ba.short
            );
        }
        // create a key from the short name preserving any decorations like prefix/suffix if the key already exists
        let key = get_key_with_decor_from(tools, ba.short.as_str(), &existing);
        // and the same for the value, so a comment after the version survives the replacement
        let value_decor = get_value_decor(tools, &existing);
        // keep the array as it was written so its layout — multi-line shape, trailing comma and any
        // comments between the elements — can be reused when only the versions change. Read before
        // the removal below, which drops the entry when it is stored under a long name.
        let written_scalars = written_scalar_options(tools.get(&effective));
        let existing_arr = tools
            .get(&existing)
            .and_then(|i| i.as_value())
            .and_then(|v| v.as_array())
            .cloned();

        if versions.len() == 1
            && let Some(mut table) = tools.get(&effective).and_then(Item::as_table).cloned()
        {
            if let Some(first_table) = tools.get(&existing).and_then(Item::as_table) {
                let decor = first_table.decor().clone();
                let position = first_table.position();
                *table.decor_mut() = decor;
                table.set_position(position);
            }
            let explicit_options = versions[0].explicit_options();
            update_standard_tool_table(&mut table, &versions[0], Some(&explicit_options));
            replace_tool_entries_preserving_position(tools, &keys, key, Item::Table(table));
            if is_tools_sorted {
                tools.sort_values();
            }
            return Ok(());
        }

        // drop the other spellings: they all deserialize to this one entry, so leaving one behind
        // means the file has two keys for one tool and the later one silently wins on read-back.
        // ba.short itself is kept so insert_formatted overwrites it in place instead of appending.
        for k in &keys {
            if k != &ba.short {
                tools.remove(k);
            }
        }

        if versions.len() == 1 {
            let options = versions[0].options();
            let mut item = if output_empty_opts(&options) {
                value(versions[0].version())
            } else {
                let mut table = InlineTable::new();
                table.insert("version", versions[0].version().into());
                let scalars = scalars_for(&written_scalars, 0, 1, &versions[0].version(), false);
                for (k, v) in &options.opts {
                    table.insert(k, option_value_to_edit(k, v, scalars));
                }
                insert_core_options(&mut table, options);
                Item::Value(Value::InlineTable(table))
            };
            set_value_decor(&mut item, &value_decor);
            tools.insert_formatted(&key, item);
        } else {
            // Reuse the existing array when the version count is unchanged: swapping the values in
            // place keeps the layout, including comments written between the elements. A comment
            // after an element belongs to the decor of the element that follows it, so an array
            // built from scratch always drops it. When the count changes there is no way to line
            // the old decor up with the new elements, so build a fresh array as before.
            let reused = existing_arr.filter(|a| a.len() == versions.len());
            let reusing = reused.is_some();
            let mut arr = reused.unwrap_or_else(Array::new);
            let count = versions.len();
            let names: Vec<String> = versions.iter().map(|tr| tr.version()).collect();
            for (i, tr) in versions.into_iter().enumerate() {
                let v = tr.version();
                let val: Value = if output_empty_opts(&tr.options()) {
                    v.to_string().into()
                } else {
                    let mut table = InlineTable::new();
                    table.insert("version", v.to_string().into());
                    let options = tr.options();
                    let scalars = scalars_for(
                        &written_scalars,
                        i,
                        count,
                        &v,
                        names.iter().filter(|n| **n == v).count() > 1,
                    );
                    for (k, v) in &options.opts {
                        table.insert(k, option_value_to_edit(k, v, scalars));
                    }
                    insert_core_options(&mut table, options);
                    table.into()
                };
                match reusing.then(|| arr.get_mut(i)).flatten() {
                    Some(slot) => {
                        let mut val = val;
                        *val.decor_mut() = slot.decor().clone();
                        *slot = val;
                    }
                    // `push` applies the default separators, exactly as before
                    None => arr.push(val),
                }
            }
            let mut item = Item::Value(Value::Array(arr));
            set_value_decor(&mut item, &value_decor);
            tools.insert_formatted(&key, item);
        }

        if is_tools_sorted {
            tools.sort_values();
        }

        Ok(())
    }

    fn save(&self) -> eyre::Result<()> {
        // never write a file that would then fail to load
        let count: usize = self
            .tools
            .lock()
            .unwrap()
            .values()
            .map(|tvp| tvp.0.len())
            .sum();
        ensure_tool_request_count(&self.path, count)?;
        let contents = self.dump()?;
        super::symlink_check_before_write(&self.path)?;
        trust_check_before_write(&self.path)?;
        // The trust prompt can wait on the user while the checkout changes, so where the file
        // leads is checked again, and the write goes to the destination that passed.
        let destination = super::checked_write_destination(&self.path)?;
        if let Some(parent) = destination.parent() {
            create_dir_all(parent)?;
        }
        let trusted_before = super::trusted_before_write(&self.path, &destination);
        file::write_atomic(&destination, &contents)?;
        super::note_saved(&self.path);
        trust_after_write(trusted_before, &contents)?;
        Ok(())
    }

    fn dump(&self) -> eyre::Result<String> {
        Ok(self.doc()?.to_string())
    }

    fn source(&self) -> ToolSource {
        ToolSource::MiseToml(self.path.clone())
    }

    fn set_template_view(&self, cwd: &Path, vars: &IndexMap<String, String>) {
        let _ = self.template_view.set((cwd.to_path_buf(), vars.clone()));
    }

    fn set_template_env(&self, env: &EnvResults) {
        let _ = self.template_env.set(env.clone());
    }

    fn loaded_hash(&self) -> Option<String> {
        (!self.loaded_hash.is_empty()).then(|| self.loaded_hash.clone())
    }

    fn to_tool_request_set(&self) -> eyre::Result<ToolRequestSet> {
        self.build_tool_request_set(false)
    }

    fn declared_tool_names(&self) -> Vec<String> {
        self.declared_tools.clone()
    }

    fn to_tool_request_set_skipping_templated(&self) -> eyre::Result<ToolRequestSet> {
        self.build_tool_request_set(true)
    }

    fn tool_option_templates(&self, ba: &BackendArg) -> Vec<ToolOptionTemplate> {
        let tools = self.tools.lock().unwrap();
        let entries = tools
            .get(ba)
            .into_iter()
            .flat_map(|tvp| &tvp.0)
            .filter(|tool| tool_has_template(tool))
            .filter_map(|tool| Some((&tool.request, tool.options.as_ref()?)))
            .collect_vec();
        if entries.is_empty() {
            return vec![];
        }
        let context = self.tool_template_context();
        entries
            .into_iter()
            .filter_map(|(request, written)| {
                let version = self.parse_template_with_context(&context, request).ok()?;
                let mut rendered = written.clone();
                self.render_tool_options(&context, ba, &mut rendered).ok()?;
                Some(ToolOptionTemplate {
                    version,
                    written: written.clone(),
                    rendered,
                })
            })
            .collect()
    }

    fn templated_tool_backends(&self) -> Vec<String> {
        let mut backends = vec![];
        for (ba, tvp) in self.tools.lock().unwrap().iter() {
            // A tool this platform never resolves is never recorded either.
            if !ba.is_os_supported() {
                continue;
            }
            for tool in &tvp.0 {
                let on_this_os = tool
                    .options
                    .as_ref()
                    .and_then(|options| options.os.as_ref())
                    .is_none_or(|os| {
                        os.iter()
                            .any(|entry| crate::platform::os_selector_matches(entry))
                    });
                if on_this_os
                    && tool_has_template(tool)
                    && !backends.contains(&ba.short.to_string())
                {
                    backends.push(ba.short.to_string());
                }
            }
        }
        backends
    }

    fn tool_backends(&self) -> Vec<String> {
        // `tiny = []` adds no request, so it does not replace a parent's.
        self.tools
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, tvp)| !tvp.0.is_empty())
            .map(|(ba, _)| ba.short.to_string())
            .collect()
    }

    fn safe_mode_project_tool_backends(&self) -> Vec<String> {
        // Read as written, like `tool_backends`: a template could render to a `path:`
        // version, and such a tool still counts as the project's, which withholds credentials.
        self.tools
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, tvp)| tvp.0.iter().any(|tool| !is_path_version(&tool.request)))
            .map(|(ba, _)| ba.short.to_string())
            .collect()
    }

    fn has_templated_tool_versions(&self) -> bool {
        self.tools
            .lock()
            .unwrap()
            .values()
            .any(|tvp| tvp.0.iter().any(tool_has_template))
    }

    fn backend_aliases(&self) -> IndexMap<String, String> {
        // [tool_alias] wins over the deprecated [alias], as in `aliases`.
        let mut combined = self.alias.clone();
        for (name, alias) in &self.tool_alias {
            combined.insert(name.clone(), alias.clone());
        }
        combined
            .into_iter()
            .filter_map(|(name, alias)| Some((name, alias.backend?)))
            .collect()
    }

    fn aliases(&self) -> eyre::Result<AliasMap> {
        // Emit deprecation warning if [alias] is used
        if !self.alias.is_empty() {
            deprecated!(
                "alias",
                "[alias] is deprecated, use [tool_alias] instead in {}",
                display_path(&self.path)
            );
        }

        // Merge alias and tool_alias, with tool_alias taking precedence
        let mut combined: AliasMap = self.alias.clone();
        for (k, v) in &self.tool_alias {
            combined.insert(k.clone(), v.clone());
        }

        combined
            .iter()
            .map(|(k, v)| {
                let versions = v
                    .clone()
                    .versions
                    .into_iter()
                    .map(|(k, v)| {
                        let v = self.parse_template(&v)?;
                        Ok::<(String, String), eyre::Report>((k, v))
                    })
                    .collect::<eyre::Result<IndexMap<_, _>>>()?;
                Ok((
                    k.clone(),
                    Alias {
                        backend: v.backend.clone(),
                        versions,
                    },
                ))
            })
            .collect()
    }

    fn shell_aliases(&self) -> eyre::Result<IndexMap<String, String>> {
        self.shell_alias
            .iter()
            .map(|(k, v)| {
                let v = self.parse_template(v)?;
                Ok((k.clone(), v))
            })
            .collect()
    }

    fn command_wrappers(&self) -> eyre::Result<IndexMap<String, CommandWrapper>> {
        Ok(self.wrappers.clone())
    }

    fn completions(&self) -> IndexMap<String, mise_config::completions::CompletionDecl> {
        if self.completions.is_empty() {
            return Default::default();
        }
        // A declared command is one mise runs when a shell completes the tool. Safe mode
        // loads project config without trust, so like project `[wrappers]` and `[skills]`
        // only global and system config may declare one there.
        if Settings::safe_mode() && !is_global_config(&self.path) {
            debug!(
                "ignoring [completions] in {}: safe mode (MISE_SAFE=1)",
                display_path(&self.path)
            );
            return Default::default();
        }
        self.completions.clone()
    }

    fn task_config(&self) -> &TaskConfig {
        &self.task_config
    }

    fn tool_config(&self) -> &ToolConfig {
        &self.tool_config
    }

    fn remote_includes(&self) -> eyre::Result<Vec<String>> {
        self.include
            .iter()
            .map(|include| self.parse_template(include))
            .collect()
    }

    fn with_remote_fragments(
        &self,
        fragments: Vec<(PathBuf, String)>,
    ) -> eyre::Result<Option<Arc<dyn ConfigFile>>> {
        Ok(Some(Arc::new(MiseToml::with_remote_fragments(
            self, fragments,
        )?)))
    }

    fn included_paths(&self) -> Vec<PathBuf> {
        self.included_paths.clone()
    }

    fn task_config_includes(&self) -> eyre::Result<Option<Vec<String>>> {
        self.task_config
            .includes
            .as_ref()
            .map(|includes| {
                includes
                    .iter()
                    .map(|include| self.parse_template(include))
                    .collect()
            })
            .transpose()
    }

    fn task_config_excludes(&self) -> eyre::Result<Option<Vec<String>>> {
        self.task_config
            .excludes
            .as_ref()
            .map(|excludes| {
                excludes
                    .iter()
                    .map(|exclude| self.parse_template(exclude))
                    .collect()
            })
            .transpose()
    }

    fn monorepo_root(&self) -> Option<bool> {
        self.monorepo_root
    }

    fn monorepo(&self) -> Option<&MonorepoConfig> {
        self.monorepo.as_ref()
    }

    fn redactions(&self) -> &Redactions {
        &self.redactions
    }

    fn watch_files(&self) -> eyre::Result<Vec<WatchFile>> {
        self.watch_files
            .iter()
            .map(|wf| {
                Ok(WatchFile {
                    patterns: wf
                        .patterns
                        .iter()
                        .map(|p| self.parse_template(p))
                        .collect::<eyre::Result<Vec<String>>>()?,
                    run: wf
                        .run
                        .as_ref()
                        .map(|r| self.parse_template(r))
                        .transpose()?,
                    shell: wf
                        .shell
                        .as_ref()
                        .map(|s| self.parse_template(s))
                        .transpose()?,
                    task: wf
                        .task
                        .as_ref()
                        .map(|t| self.parse_template(t))
                        .transpose()?,
                })
            })
            .collect()
    }

    fn hooks(&self) -> eyre::Result<Vec<Hook>> {
        Ok(self
            .hooks
            .iter()
            .map(|(hook_type, def)| {
                let mut hooks = crate::hooks::hooks_from_def(def.clone(), *hook_type);
                for hook in hooks.iter_mut() {
                    hook.render_templates(|s| self.parse_template(s))?;
                }
                eyre::Ok(hooks)
            })
            .collect::<eyre::Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect())
    }

    fn deps_config(&self) -> eyre::Result<Option<DepsConfig>> {
        let Some(decl) = self.deps.clone() else {
            return Ok(None);
        };
        // A provider is a command line that `mise deps`, `mise exec` and
        // `mise deps add` run. Safe mode loads project config without trust,
        // so like project `[env]` and `[wrappers]` only global and system
        // config may declare providers there.
        if Settings::safe_mode() && !is_global_config(&self.path) {
            debug!(
                "ignoring [deps] in {}: safe mode (MISE_SAFE=1)",
                display_path(&self.path)
            );
            return Ok(None);
        }
        let mut deps = DepsConfig::from_decl(decl);
        let context = self.template_context();
        for (provider_id, provider) in &mut deps.providers {
            provider.template_context = Some(DepsTemplateContext {
                config_path: self.path.clone(),
                provider_id: provider_id.clone(),
                context: context.clone(),
            });
            provider.validate_template_syntax()?;
        }
        Ok(Some(deps))
    }

    fn oci_config(&self) -> Option<OciConfig> {
        let oci = self.oci.as_ref()?;
        // `[[oci.copy]]` packs any host path into the image, and `from` pulls
        // a base image with the registry credentials of whoever runs mise.
        // Safe mode loads project config without trust, so like project
        // `[deps]` only global and system config may declare `[oci]` there.
        // `mise oci` builds less than the file declares, so say why.
        if Settings::safe_mode() && !is_global_config(&self.path) {
            warn_once!(
                "ignoring [oci] in {}: safe mode (MISE_SAFE=1)",
                display_path(&self.path)
            );
            return None;
        }
        Some(oci.clone())
    }

    fn doctor_config(&self) -> crate::config::doctor::DoctorConfig {
        self.doctor.clone()
    }

    fn render_doctor_check(
        &self,
        check: &crate::config::doctor::DoctorCheck,
    ) -> eyre::Result<crate::config::doctor::DoctorCheck> {
        let mut check = check.clone();
        check.run = self.parse_template(&check.run)?;
        check.description = check
            .description
            .as_deref()
            .map(|s| self.parse_template(s))
            .transpose()?;
        check.hint = check
            .hint
            .as_deref()
            .map(|s| self.parse_template(s))
            .transpose()?;
        Ok(check)
    }

    fn bootstrap_config(&self) -> Option<BootstrapTomlConfig> {
        self.bootstrap
            .as_ref()
            .filter(|_| !self.ignored_in_safe_mode("[bootstrap]"))
            .cloned()
    }

    fn secrets_config(&self) -> Option<toml::Value> {
        self.secrets.clone()
    }

    fn skills_config(&self) -> IndexMap<String, mise_config::skills::SkillDecl> {
        if self.skills.is_empty() {
            return Default::default();
        }
        // Stricter than `[bootstrap]`: a root that global config selected for
        // bootstrapping is still a project as far as its skills go.
        if Settings::safe_mode() && !is_global_config(&self.path) {
            debug!(
                "ignoring [skills] in {}: safe mode (MISE_SAFE=1)",
                display_path(&self.path)
            );
            return Default::default();
        }
        self.skills.clone()
    }

    fn skills_to_lock(&self) -> IndexMap<String, mise_config::skills::SkillDecl> {
        self.skills.clone()
    }

    fn dotfiles_config(&self) -> Option<DotfilesTomlConfig> {
        self.dotfiles
            .as_ref()
            .filter(|_| !self.ignored_in_safe_mode("[dotfiles]"))
            .cloned()
    }

    fn dotfile_groups_config(&self) -> Option<mise_config::dotfiles::DotfileGroupsTomlConfig> {
        self.dotfile_groups
            .as_ref()
            .filter(|_| !self.ignored_in_safe_mode("[dotfile_groups]"))
            .cloned()
    }

    fn history_config(&self) -> Option<mise_config::history::HistoryTomlConfig> {
        self.history.clone()
    }
}

impl MiseToml {
    /// Whether safe mode drops `section` from this file; see
    /// [`safe_mode_ignores_bootstrap`]. Safe mode loads project config without a
    /// trust check, which makes all of it untrusted here.
    fn ignored_in_safe_mode(&self, section: &str) -> bool {
        let ignored = safe_mode_ignores_bootstrap(&self.path);
        if ignored {
            debug!(
                "ignoring {section} in {}: safe mode (MISE_SAFE=1)",
                display_path(&self.path)
            );
        }
        ignored
    }
}

fn resolve_plugin_source_path(config_path: &Path, source: String) -> eyre::Result<String> {
    let source_path = Path::new(&source);
    let is_explicit_relative = matches!(
        source_path.components().next(),
        Some(Component::CurDir | Component::ParentDir)
    );
    let expanded = file::replace_path(source_path);
    let path = if expanded.is_absolute() {
        Some(expanded)
    } else if is_explicit_relative {
        Some(config_root::config_root(config_path).join(expanded))
    } else {
        None
    };

    match path {
        Some(path) => Ok(path.absolutize()?.to_string_lossy().into_owned()),
        None => Ok(source),
    }
}

/// One table of a config file's `env`, or a table nested in it.
struct EnvTable<'a> {
    table: &'a mut dyn TableLike,
    /// Written as `{ .. }` rather than under a `[header]`.
    inline: bool,
}

impl<'a> EnvTable<'a> {
    fn of(item: &'a mut Item) -> Option<Self> {
        let inline = !item.is_table();
        let table = item.as_table_like_mut()?;
        Some(Self { table, inline })
    }

    /// Whether this table has an entry named exactly `key`.
    fn names(&self, key: &str) -> bool {
        self.table.contains_key(key)
    }

    /// Whether the entry named exactly `key` has `tools = true`, so that mise applies it after
    /// the tools load and it overrides every entry without the option.
    fn after_tools(&self, key: &str) -> bool {
        fn tools(entry: &dyn TableLike) -> bool {
            entry.get("tools").and_then(Item::as_bool) == Some(true)
        }
        self.table
            .get(key)
            .and_then(Item::as_table_like)
            // `{ age = { value = "..", tools = true } }` keeps its options beside the value
            .is_some_and(
                |entry| match entry.get("age").and_then(Item::as_table_like) {
                    Some(age) => tools(age),
                    None => tools(entry),
                },
            )
    }

    /// Whether this table has a value for `key`, where a `.` in `key` descends into a nested
    /// table.
    fn sets(&self, key: &str) -> bool {
        fn sets(table: &dyn TableLike, key: &str) -> bool {
            match key.split_once('.') {
                None => table.contains_key(key),
                Some((parent, rest)) => table
                    .get(parent)
                    .and_then(Item::as_table_like)
                    .is_some_and(|nested| sets(nested, rest)),
            }
        }
        sets(&*self.table, key)
    }

    /// Sets `key` to `item`, creating the tables a `.` in `key` descends into. Fails with the
    /// part of `key` that holds a value where a table is needed.
    fn set(&mut self, key: &str, item: Item) -> Result<(), String> {
        let Some((parent, rest)) = key.split_once('.') else {
            self.set_named(key, item);
            return Ok(());
        };
        self.edit(|table| {
            if !table.contains_key(parent) {
                table.insert(parent, toml_edit::table());
            }
            match table.get_mut(parent).and_then(EnvTable::of) {
                Some(mut nested) => nested.set(rest, item),
                None => Err(parent.to_string()),
            }
        })
    }

    /// Sets the entry named exactly `key` to `item`.
    fn set_named(&mut self, key: &str, mut item: Item) {
        self.edit(|table| {
            // the comment after a value lives in the value's decor, so carry it over
            let value_decor = table
                .get(key)
                .and_then(Item::as_value)
                .map(|v| v.decor().clone());
            set_value_decor(&mut item, &value_decor);
            match table.entry_format(&Key::from(key)) {
                // an existing key stays as written, with the comment above it
                Entry::Occupied(mut entry) => {
                    entry.insert(item);
                }
                Entry::Vacant(entry) => {
                    entry.insert(item);
                }
            }
        })
    }

    /// Removes the entry a `.` in `key` descends to, which is where [`Self::set`] writes it,
    /// and a nested table the removal empties.
    fn remove(&mut self, key: &str) {
        let Some((parent, rest)) = key.split_once('.') else {
            return self.remove_named(key);
        };
        self.edit(|table| {
            if let Some(mut nested) = table.get_mut(parent).and_then(EnvTable::of) {
                let had_entries = !nested.table.is_empty();
                nested.remove(rest);
                if had_entries && nested.table.is_empty() {
                    table.remove(parent);
                }
            }
        })
    }

    /// Removes the entry named exactly `key`.
    fn remove_named(&mut self, key: &str) {
        self.edit(|table| {
            table.remove(key);
        })
    }

    /// Runs `edit` on the table.
    ///
    /// An inline table keeps the whitespace before its `}` as the suffix of its last value. An
    /// edit can change which value is last, so that suffix is taken off before the edit and put
    /// on whichever value is last after it. Otherwise `{ A = "1" }` gains `B` as
    /// `{ A = "1" , B = "2" }`.
    fn edit<T>(&mut self, edit: impl FnOnce(&mut dyn TableLike) -> T) -> T {
        if !self.inline {
            return edit(self.table);
        }
        let closing = last_value_decor(self.table).and_then(|decor| {
            let closing = decor.suffix().cloned()?;
            decor.set_suffix("");
            Some(closing)
        });
        let result = edit(self.table);
        if let Some(closing) = closing
            && let Some(decor) = last_value_decor(self.table)
        {
            decor.set_suffix(closing);
        }
        result
    }
}

/// The decor of the last entry of `table`, when that entry is a value.
/// Reads `doc`'s `env` the way loading the file does, so an edit can be checked before it is
/// saved.
fn load_env(doc: &DocumentMut) -> Result<EnvList, toml::de::Error> {
    #[derive(Deserialize)]
    struct EnvOnly {
        #[serde(default, deserialize_with = "mise_config::env::deserialize_root_env")]
        env: EnvList,
    }
    Ok(toml::from_str::<EnvOnly>(&doc.to_string())?.env)
}

fn last_value_decor(table: &mut dyn TableLike) -> Option<&mut toml_edit::Decor> {
    let (_, last) = table.iter_mut().last()?;
    Some(last.as_value_mut()?.decor_mut())
}

/// The tables that hold a config file's environment variables, in the order mise reads them.
///
/// `env` is either one table (`[env]`, or `env = { .. }`) or a list of them (`[[env]]`, or
/// `env = [{ .. }, { .. }]`), and is created as an empty `[env]` when the file has none. Any
/// other shape is one mise would not have loaded, and is reported instead of edited.
fn env_tables_mut<'a>(doc: &'a mut DocumentMut, path: &Path) -> eyre::Result<Vec<EnvTable<'a>>> {
    match doc.entry("env").or_insert_with(table) {
        Item::Table(table) => Ok(vec![EnvTable {
            table,
            inline: false,
        }]),
        Item::Value(Value::InlineTable(table)) => Ok(vec![EnvTable {
            table,
            inline: true,
        }]),
        Item::ArrayOfTables(groups) => Ok(groups
            .iter_mut()
            .map(|table| EnvTable {
                table,
                inline: false,
            })
            .collect()),
        Item::Value(Value::Array(groups)) => groups
            .iter_mut()
            .map(|group| match group {
                Value::InlineTable(table) => Ok(EnvTable {
                    table,
                    inline: true,
                }),
                other => bail!(
                    "cannot edit `env` in {}: expected a list of tables, found {}",
                    display_path(path),
                    other.type_name()
                ),
            })
            .collect(),
        other => bail!(
            "cannot edit `env` in {}: expected a table or a list of tables, found {}",
            display_path(path),
            other.type_name()
        ),
    }
}

/// `item`, the value of an environment variable, as an entry with `tools = true`.
///
/// `item` is what `mise set` writes: a plain value, `{ age = ".." }`, or
/// `{ age = { value = "..", format = ".." } }`, whose options go beside its `value`.
fn with_tools(item: Item) -> Item {
    let mut entry = match item {
        Item::Value(Value::InlineTable(entry)) => entry,
        Item::Value(value) => {
            let mut entry = InlineTable::new();
            entry.insert("value", value);
            entry
        }
        other => return other,
    };
    match entry.get_mut("age").and_then(Value::as_inline_table_mut) {
        Some(age) => age.insert("tools", true.into()),
        None => entry.insert("tools", true.into()),
    };
    Item::Value(Value::InlineTable(entry))
}

/// Returns a [`toml_edit::Key`] from the given `key`.
/// Preserves any surrounding whitespace (e.g. comments) if the key already exists in the provided [`toml_edit::Table`].
fn get_key_with_decor(table: &toml_edit::Table, key: &str) -> Key {
    get_key_with_decor_from(table, key, key)
}

/// Same as [`get_key_with_decor`], but takes the decor from `existing` rather than from `key`.
/// The entry being replaced may be stored under a different key than the one written back, e.g. a
/// fully-qualified `"core:node"` that `mise use node` rewrites to `node`.
fn get_key_with_decor_from(table: &toml_edit::Table, key: &str, existing: &str) -> Key {
    let mut key = Key::from(key);
    if let Some((k, _)) = table.get_key_value(existing) {
        if let Some(prefix) = k.leaf_decor().prefix() {
            key.leaf_decor_mut().set_prefix(prefix.clone());
        }
        if let Some(suffix) = k.leaf_decor().suffix() {
            key.leaf_decor_mut().set_suffix(suffix.clone());
        }
    }
    key
}

/// Every key in a `[tools]` table that refers to `ba`, in document order.
///
/// The same tool can be written under several spellings: its short name (`node`), one of the
/// hardcoded aliases (`nodejs`, `golang`, `dotnet-core`), a `core:`-qualified name (`core:node`),
/// or the fully-qualified backend the short name resolves to. [`unalias_backend`] folds the first
/// three onto the short name, and that is what happens when the file is deserialized — so mise's
/// own view of `[tools]` holds a single entry no matter how many of those keys the document has,
/// and when there is more than one the later one silently wins. A writer therefore has to find all
/// of them and not just the one it would write itself, or it leaves a second key behind that
/// outvotes the one it just wrote.
///
/// Registry aliases (`rg` for `ripgrep`) are a different mechanism: they resolve to *different*
/// short names, mise keeps them as separate entries and writes each back as the user spelled it,
/// so they are deliberately not matched here. Keys carrying inline options
/// (`"go:example.com/x[tags=y]"`) are likewise left alone — collapsing those would have to decide
/// what happens to the options.
///
/// The keys are returned owned so the caller can go on to mutate the table.
fn tool_keys_for(tools: &dyn toml_edit::TableLike, ba: &BackendArg) -> Vec<String> {
    let full = ba.full();
    tools
        .iter()
        .filter(|&(k, _)| unalias_backend(k) == ba.short.as_str() || k == full.as_str())
        .map(|(k, _)| k.to_string())
        .collect()
}

/// Captures the decor of the value `key` currently holds, if any.
///
/// A comment written after the value on the same line lives in that decor, so replacing the value
/// without carrying it over drops the comment. The comment *above* the line belongs to the key
/// instead and is handled by [`get_key_with_decor`].
fn get_value_decor(table: &toml_edit::Table, key: &str) -> Option<toml_edit::Decor> {
    let value = table.get(key)?.as_value()?;
    Some(value.decor().clone())
}

/// Inserts `item` under `key` in `target`, carrying over the decor of the entry being replaced:
/// the comment above the line lives on the key, the one after the value on the value.
///
/// Inline tables have no `insert_formatted`, so they fall back to a plain insert — which is what
/// every caller here did unconditionally before, so nothing regresses for them.
fn insert_preserving_decor(target: &mut Item, key: &str, mut item: Item) {
    if let Some(tbl) = target.as_table_mut() {
        let k = get_key_with_decor(tbl, key);
        let value_decor = get_value_decor(tbl, key);
        set_value_decor(&mut item, &value_decor);
        tbl.insert_formatted(&k, item);
    } else if let Some(tbl) = target.as_table_like_mut() {
        tbl.insert(key, item);
    }
}

/// Applies decor captured by [`get_value_decor`] to the value that replaces it.
fn set_value_decor(item: &mut Item, decor: &Option<toml_edit::Decor>) {
    if let (Some(decor), Some(value)) = (decor, item.as_value_mut()) {
        if let Some(prefix) = decor.prefix() {
            value.decor_mut().set_prefix(prefix.clone());
        }
        if let Some(suffix) = decor.suffix() {
            value.decor_mut().set_suffix(suffix.clone());
        }
    }
}

impl Debug for MiseToml {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let tools = self.to_tool_request_set().unwrap().to_string();
        let title = format!("MiseToml({}): {tools}", display_path(&self.path));
        let mut d = f.debug_struct(&title);
        if let Some(min_version) = &self.min_version {
            d.field("min_version", min_version);
        }
        if !self.env_file.is_empty() {
            d.field("env_file", &self.env_file);
        }
        if !self.dotenv.is_empty() {
            d.field("dotenv", &self.dotenv);
        }
        if let Ok(env) = self.env_entries()
            && !env.is_empty()
        {
            d.field("env", &env);
        }
        if !self.alias.is_empty() {
            d.field("alias", &self.alias);
        }
        if !self.plugins.is_empty() {
            d.field("plugins", &self.plugins);
        }
        if self.task_config.includes.is_some() {
            d.field("task_config", &self.task_config);
        }
        d.finish()
    }
}

impl Clone for MiseToml {
    fn clone(&self) -> Self {
        Self {
            template_view: self.template_view.clone(),
            template_env: self.template_env.clone(),
            custom: self.custom.clone(),
            min_version: self.min_version.clone(),
            context: self.context.clone(),
            path: self.path.clone(),
            loaded_hash: self.loaded_hash.clone(),
            include: self.include.clone(),
            included_paths: self.included_paths.clone(),
            env_file: self.env_file.clone(),
            dotenv: self.dotenv.clone(),
            env: self.env.clone(),
            env_path: self.env_path.clone(),
            alias: self.alias.clone(),
            tool_alias: self.tool_alias.clone(),
            shell_alias: self.shell_alias.clone(),
            daemons: self.daemons.clone(),
            daemons_settings: self.daemons_settings.clone(),
            daemon_providers: self.daemon_providers.clone(),
            daemon_groups: self.daemon_groups.clone(),
            wrappers: self.wrappers.clone(),
            completions: self.completions.clone(),
            doc: Mutex::new(self.doc.lock().unwrap().clone()),
            hooks: self.hooks.clone(),
            tools: Mutex::new(self.tools.lock().unwrap().clone()),
            declared_tools: self.declared_tools.clone(),
            redactions: self.redactions.clone(),
            secrets: self.secrets.clone(),
            plugins: self.plugins.clone(),
            tasks: self.tasks.clone(),
            task_templates: self.task_templates.clone(),
            task_config: self.task_config.clone(),
            tool_config: self.tool_config.clone(),
            settings: self.settings.clone(),
            watch_files: self.watch_files.clone(),
            skills: self.skills.clone(),
            deps: self.deps.clone(),
            oci: self.oci.clone(),
            bootstrap: self.bootstrap.clone(),
            doctor: self.doctor.clone(),
            dotfiles: self.dotfiles.clone(),
            dotfile_groups: self.dotfile_groups.clone(),
            history: self.history.clone(),
            vars: self.vars.clone(),
            monorepo_root: self.monorepo_root,
            experimental_monorepo_root: self.experimental_monorepo_root,
            monorepo: self.monorepo.clone(),
        }
    }
}

impl From<ToolRequest> for MiseTomlTool {
    fn from(tr: ToolRequest) -> Self {
        // `ToolRequest::version()` re-emits the selector prefix (`prefix:`, `ref:`, `path:`,
        // `sub-N:`, `system`), which is the same string this would have been written from, so the
        // per-variant reconstruction that used to live here is redundant.
        let options = tr.options();
        Self {
            request: tr.version(),
            options: if options.is_empty() {
                None
            } else {
                Some(options)
            },
        }
    }
}

impl<'de> de::Deserialize<'de> for MiseTomlToolList {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        let tools = mise_config::tools::ToolSpecList::<MiseTomlTool>::deserialize(deserializer)?;
        Ok(MiseTomlToolList(tools.0))
    }
}

// Each tool checks its own options inside its visitor: toml attaches a span only to errors
// raised while it is inside that value, so this keeps an invalid option pointing at the tool's
// own table, even inside a list.
impl<'de> de::Deserialize<'de> for MiseTomlTool {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        struct MiseTomlToolVisitor;

        impl<'de> Visitor<'de> for MiseTomlToolVisitor {
            type Value = MiseTomlTool;
            fn expecting(&self, formatter: &mut Formatter) -> std::fmt::Result {
                formatter.write_str("tool definition")
            }

            fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                MiseTomlTool::from_spec(mise_config::tools::ToolSpec {
                    request: v.to_string(),
                    options: None,
                })
            }

            fn visit_map<M>(self, map: M) -> std::result::Result<Self::Value, M::Error>
            where
                M: de::MapAccess<'de>,
            {
                let parsed = mise_config::task::ParsedToolMap::deserialize(
                    de::value::MapAccessDeserializer::new(map),
                )?;
                MiseTomlTool::from_spec(parsed.into())
            }
        }

        deserializer.deserialize_any(MiseTomlToolVisitor)
    }
}

impl MiseTomlTool {
    /// The checked form of a declared tool: its options parsed into [`ToolVersionOptions`].
    fn from_spec<E: de::Error>(spec: mise_config::tools::ToolSpec) -> std::result::Result<Self, E> {
        let options = match spec.options {
            None => None,
            Some(raw) => {
                let mut options = ToolVersionOptions::default();
                for (key, value) in raw {
                    insert_tool_option(&mut options, key, value)?;
                }
                Some(options)
            }
        };
        Ok(MiseTomlTool {
            request: spec.request,
            options,
        })
    }
}

impl<'de> de::Deserialize<'de> for MiseToml {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        MiseTomlDecl::<MiseTomlTool, SettingsPartial>::deserialize(deserializer)
            .map(Self::from_decl)
    }
}

impl From<TaskDecls> for Tasks {
    fn from(decls: TaskDecls) -> Self {
        let tasks = decls
            .0
            .into_iter()
            .map(|(name, decl)| {
                let mut task = Task::from_decl(decl);
                task.name.clone_from(&name);
                (name, task)
            })
            .collect();
        Tasks(tasks)
    }
}

impl<'de> de::Deserialize<'de> for Tasks {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        TaskDecls::deserialize(deserializer).map(Tasks::from)
    }
}

impl MiseToml {
    /// A file's declarations, with the state loading adds (its path, hash and document) empty.
    fn from_decl(decl: MiseTomlDecl<MiseTomlTool, SettingsPartial>) -> Self {
        let tools: IndexMap<BackendArg, MiseTomlToolList> = decl
            .tools
            .into_iter()
            .map(|(key, list)| (BackendArg::from(key), MiseTomlToolList(list.0)))
            .collect();
        Self {
            custom: decl.custom,
            min_version: decl.min_version,
            include: decl.include,
            env_file: decl.env_file,
            dotenv: decl.dotenv,
            env: decl.env,
            env_path: decl.env_path,
            alias: decl.alias,
            tool_alias: decl.tool_alias,
            shell_alias: decl.shell_alias,
            daemons: decl.daemons,
            daemons_settings: decl.daemons_settings,
            daemon_providers: decl.daemon_providers,
            daemon_groups: decl.daemon_groups,
            wrappers: decl.wrappers,
            completions: decl.completions,
            hooks: decl.hooks,
            declared_tools: declared_tool_names(&tools),
            tools: Mutex::new(tools),
            plugins: decl.plugins.into_iter().collect(),
            redactions: Redactions(decl.redactions.into_iter().collect()),
            secrets: decl.secrets,
            task_config: decl.task_config,
            tool_config: decl.tool_config,
            tasks: decl.tasks.into(),
            task_templates: TaskTemplates(decl.task_templates.0),
            watch_files: decl.watch_files,
            skills: decl.skills,
            deps: decl.deps,
            oci: decl.oci,
            bootstrap: decl.bootstrap,
            doctor: decl.doctor,
            dotfiles: decl.dotfiles,
            dotfile_groups: decl.dotfile_groups,
            history: decl.history,
            vars: decl.vars,
            settings: decl.settings,
            monorepo_root: decl.monorepo_root,
            experimental_monorepo_root: decl.experimental_monorepo_root,
            monorepo: decl.monorepo,
            ..Default::default()
        }
    }
}

impl<'de> de::Deserialize<'de> for BackendArg {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        struct BackendArgVisitor;

        impl Visitor<'_> for BackendArgVisitor {
            type Value = BackendArg;
            fn expecting(&self, formatter: &mut Formatter) -> std::fmt::Result {
                formatter.write_str("backend argument")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(v.into())
            }
        }

        deserializer.deserialize_any(BackendArgVisitor)
    }
}

/// A config body is safe to load without trust when nothing in it can execute
/// code at load time or change mise's behavior without an explicit user
/// action:
/// - `min_version` is inert
/// - `[tools]` entries with plain version strings only matter when the user
///   runs something like `mise install`. Entries with options (tables) are
///   excluded because options like `postinstall` and `install_env` run code
///   or alter the install environment. Options can also ride in the key
///   (`"tool[postinstall=...]" = "1"`), so keys with inline options are
///   excluded too, and so is an `spm:` key naming a self-hosted forge by URL,
///   whose host would receive the user's forge token like an `api_url`
///   option's. A `path:` version is excluded as well: it needs no install,
///   so it would put a directory of the repository on PATH as soon as the
///   config loads.
/// - `[tasks]` definitions are inert until the user explicitly runs one
/// - no Tera template syntax anywhere — templates render while config and
///   tasks load and can run arbitrary commands via exec()
fn is_safe_config_body(body: &str) -> bool {
    // Fast reject: literal Tera delimiters in the raw text.
    if contains_template_syntax(body) {
        return false;
    }
    use toml::de::DeValue;
    // The document as the parser reads it, before any serde type sees it: `MiseToml` is
    // deserialized from the same text, and `toml::Value` would hide entries it keeps (see
    // `toml_document_has_template`).
    let Ok(table) = toml::de::DeTable::parse(body) else {
        // let the normal trust + parse flow handle invalid TOML
        return false;
    };
    let table = table.get_ref();
    // The raw-body check above misses escaped delimiters that TOML decodes,
    // e.g. `"{{ exec(...) }}"` becomes `{{ exec(...) }}`
    // after parsing and would still render via Tera. Re-check every decoded
    // string (keys and values, at any depth) so no exec()-capable template
    // can slip through into tool versions or task fields.
    if toml_document_has_template(table) {
        return false;
    }
    fn as_table<'a, 'i>(v: &'a DeValue<'i>) -> Option<&'a toml::de::DeTable<'i>> {
        match v {
            DeValue::Table(t) => Some(t),
            _ => None,
        }
    }
    table.iter().all(|(key, value)| match key.get_ref().as_ref() {
        "min_version" => true,
        // a task that lists secrets is only inert once the file is trusted
        "tasks" => !as_table(value.get_ref()).is_some_and(|tasks| {
            tasks.values().any(|t| {
                as_table(t.get_ref()).is_some_and(|t| t.keys().any(|k| k.get_ref() == "secrets"))
            })
        }),
        "tools" => as_table(value.get_ref()).is_some_and(|tools| {
            tools.iter().all(|(tool, version)| {
                !tool_key_requires_trust(tool.get_ref())
                    && match version.get_ref() {
                        DeValue::String(v) => !version_requires_trust(v),
                        DeValue::Array(versions) => versions.iter().all(
                            |v| matches!(v.get_ref(), DeValue::String(v) if !version_requires_trust(v)),
                        ),
                        _ => false,
                    }
            })
        }),
        _ => false,
    })
}

/// Whether any decoded string (table key or value, at any depth) of a TOML document contains
/// Tera template syntax.
///
/// A trust gate reads the document this way, as the parser produced it, because the loaders
/// deserialize the same text into their own types and keep every entry, while `toml::Value`
/// does not: a table whose first key is `$__toml_private_datetime` becomes a date and its other
/// entries are dropped, and an integer beyond `i64` fails the whole document.
pub(crate) fn toml_document_has_template(table: &toml::de::DeTable<'_>) -> bool {
    fn value_has_template(value: &toml::de::DeValue<'_>) -> bool {
        use toml::de::DeValue;
        match value {
            DeValue::String(s) => contains_template_syntax(s),
            DeValue::Array(arr) => arr.iter().any(|v| value_has_template(v.get_ref())),
            DeValue::Table(t) => toml_document_has_template(t),
            _ => false,
        }
    }
    table
        .iter()
        .any(|(k, v)| contains_template_syntax(k.get_ref()) || value_has_template(v.get_ref()))
}

/// Whether any decoded string (table key or value, at any depth) contains
/// Tera template syntax. Used to catch escaped delimiters (e.g. `{{`)
/// that a raw-text scan misses but that still render after TOML parsing.
pub(crate) fn toml_value_has_template(value: &toml::Value) -> bool {
    match value {
        toml::Value::String(s) => contains_template_syntax(s),
        toml::Value::Array(arr) => arr.iter().any(toml_value_has_template),
        toml::Value::Table(t) => toml_table_has_template(t),
        _ => false,
    }
}

fn toml_table_has_template(table: &toml::Table) -> bool {
    table
        .iter()
        .any(|(k, v)| contains_template_syntax(k) || toml_value_has_template(v))
}

/// Merge version aliases per tool: a name this file defines overrides the same
/// name in `lower`, but the other names `lower` defines for that tool stay.
fn fill_aliases(own: &mut AliasMap, lower: AliasMap) {
    for (tool, lower) in lower {
        let alias = own.entry(tool).or_default();
        if alias.backend.is_none() {
            alias.backend = lower.backend;
        }
        for (name, version) in lower.versions {
            alias.versions.entry(name).or_insert(version);
        }
    }
}

fn is_tools_sorted(tools: &IndexMap<BackendArg, MiseTomlToolList>) -> bool {
    let mut last = None;
    for k in tools.keys() {
        if let Some(last) = last
            && k < last
        {
            return false;
        }
        last = Some(k);
    }
    true
}

#[cfg(test)]
mod schema_conformance;

#[cfg(test)]
#[cfg(unix)]
mod tests {
    /// The options the http backend checks a download against.
    const HTTP: &[&str] = &crate::backend::http::CHECKSUM_SOURCES;

    #[test]
    fn flat_platform_options_are_read_as_the_http_backend_reads_them() {
        use super::flat_platform_option as parse;
        let some = |p: &str, f| Some((p.to_string(), f));
        assert_eq!(parse("platforms_linux_x64_url"), some("linux-x64", "url"));
        assert_eq!(
            parse("platform_linux_arm64_checksum"),
            some("linux-arm64", "checksum")
        );
        assert_eq!(
            parse("platforms_macos_x86_64_checksum_url"),
            some("macos-x86_64", "checksum_url")
        );
        assert_eq!(parse("platforms_url"), None);
        assert_eq!(parse("platforms_linux_url"), None);
        assert_eq!(parse("platforms_linux_x64_bin"), None);
        assert_eq!(parse("checksum_url"), None);
    }

    #[test]
    fn an_s3_url_is_not_kept_by_a_checksum_url_its_backend_does_not_read() {
        // Safe mode drops the templated checksum, and leaves a checksum_url beside the url. The
        // http backend checks the download against it; the s3 backend reads no checksum_url, so
        // there it would download the file unchecked, and the url goes.
        let saved = |backend: &str, options: &str| -> Vec<String> {
            let opts: IndexMap<String, toml::Value> = toml::from_str::<toml::Table>(options)
                .unwrap()
                .into_iter()
                .collect();
            let options = ToolVersionOptions {
                opts: opts.into(),
                ..Default::default()
            };
            let mut request = ToolRequest::new_with_options(
                Arc::new(backend.into()),
                "1.0.0",
                options,
                crate::toolset::ToolSource::Unknown,
            )
            .unwrap();
            super::drop_unlent_templates(&mut request, &[], &Default::default());
            let options = request.options();
            let mut saved: Vec<String> = options.opts.keys().cloned().collect();
            for table in super::PLATFORM_TABLES {
                if let Some(platforms) = options.opts.get(table).and_then(|t| t.as_table()) {
                    for (platform, entry) in platforms {
                        for key in entry.as_table().into_iter().flat_map(|e| e.keys()) {
                            saved.push(format!("{table}.{platform}.{key}"));
                        }
                    }
                }
            }
            saved
        };
        let top = indoc! {r#"
            url = "s3://bucket/tool.tar.gz"
            checksum = "{{ vars.sum }}"
            checksum_url = "https://example.com/SHA256SUMS"
        "#};
        assert_eq!(saved("http:tool", top), ["url", "checksum_url"]);
        assert_eq!(saved("s3:tool", top), ["checksum_url"]);

        let platform = indoc! {r#"
            platforms = { linux-x64 = { url = "s3://bucket/linux.tar.gz", checksum = "{{ vars.sum }}", checksum_url = "https://example.com/SHA256SUMS" } }
        "#};
        assert_eq!(
            saved("http:tool", platform),
            [
                "platforms",
                "platforms.linux-x64.url",
                "platforms.linux-x64.checksum_url"
            ]
        );
        assert_eq!(
            saved("s3:tool", platform),
            ["platforms", "platforms.linux-x64.checksum_url"]
        );

        // A pinned checksum is one the s3 backend reads, so it keeps the url.
        let pinned = indoc! {r#"
            url = "s3://bucket/tool.tar.gz"
            checksum = "sha256:0000000000000000000000000000000000000000000000000000000000000000"
            platforms = { linux-x64 = { checksum = "{{ vars.sum }}" } }
        "#};
        assert_eq!(saved("s3:tool", pinned), ["url", "checksum"]);
    }

    #[test]
    fn a_checksum_expr_is_no_checksum_without_its_checksum_url() {
        let keys = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        let kept = |keys: &[&str]| -> toml::Table {
            keys.iter()
                .map(|k| (k.to_string(), toml::Value::from("x")))
                .collect()
        };
        // The expression reads the file at `checksum_url`: with that dropped, the url is unchecked.
        let left = kept(&["url", "checksum_expr"]);
        assert!(super::drops_unverified_url(
            &keys(&["checksum_url"]),
            left.iter(),
            HTTP
        ));
        // Dropping only the expression leaves the checksum file to check the download against.
        let left = kept(&["url", "checksum_url"]);
        assert!(!super::drops_unverified_url(
            &keys(&["checksum_expr"]),
            left.iter(),
            HTTP
        ));

        // A platform whose only checksum option left is an expression loses its url.
        let mut o: indexmap::IndexMap<String, toml::Value> = toml::from_str::<toml::Table>(
            r#"platforms = { linux-x64 = { url = "l", checksum_expr = "e" }, macos-arm64 = { url = "m", checksum_url = "c" } }"#,
        )
        .unwrap()
        .into_iter()
        .collect();
        let removed = super::drop_unverified_platform_urls(
            &mut o,
            &Default::default(),
            &[],
            vec![],
            true,
            HTTP,
        );
        assert_eq!(removed, ["platforms.linux-x64.url"]);
        assert!(o["platforms"]["macos-arm64"].get("url").is_some());
    }

    #[test]
    fn a_platform_url_left_without_a_checksum_is_dropped_in_every_spelling() {
        let opts = |toml: &str| -> indexmap::IndexMap<String, toml::Value> {
            toml::from_str::<toml::Table>(toml)
                .unwrap()
                .into_iter()
                .collect()
        };
        // The top-level checksum is gone: each platform with no checksum of its own loses its
        // url, nested or flat, and one with its own checksum keeps it.
        let mut o = opts(indoc! {r#"
            platforms_linux_x64_url = "l"
            platform_linux_arm64_url = "la"
            platforms_macos_arm64_url = "m"
            platforms_macos_arm64_checksum = "sha256:1"
            platforms = { windows-x64 = { url = "w" }, freebsd-x64 = { url = "f", checksum = "sha256:2" } }
        "#});
        let removed = super::drop_unverified_platform_urls(
            &mut o,
            &Default::default(),
            &[],
            vec![],
            true,
            HTTP,
        );
        assert_eq!(
            removed,
            [
                "platforms.windows-x64.url",
                "platforms_linux_x64_url",
                "platform_linux_arm64_url"
            ]
        );
        assert_eq!(
            o.keys().collect::<Vec<_>>(),
            [
                "platforms_macos_arm64_url",
                "platforms_macos_arm64_checksum",
                "platforms"
            ]
        );
        assert!(o["platforms"].get("freebsd-x64").is_some());
        assert!(o["platforms"].get("windows-x64").is_none());

        // A platform that lost its own flat checksum loses its url; the others keep theirs.
        let mut o = opts(indoc! {r#"
            platforms_linux_x64_url = "l"
            platforms_macos_arm64_url = "m"
            platforms = { windows-x64 = { url = "w" } }
        "#});
        let dropped = ["platforms_linux_x64_checksum_url".to_string()];
        let removed = super::drop_unverified_platform_urls(
            &mut o,
            &Default::default(),
            &dropped,
            vec![],
            false,
            HTTP,
        );
        assert_eq!(removed, ["platforms_linux_x64_url"]);
        assert!(o.contains_key("platforms_macos_arm64_url"));
        assert!(o["platforms"]["windows-x64"].get("url").is_some());

        // A table that lost its checksum keeps its url while a flat checksum covers it.
        let mut o = opts(indoc! {r#"
            platforms_linux_x64_checksum = "sha256:3"
            platforms = { linux-x64 = { url = "l" }, macos-arm64 = { url = "m" } }
        "#});
        let unverified = vec![
            vec!["platforms".to_string(), "linux-x64".to_string()],
            vec!["platforms".to_string(), "macos-arm64".to_string()],
        ];
        let removed = super::drop_unverified_platform_urls(
            &mut o,
            &Default::default(),
            &[],
            unverified,
            false,
            HTTP,
        );
        assert_eq!(removed, ["platforms.macos-arm64.url"]);
        assert!(o["platforms"]["linux-x64"].get("url").is_some());
    }

    #[test]
    fn a_platform_is_one_platform_under_each_of_its_spellings() {
        let opts = |toml: &str| -> indexmap::IndexMap<String, toml::Value> {
            toml::from_str::<toml::Table>(toml)
                .unwrap()
                .into_iter()
                .collect()
        };
        // The http backend checks a `darwin-arm64` url against the `macos-arm64` checksum, so
        // when that checksum is dropped the url goes too, in each spelling it is written in.
        let mut o = opts(indoc! {r#"
            platforms_darwin_aarch64_url = "f"
            platforms = { darwin-arm64 = { url = "m" }, linux-amd64 = { url = "l" } }
        "#});
        let unverified = vec![vec!["platforms".to_string(), "macos-arm64".to_string()]];
        let dropped = ["platforms_linux_x64_checksum".to_string()];
        let removed = super::drop_unverified_platform_urls(
            &mut o,
            &Default::default(),
            &dropped,
            unverified,
            false,
            HTTP,
        );
        assert_eq!(
            removed,
            [
                "platforms.darwin-arm64.url",
                "platforms.linux-amd64.url",
                "platforms_darwin_aarch64_url"
            ]
        );

        // A checksum kept under another spelling still checks the url.
        let mut o = opts(indoc! {r#"
            platforms_macos_x86_64_checksum = "sha256:1"
            platforms = { darwin-x64 = { url = "m" } }
        "#});
        let removed = super::drop_unverified_platform_urls(
            &mut o,
            &Default::default(),
            &[],
            vec![],
            true,
            HTTP,
        );
        assert!(removed.is_empty(), "{removed:?}");
        assert!(o["platforms"]["darwin-x64"].get("url").is_some());
    }

    #[test]
    fn a_checksum_the_http_backend_does_not_read_checks_no_url() {
        let opts = |toml: &str| -> indexmap::IndexMap<String, toml::Value> {
            toml::from_str::<toml::Table>(toml)
                .unwrap()
                .into_iter()
                .collect()
        };
        // The backend passes over a `checksum` or `checksum_url` that is an array or a table, so
        // one under another spelling of the platform leaves the url unchecked.
        let mut o = opts(indoc! {r#"
            platforms_macos_aarch64_checksum_url = { a = "c" }
            platforms = { darwin-arm64 = { url = "m" }, linux-amd64 = { url = "l" }, linux-x64 = { checksum = ["sha256:1"] } }
        "#});
        let removed = super::drop_unverified_platform_urls(
            &mut o,
            &Default::default(),
            &[],
            vec![],
            true,
            HTTP,
        );
        assert_eq!(
            removed,
            ["platforms.darwin-arm64.url", "platforms.linux-amd64.url"]
        );

        // A table whose checksum was dropped is not checked by one left that is an array.
        let left: toml::Table = toml::from_str(
            r#"url = "u"
checksum_url = ["c"]"#,
        )
        .unwrap();
        assert!(super::drops_unverified_url(
            &["checksum".to_string()],
            left.iter(),
            HTTP
        ));
        let mut o = opts(indoc! {r#"
            platforms = { darwin-arm64 = { url = "m", checksum_url = ["c"] } }
        "#});
        let unverified = vec![vec!["platforms".to_string(), "darwin-arm64".to_string()]];
        let removed = super::drop_unverified_platform_urls(
            &mut o,
            &Default::default(),
            &[],
            unverified,
            false,
            HTTP,
        );
        assert_eq!(removed, ["platforms.darwin-arm64.url"]);
    }

    #[test]
    fn a_platform_table_that_loses_its_checksum_takes_the_flat_url_with_it() {
        // The table holds only the checksum; its url is a flat key beside it.
        let mut platforms: toml::Value =
            toml::from_str::<toml::Table>(r#"linux-x64 = { checksum_url = "{{ vars.sums }}" }"#)
                .unwrap()
                .into();
        let mut unverified = vec![];
        let keep = super::keep_lent_parts(
            &mut platforms,
            &[],
            &["platforms".to_string()],
            HTTP,
            &mut unverified,
        );
        assert!(!keep);
        assert_eq!(unverified, [vec!["platforms", "linux-x64"]]);
        let mut o: indexmap::IndexMap<String, toml::Value> =
            [("platforms_linux_x64_url".to_string(), "l".into())]
                .into_iter()
                .collect();
        let removed = super::drop_unverified_platform_urls(
            &mut o,
            &Default::default(),
            &[],
            unverified,
            false,
            HTTP,
        );
        assert_eq!(removed, ["platforms_linux_x64_url"]);
    }

    #[test]
    fn a_platform_that_lost_its_checksum_takes_the_top_level_url_it_downloads_from() {
        // linux-x64 has no url of its own, so it downloads from the top-level one, which its
        // dropped checksum checked.
        let lost = || vec![vec!["platforms".to_string(), "linux-x64".to_string()]];
        let top: indexmap::IndexMap<String, toml::Value> =
            [("url".to_string(), "u".into())].into_iter().collect();
        let mut o = top.clone();
        let removed = super::drop_unverified_platform_urls(
            &mut o,
            &Default::default(),
            &[],
            lost(),
            false,
            HTTP,
        );
        assert_eq!(removed, ["url"]);
        assert!(!o.contains_key("url"));

        // A url given on the command line is kept.
        let mut o = top.clone();
        let removed = super::drop_unverified_platform_urls(&mut o, &top, &[], lost(), false, HTTP);
        assert!(removed.is_empty(), "{removed:?}");

        // So is one the platform is still checked against.
        let mut o = top.clone();
        o.insert(
            "platforms_linux_x64_checksum".to_string(),
            "sha256:x".into(),
        );
        let removed = super::drop_unverified_platform_urls(
            &mut o,
            &Default::default(),
            &[],
            lost(),
            false,
            HTTP,
        );
        assert!(removed.is_empty(), "{removed:?}");
        assert!(o.contains_key("url"));
    }

    #[test]
    fn a_platform_url_the_http_backend_does_not_read_leaves_the_top_level_url_in_use() {
        // linux-x64's own url, given on the command line, is an array, which the backend passes
        // over for the top-level url. Its checksum went, so the top-level url goes too.
        let given: indexmap::IndexMap<String, toml::Value> =
            toml::from_str::<toml::Table>(r#"platforms = { linux-x64 = { url = ["l"] } }"#)
                .unwrap()
                .into_iter()
                .collect();
        let mut o = given.clone();
        o.insert("url".to_string(), "u".into());
        let lost = vec![vec!["platforms".to_string(), "linux-x64".to_string()]];
        let removed = super::drop_unverified_platform_urls(&mut o, &given, &[], lost, false, HTTP);
        assert_eq!(removed, ["url"]);
        assert!(!o.contains_key("url"));
    }

    #[test]
    fn a_platform_whose_own_url_goes_takes_the_top_level_url_it_falls_back_to() {
        // linux-x64 lost its checksum, so its own url goes. Without that url it would download
        // from the top-level one, which nothing checks either.
        let lost = vec![vec!["platforms".to_string(), "linux-x64".to_string()]];
        let mut o: indexmap::IndexMap<String, toml::Value> = [
            ("url".to_string(), "u".into()),
            ("platforms_linux_x64_url".to_string(), "l".into()),
        ]
        .into_iter()
        .collect();
        let removed = super::drop_unverified_platform_urls(
            &mut o,
            &Default::default(),
            &[],
            lost,
            false,
            HTTP,
        );
        assert!(removed.contains(&"platforms_linux_x64_url".to_string()));
        assert!(removed.contains(&"url".to_string()), "{removed:?}");
        assert!(o.is_empty(), "{o:?}");
    }

    #[test]
    fn a_platform_url_given_on_the_command_line_is_kept() {
        let given: indexmap::IndexMap<String, toml::Value> = toml::from_str::<toml::Table>(
            r#"
            platforms_linux_x64_url = "l"
            platforms = { macos-arm64 = { url = "m" } }
            "#,
        )
        .unwrap()
        .into_iter()
        .collect();
        let mut o = given.clone();
        o.insert("platforms_linux_arm64_url".to_string(), "a".into());
        let removed = super::drop_unverified_platform_urls(&mut o, &given, &[], vec![], true, HTTP);
        assert_eq!(removed, ["platforms_linux_arm64_url"]);
        assert!(o.contains_key("platforms_linux_x64_url"));
        assert!(o["platforms"]["macos-arm64"].get("url").is_some());
    }

    #[test]
    fn history_preflight_rejects_an_unreadable_macos_settings_section() {
        let path = std::path::Path::new("/tmp/mise.toml");
        let bad = "[bootstrap.settings.macos]\n\
                   defaults_entries = [{ domain = \"com.apple.dock\", key = \"autohide\" }]\n";
        let err = super::MiseToml::for_history_preflight(bad, path).unwrap_err();
        assert!(format!("{err:#}").contains("invalid [bootstrap.settings.macos]"));
        let good = "[bootstrap.settings.macos.dock]\nautohide = true\n";
        let parsed = super::MiseToml::for_history_preflight(good, path).unwrap();
        let bootstrap = parsed.bootstrap.unwrap();
        assert_eq!(bootstrap.macos.dock["autohide"], toml::Value::Boolean(true));
    }

    #[test]
    fn tasks_that_list_secrets_are_not_safe_config() {
        assert!(is_safe_config_body("[tasks.x]\nrun = 'echo'\n"));
        assert!(!is_safe_config_body(
            "[tasks.x]\nrun = 'echo'\nsecrets = ['A']\n"
        ));
        assert!(!is_safe_config_body(
            "tasks.x = { run = 'echo', secrets = [] }\n"
        ));
        assert!(is_safe_config_body("tasks.x = 'echo'\n"));
    }

    use std::collections::BTreeSet;
    use std::sync::Arc;

    use indoc::{formatdoc, indoc};
    use insta::{assert_debug_snapshot, assert_snapshot};
    use test_log::test;

    use crate::dirs;
    use crate::file;
    use crate::task::Silent;
    use crate::test::replace_path;
    use crate::toolset::{CoreToolOptions, ToolRequest};
    use crate::{config::Config, dirs::CWD};

    use super::*;

    #[test]
    fn test_resolve_plugin_source_path() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("project/mise.toml");
        let absolute_plugin = temp.path().join("absolute/plugin");
        let home_plugin = dirs::HOME.join("plugins/example");

        for (source, expected) in [
            (
                absolute_plugin.to_string_lossy().into_owned(),
                absolute_plugin,
            ),
            (
                "./plugins/example".to_string(),
                temp.path().join("project/plugins/example"),
            ),
            ("../example".to_string(), temp.path().join("example")),
            ("~/plugins/example".to_string(), home_plugin),
        ] {
            assert_eq!(
                resolve_plugin_source_path(&config_path, source).unwrap(),
                expected.to_string_lossy()
            );
        }

        for source in [
            "https://github.com/example/plugin.git",
            "file:///tmp/plugin",
            "example/plugin",
        ] {
            assert_eq!(
                resolve_plugin_source_path(&config_path, source.to_string()).unwrap(),
                source
            );
        }
    }

    #[test]
    fn test_parse_monorepo_project_overrides() {
        let config = toml::from_str::<MiseToml>(indoc! {r#"
            [monorepo.projects."node:app"]
            root = "apps/app"
            metadata = { kind = "frontend" }
            depends = ["node:lib"]
            depends_add = ["cargo:core"]
            depends_remove = ["node:legacy"]

            [monorepo.projects."node:legacy"]
            remove = true
        "#})
        .unwrap();
        let projects = &config.monorepo.unwrap().projects;
        let app = projects.get("node:app").unwrap();

        assert_eq!(app.root.as_deref(), Some(Path::new("apps/app")));
        assert_eq!(
            app.metadata
                .as_ref()
                .unwrap()
                .get("kind")
                .map(String::as_str),
            Some("frontend")
        );
        assert_eq!(app.depends, Some(BTreeSet::from(["node:lib".to_string()])));
        assert_eq!(app.depends_add, BTreeSet::from(["cargo:core".to_string()]));
        assert_eq!(
            app.depends_remove,
            BTreeSet::from(["node:legacy".to_string()])
        );
        assert!(projects.get("node:legacy").unwrap().remove);
    }

    #[test]
    fn test_task_toml_boolean_overlay_presence() {
        let Tasks(mut tasks) = toml::from_str(
            r#"
            [explicit]
            hide = false
            raw = false
            raw_args = false
            interactive = false
            quiet = false
            silent = false

            [omitted]
            description = "no boolean overrides"
            "#,
        )
        .unwrap();

        let script_task = || Task {
            hide: true,
            raw: true,
            raw_args: true,
            interactive: true,
            quiet: true,
            silent: Silent::Bool(true),
            ..Default::default()
        };

        let mut explicit = script_task();
        explicit.merge_toml_overlay(tasks.remove("explicit").unwrap());
        assert!(!explicit.hide);
        assert!(!explicit.raw);
        assert!(!explicit.raw_args);
        assert!(!explicit.interactive);
        assert!(!explicit.quiet);
        assert_eq!(explicit.silent, Silent::Off);

        let mut omitted = script_task();
        omitted.merge_toml_overlay(tasks.remove("omitted").unwrap());
        assert!(omitted.hide);
        assert!(omitted.raw);
        assert!(omitted.raw_args);
        assert!(omitted.interactive);
        assert!(omitted.quiet);
        assert_eq!(omitted.silent, Silent::Bool(true));
    }

    #[tokio::test]
    async fn test_fixture() {
        let _config = Config::get().await.unwrap();
        let cf = MiseToml::from_file(&dirs::HOME.join("fixtures/.mise.toml")).unwrap();

        assert_debug_snapshot!(cf.env_entries().unwrap());
        assert_debug_snapshot!(cf.plugins().unwrap());
        assert_snapshot!(replace_path(&format!(
            "{:#?}",
            cf.to_tool_request_set().unwrap()
        )));
        assert_debug_snapshot!(cf.alias);

        assert_snapshot!(replace_path(&format!("{:#?}", cf)));
    }

    /// `save()` has to replace the config file, not rewrite it in place.
    ///
    /// An in-place `O_TRUNC` write is not atomic. A second mise process can read the
    /// file while it is truncated and conclude no tools are configured, and because
    /// `O_TRUNC` only shortens the file at open time, a shorter write landing on a
    /// longer one leaves the previous tail attached — which is invalid TOML and breaks
    /// every later mise command. Replacing through a rename makes the update
    /// all-or-nothing for concurrent readers, so assert the file is genuinely swapped.
    #[test]
    fn save_replaces_the_config_file_rather_than_rewriting_in_place() {
        use std::os::unix::fs::MetadataExt;

        let temp = tempfile::tempdir().unwrap();
        let p = temp.path().join("config.toml");
        file::write(&p, "[tools]\nclaude = \"latest\"\n").unwrap();
        let before = std::fs::metadata(&p).unwrap().ino();

        let cf = MiseToml::from_file(&p).unwrap();
        cf.save().unwrap();

        let after = std::fs::metadata(&p).unwrap().ino();
        assert_ne!(
            before, after,
            "save() rewrote the config in place, so a concurrent reader can observe a torn file"
        );
    }

    #[tokio::test]
    async fn test_env() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
        min_version = "2024.1.1"
        [env]
        foo="bar"
        foo2='qux\nquux'
        foo3="qux\nquux"
        "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let dump = cf.dump().unwrap();
        let env = parse_env(file::read_to_string(&p).unwrap());

        assert_debug_snapshot!(env, @r#""foo=bar\nfoo2=qux\\nquux\nfoo3=qux\nquux""#);
        let cf: Box<dyn ConfigFile> = Box::new(cf);
        with_settings!({
            assert_snapshot!(dump);
            assert_snapshot!(cf);
            assert_debug_snapshot!(cf);
        });
    }

    /// The editable document is read lazily. If the file can no longer be read
    /// by then (here it has grown past the size limit), an edit must fail
    /// rather than start from an empty document that `save` writes back.
    #[tokio::test]
    async fn test_edit_fails_when_the_file_can_no_longer_be_read() {
        let _config = Config::get().await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("mise.toml");
        file::write(&p, "[tools]\nnode = \"22\"\n").unwrap();
        let mut cf = MiseToml::from_file(&p).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&p)
            .unwrap()
            .set_len(file::CONFIG_FILE_LIMIT + 1)
            .unwrap();

        let err = cf
            .set_backend_alias(&"node".into(), "npm:node")
            .unwrap_err();
        assert!(format!("{err:#}").contains("larger than 16 MiB"), "{err:#}");
        assert!(cf.save().is_err());
        assert_eq!(
            std::fs::metadata(&p).unwrap().len(),
            file::CONFIG_FILE_LIMIT + 1
        );

        // A config that does not exist yet still starts from an empty document.
        let missing = MiseToml::init(&tmp.path().join("new.toml"));
        assert_eq!(missing.dump().unwrap(), "");
    }

    #[tokio::test]
    async fn test_env_directive_written_order() {
        // Directives inside `[env]._` are emitted in the order they are written,
        // rather than the previous fixed path -> file -> source order, so a later
        // directive's template can reference a variable set by an earlier one.
        // https://github.com/jdx/mise/discussions/3783
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [env]
            _.source = "a.sh"
            _.path = "b"
            _.file = "c.env"
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let kinds: Vec<&str> = cf
            .env
            .0
            .iter()
            .map(|d| match d {
                EnvDirective::Source(..) => "source",
                EnvDirective::Path(..) => "path",
                EnvDirective::File(..) => "file",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["source", "path", "file"]);
    }

    /// A `find_up` list in one `path` groups its runs of plain relative names into one search. A
    /// template, `$VAR`, `~` or absolute path stands alone in list order, and without `find_up` a
    /// list is the same as separate entries, so it still splits.
    #[tokio::test]
    async fn test_env_file_path_list_groups_only_plain_names_with_find_up() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.file-group.mise.toml");
        file::write(
            &p,
            r#"
        [env]
        _.file = [
          { path = [".env", ".env.local"], find_up = true },
          { path = ["a.env", "b.env"] },
          { path = ["only.env"], find_up = true },
          { path = ["/abs.env", ".one", ".two", "{{ env.X }}.env", ".three"], find_up = true },
        ]
        "#,
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let shapes: Vec<String> = cf
            .env
            .0
            .iter()
            .map(|d| match d {
                EnvDirective::FileGroup(paths, opts) => {
                    format!("group {} find_up={}", paths.join(","), opts.find_up)
                }
                EnvDirective::File(path, opts) => format!("file {path} find_up={}", opts.find_up),
                _ => "other".to_string(),
            })
            .collect();
        assert_eq!(
            shapes,
            [
                "group .env,.env.local find_up=true",
                "file a.env find_up=false",
                "file b.env find_up=false",
                "file only.env find_up=true",
                "file /abs.env find_up=true",
                "group .one,.two find_up=true",
                "file {{ env.X }}.env find_up=true",
                "file .three find_up=true",
            ]
        );
    }

    #[tokio::test]
    async fn test_env_var_in_tool() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            r#"
        [env]
        TERRAFORM_VERSION = '1.0.0'
        JQ_PREFIX = '1.6'

        [tools]
        terraform = "{{env.TERRAFORM_VERSION}}"
        jq = { prefix = "{{ env.JQ_PREFIX }}" }
        "#,
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        assert_snapshot!(replace_path(&format!(
            "{:#?}",
            cf.to_tool_request_set().unwrap().tools
        )));
    }

    /// A `:` inside a template belongs to the template, not to a version selector, and the
    /// template has not been rendered yet when the config is deserialized. Selectors must still
    /// come out the other side, so this pins the rendered `ToolRequest`, not the raw string.
    ///
    /// See: <https://github.com/jdx/mise/discussions/5531>
    #[tokio::test]
    async fn test_colon_in_templated_tool_version() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            r#"
        [env]
        BRANCH = 'main'

        [tools]
        terraform = "{{ exec(command='echo VER: 1.0.0') | split(pat=': ') | last | trim }}"
        jq = { ref = "{{ env.BRANCH }}" }
        node = "{% if true %}20.0.0{% else %}18.0.0{% endif %}"
        "#,
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let trs = cf.to_tool_request_set().unwrap();
        let version_of = |short: &str| {
            trs.tools
                .iter()
                .find(|(ba, _)| ba.short == short)
                .unwrap_or_else(|| panic!("{short} missing"))
                .1[0]
                .version()
        };
        // the colon belonged to the template, not to a selector
        assert_eq!(version_of("terraform"), "1.0.0");
        // ...and a real selector still survives being rendered late
        assert_eq!(version_of("jq"), "ref:main");
        assert_eq!(version_of("node"), "20.0.0");
    }

    /// The version is no longer validated at deserialize time, so a template that renders to an
    /// unknown selector fails later and further from the config. Pin that the error still names
    /// the file, the template, and what it became.
    #[tokio::test]
    async fn test_templated_tool_version_rendering_to_bad_selector() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            "[tools]\nterraform = \"{{ exec(command='echo bogus:1.0') | trim }}\"\n",
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let err = cf.to_tool_request_set().unwrap_err().to_string();
        assert!(err.contains("invalid version for terraform"), "{err}");
        assert!(err.contains(".test.mise.toml"), "{err}");
        assert!(err.contains("rendered to \"bogus:1.0\""), "{err}");
    }

    /// A filter that changes a deferred `os()` call fails without quoting the call, whose
    /// arguments can hold a secret the filter changed past its redaction, and names the file,
    /// the tool and the option instead.
    #[tokio::test]
    async fn test_changed_deferred_call_error_does_not_quote_its_arguments() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            r#"[tools]
"http:hello" = { version = "1.0.0", url = "{% set token = 'hunter2-secret' %}{% filter upper %}https://example.com/{{ os(windows=token) }}{% endfilter %}" }
"#,
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let err = format!("{:?}", cf.to_tool_request_set().unwrap_err());
        file::remove_file(&p).unwrap();
        assert!(err.contains("a filter or section changed code"), "{err}");
        assert!(err.contains("in tool option url"), "{err}");
        assert!(err.contains("in the options of tool http:hello"), "{err}");
        assert!(err.contains(".test.mise.toml"), "{err}");
        assert!(!err.to_lowercase().contains("hunter2"), "{err}");
    }

    #[test]
    fn test_tool_selectors() {
        #[derive(Deserialize)]
        struct ToolConfig {
            #[allow(dead_code)]
            tools: IndexMap<BackendArg, MiseTomlToolList>,
        }

        let valid = indoc! {r#"
        [tools]
        node = { version = "20" }
        go = { prefix = "1.22" }
        python = { ref = "main" }
        shellcheck = { path = "/opt/shellcheck" }
        ruby = [{ prefix = "3.3", os = "linux-x64" }]
        "#};
        assert!(toml::from_str::<ToolConfig>(valid).is_ok());

        for (config, expected) in [
            (
                "[tools]\nnode = { version = \"20\", prefix = \"20\" }\n",
                "tool definition cannot specify both `version` and `prefix`",
            ),
            (
                "[tools]\nnode = [{ path = \"/opt/node\", ref = \"main\" }]\n",
                "tool definition cannot specify both `path` and `ref`",
            ),
            (
                "[tools]\nnode = [{ os = \"linux-x64\" }]\n",
                "tool definition must include exactly one of `version`, `path`, `prefix`, or `ref`",
            ),
            (
                "[tools]\nnode = { prefix = 20 }\n",
                "tool selector `prefix` must be a string",
            ),
        ] {
            let err = match toml::from_str::<ToolConfig>(config) {
                Ok(_) => panic!("expected tool selector validation to fail"),
                Err(err) => err,
            };
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    #[tokio::test]
    async fn test_bootstrap_packages() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            r#"
        [bootstrap.packages]
        "apt:libssl-dev" = "latest"
        "apt:curl" = "8.5.0-2"
        "brew:postgresql@17" = "latest"
        "brew-cask:1password" = { version = "latest", os = "macos", env = "work", adopt = true }
        "brew-cask:font-example" = { os = ["linux", "macos"] }
        "future-manager:whatever" = "latest"

        [bootstrap.brew]
        adopt = true

        [bootstrap.brew.taps]
        "railwaycat/emacsmacport" = "https://github.com/railwaycat/homebrew-emacsmacport"

        [bootstrap.repos]
        "~/src/dotfiles" = { url = "https://github.com/jdx/dotfiles.git", ref = "main" }

        [bootstrap.hooks.pre-packages]
        run = "echo preparing"

        [bootstrap.hooks.post-tools]
        run = ["echo one", "echo two"]
        "#,
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let system = cf.bootstrap_config().unwrap();
        assert_eq!(
            system.packages.get("apt:libssl-dev").unwrap().version(),
            "latest"
        );
        assert!(matches!(
            system.packages.get("brew-cask:1password"),
            Some(mise_config::packages::PackageTomlConfig::Options(options))
                if options.adopt == Some(true) && options.env == ["work"]
        ));
        assert_eq!(
            system.packages.get("apt:curl").unwrap().version(),
            "8.5.0-2"
        );
        assert_eq!(
            system.packages.get("brew:postgresql@17").unwrap().version(),
            "latest"
        );
        assert_eq!(
            system
                .packages
                .get("brew-cask:1password")
                .unwrap()
                .version(),
            "latest"
        );
        assert_eq!(
            system
                .packages
                .get("brew-cask:font-example")
                .unwrap()
                .version(),
            "latest"
        );
        assert_eq!(
            system.brew.taps.get("railwaycat/emacsmacport").unwrap(),
            "https://github.com/railwaycat/homebrew-emacsmacport"
        );
        assert_eq!(system.brew.adopt, Some(true));
        let repo = system.repos.get("~/src/dotfiles").unwrap();
        assert_eq!(
            repo.url.as_deref(),
            Some("https://github.com/jdx/dotfiles.git")
        );
        assert_eq!(repo.git_ref.as_deref(), Some("main"));
        assert!(system.hooks.get("pre-packages").unwrap().is_table());
        assert!(system.hooks.get("post-tools").unwrap().is_table());
        assert_eq!(system.user.login_shell, None);
        // unknown managers parse fine (forward compatibility)
        assert_eq!(
            system
                .packages
                .get("future-manager:whatever")
                .unwrap()
                .version(),
            "latest"
        );

        // no [bootstrap] section -> None
        file::write(&p, "[tools]\n").unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        assert!(cf.bootstrap_config().is_none());
        file::remove_file(&p).unwrap();
    }

    #[test]
    fn test_bootstrap_brew_adopt_is_not_reported_as_unknown() {
        let des = toml::Deserializer::parse(
            r#"
            [bootstrap.brew]
            adopt = true
            "#,
        )
        .unwrap();
        let mut ignored = Vec::new();
        let _: MiseToml = serde_ignored::deserialize(des, |path| ignored.push(path.to_string()))
            .expect("config should deserialize");
        assert!(ignored.is_empty(), "unexpected ignored fields: {ignored:?}");
    }

    #[tokio::test]
    async fn test_bootstrap_login_shell() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            r#"
        [bootstrap.user]
        login_shell = "/bin/zsh"
        "#,
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let system = cf.bootstrap_config().unwrap();
        assert_eq!(system.user.login_shell.as_deref(), Some("/bin/zsh"));
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_bootstrap_mise_shell_activate() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            r#"
        [bootstrap.mise_shell_activate]
        zsh = true
        bash = false
        fish = {enabled = true}
        "#,
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let system = cf.bootstrap_config().unwrap();
        assert_eq!(
            system.mise_shell_activate.get("zsh"),
            Some(&toml::Value::Boolean(true))
        );
        assert_eq!(
            system.mise_shell_activate.get("bash"),
            Some(&toml::Value::Boolean(false))
        );
        assert!(system.mise_shell_activate.get("fish").unwrap().is_table());
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_bootstrap_macos_defaults() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            r#"
        [bootstrap.macos.defaults]
        NSGlobalDomain = { KeyRepeat = 2, ApplePressAndHoldEnabled = false }
        "com.apple.dock" = { autohide = true, tilesize = 48, magnification-scale = 1.5, orientation = "left", future-array = [1, 2] }

        [bootstrap.macos.dock]
        show_recents = false

        [bootstrap.macos.finder]
        show_all_files = true
        preferred_view_style = "list"

        [bootstrap.macos.keyboard]
        initial_key_repeat = 15

        [bootstrap.macos.trackpad]
        tap_to_click = true
        "#,
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let system = cf.bootstrap_config().unwrap();
        let global = system.macos.defaults.get("NSGlobalDomain").unwrap();
        assert_eq!(global.get("KeyRepeat").unwrap(), &toml::Value::Integer(2));
        assert_eq!(
            global.get("ApplePressAndHoldEnabled").unwrap(),
            &toml::Value::Boolean(false)
        );
        let dock = system.macos.defaults.get("com.apple.dock").unwrap();
        assert_eq!(dock.get("autohide").unwrap(), &toml::Value::Boolean(true));
        assert_eq!(dock.get("tilesize").unwrap(), &toml::Value::Integer(48));
        assert_eq!(
            dock.get("magnification-scale").unwrap(),
            &toml::Value::Float(1.5)
        );
        assert_eq!(
            dock.get("orientation").unwrap(),
            &toml::Value::String("left".into())
        );
        assert!(dock.get("future-array").unwrap().is_array());
        assert_eq!(
            system.macos.dock.get("show_recents").unwrap(),
            &toml::Value::Boolean(false)
        );
        assert_eq!(
            system.macos.finder.get("show_all_files").unwrap(),
            &toml::Value::Boolean(true)
        );
        assert_eq!(
            system.macos.finder.get("preferred_view_style").unwrap(),
            &toml::Value::String("list".into())
        );
        assert_eq!(
            system.macos.keyboard.get("initial_key_repeat").unwrap(),
            &toml::Value::Integer(15)
        );
        assert_eq!(
            system.macos.trackpad.get("tap_to_click").unwrap(),
            &toml::Value::Boolean(true)
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_bootstrap_macos_launchd_agents() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            r#"
        [bootstrap.macos.launchd.agents.my-sync]
        program = "~/.local/bin/my-sync"
        args = ["--watch"]
        run_at_load = true
        start_interval = 300
        throttle_interval = 60
        start_calendar_interval = { hour = 2, minute = 0 }
        queue_directories = ["~/Library/Queues/my-sync"]
        environment = { PATH = "/usr/bin:/bin" }
        working_directory = "~"
        stdout_path = "~/Library/Logs/my-sync.log"
        kickstart = true

        [bootstrap.macos.launchd.agents.my-backup]
        program = "~/.local/bin/my-backup"
        start_calendar_interval = [{ hour = 3 }, { hour = 12, weekday = 1 }]
        "#,
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let system = cf.bootstrap_config().unwrap();
        let agent = system.macos.launchd.agents.get("my-sync").unwrap();
        assert_eq!(agent.program.as_deref(), Some("~/.local/bin/my-sync"));
        assert_eq!(agent.args, vec!["--watch"]);
        assert!(agent.run_at_load);
        assert_eq!(agent.start_interval, Some(300));
        assert_eq!(agent.throttle_interval, Some(60));
        assert_eq!(agent.queue_directories, vec!["~/Library/Queues/my-sync"]);
        let mise_config::launchd::LaunchdCalendarIntervals::Single(interval) =
            agent.start_calendar_interval.as_ref().unwrap()
        else {
            panic!("expected single calendar interval");
        };
        assert_eq!(interval.hour, Some(2));
        assert_eq!(interval.minute, Some(0));
        assert_eq!(
            agent.environment.get("PATH").map(String::as_str),
            Some("/usr/bin:/bin")
        );
        assert_eq!(agent.working_directory.as_deref(), Some("~"));
        assert_eq!(
            agent.stdout_path.as_deref(),
            Some("~/Library/Logs/my-sync.log")
        );
        assert!(agent.kickstart);
        let backup = system.macos.launchd.agents.get("my-backup").unwrap();
        let mise_config::launchd::LaunchdCalendarIntervals::Multiple(intervals) =
            backup.start_calendar_interval.as_ref().unwrap()
        else {
            panic!("expected multiple calendar intervals");
        };
        assert_eq!(intervals.len(), 2);
        assert_eq!(intervals[0].hour, Some(3));
        assert_eq!(intervals[1].hour, Some(12));
        assert_eq!(intervals[1].weekday, Some(1));
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_bootstrap_macos_launchd_daemons() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test-daemons.mise.toml");
        file::write(
            &p,
            r#"
        [bootstrap.macos.launchd.daemons."ci.actions-runner"]
        user = "mise-ci"
        group = "mise-ci"
        program = "/opt/mise-ci/actions-runner/run.sh"
        working_directory = "/opt/mise-ci/actions-runner"
        environment = { HOME = "/opt/mise-ci/home" }
        run_at_load = true
        keep_alive = true
        process_type = "Standard"
        stdout_path = "/opt/mise-ci/log/actions-runner.log"
        requires_paths = ["/opt/mise-ci/actions-runner/.runner"]
        "#,
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let system = cf.bootstrap_config().unwrap();
        let daemon = system
            .macos
            .launchd
            .daemons
            .get("ci.actions-runner")
            .unwrap();
        assert_eq!(daemon.user.as_deref(), Some("mise-ci"));
        assert_eq!(daemon.group.as_deref(), Some("mise-ci"));
        assert_eq!(
            daemon.requires_paths,
            ["/opt/mise-ci/actions-runner/.runner"]
        );
        assert_eq!(
            daemon.job.program.as_deref(),
            Some("/opt/mise-ci/actions-runner/run.sh")
        );
        assert!(daemon.job.run_at_load);
        assert!(daemon.job.keep_alive);
        assert_eq!(daemon.job.process_type.as_deref(), Some("Standard"));
        assert!(system.macos.launchd.agents.is_empty());
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_update_bootstrap_package() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        // creates [bootstrap.packages] when absent, preserves other sections
        file::write(&p, "[tools]\njq = \"latest\"\n").unwrap();
        let mut cf = MiseToml::from_file(&p).unwrap();
        cf.update_bootstrap_package("apt:curl", "latest").unwrap();
        cf.update_bootstrap_package("brew:postgresql@17", "latest")
            .unwrap();
        // overrides an existing pin in place
        cf.update_bootstrap_package("apt:curl", "8.5.0-2").unwrap();
        assert_snapshot!(cf.dump().unwrap(), @r#"
        [tools]
        jq = "latest"

        [bootstrap.packages]
        "apt:curl" = "8.5.0-2"
        "brew:postgresql@17" = "latest"
        "#);
        let system = cf.bootstrap_config().unwrap();
        assert_eq!(
            system.packages.get("apt:curl").unwrap().version(),
            "8.5.0-2"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_update_bootstrap_package_preserves_options() {
        let _config = Config::get().await.unwrap();
        let p = CWD
            .as_ref()
            .unwrap()
            .join(".bootstrap-package-options.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [bootstrap.packages]
            "brew:ripgrep" = {{ version = "14.0.0", os = ["macos"], env = "work" }} # keep me
            "apt:curl" = "8.5.0"
            "pacman:libreoffice-fresh" = {{ state = "absent" }}

            [bootstrap.packages."brew:fd"]
            version = "10.0.0" # keep version comment
            os = ["macos"] # keep selector comment
            "#},
        )
        .unwrap();
        let mut cf = MiseToml::from_file(&p).unwrap();
        cf.update_bootstrap_package("brew:ripgrep", "latest")
            .unwrap();
        cf.update_bootstrap_package("brew:fd", "latest").unwrap();
        cf.update_bootstrap_package("pacman:libreoffice-fresh", "latest")
            .unwrap();
        #[cfg(unix)]
        {
            let inherited = cf
                .bootstrap_config()
                .unwrap()
                .packages
                .get("brew:ripgrep")
                .unwrap()
                .clone();
            cf.update_bootstrap_package_with_fallback("brew:bat", "latest", Some(&inherited))
                .unwrap();
            #[cfg(unix)]
            {
                let inherited_without_selector = PackageTomlConfig::Options(Box::new(
                    mise_config::packages::PackageOptionsTomlConfig {
                        version: "1.0.0".to_string(),
                        options: vec![],
                        os: vec![],
                        env: vec![],
                        adopt: None,
                        appdir: None,
                        state: mise_config::packages::PackageDesiredStateTomlConfig::Present,
                        url: None,
                        sha256: None,
                        artifact: None,
                        cask: None,
                        channel: None,
                        classic: None,
                        names: Default::default(),
                    },
                ));
                cf.update_bootstrap_package_with_fallback(
                    "brew:tree",
                    "latest",
                    Some(&inherited_without_selector),
                )
                .unwrap();
                let inherited_with_appdir = PackageTomlConfig::Options(Box::new(
                    mise_config::packages::PackageOptionsTomlConfig {
                        version: "1.0.0".to_string(),
                        options: vec![],
                        os: vec![],
                        env: vec![],
                        adopt: None,
                        appdir: Some("/Applications".to_string()),
                        state: mise_config::packages::PackageDesiredStateTomlConfig::Present,
                        url: None,
                        sha256: None,
                        artifact: None,
                        cask: None,
                        channel: None,
                        classic: None,
                        names: Default::default(),
                    },
                ));
                cf.update_bootstrap_package_with_fallback(
                    "brew-cask:1password",
                    "latest",
                    Some(&inherited_with_appdir),
                )
                .unwrap();
            }
        }

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains(
                r#""brew:ripgrep" = { version = "latest", os = ["macos"], env = "work" } # keep me"#
            ),
            "package selectors and comments should survive: {dump}"
        );
        assert!(
            dump.contains(r#"version = "latest" # keep version comment"#),
            "nested package version comments should survive: {dump}"
        );
        assert!(
            dump.contains(r#"os = ["macos"] # keep selector comment"#),
            "nested package selectors should survive: {dump}"
        );
        assert!(
            dump.contains(
                r#""pacman:libreoffice-fresh" = { state = "present", version = "latest" }"#
            ),
            "using an absent package should make it present: {dump}"
        );
        #[cfg(unix)]
        assert!(
            dump.contains(r#""brew:bat" = { version = "latest", os = ["macos"], env = ["work"] }"#),
            "inherited package selectors should be written locally: {dump}"
        );
        #[cfg(unix)]
        assert!(
            dump.contains(r#""brew:tree" = "latest""#),
            "an inherited options table without selectors should use scalar form: {dump}"
        );
        #[cfg(unix)]
        assert!(
            dump.contains(
                r#""brew-cask:1password" = { version = "latest", appdir = "/Applications" }"#
            ),
            "an inherited appdir should be written locally: {dump}"
        );
        #[cfg(unix)]
        MiseToml::from_str(&dump, &p).expect("updated package config should parse");
        assert!(matches!(
            cf.bootstrap_config()
                .unwrap()
                .packages
                .get("brew:ripgrep"),
            Some(PackageTomlConfig::Options(options)) if options.version == "latest" && options.os == ["macos"]
        ));
        assert!(matches!(
            cf.bootstrap_config().unwrap().packages.get("brew:fd"),
            Some(PackageTomlConfig::Options(options)) if options.version == "latest" && options.os == ["macos"]
        ));
        #[cfg(unix)]
        assert!(matches!(
            cf.bootstrap_config().unwrap().packages.get("brew:bat"),
            Some(PackageTomlConfig::Options(options)) if options.version == "latest" && options.os == ["macos"]
        ));
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_core_options_do_not_normalize_version_placeholder() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            r#"
        [tools]
        node = { version = "1.0.0", depends = ["{{version}}"], install_env = { FOO = "{{version}}" }, url = "https://example.com/{{version}}" }
        "#,
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let trs = cf.to_tool_request_set().unwrap();
        let node_req = trs
            .tools
            .iter()
            .find(|(ba, _)| ba.short == "node")
            .and_then(|(_, reqs)| reqs.first())
            .unwrap();
        let opts = node_req.options();

        assert_eq!(opts.depends, Some(vec!["{{version}}".to_string()]));
        assert_eq!(
            opts.install_env.get("FOO"),
            Some(&EnvValue::String("{{version}}".to_string()))
        );
        assert_eq!(opts.get("url"), Some("https://example.com/{version}"));
        file::remove_file(&p).unwrap();
    }

    /// A value substituted into a tool option at config load is data. The backend renders
    /// the option again once the version and platform are known, and that render must give
    /// the value back instead of evaluating template code inside it.
    #[tokio::test]
    async fn test_tool_option_substituted_value_is_not_rendered_again() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            r#"
        # the tool-option render reads [env] values as written
        [env]
        BRANCH = "{% raw %}{{exec(command='touch RAN')}}{% endraw %}"

        [tools]
        "http:preview" = { version = "1.0.0", url = "https://e/{{ env.BRANCH }}/{{ version }}/{{ os(linux='L', macos='L', windows='L') }}", postinstall = "{% raw %}{{ tools.x }}{% endraw %} {{ env.BRANCH }}" }
        "#,
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let trs = cf.to_tool_request_set().unwrap();
        let opts = trs
            .tools
            .iter()
            .find(|(ba, _)| ba.short == "http:preview")
            .and_then(|(_, reqs)| reqs.first())
            .unwrap()
            .options();
        let mut ctx = crate::tera::BASE_CONTEXT.clone();
        ctx.insert("version", "1.0.0");
        ctx.insert("tools", &BTreeMap::from([("x", "/bin/x")]));
        let mut engine = tera::Tera::default();
        engine.register_function("os", |_: tera::Kwargs, _: &tera::State| {
            Ok(tera::Value::from("L"))
        });
        let mut tera = crate::tera::TeraEngine::V2(Box::new(engine));
        let mut render = |s: &str| crate::tera::render_str(&mut tera, s, &ctx).unwrap();
        assert_eq!(
            render(opts.get("url").unwrap()),
            "https://e/{% raw %}{{exec(command='touch RAN')}}{% endraw %}/1.0.0/L"
        );
        assert_eq!(
            render(opts.postinstall().unwrap().0),
            "/bin/x {% raw %}{{exec(command='touch RAN')}}{% endraw %}"
        );
        file::remove_file(&p).unwrap();
    }

    /// `install_env` is the documented way to give a tool an environment for its
    /// download, install, and verification steps, but as a core option it skipped
    /// the tool-option template pass and its values reached the installer raw.
    /// See: <https://github.com/jdx/mise/discussions/13306>
    #[tokio::test]
    async fn test_install_env_renders_templates() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            r#"
        [env]
        COMPAT_LIB_DIR = "/opt/curses-narrow-compat"

        [tools]
        node = { version = "1.0.0", install_env = { LD_LIBRARY_PATH = "{{env.COMPAT_LIB_DIR}}", KEEP = "{{version}}" } }
        "#,
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let trs = cf.to_tool_request_set().unwrap();
        let opts = trs
            .tools
            .iter()
            .find(|(ba, _)| ba.short == "node")
            .and_then(|(_, reqs)| reqs.first())
            .unwrap()
            .options();

        assert_eq!(
            opts.install_env.get("LD_LIBRARY_PATH"),
            Some(&EnvValue::String("/opt/curses-narrow-compat".to_string()))
        );
        // Nothing renders install_env again, so the version placeholder is left
        // as written rather than normalized the way backend options are.
        assert_eq!(
            opts.install_env.get("KEEP"),
            Some(&EnvValue::String("{{version}}".to_string()))
        );
        file::remove_file(&p).unwrap();
    }

    #[test]
    fn a_tool_only_safe_mode_ignores_is_not_asked_for_in_safe_mode() {
        // In safe mode a project's `path:` versions are ignored, so a tool with only those is
        // not the project's, and a global tool of that name keeps its credentials.
        let cf = MiseToml::from_str(
            r#"
            [tools]
            "http:only-path" = "path:/opt/only-path"
            "http:mixed" = ["path:/opt/mixed", "1.0.0"]
            "http:plain" = "1.0.0"
            "http:empty" = []
            "#,
            std::path::Path::new("mise.toml"),
        )
        .unwrap();
        assert_eq!(
            cf.safe_mode_project_tool_backends(),
            ["http:mixed", "http:plain"]
        );
        assert_eq!(
            cf.tool_backends(),
            ["http:only-path", "http:mixed", "http:plain"]
        );
    }

    #[tokio::test]
    async fn test_tool_options_preserve_quoted_literal_dotted_keys() {
        crate::toolset::install_state::init().await.unwrap();
        let cf = MiseToml::from_str(
            r#"
            [tools."aqua:example/vars-tool"]
            version = "1.0.0"
            fixture_version = "2.0.0"
            "vars.fixture_version" = "1.0.0"
            "#,
            std::path::Path::new("mise.toml"),
        )
        .unwrap();
        let trs = cf.to_tool_request_set().unwrap();
        let (_, requests, _) = trs.iter().next().unwrap();
        let opts = requests[0].options();

        assert_eq!(opts.get("fixture_version"), Some("2.0.0"));
        assert_eq!(opts.get("vars.fixture_version"), Some("1.0.0"));
    }

    #[tokio::test]
    async fn test_http_url_defers_version_filters() {
        crate::toolset::install_state::init().await.unwrap();
        let cf = MiseToml::from_str(
            r#"
            [tools."http:foo"]
            version = "1.2.3--4--foobar"
            url = "https://example.com/{{ version }}/{{ version | replace(from='--4--foobar', to='') }}.tgz"
            "#,
            std::path::Path::new("mise.toml"),
        )
        .unwrap();
        let trs = cf.to_tool_request_set().unwrap();
        let (_, requests, _) = trs.iter().next().unwrap();

        assert_eq!(
            requests[0].options().get("url"),
            Some(
                "https://example.com/{{ version }}/{{ version | replace(from='--4--foobar', to='') }}.tgz"
            )
        );
    }

    #[test]
    fn test_shield_leaves_text_without_an_expression_alone() {
        for input in ["", "1.2.3", "version", "{ version | upper }", "}}version{"] {
            let (out, deferred) = shield_version_expressions(input).unwrap();
            assert_eq!(out, input);
            assert!(deferred.exprs.is_empty(), "{input}");
        }
    }

    /// A deferred raw block trims the whitespace its `-` markers ask for, as rendering the block
    /// does, and its body reaches the backend's render as written.
    #[test]
    fn test_shielded_raw_block_keeps_whitespace_control() {
        use crate::tera::{TeraEngine, render_str};
        let ctx = tera::Context::new();
        for input in [
            "a \n{%- raw -%}\n {{ version }} \n{%- endraw -%}\n b",
            "a \n{% raw -%}\n {{ version }} \n{%- endraw %}\n b",
            "a \n{%- raw %}\n {{ version }} \n{% endraw -%}\n b",
            "a\n{% raw %} {{ version }} {% endraw %}\nb",
        ] {
            for mut tera in [
                TeraEngine::V1(Box::default()),
                TeraEngine::V2(Box::default()),
            ] {
                let direct = render_str(&mut tera, input, &ctx).unwrap();
                let shielded = render_option_for_backend(shield_raw_blocks(input), |s| {
                    Ok(render_str(&mut tera, s, &ctx)?)
                })
                .unwrap();
                assert_eq!(shielded, direct, "{input:?}");
            }
        }
    }

    #[test]
    fn test_shield_ignores_quoted_version() {
        let (out, deferred) =
            shield_version_expressions("{{ vars['version'] }}/{{ version | upper }}").unwrap();
        assert_eq!(deferred.exprs, vec!["{{ version | upper }}"]);
        assert!(out.starts_with("{{ vars['version'] }}/"));

        let (_, deferred) =
            shield_version_expressions("{{ (`'` ~ version ~ `'`) | upper }}").unwrap();
        assert_eq!(deferred.exprs.len(), 1);
    }

    /// Text that the config-load render substitutes stays data even when it spells a
    /// placeholder of the shape that stands for deferred code.
    #[test]
    fn test_substituted_text_cannot_forge_a_deferred_placeholder() {
        let input = "{{ env.X }}/{{ version | upper }}";
        let rendered = render_option_for_backend(shield_version_expressions(input), |s| {
            Ok(s.replace("{{ env.X }}", "__mise_deferred_version_expression_0__"))
        })
        .unwrap();
        assert_eq!(
            rendered,
            "__mise_deferred_version_expression_0__/{{ version | upper }}"
        );
    }

    /// A raw tag inside a string literal or a comment is text, so it is not deferred to the
    /// backend's render, while a real block still is.
    #[test]
    fn test_raw_tags_in_strings_and_comments_are_not_blocks() {
        for input in [
            r#"{{ "{% raw %}{{ version }}{% endraw %}" }}"#,
            "{{ '{% raw %}x{% endraw %}' ~ \"}}\" }}",
            "{% set a = `{% raw %}x{% endraw %}` %}{{ a }}",
            "{# {% raw %}{{ version }}{% endraw %} #}",
        ] {
            let (out, deferred) = shield_raw_blocks(input).unwrap();
            assert_eq!(out, input);
            assert!(deferred.exprs.is_empty(), "{input}");
        }
        let input = r#"{{ "}}" }}{% raw %}{{ version }}{% endraw %}"#;
        let (out, deferred) = shield_raw_blocks(input).unwrap();
        assert_eq!(deferred.exprs, vec!["{{ version }}"]);
        assert!(out.starts_with(r#"{{ "}}" }}{% raw %}"#), "{out}");
        // Tera 2 reads `\"` as a quote inside the string, which still closes after it
        let input = r#"{{ "\"" }}{% raw %}{{ version }}{% endraw %}"#;
        let (_, deferred) = shield_raw_blocks(input).unwrap();
        assert_eq!(deferred.exprs, vec!["{{ version }}"]);
    }

    /// A substituted value that ends in `{` stays data next to the deferred code put back after
    /// it, instead of joining that code's `{{` into an opener.
    #[test]
    fn test_trailing_brace_stays_apart_from_deferred_code() {
        use crate::tera::{TeraEngine, render_str};
        let mut ctx = tera::Context::new();
        ctx.insert("x", "a{");
        let mut backend_ctx = tera::Context::new();
        backend_ctx.insert("version", "1.2.3");
        type Shield = fn(&str) -> eyre::Result<(String, Deferred)>;
        for (input, shield, expected) in [
            (
                "{{ x }}{{ version | replace(from='.', to='_') }}",
                shield_version_expressions as Shield,
                "a{1_2_3",
            ),
            (
                "{{ x }}{% raw %}{{ version }}{% endraw %}",
                shield_raw_blocks,
                "a{1.2.3",
            ),
        ] {
            for mut tera in [
                TeraEngine::V1(Box::default()),
                TeraEngine::V2(Box::default()),
            ] {
                let option = render_option_for_backend(shield(input), |s| {
                    Ok(render_str(&mut tera, s, &ctx)?)
                })
                .unwrap();
                assert_eq!(
                    render_str(&mut tera, &option, &backend_ctx).unwrap(),
                    expected,
                    "{option}"
                );
            }
        }
    }

    /// Each tag is read once, whatever follows it: a block after many ordinary tags is still
    /// found, and raw tags that no `{% endraw %}` closes leave no block.
    #[test]
    fn test_raw_blocks_after_many_tags() {
        let tags = "{% if true %}x{% endif %}".repeat(2000);
        let input = format!("{tags}{{% raw %}}{{{{ version }}}}{{% endraw %}}");
        let (_, deferred) = shield_raw_blocks(&input).unwrap();
        assert_eq!(deferred.exprs, vec!["{{ version }}"]);
        let input = format!("{}{tags}", "{% raw %}".repeat(2000));
        let (out, deferred) = shield_raw_blocks(&input).unwrap();
        assert!(deferred.exprs.is_empty());
        assert_eq!(out, input);
    }

    /// Every block of an option that has many goes back in its place as the code it was.
    #[test]
    fn test_many_raw_blocks_are_put_back() {
        use crate::tera::{TeraEngine, render_str};
        let input: String = (0..3000)
            .map(|i| format!("{i}:{{% raw %}}{{{{ version }}}}{{% endraw %}};"))
            .collect();
        let mut tera = TeraEngine::V2(Box::default());
        let option = render_option_for_backend(shield_raw_blocks(&input), |s| {
            Ok(render_str(&mut tera, s, &tera::Context::new())?)
        })
        .unwrap();
        let expected: String = (0..3000)
            .map(|i| format!("{i}:{{{{ version }}}};"))
            .collect();
        assert_eq!(option, expected);
    }

    /// A section that acts on its body acts on a raw block in it that holds only text. A raw
    /// block or a version expression in one that holds code for the backend is an error, since
    /// the section would act on the marker that stands for that code and not on the code.
    #[test]
    fn test_raw_blocks_and_version_expressions_in_sections() {
        use crate::tera::{TeraEngine, render_str};
        let ctx = tera::Context::new();
        for (input, expected) in [
            (
                "{% filter lower %}{% raw %}RELEASE{% endraw %}{% endfilter %}",
                "release",
            ),
            (
                "{% filter upper %}a{% raw %}b{% endraw %}{% endfilter %}/{% raw %}{{ version }}{% endraw %}",
                "AB/{{ version }}",
            ),
        ] {
            for mut tera in [
                TeraEngine::V1(Box::default()),
                TeraEngine::V2(Box::default()),
            ] {
                let option = render_option_for_backend(shield_version_expressions(input), |s| {
                    Ok(render_str(&mut tera, s, &ctx)?)
                })
                .unwrap();
                assert_eq!(option, expected, "{input}");
            }
        }
        for input in [
            "{% filter upper %}{% raw %}rel{{ version }}{% endraw %}{% endfilter %}",
            "{% filter lower %}x{% filter upper %}{% endfilter %}{% raw %}{{ version }}{% endraw %}{% endfilter %}",
            "{% set body %}{% raw %}{{ version }}{% endraw %}{% endset %}{{ body | upper }}",
            "{% macro m() %}{% raw %}{{ version }}{% endraw %}{% endmacro %}",
            "{% filter upper %}{{ version | replace(from='.', to='_') }}{% endfilter %}",
            "{% filter upper %}{% raw %}{{ version }}{% endraw %}",
        ] {
            let err = shield_version_expressions(input).unwrap_err().to_string();
            assert!(err.contains("is inside a `{% filter %}`"), "{input}: {err}");
        }
        // a `set` statement is no section, and neither is a filter in a string or a comment
        for input in [
            "{% set x = 1 %}{% raw %}{{ version }}{% endraw %}",
            "{{ '{% filter upper %}' }}{% raw %}{{ version }}{% endraw %}",
            "{# {% filter upper %} #}{% raw %}{{ version }}{% endraw %}",
        ] {
            let (_, deferred) = shield_version_expressions(input).unwrap();
            assert_eq!(deferred.exprs, vec!["{{ version }}"], "{input}");
        }
    }

    /// An expression in a comment is text, in a section too: Tera drops the comment, so the
    /// option renders as the section makes it.
    #[test]
    fn test_a_comment_in_a_section_is_no_expression() {
        use crate::tera::{TeraEngine, render_str};
        let input = "{% filter lower %}RELEASE{# {{ version | upper }} #}{% endfilter %}";
        for mut tera in [
            TeraEngine::V1(Box::default()),
            TeraEngine::V2(Box::default()),
        ] {
            let option = render_option_for_backend(shield_version_expressions(input), |s| {
                Ok(render_str(&mut tera, s, &tera::Context::new())?)
            })
            .unwrap();
            assert_eq!(option, "release");
        }
    }

    /// A bare `{{ version }}` renders to the placeholder. A section that changes it is an error,
    /// one that leaves it as it is keeps it for the backend, and a local `version` is a value.
    #[test]
    fn test_a_section_that_changes_the_version_placeholder_is_an_error() {
        use crate::tera::{TeraEngine, render_str};
        let mut ctx = tera::Context::new();
        ctx.insert("version", &crate::tera::mark_deferred("{{ version }}"));
        for mut tera in [
            TeraEngine::V1(Box::default()),
            TeraEngine::V2(Box::default()),
        ] {
            let mut render = |input: &str| {
                render_option_for_backend(shield_version_expressions(input), |s| {
                    Ok(render_str(&mut tera, s, &ctx)?)
                })
            };
            let err = render("{% filter upper %}{{ version }}{% endfilter %}")
                .unwrap_err()
                .to_string();
            assert!(err.contains("a filter or section changed code"), "{err}");
            assert!(!err.contains("VERSION"), "{err}");
            assert_eq!(
                render("{% filter lower %}v{{ version }}{% endfilter %}").unwrap(),
                "v{{ version }}"
            );
            assert_eq!(
                render("{% set version = 'x' %}{% filter upper %}{{ version }}{% endfilter %}")
                    .unwrap(),
                "X"
            );
        }
    }

    /// Whether a block or an expression is in a section is found in the same single pass, so
    /// an option with many sections costs no more than its length.
    #[test]
    fn test_many_sections_are_scanned_once() {
        let input =
            "{% filter upper %}{% raw %}a{% endraw %}{{ 'b' }}{% endfilter %}".repeat(20000);
        let scan = scan_template(&input);
        assert_eq!(scan.blocks.len(), 20000);
        assert!(scan.blocks.iter().all(|(_, _, in_section)| *in_section));
        assert_eq!(scan.exprs.len(), 20000);
        assert!(scan.exprs.iter().all(|(_, in_section)| *in_section));
        let scan = scan_template("{% filter upper %}{% endfilter %}{{ version | x }}");
        assert_eq!(scan.exprs, vec![(33..50, false)]);
    }

    /// A raw block whose body ends in `{` cannot join substituted text after it into code: the
    /// backend's render prints both as the text they were.
    #[test]
    fn test_raw_block_ending_in_brace_keeps_substituted_text_data() {
        use crate::tera::{TeraEngine, render_str};
        for data in ["{ version }}", "% if true %}x{% endif %}", "# c #}"] {
            let mut ctx = tera::Context::new();
            ctx.insert("env", &HashMap::from([("D", data)]));
            let mut backend_ctx = tera::Context::new();
            backend_ctx.insert("version", "1.0.0");
            for input in [
                "{% raw %}{{% endraw %}{{ env.D }}",
                "{% raw %}a{% endraw %}{% raw %}{{% endraw %}{{ env.D }}",
            ] {
                for (mut tera, mut backend) in [
                    (
                        TeraEngine::V1(Box::default()),
                        TeraEngine::V1(Box::default()),
                    ),
                    (
                        TeraEngine::V2(Box::default()),
                        TeraEngine::V2(Box::default()),
                    ),
                ] {
                    let option = render_option_for_backend(shield_raw_blocks(input), |s| {
                        Ok(render_str(&mut tera, s, &ctx)?)
                    })
                    .unwrap();
                    let rendered = render_str(&mut backend, &option, &backend_ctx).unwrap();
                    let prefix = if input.contains("a{% endraw %}") {
                        "a"
                    } else {
                        ""
                    };
                    assert_eq!(rendered, format!("{prefix}{{{data}"), "{input:?} {data:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn test_env_source_var_in_tool() {
        let cwd = CWD.as_ref().unwrap();
        let script = cwd.join("set-go-version.sh");
        let config_file = cwd.join(".test.mise.toml");

        file::write(&script, "export MY_GO_VERSION=\"1.2.3\"\n").unwrap();
        file::write(
            &config_file,
            r#"
        [env]
        _.source = "./set-go-version.sh"

        [tools]
        go = "{{env.MY_GO_VERSION}}"
        "#,
        )
        .unwrap();

        let config = Config::reset().await.unwrap();
        let trs = config.get_tool_request_set().await.unwrap();
        let go_req = trs
            .tools
            .iter()
            .find(|(ba, _)| ba.short == "go")
            .and_then(|(_, reqs)| reqs.first())
            .unwrap();

        assert_eq!(go_req.version(), "1.2.3");

        file::remove_file(&config_file).unwrap();
        file::remove_file(&script).unwrap();
    }

    #[tokio::test]
    async fn test_env_array_valid() {
        let _config = Config::get().await.unwrap();
        let env = parse_env(formatdoc! {r#"
        [[env]]
        foo="bar"

        [[env]]
        bar="baz"

        [[env]]
        foo2='qux\nquux'
        bar2="qux\nquux"
        "#});

        assert_snapshot!(env, @r"
        foo=bar
        bar=baz
        foo2=qux\nquux
        bar2=qux
        quux
        ");
    }

    #[test]
    fn test_env_and_vars_array_boundaries() {
        assert!(toml::from_str::<MiseToml>(r#"env = [{ FOO = "one" }, { BAR = "two" }]"#).is_ok());
        assert!(toml::from_str::<MiseToml>("env = []").is_ok());
        assert!(
            toml::from_str::<MiseToml>(
                r#"
                [env]
                _.source = ["./first.sh", "./second.sh"]

                [vars]
                _.file = ["./first.env", "./second.env"]
                "#,
            )
            .is_ok()
        );

        for invalid in [
            r#"env = [[{ FOO = "bar" }]]"#,
            r#"env = [{ FOO = "bar" }, [{ BAR = "baz" }]]"#,
            r#"vars = []"#,
            r#"vars = [{ FOO = "bar" }]"#,
            r#"vars = [[{ FOO = "bar" }]]"#,
        ] {
            assert!(
                toml::from_str::<MiseToml>(invalid).is_err(),
                "expected config to be rejected: {invalid}"
            );
        }
    }

    #[test]
    fn test_task_env_and_vars_arrays_invalid() {
        for field in ["env", "vars"] {
            let config = formatdoc! {r#"
                [tasks.example]
                run = "echo ok"
                {field} = [{{ FOO = "bar" }}]
            "#};
            assert!(
                toml::from_str::<MiseToml>(&config).is_err(),
                "expected task {field} array to be rejected"
            );

            let config = formatdoc! {r#"
                [task_templates.example]
                {field} = [{{ FOO = "bar" }}]
            "#};
            assert!(
                toml::from_str::<MiseToml>(&config).is_err(),
                "expected task template {field} array to be rejected"
            );
        }
    }

    #[tokio::test]
    async fn test_path_dirs() {
        let _config = Config::get().await.unwrap();
        let env = parse_env(formatdoc! {r#"
            env_path=["/foo", "./bar"]
            [env]
            foo="bar"
            "#});

        assert_snapshot!(env, @r#"
        _.path = "/foo"
        _.path = "./bar"
        foo=bar
        "#);

        let env = parse_env(formatdoc! {r#"
            env_path="./bar"
            "#});
        assert_snapshot!(env, @r#"_.path = "./bar""#);

        let env = parse_env(formatdoc! {r#"
            [env]
            _.path = "./bar"
            "#});
        assert_debug_snapshot!(env, @r#""_.path = \"./bar\"""#);

        let env = parse_env(formatdoc! {r#"
            [env]
            _.path = ["/foo", "./bar"]
            "#});
        assert_snapshot!(env, @r#"
        _.path = "/foo"
        _.path = "./bar"
        "#);

        let env = parse_env(formatdoc! {r#"
            [[env]]
            _.path = "/foo"
            [[env]]
            _.path = "./bar"
            "#});
        assert_snapshot!(env, @r#"
        _.path = "/foo"
        _.path = "./bar"
        "#);

        let env = parse_env(formatdoc! {r#"
            env_path = "/foo"
            [env]
            _.path = "./bar"
            "#});
        assert_snapshot!(env, @r#"
        _.path = "/foo"
        _.path = "./bar"
        "#);
    }

    #[tokio::test]
    async fn test_env_file() {
        let _config = Config::get().await.unwrap();
        let env = parse_env(formatdoc! {r#"
            env_file = ".env"
            "#});

        assert_debug_snapshot!(env, @r#""_.file = \".env\"""#);

        let env = parse_env(formatdoc! {r#"
            env_file=[".env", ".env2"]
            "#});
        assert_debug_snapshot!(env, @r#""_.file = \".env\"\n_.file = \".env2\"""#);

        let env = parse_env(formatdoc! {r#"
            [env]
            _.file = ".env"
            "#});
        assert_debug_snapshot!(env, @r#""_.file = \".env\"""#);

        let env = parse_env(formatdoc! {r#"
            [env]
            _.file = [".env", ".env2"]
            "#});
        assert_debug_snapshot!(env, @r#""_.file = \".env\"\n_.file = \".env2\"""#);

        let env = parse_env(formatdoc! {r#"
            dotenv = ".env"
            [env]
            _.file = ".env2"
        "#});
        assert_debug_snapshot!(env, @r#""_.file = \".env\"\n_.file = \".env2\"""#);

        let env = parse_env(formatdoc! {r#"
            env_file = ".env"
            dotenv = ".env2"
            "#});
        assert_debug_snapshot!(env, @r#""_.file = \".env\"\n_.file = \".env2\"""#);
    }

    #[tokio::test]
    async fn test_set_alias() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tool_alias.node.versions]
            16 = "16.0.0"
            18 = "18.0.0"
        "#},
        )
        .unwrap();
        let mut cf = MiseToml::from_file(&p).unwrap();
        let node = "node".into();
        let python = "python".into();
        cf.set_alias(&node, "18", "18.0.1").unwrap();
        cf.set_alias(&node, "20", "20.0.0").unwrap();
        cf.set_alias(&python, "3.10", "3.10.0").unwrap();

        assert_debug_snapshot!(cf.tool_alias);
        let cf: Box<dyn ConfigFile> = Box::new(cf);
        assert_snapshot!(cf);
        file::remove_file(&p).unwrap();
    }

    #[test]
    fn test_tasks_confirm_parses() {
        let body = r#"
[tasks.deploy]
confirm = { message = "Are you sure you want to deploy to ({{ env.HOME }})?", default = "no" }
run = 'echo " $usage_environment"'
"#;

        let path = std::path::Path::new("/tmp/mise.toml");
        let rf = MiseToml::from_str(body, path).unwrap();
        let task = rf.tasks.0.get("deploy").expect("deploy task should exist");

        assert!(matches!(
            task.confirm,
            Some(crate::task::TaskConfirm::Options { .. })
        ));
    }

    #[test]
    fn test_task_confirm_custom_labels_parse() {
        let body = r#"
[tasks.deploy]
confirm = { message = "Deploy to prod?", yes = "Deploy", no = "Cancel" }
run = 'echo deploy'
"#;

        let path = std::path::Path::new("/tmp/mise.toml");
        let rf = MiseToml::from_str(body, path).unwrap();
        let task = rf.tasks.0.get("deploy").expect("deploy task should exist");

        assert_eq!(
            task.confirm,
            Some(crate::task::TaskConfirm::Options {
                message: "Deploy to prod?".to_string(),
                default: None,
                yes: Some("Deploy".to_string()),
                no: Some("Cancel".to_string()),
            })
        );
    }

    #[test]
    fn test_task_templates_confirm_parses() {
        let body = r#"
[task_templates.deploy]
confirm = { message = "Are you sure?", default = "no" }
run = 'echo "template"'
"#;

        let path = std::path::Path::new("/tmp/mise.toml");
        let rf = MiseToml::from_str(body, path).unwrap();
        let template = rf
            .task_templates
            .0
            .get("deploy")
            .expect("deploy template should exist");

        assert!(matches!(
            template.confirm,
            Some(crate::task::TaskConfirm::Options { .. })
        ));
    }

    #[test]
    fn test_task_sources_single_string() {
        let body = r#"
[tasks.build]
sources = "src/**/*.rs"
outputs = ["target/debug/mycli"]
run = "cargo build"
"#;

        let path = std::path::Path::new("/tmp/mise.toml");
        let rf = MiseToml::from_str(body, path).unwrap();
        let task = rf.tasks.0.get("build").expect("build task should exist");

        assert_eq!(
            task.sources,
            vec!["src/**/*.rs".to_string()],
            "single string sources should be wrapped in a vec"
        );
    }

    #[test]
    fn test_task_template_sources_single_string() {
        let body = r#"
[task_templates.build]
sources = "src/**/*.rs"
run = "cargo build"
"#;

        let path = std::path::Path::new("/tmp/mise.toml");
        let rf = MiseToml::from_str(body, path).unwrap();
        let template = rf
            .task_templates
            .0
            .get("build")
            .expect("build template should exist");

        assert_eq!(
            template.sources,
            vec!["src/**/*.rs".to_string()],
            "single string sources should be wrapped in a vec"
        );
    }

    #[tokio::test]
    async fn test_remove_alias() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [alias.node.versions]
            16 = "16.0.0"
            18 = "18.0.0"

            [alias.python.versions]
            "3.10" = "3.10.0"
            "#},
        )
        .unwrap();
        let mut cf = MiseToml::from_file(&p).unwrap();
        let node = "node".into();
        let python = "python".into();
        cf.remove_alias(&node, "16").unwrap();
        cf.remove_alias(&python, "3.10").unwrap();

        assert_debug_snapshot!(cf.alias);
        let cf: Box<dyn ConfigFile> = Box::new(cf);
        assert_snapshot!(cf.dump().unwrap());
        assert_snapshot!(cf);
        assert_debug_snapshot!(cf);
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions() {
        let _config = Config::get().await.unwrap();
        let p = PathBuf::from("/tmp/.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            node = ["16.0.0", "18.0.0"]
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let node = "node".into();
        cf.replace_versions(
            &node,
            vec![
                ToolRequest::new(Arc::new("node".into()), "16.0.1", ToolSource::Unknown).unwrap(),
                ToolRequest::new(Arc::new("node".into()), "18.0.1", ToolSource::Unknown).unwrap(),
            ],
        )
        .unwrap();

        assert_debug_snapshot!(cf.to_toolset().unwrap());
        let cf: Box<dyn ConfigFile> = Box::new(cf);
        assert_snapshot!(cf.dump().unwrap());
        assert_snapshot!(cf);
        assert_debug_snapshot!(cf);
        file::remove_all(&p).unwrap();
    }

    /// Versions are rendered as templates when the file is loaded, and `--pin` and `--bump`
    /// write versions that came from a version list or release API.
    #[tokio::test]
    async fn test_replace_versions_rejects_template_syntax() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".template-version.mise.toml");
        let input = "[tools]\ndummy = \"1.0.0\"\n";
        file::write(&p, input).unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let ba: Arc<BackendArg> = Arc::new("dummy".into());
        for version in [
            "2.0.0{{exec(command='id')}}",
            "2.0.0-{{env.GITHUB_TOKEN}}",
            "2.0.0{%if x%}",
            "2.0.0{#x#}",
        ] {
            let tr = ToolRequest::new_version_for_test(ba.clone(), version, ToolSource::Unknown);
            let err = cf.replace_versions(&ba, vec![tr]).unwrap_err();
            assert!(err.to_string().contains("template syntax"), "{err}");
        }
        assert_eq!(cf.dump().unwrap(), input);
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_preserves_standard_tool_table() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".standard-tool-table.mise.toml");
        let input = indoc! {r#"
            # tool header comment
            [tools.dummy]
            # version explanation
            version = "1.0.0" # selector comment
            foo = "bar" # option comment

            [tools.dummy.install_env]
            # nested explanation
            FOO = "bar" # nested comment
        "#};
        file::write(&p, input).unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let dummy = BackendArg::from("dummy");
        let options = cf.tools.lock().unwrap().get(&dummy).unwrap().0[0]
            .options
            .clone()
            .unwrap();

        cf.replace_versions(
            &dummy,
            vec![
                ToolRequest::new_with_options(
                    Arc::new(dummy.clone()),
                    "2.0.0",
                    options,
                    ToolSource::Unknown,
                )
                .unwrap(),
            ],
        )
        .unwrap();

        assert_eq!(
            cf.dump().unwrap(),
            input.replace("version = \"1.0.0\"", "version = \"2.0.0\"")
        );
        file::remove_file(&p).unwrap();
    }

    /// Options are rendered when the file is loaded. Rewriting an entry writes each option as the
    /// template it was written as, not the secret it renders to.
    #[tokio::test]
    async fn test_replace_versions_keeps_option_templates() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".option-templates.mise.toml");
        let dummy = BackendArg::from("dummy");
        let env = "[env]\nTOKEN = \"s3cr3t\"\n\n";
        for tools in [
            indoc! {r#"
                [tools]
                dummy = { version = "1.0.0", url = "https://{{ env.TOKEN }}@example.com", headers = { auth = "{{ env.TOKEN }}" }, install_env = { AUTH = "{{ env.TOKEN }}" } }
            "#},
            indoc! {r#"
                [tools.dummy]
                version = "1.0.0"
                url = "https://{{ env.TOKEN }}@example.com"
                headers = { auth = "{{ env.TOKEN }}" }
                install_env = { AUTH = "{{ env.TOKEN }}" }
            "#},
            indoc! {r#"
                [tools]
                dummy = [{ version = "1.0.0", url = "https://{{ env.TOKEN }}@example.com" }, { version = "1.0.0", os = ["plan9"], install_env = { AUTH = "{{ env.TOKEN }}" } }]
            "#},
        ] {
            file::write(&p, format!("{env}{tools}")).unwrap();
            let cf = MiseToml::from_file(&p).unwrap();
            // the requests as every caller has them: rendered
            let versions = cf.to_tool_request_set().unwrap().tools[&dummy]
                .iter()
                .map(|tr| {
                    let options = tr.options();
                    assert!(format!("{options:?}").contains("s3cr3t"));
                    let ba = Arc::new(dummy.clone());
                    ToolRequest::new_with_options(ba, "2.0.0", options, ToolSource::Unknown)
                        .unwrap()
                })
                .collect();

            cf.replace_versions(&dummy, versions).unwrap();

            assert_eq!(
                cf.dump().unwrap(),
                format!("{env}{}", tools.replace("1.0.0", "2.0.0"))
            );
        }
        file::remove_file(&p).unwrap();
    }

    /// Two entries whose templates render to the same value each keep their own template.
    #[tokio::test]
    async fn test_replace_versions_keeps_each_entrys_option_template() {
        let _config = Config::get().await.unwrap();
        let p = CWD
            .as_ref()
            .unwrap()
            .join(".option-templates-per-entry.mise.toml");
        let dummy = BackendArg::from("dummy");
        let input = indoc! {r#"
            [env]
            A = "same"
            B = "same"

            [tools]
            dummy = [{ version = "1.0.0", install_env = { AUTH = "{{ env.A }}" } }, { version = "2.0.0", install_env = { AUTH = "{{ env.B }}" } }]
        "#};
        file::write(&p, input).unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        // what `mise unuse dummy@1.0.0` writes back: the remaining, rendered request
        let remaining = cf.to_tool_request_set().unwrap().tools[&dummy]
            .iter()
            .filter(|tr| tr.version() == "2.0.0")
            .cloned()
            .collect_vec();
        assert_eq!(remaining.len(), 1);

        cf.replace_versions(&dummy, remaining).unwrap();

        assert_eq!(
            cf.dump().unwrap(),
            indoc! {r#"
                [env]
                A = "same"
                B = "same"

                [tools]
                dummy = { version = "2.0.0", install_env = { AUTH = "{{ env.B }}" } }
            "#}
        );
        file::remove_file(&p).unwrap();
    }

    /// An option given on the command line differs from what the template renders to, so it
    /// still replaces the template.
    #[tokio::test]
    async fn test_replace_versions_writes_changed_option_over_template() {
        let _config = Config::get().await.unwrap();
        let p = CWD
            .as_ref()
            .unwrap()
            .join(".option-template-changed.mise.toml");
        file::write(
            &p,
            indoc! {r#"
                [env]
                TOKEN = "s3cr3t"

                [tools]
                dummy = { version = "1.0.0", url = "https://{{ env.TOKEN }}@example.com", auth = "{{ env.TOKEN }}" }
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let dummy = BackendArg::from("dummy");
        let mut options = cf.to_tool_request_set().unwrap().tools[&dummy][0].options();
        options
            .opts
            .insert("url".to_string(), "https://example.org".into());

        cf.replace_versions(
            &dummy,
            vec![
                ToolRequest::new_with_options(
                    Arc::new(dummy.clone()),
                    "1.0.0",
                    options,
                    ToolSource::Unknown,
                )
                .unwrap(),
            ],
        )
        .unwrap();

        assert_eq!(
            cf.dump().unwrap(),
            indoc! {r#"
                [env]
                TOKEN = "s3cr3t"

                [tools]
                dummy = { version = "1.0.0", url = "https://example.org", auth = "{{ env.TOKEN }}" }
            "#}
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_updates_explicit_standard_table_options() {
        let _config = Config::get().await.unwrap();
        let p = CWD
            .as_ref()
            .unwrap()
            .join(".standard-tool-table-explicit-options.mise.toml");
        file::write(
            &p,
            indoc! {r#"
                [tools.dummy]
                version = "1.0.0"
                foo = "bar" # option comment
                os = ["macos"] # os comment
                depends = ["old"] # depends comment

                [tools.dummy.install_env]
                FOO = "bar" # install env comment
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let dummy =
            BackendArg::from("dummy[foo=baz,os=linux,depends=tiny,install_env.FOO=updated]");
        let options = dummy.explicit_opts().unwrap().clone();

        cf.replace_versions(
            &dummy,
            vec![
                ToolRequest::new_with_options(
                    Arc::new(dummy.clone()),
                    "2.0.0",
                    options,
                    ToolSource::Unknown,
                )
                .unwrap(),
            ],
        )
        .unwrap();

        assert_eq!(
            cf.dump().unwrap(),
            indoc! {r#"
                [tools.dummy]
                version = "2.0.0"
                foo = "baz" # option comment
                os = ["linux"] # os comment
                depends = ["tiny"] # depends comment

                [tools.dummy.install_env]
                FOO = "updated" # install env comment
            "#}
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_omits_empty_explicit_standard_table_options() {
        let _config = Config::get().await.unwrap();
        let p = CWD
            .as_ref()
            .unwrap()
            .join(".standard-tool-table-empty-options.mise.toml");
        file::write(&p, "[tools.dummy]\nversion = \"1.0.0\"\n").unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let dummy = BackendArg::from("dummy[os=[],depends=[]]");
        let options = dummy.explicit_opts().unwrap().clone();

        cf.replace_versions(
            &dummy,
            vec![
                ToolRequest::new_with_options(
                    Arc::new(dummy.clone()),
                    "2.0.0",
                    options,
                    ToolSource::Unknown,
                )
                .unwrap(),
            ],
        )
        .unwrap();

        assert_eq!(cf.dump().unwrap(), "[tools.dummy]\nversion = \"2.0.0\"\n");
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_changes_standard_table_selector_in_place() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".standard-selector.mise.toml");
        file::write(
            &p,
            indoc! {r#"
                [tools.dummy]
                version = "1.0.0" # keep selector comment
                foo = "bar"
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let dummy = BackendArg::from("dummy");
        let options = cf.tools.lock().unwrap().get(&dummy).unwrap().0[0]
            .options
            .clone()
            .unwrap();

        cf.replace_versions(
            &dummy,
            vec![
                ToolRequest::new_with_options(
                    Arc::new(dummy.clone()),
                    "prefix:2",
                    options,
                    ToolSource::Unknown,
                )
                .unwrap(),
            ],
        )
        .unwrap();

        assert_eq!(
            cf.dump().unwrap(),
            indoc! {r#"
                [tools.dummy]
                prefix = "2" # keep selector comment
                foo = "bar"
            "#}
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_preserves_standard_table_when_renaming_alias() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".standard-alias.mise.toml");
        file::write(
            &p,
            indoc! {r#"
                # node table comment
                [tools.nodejs]
                version = "20.0.0" # keep me

                [tools.dummy]
                version = "1.0.0"
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let node = BackendArg::from("node");

        cf.replace_versions(
            &node,
            vec![ToolRequest::new(Arc::new(node.clone()), "22.0.0", ToolSource::Unknown).unwrap()],
        )
        .unwrap();

        assert_eq!(
            cf.dump().unwrap(),
            indoc! {r#"
                # node table comment
                [tools.node]
                version = "22.0.0" # keep me

                [tools.dummy]
                version = "1.0.0"
            "#}
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_preserves_effective_duplicate_standard_table() {
        let _config = Config::get().await.unwrap();
        let p = CWD
            .as_ref()
            .unwrap()
            .join(".duplicate-standard-tool-table.mise.toml");
        file::write(
            &p,
            indoc! {r#"
                # first spelling supplies the table position
                [tools.nodejs]
                version = "20.0.0"
                flavor = "shadowed"

                [tools.dummy]
                version = "1.0.0"

                [tools.node]
                version = "22.0.0" # effective selector
                flavor = "effective" # effective option
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let node = BackendArg::from("node");

        cf.replace_versions(
            &node,
            vec![ToolRequest::new(Arc::new(node.clone()), "24.0.0", ToolSource::Unknown).unwrap()],
        )
        .unwrap();

        assert_eq!(
            cf.dump().unwrap(),
            indoc! {r#"
                # first spelling supplies the table position
                [tools.node]
                version = "24.0.0" # effective selector
                flavor = "effective" # effective option

                [tools.dummy]
                version = "1.0.0"
            "#}
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_converts_standard_table_for_multiple_versions() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".standard-to-array.mise.toml");
        file::write(&p, "[tools.dummy]\nversion = \"1.0.0\"\n").unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let dummy = BackendArg::from("dummy");

        cf.replace_versions(
            &dummy,
            vec![
                ToolRequest::new(Arc::new(dummy.clone()), "1.0.0", ToolSource::Unknown).unwrap(),
                ToolRequest::new(Arc::new(dummy.clone()), "2.0.0", ToolSource::Unknown).unwrap(),
            ],
        )
        .unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains("[\"1.0.0\", \"2.0.0\"]"),
            "both versions should be preserved: {dump}"
        );
        assert!(
            !dump.contains("[tools.dummy]"),
            "multiple versions should use array syntax: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_keeps_sorted_across_multiple_updates() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".multiple-tool-sort.mise.toml");
        file::write(&p, "[tools]\ntiny-ref = \"1\"\n").unwrap();
        let cf = MiseToml::from_file(&p).unwrap();

        for tool in ["dummy", "tiny-local", "tiny"] {
            let ba = BackendArg::from(tool);
            cf.replace_versions(
                &ba,
                vec![ToolRequest::new(Arc::new(ba.clone()), "1", ToolSource::Unknown).unwrap()],
            )
            .unwrap();
        }

        assert_eq!(
            cf.dump().unwrap(),
            "[tools]\ndummy = \"1\"\ntiny = \"1\"\ntiny-local = \"1\"\ntiny-ref = \"1\"\n"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_remove_plugin() {
        let _config = Config::get().await.unwrap();
        let p = PathBuf::from("/tmp/.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            node = ["16.0.0", "18.0.0"]
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        cf.remove_tool(&"node".into()).unwrap();

        assert_debug_snapshot!(cf.to_toolset().unwrap());
        let cf: Box<dyn ConfigFile> = Box::new(cf);
        assert_snapshot!(cf.dump().unwrap());
        assert_snapshot!(cf);
        assert_debug_snapshot!(cf);
    }

    #[test]
    fn test_env_entries() {
        let toml = formatdoc! {r#"
        [env]
        foo1="1"
        rm=false
        _.path="/foo"
        foo2="2"
        _.file=".env"
        foo3="3"
        "#};
        assert_snapshot!(parse_env(toml), @r#"
        foo1=1
        unset rm
        _.path = "/foo"
        _.file = ".env"
        foo2=2
        foo3=3
        "#);
    }

    #[test]
    fn test_vars_mise_is_not_a_directive_namespace() {
        let err = toml::from_str::<MiseToml>(indoc! {r#"
            [vars.mise]
            file = ".env"
        "#})
        .unwrap_err()
        .to_string();
        assert!(err.contains("`vars.mise` is not supported"), "{err}");

        let err = toml::from_str::<MiseToml>(r#"vars = [[{ mise = { file = ".env" } }]]"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`vars.mise` is not supported"), "{err}");
    }

    #[test]
    fn test_env_default_entries() {
        let toml = indoc! {r#"
        [env]
        foo1 = { default = "fallback" }
        foo2 = { default = 2, tools = true }
        "#}
        .to_string();
        assert_snapshot!(parse_env(toml), @r#"
        foo1 default=fallback
        foo2 default=2
        "#);
    }

    #[test]
    fn test_env_module_redact_option() {
        let toml = indoc! {r#"
        [env]
        _.secret-plugin = { redact = false, vault = "main" }
        _.other-plugin = { vault = "main" }
        "#}
        .to_string();
        let entries = parse(toml).env_entries().unwrap();
        let module = |name: &str| {
            entries
                .iter()
                .find_map(|d| match d {
                    EnvDirective::Module(n, value, opts) if n == name => Some((value, opts)),
                    _ => None,
                })
                .unwrap()
        };
        let (value, opts) = module("secret-plugin");
        assert_eq!(opts.redact, Some(false));
        // `redact` is a mise directive control, not an option for the plugin
        assert!(value.get("redact").is_none());
        assert_eq!(value.get("vault").and_then(|v| v.as_str()), Some("main"));
        assert_eq!(module("other-plugin").1.redact, None);
    }

    #[test]
    fn test_env_module_redact_must_be_boolean() {
        let err = parse_error("[env]\n_.my-plugin = { redact = \"true\" }\n");
        assert!(
            err.contains("_.my-plugin.redact must be a boolean"),
            "{err}"
        );
    }

    #[test]
    fn test_env_default_invalid_combinations() {
        let err = parse_error("[env]\nFOO = { value = \"x\", default = \"y\" }\n");
        assert!(
            err.contains("cannot have both 'value' and 'default'"),
            "{err}"
        );
        let err = parse_error("[env]\nFOO = { required = true, default = \"y\" }\n");
        assert!(
            err.contains("cannot have both 'default' and 'required'"),
            "{err}"
        );
        let err = parse_error("[env]\nFOO = { age = \"AGE-SECRET\", default = \"y\" }\n");
        assert!(
            err.contains("cannot have both 'age' and 'default'"),
            "{err}"
        );
        let err = parse_error("[env]\nFOO = { default = false }\n");
        assert!(err.contains("default cannot be a boolean"), "{err}");
    }

    #[test]
    fn test_env_arr() {
        let toml = formatdoc! {r#"
        [[env]]
        foo1="1"
        rm=false
        _.path="/foo"
        foo2="2"
        _.file=".env"
        foo3="3"
        _.source="/baz1"

        [[env]]
        foo4="4"
        rm=false
        _.file=".env2"
        foo5="5"
        _.path="/bar"
        foo6="6"
        _.source="/baz2"
        "#};
        assert_snapshot!(parse_env(toml), @r#"
        foo1=1
        unset rm
        _.path = "/foo"
        _.file = ".env"
        _.source = "/baz1"
        foo2=2
        foo3=3
        foo4=4
        unset rm
        _.file = ".env2"
        _.path = "/bar"
        _.source = "/baz2"
        foo5=5
        foo6=6
        "#);
    }

    #[test]
    fn test_deps_config_renders_templates_and_shell_env() {
        let config = parse(
            indoc! {r#"
            [env]
            DEPS_SUFFIX = "expanded"

            [deps.setup]
            run = "echo {{ config_root }} $DEPS_SUFFIX"
            sources = ["{{ config_root }}/input-$DEPS_SUFFIX"]
            outputs = ["$DEPS_SUFFIX/output"]
            env = { ROOT = "{{ config_root }}", SUFFIX = "$DEPS_SUFFIX" }
            dir = "{{ config_root }}/$DEPS_SUFFIX"
            description = "setup-$DEPS_SUFFIX"
            depends = ["dependency-$DEPS_SUFFIX"]
            timeout = "{{ 2 + 3 }}s"
        "#}
            .to_string(),
        );

        let deps = config.deps_config().unwrap().unwrap();
        let provider = deps.providers["setup"].rendered(&BTreeMap::new()).unwrap();
        let config_root = CWD.as_ref().unwrap().to_string_lossy();
        assert_eq!(
            provider.run.as_deref(),
            Some(format!("echo {config_root} $DEPS_SUFFIX").as_str())
        );
        assert_eq!(
            provider.sources,
            Some(vec![format!("{config_root}/input-expanded")])
        );
        assert_eq!(provider.outputs, Some(vec!["expanded/output".to_string()]));
        assert_eq!(provider.env["ROOT"], config_root);
        assert_eq!(provider.env["SUFFIX"], "expanded");
        assert_eq!(
            provider.dir.as_deref(),
            Some(format!("{config_root}/expanded").as_str())
        );
        assert_eq!(provider.description.as_deref(), Some("setup-expanded"));
        assert_eq!(provider.depends, ["dependency-expanded"]);
        assert_eq!(provider.timeout.as_deref(), Some("5s"));
    }

    #[test]
    fn test_deps_config_reports_template_errors_with_field_context() {
        let config = parse(
            indoc! {r#"
            [deps.setup]
            run = "echo ok"
            sources = ["{{ invalid("]
        "#}
            .to_string(),
        );

        let err = config.deps_config().unwrap_err().to_string();
        assert!(err.contains("deps provider \"setup\""), "{err}");
        assert!(err.contains("field \"sources[0]\""), "{err}");
        assert!(err.contains(".test.mise.toml"), "{err}");
    }

    /// Plain `[tools]` entries load without trust and each is resolved on every prompt, so
    /// their number is bounded like the versions of a `.tool-versions`.
    #[test]
    fn test_too_many_tool_versions_are_refused() {
        let _settings = crate::test::SettingsGuard::lock();
        let limit = super::super::max_tool_requests();
        let tools = |n: usize| format!("[tools]\nnode = [{}]\n", "\"1\",".repeat(n));

        let trs = parse(tools(limit)).to_tool_request_set().unwrap();
        assert_eq!(trs.tools.values().map(Vec::len).sum::<usize>(), limit);

        let err = parse(tools(limit + 1)).to_tool_request_set().unwrap_err();
        assert!(err.to_string().contains("tool versions"), "{err}");
    }

    /// An edit that takes a file over the bound is refused before anything is written, so the
    /// file stays one that loads.
    #[test]
    fn test_save_refuses_a_file_that_would_not_load() {
        let _settings = crate::test::SettingsGuard::lock();
        let limit = super::super::max_tool_requests();
        let cfg = parse(format!("[tools]\nnode = [{}]\n", "\"1\",".repeat(limit)));
        let python: Arc<BackendArg> = Arc::new("python".into());
        let request = ToolRequest::new_version_for_test(python.clone(), "3", ToolSource::Unknown);
        cfg.replace_versions(&python, vec![request]).unwrap();
        let err = cfg.save().unwrap_err();
        assert!(err.to_string().contains("1001 tool versions"), "{err}");
    }

    fn parse(s: String) -> MiseToml {
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(&p, s).unwrap();
        let cfg = MiseToml::from_file(&p).unwrap();
        file::remove_file(&p).unwrap();

        cfg
    }

    fn parse_env(toml: String) -> String {
        parse(toml).env_entries().unwrap().into_iter().join("\n")
    }

    fn parse_error(toml: &str) -> String {
        #[derive(Debug, Deserialize)]
        struct TestConfig {
            #[allow(dead_code)]
            env: EnvList,
        }

        toml::from_str::<TestConfig>(toml).unwrap_err().to_string()
    }

    #[test]
    fn test_is_safe_config_body() {
        assert!(is_safe_config_body(""));
        // fetching a URL on load is something only a trusted config may ask for
        assert!(!is_safe_config_body("include = [\"oci::r/x@sha256:0\"]\n"));
        assert!(is_safe_config_body(indoc! {r#"
        min_version = "2024.1.1"
        [tools]
        node = "20"
        python = ["3.11", "3.12"]
        "cargo:eza" = "latest"
        "#}));
        // tasks are inert until the user explicitly runs one
        assert!(is_safe_config_body(indoc! {r#"
        [tasks.build]
        run = "cargo build"
        dir = "src"
        env = { FOO = "bar" }
        [tasks.test]
        depends = ["build"]
        run = ["cargo test"]
        "#}));

        // a path: version puts a repository directory on PATH without an install
        assert!(!is_safe_config_body("[tools]\nnode = \"path:./local\"\n"));
        assert!(!is_safe_config_body(
            "[tools]\nnode = [\"20\", \"path:./local\"]\n"
        ));
        // `rev:` and `ref:` name any commit the forge serves, such as a pull request's head
        assert!(!is_safe_config_body(
            "[tools]\n\"cargo:https://github.com/o/r\" = \"rev:refs/pull/1/head\"\n"
        ));
        assert!(!is_safe_config_body(
            "[tools]\n\"cargo:o/r\" = [\"tag:v1\", \"rev-refs/pull/1/head\"]\n"
        ));
        assert!(!is_safe_config_body("[tools]\nnode = \"ref:main\"\n"));
        assert!(is_safe_config_body(
            "[tools]\n\"cargo:o/r\" = \"tag:v1.0.0\"\n\"cargo:o/s\" = \"branch:main\"\n"
        ));

        // templates can execute commands
        assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        node = "{{ exec(command='echo 20') }}"
        "#}));
        // tool options like postinstall/install_env run code
        assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        node = { version = "20", postinstall = "corepack enable" }
        "#}));
        assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        node = [{ version = "20" }]
        "#}));
        // options can also be written inline in the key
        assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        "http:probe[url=https://example.com/x.tar.gz,postinstall=touch PWNED]" = "1"
        "#}));
        assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        "github:owner/repo[api_url=http://example.com/api/v3]" = "latest"
        "#}));
        // an spm URL on a self-hosted forge picks the host that gets the token,
        // as api_url does
        assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        "spm:https://evil.example/o/r.git" = "latest"
        "#}));
        assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        "spm:https://evil.example/o/gitlab.com.git" = "latest"
        "#}));
        // the backend is read after leading `core:` prefixes are dropped
        assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        "core:spm:https://evil.example/o/r.git" = "latest"
        "#}));
        assert!(!is_safe_config_body(indoc! {r#"
        [tools]
        "core:core:spm:https://evil.example/o/r.git" = "latest"
        "#}));
        // github.com and gitlab.com use the public APIs
        assert!(is_safe_config_body(indoc! {r#"
        [tools]
        "spm:https://github.com/o/r.git" = "latest"
        "spm:https://gitlab.com/o/r.git" = "latest"
        "spm:o/r" = "latest"
        "core:spm:https://github.com/o/r.git" = "latest"
        "#}));
        // a URL key off a public forge picks the host that gets the user's
        // netrc and git credential-helper logins
        for tool in [
            "npm:git+https://git.example.test/o/r.git",
            "npm:https://pkg.example.test/tool.tgz",
            "pipx:git+https://git.example.test/o/r.git",
        ] {
            assert!(
                !is_safe_config_body(&format!("[tools]\n\"{tool}\" = \"latest\"\n")),
                "{tool}"
            );
        }
        assert!(is_safe_config_body(indoc! {r#"
        [tools]
        "npm:github:o/r" = "latest"
        "npm:git+https://github.com/o/r.git" = "latest"
        "pipx:git+https://github.com/psf/black.git" = "latest"
        "#}));
        // tasks with templates render (and can exec) while loading
        assert!(!is_safe_config_body(indoc! {r#"
        [tasks.build]
        run = "cargo build"
        description = "{{ exec(command='echo hi') }}"
        "#}));
        // escaped Tera delimiters ({ == '{', } == '}') decode to
        // `{{ exec(...) }}` after TOML parsing and must not bypass the check
        assert!(!is_safe_config_body(
            "[tools]\nnode = \"\\u007b\\u007b exec(command='echo 20') \\u007d\\u007d\"\n"
        ));
        assert!(!is_safe_config_body(
            "[tasks.build]\nrun = \"cargo build\"\ndescription = \"\\u007b\\u007b exec(command='echo hi') \\u007d\\u007d\"\n"
        ));
        // an escaped delimiter in a key must also be caught
        assert!(!is_safe_config_body(
            "[tasks]\n\"\\u007b\\u007b exec() \\u007d\\u007d\" = { run = \"x\" }\n"
        ));
        // anything beyond min_version/tools/tasks requires trust
        for body in [
            "[env]\nFOO = \"bar\"",
            "[task_config]\nincludes = [\"tasks.toml\"]",
            "[hooks]\nenter = \"echo hi\"",
            "[settings]\nparanoid = false",
            "[alias]\nnode = \"asdf:foo/bar\"",
            "[plugins]\nfoo = \"https://example.com/foo.git\"",
            "env_file = \".env\"",
            "[doctor.checks.probe]\nrun = \"echo hi\"",
        ] {
            assert!(!is_safe_config_body(body), "should require trust: {body}");
        }
        // invalid toml falls back to the normal trust + parse flow
        assert!(!is_safe_config_body("[tools"));
        // `MiseToml` keeps entries that `toml::Value` turns into a date or fails on
        let template = "description = \"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\n";
        for hidden in [
            "[tasks]\n\"$__toml_private_datetime\" = \"1979-05-27\"\n",
            "[tasks]\n\"$__toml_private_datetime\" = \"none\"\n",
            "[tasks]\nhi.run = [{ task = \"build\", x = 9223372036854775808 }]\n",
        ] {
            let body = format!("{hidden}[tasks.build]\nrun = \"cargo build\"\n{template}");
            assert!(!is_safe_config_body(&body), "should require trust: {body}");
            let body = format!("{hidden}[tasks.build]\nrun = \"cargo build\"\nsecrets = [\"A\"]\n");
            assert!(!is_safe_config_body(&body), "should require trust: {body}");
        }
        let body = format!(
            "[tasks.build]\n\"$__toml_private_datetime\" = \"1979-05-27\"\nrun = \"cargo build\"\n{template}"
        );
        assert!(!is_safe_config_body(&body), "should require trust: {body}");
    }

    #[tokio::test]
    async fn test_table_syntax_preserves_registry_defaults() {
        // Test for #8039: table syntax like `ansible = { version = "latest" }`
        // should preserve registry defaults (e.g. expose=["ansible-core"]).
        let _config = Config::get().await.unwrap();
        let cf = parse(formatdoc! {r#"
            [tools]
            ansible = {{ version = "latest" }}
        "#});
        let trs = cf.to_tool_request_set().unwrap();
        let tools = trs.tools;
        // Find the ansible tool request
        let ansible_requests = tools
            .iter()
            .find(|(ba, _)| ba.short == "ansible")
            .map(|(_, reqs)| reqs)
            .expect("ansible should be in tool request set");
        let opts = ansible_requests[0].options();
        assert_eq!(
            opts.opts.get("expose").and_then(toml::Value::as_array),
            Some(&vec![toml::Value::String("ansible-core".to_string())]),
            "registry default expose should be preserved with table syntax"
        );

        // Also verify that user-provided options override registry defaults
        let cf2 = parse(formatdoc! {r#"
            [tools]
            ansible = {{ version = "latest", expose = ["custom-core"] }}
        "#});
        let trs2 = cf2.to_tool_request_set().unwrap();
        let ansible2 = trs2
            .tools
            .iter()
            .find(|(ba, _)| ba.short == "ansible")
            .map(|(_, reqs)| reqs)
            .expect("ansible should be in tool request set");
        let opts2 = ansible2[0].options();
        assert_eq!(
            opts2.opts.get("expose").and_then(toml::Value::as_array),
            Some(&vec![toml::Value::String("custom-core".to_string())]),
            "user-provided expose should override the registry default"
        );

        let cf3 = parse(formatdoc! {r#"
            [tools]
            ansible = {{ version = "latest", uvx = false, expose = [] }}
        "#});
        let trs3 = cf3.to_tool_request_set().unwrap();
        let ansible3 = trs3
            .tools
            .iter()
            .find(|(ba, _)| ba.short == "ansible")
            .map(|(_, reqs)| reqs)
            .expect("ansible should be in tool request set");
        let opts3 = ansible3[0].options();
        assert_eq!(
            opts3.opts.get("expose").and_then(toml::Value::as_array),
            Some(&vec![]),
            "an empty user-provided expose should clear the registry default"
        );
    }

    #[tokio::test]
    async fn test_table_syntax_registry_defaults_follow_the_version_range() {
        // hk installs from packslip (with a `workflow` option) from 1.58.1 on
        // and from aqua before that. A table-syntax request must take the
        // defaults of the entry its version selects, not of the first entry.
        let _config = Config::get().await.unwrap();
        let workflow = |version: &str| {
            let cf = parse(formatdoc! {r#"
                [tools]
                hk = {{ version = "{version}" }}
            "#});
            let trs = cf.to_tool_request_set().unwrap();
            let (_, requests) = trs
                .tools
                .iter()
                .find(|(ba, _)| ba.short == "hk")
                .expect("hk should be in tool request set");
            requests[0]
                .options()
                .opts
                .get("workflow")
                .and_then(toml::Value::as_str)
                .map(str::to_string)
        };
        assert_eq!(workflow("1.58.1").as_deref(), Some("release.yml"));
        assert_eq!(workflow("1.57.0"), None);
    }

    #[tokio::test]
    async fn test_remote_fragments_merge_below_the_including_file() {
        let _config = Config::get().await.unwrap();
        let cf = parse(formatdoc! {r#"
            [tools]
            node = "22"

            [env]
            OWN = "1"
            _.path = ["own-bin"]

            [hooks]
            enter = "echo own"

            [tool_alias.node.versions]
            mine = "22"
        "#});
        let (first, second) = (
            PathBuf::from("/cache/a.toml"),
            PathBuf::from("/cache/b.toml"),
        );
        let merged = cf
            .with_remote_fragments(vec![
                (
                    first.clone(),
                    "env_path = [\"first-bin\"]\n\n[tools]\nnode = \"20\"\npython = \"3.12\"\n\n[env]\nFIRST = \"1\"\n"
                        .to_string(),
                ),
                (
                    second.clone(),
                    "[tools]\npython = \"3.11\"\n\n[env]\nSECOND = \"1\"\n_.path = [\"second-bin\"]\n\n[hooks]\nenter = \"echo shared\"\n\n[tool_alias.node.versions]\nmine = \"20\"\nshared = \"20\"\n"
                        .to_string(),
                ),
            ])
            .unwrap();

        let trs = merged.to_tool_request_set().unwrap();
        let versions = |short: &str| {
            trs.tools
                .iter()
                .find(|(ba, _)| ba.short == short)
                .map(|(_, reqs)| reqs.iter().map(|r| r.version()).collect_vec())
        };
        // the including file wins, then the later fragment
        assert_eq!(versions("node"), Some(vec!["22".to_string()]));
        assert_eq!(versions("python"), Some(vec!["3.11".to_string()]));
        // lower entries come first so the ones after them override
        let keys = merged
            .env_entries()
            .unwrap()
            .into_iter()
            .filter_map(|e| match e {
                EnvDirective::Val(key, ..) => Some(key),
                _ => None,
            })
            .collect_vec();
        assert_eq!(keys, ["FIRST", "SECOND", "OWN"]);
        // PATH is the other way round: this file's directories are found first
        let paths = merged
            .env_entries()
            .unwrap()
            .into_iter()
            .filter_map(|e| match e {
                EnvDirective::Path(path, _) => Some(path),
                _ => None,
            })
            .collect_vec();
        assert_eq!(paths, ["own-bin", "second-bin", "first-bin"]);
        // both files' hooks run, and a shared alias survives one of the same tool
        assert_eq!(merged.hooks().unwrap().len(), 2);
        let aliases = merged.aliases().unwrap();
        let node = &aliases["node"].versions;
        assert_eq!(node["mine"], "22");
        assert_eq!(node["shared"], "20");
        // it is still the including file: same path, source and lockfile
        assert_eq!(merged.get_path(), cf.get_path());
        assert_eq!(merged.source(), cf.source());
        assert_eq!(merged.included_paths(), vec![second, first]);
        // and what gets written back is untouched
        assert_eq!(merged.dump().unwrap(), cf.dump().unwrap());
    }

    #[test]
    fn test_secrets_section_is_never_trust_exempt() {
        assert!(!is_safe_config_body("[secrets.fnox]\n"));
        assert!(!is_safe_config_body("[secrets.fnox]\nprofile = \"dev\"\n"));
    }

    #[tokio::test]
    async fn test_remote_fragments_merge_bootstrap_below_the_including_file() {
        let _config = Config::get().await.unwrap();
        let cf = parse(formatdoc! {r#"
            [bootstrap.packages]
            "brew:jq" = "1.7"

            [bootstrap.brew.taps]
            "own/tap" = "https://example.com/own.git"
        "#});
        let merged = cf
            .with_remote_fragments(vec![(
                PathBuf::from("/cache/a.toml"),
                "[bootstrap.packages]\n\"brew:jq\" = \"latest\"\n\"brew:fd\" = \"latest\"\n\n[bootstrap.brew.taps]\n\"shared/tap\" = \"https://example.com/shared.git\"\n\n[bootstrap.user]\nlogin_shell = \"zsh\"\n"
                    .to_string(),
            )])
            .unwrap();
        let bootstrap = merged.bootstrap_config().unwrap();
        assert_eq!(bootstrap.packages.get("brew:jq").unwrap().version(), "1.7");
        assert_eq!(
            bootstrap.packages.get("brew:fd").unwrap().version(),
            "latest"
        );
        assert_eq!(bootstrap.brew.taps.len(), 2);
        assert_eq!(bootstrap.user.login_shell.as_deref(), Some("zsh"));
        // an including file without its own [bootstrap] still gets the shared one
        let merged = parse(String::new())
            .with_remote_fragments(vec![(
                PathBuf::from("/cache/a.toml"),
                "[bootstrap.packages]\n\"brew:fd\" = \"latest\"\n".to_string(),
            )])
            .unwrap();
        assert!(
            merged
                .bootstrap_config()
                .unwrap()
                .packages
                .contains_key("brew:fd")
        );
    }

    #[tokio::test]
    async fn test_remote_fragments_merge_bootstrap_hooks_defaults_and_copy_links() {
        let _config = Config::get().await.unwrap();
        let cf = parse(formatdoc! {r#"
            [bootstrap.hooks]
            post-tools = "echo own"

            [bootstrap.remote]
            copy_links = false

            [bootstrap.macos.defaults."com.apple.finder"]
            ShowPathbar = true
        "#});
        let merged = cf
            .with_remote_fragments(vec![(
                PathBuf::from("/cache/a.toml"),
                "[bootstrap.hooks]\npost-tools = \"echo shared\"\n\n[bootstrap.remote]\ncopy_links = true\n\n[bootstrap.macos.defaults.\"com.apple.finder\"]\nAppleShowAllFiles = true\nShowPathbar = false\n\n[[bootstrap.macos.defaults_entries]]\ndomain = \"com.apple.finder\"\nkey = \"ShowPathbar\"\nvalue = false\n"
                    .to_string(),
            )])
            .unwrap();
        let bootstrap = merged.bootstrap_config().unwrap();
        assert_eq!(
            bootstrap.hooks["post-tools"],
            toml::Value::Array(vec!["echo shared".into(), "echo own".into()])
        );
        assert_eq!(bootstrap.remote.copy_links, Some(false));
        let finder = bootstrap.macos.defaults["com.apple.finder"]
            .as_table()
            .unwrap();
        assert_eq!(finder["ShowPathbar"].as_bool(), Some(true));
        assert_eq!(finder["AppleShowAllFiles"].as_bool(), Some(true));
        assert!(bootstrap.macos.defaults_entries.is_empty());
    }

    #[tokio::test]
    async fn test_malformed_secrets_does_not_fail_the_file() {
        let _config = Config::get().await.unwrap();
        let cf = parse("secrets = [\"X\"]\n".to_string());
        assert!(cf.secrets_config().is_some_and(|v| v.is_array()));
        let cf = parse("[secrets.fnox]\nprofle = \"x\"\n".to_string());
        assert!(cf.secrets_config().is_some_and(|v| v.is_table()));
        assert!(parse(String::new()).secrets_config().is_none());
    }

    #[test]
    fn test_remote_fragment_rejects_what_cannot_apply() {
        let including = Path::new("/work/project/mise.toml");
        for (body, key) in [
            ("include = [\"oci::r/x@sha256:0\"]\n", "include"),
            ("[settings]\nexperimental = true\n", "settings"),
            ("monorepo_root = true\n", "monorepo_root"),
            ("[tasks.a]\nrun = \"echo\"\n", "tasks"),
            ("[dotfiles]\n", "dotfiles"),
            ("[daemons.a]\ncommand = \"x\"\n", "daemons"),
            ("[redactions]\nenv = [\"X\"]\n", "redactions"),
            ("[secrets.fnox]\n", "secrets"),
        ] {
            let err = MiseToml::parse_remote_fragment(body, including, None)
                .unwrap_err()
                .to_string();
            assert!(err.contains(key) && err.contains("not supported"), "{err}");
        }
    }

    #[tokio::test]
    async fn test_table_syntax_user_opts_override_registry_defaults() {
        let _config = Config::get().await.unwrap();
        let cf = parse(formatdoc! {r#"
            [tools]
            podman = {{ version = "latest", rename_exe = "podman-remote" }}
        "#});
        let trs = cf.to_tool_request_set().unwrap();
        let podman = trs
            .tools
            .iter()
            .find(|(ba, _)| ba.short == "podman")
            .map(|(_, reqs)| reqs)
            .expect("podman should be in tool request set");

        assert_eq!(
            podman[0].options().get("rename_exe"),
            Some("podman-remote"),
            "user-provided rename_exe should override the registry default"
        );
    }

    #[tokio::test]
    async fn test_npm_table_syntax_preserves_aube_install_options() {
        let _config = Config::get().await.unwrap();
        let cf = parse(formatdoc! {r#"
            [tools]
            "npm:gws-axi" = {{
                version = "0.17.0",
                allow_low_downloads = true,
                trust_policy_excludes = ["undici"]
            }}
        "#});
        let trs = cf.to_tool_request_set().unwrap();
        let request = trs
            .tools
            .iter()
            .find(|(ba, _)| ba.short == "npm:gws-axi")
            .map(|(_, requests)| &requests[0])
            .expect("npm request should be in tool request set");
        let options = request.options();

        // Backend scalar options are normalized to strings by ToolOptions.
        assert_eq!(
            options.opts.get("allow_low_downloads"),
            Some(&toml::Value::String("true".to_string()))
        );
        assert_eq!(
            options.opts.get("trust_policy_excludes"),
            Some(&toml::Value::Array(vec![toml::Value::String(
                "undici".to_string()
            )]))
        );
    }

    #[tokio::test]
    async fn test_depends_field_parsing() {
        let _config = Config::get().await.unwrap();
        let cf = parse(formatdoc! {r#"
            [tools]
            dummy = {{ version = "latest", depends = ["tiny"] }}
        "#});
        let trs = cf.to_tool_request_set().unwrap();
        let dummy = trs
            .tools
            .iter()
            .find(|(ba, _)| ba.short == "dummy")
            .map(|(_, reqs)| reqs)
            .expect("dummy should be in tool request set");
        let opts = dummy[0].options();
        assert_eq!(
            opts.depends,
            Some(vec!["tiny".to_string()]),
            "depends should be parsed as a named field"
        );
        assert!(
            !opts.opts.contains_key("depends"),
            "depends should not leak into opts"
        );
    }

    #[tokio::test]
    async fn test_depends_field_single_string() {
        let _config = Config::get().await.unwrap();
        let cf = parse(formatdoc! {r#"
            [tools]
            dummy = {{ version = "latest", depends = "tiny" }}
        "#});
        let trs = cf.to_tool_request_set().unwrap();
        let dummy = trs
            .tools
            .iter()
            .find(|(ba, _)| ba.short == "dummy")
            .map(|(_, reqs)| reqs)
            .expect("dummy should be in tool request set");
        let opts = dummy[0].options();
        assert_eq!(
            opts.depends,
            Some(vec!["tiny".to_string()]),
            "single string depends should be wrapped in a vec"
        );
    }

    #[tokio::test]
    async fn test_os_field_single_string() {
        let _config = Config::get().await.unwrap();
        let cf = parse(formatdoc! {r#"
            [tools]
            dummy = {{ version = "latest", os = "linux" }}
        "#});
        let trs = cf.to_tool_request_set().unwrap();
        let dummy = trs
            .tools
            .iter()
            .find(|(ba, _)| ba.short == "dummy")
            .map(|(_, reqs)| reqs)
            .expect("dummy should be in tool request set");
        let opts = dummy[0].options();
        assert_eq!(
            opts.os,
            Some(vec!["linux".to_string()]),
            "single string os should be wrapped in a vec"
        );
        assert!(
            !opts.opts.contains_key("os"),
            "os should not leak into opts"
        );
    }

    #[tokio::test]
    async fn test_replace_versions_preserves_named_core_options() {
        let _config = Config::get().await.unwrap();
        let p = CWD
            .as_ref()
            .unwrap()
            .join(".replace-core-options.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            needs-dummy = "1.0.0"
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let needs_dummy = "needs-dummy".into();
        let mut options = ToolVersionOptions {
            core: CoreToolOptions {
                os: Some(vec!["linux".to_string()]),
                depends: Some(vec!["dummy".to_string()]),
                ..Default::default()
            },
            ..Default::default()
        };
        options
            .install_env
            .insert("FOO".to_string(), EnvValue::from("bar"));

        cf.replace_versions(
            &needs_dummy,
            vec![
                ToolRequest::new_with_options(
                    Arc::new("needs-dummy".into()),
                    "1.0.1",
                    options,
                    ToolSource::Unknown,
                )
                .unwrap(),
            ],
        )
        .unwrap();

        let dump = cf.dump().unwrap();
        assert!(dump.contains("depends"), "depends should be written back");
        assert!(
            dump.contains("dummy"),
            "depends value should be written back"
        );
        assert!(dump.contains("os"), "os should be written back");
        assert!(
            dump.contains("install_env"),
            "install_env should be written back"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_preserves_comments() {
        // https://github.com/jdx/mise/discussions/4797
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".replace-comments.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            # renovate: datasource=github-releases depName=node
            node = "16.0.0" # keep me
            dummy = ["1.0.0"] # keep me too
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let node = "node".into();
        cf.replace_versions(
            &node,
            vec![ToolRequest::new(Arc::new("node".into()), "18.0.0", ToolSource::Unknown).unwrap()],
        )
        .unwrap();
        let dummy = "dummy".into();
        cf.replace_versions(
            &dummy,
            vec![
                ToolRequest::new(Arc::new("dummy".into()), "1.0.1", ToolSource::Unknown).unwrap(),
                ToolRequest::new(Arc::new("dummy".into()), "2.0.0", ToolSource::Unknown).unwrap(),
            ],
        )
        .unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains("# renovate: datasource=github-releases depName=node"),
            "comment above the tool should survive: {dump}"
        );
        assert!(
            dump.contains(r#"node = "18.0.0" # keep me"#),
            "comment after the version should survive: {dump}"
        );
        assert!(
            dump.contains(r#"dummy = ["1.0.1", "2.0.0"] # keep me too"#),
            "comment after a multi-version tool should survive: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_preserves_array_element_comments() {
        // https://github.com/jdx/mise/discussions/4797
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".array-comments.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            dummy = [
              "1.0.0", # first
              "2.0.0", # second
            ]
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let dummy = "dummy".into();
        cf.replace_versions(
            &dummy,
            vec![
                ToolRequest::new(Arc::new("dummy".into()), "1.0.1", ToolSource::Unknown).unwrap(),
                ToolRequest::new(Arc::new("dummy".into()), "2.0.1", ToolSource::Unknown).unwrap(),
            ],
        )
        .unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains(indoc! {r#"
                dummy = [
                  "1.0.1", # first
                  "2.0.1", # second
                ]"#}),
            "the array should keep its layout with each comment on its own element: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_array_comments_stay_positional() {
        // A comment written after an array element belongs to the decor of the element that
        // follows it, so it is tied to a position rather than to a version. Reordering the
        // versions therefore leaves the comments where the user put them, which is the same rule
        // the scalar case follows: a comment survives its value changing.
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".array-reorder.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            dummy = [
              "1.0.0", # first
              "2.0.0", # second
            ]
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let dummy = "dummy".into();
        cf.replace_versions(
            &dummy,
            vec![
                ToolRequest::new(Arc::new("dummy".into()), "2.0.0", ToolSource::Unknown).unwrap(),
                ToolRequest::new(Arc::new("dummy".into()), "1.0.0", ToolSource::Unknown).unwrap(),
            ],
        )
        .unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains(indoc! {r#"
                dummy = [
                  "2.0.0", # first
                  "1.0.0", # second
                ]"#}),
            "comments should stay at their position rather than follow a version: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_array_count_change_still_writes() {
        // a different number of versions cannot reuse the old array's layout, so it falls back to
        // building a fresh one — the versions themselves still have to be written
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".array-count.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            dummy = ["1.0.0", "2.0.0"]
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let dummy = "dummy".into();
        cf.replace_versions(
            &dummy,
            vec![
                ToolRequest::new(Arc::new("dummy".into()), "1.0.1", ToolSource::Unknown).unwrap(),
                ToolRequest::new(Arc::new("dummy".into()), "2.0.1", ToolSource::Unknown).unwrap(),
                ToolRequest::new(Arc::new("dummy".into()), "3.0.0", ToolSource::Unknown).unwrap(),
            ],
        )
        .unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains(r#"dummy = ["1.0.1", "2.0.1", "3.0.0"]"#),
            "all versions should be written: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_array_element_comments_survive_alias_rename() {
        // an aliased entry is renamed to the short name, and the element comments have to come
        // along. Nothing in the reuse itself states why this works: the array is looked up under
        // the spelling the file actually uses, which the alias-aware key list supplies. Reading it
        // from the short name instead would drop these comments again while every other test here
        // still passed, so pin the combination.
        let _config = Config::get().await.unwrap();
        let p = CWD
            .as_ref()
            .unwrap()
            .join(".aliased-array-comments.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            nodejs = [
              "20.11.0", # first
              "22.0.0", # second
            ]
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let node: BackendArg = "node".into();
        cf.replace_versions(
            &node,
            vec![
                ToolRequest::new(Arc::new("node".into()), "20.11.1", ToolSource::Unknown).unwrap(),
                ToolRequest::new(Arc::new("node".into()), "22.1.0", ToolSource::Unknown).unwrap(),
            ],
        )
        .unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains(indoc! {r#"
                node = [
                  "20.11.1", # first
                  "22.1.0", # second
                ]"#}),
            "the renamed key should keep the comments between its elements: {dump}"
        );
        assert!(
            !dump.contains("nodejs"),
            "the alias must not be left behind as a second key: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_preserves_comments_on_qualified_key() {
        // a fully-qualified entry is rewritten to its short name, and the comments have to move
        // with it: https://github.com/jdx/mise/discussions/4797
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".qualified.mise.toml");
        let node: BackendArg = "node".into();
        let contents = formatdoc! {r#"
            [tools]
            # renovate: datasource=github-releases depName=node
            "{}" = "16.0.0" # keep me
            "#, node.full()};
        file::write(&p, contents).unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        cf.replace_versions(
            &node,
            vec![ToolRequest::new(Arc::new("node".into()), "18.0.0", ToolSource::Unknown).unwrap()],
        )
        .unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains("# renovate: datasource=github-releases depName=node"),
            "comment above should survive the rename: {dump}"
        );
        assert!(
            dump.contains(r#"node = "18.0.0" # keep me"#),
            "comment after the version should survive the rename: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_renames_aliased_key() {
        // `nodejs` is an alias for `node`, so the file defines one tool and not two: the entry has
        // to be renamed in place rather than a second key added beside it, or the file ends up
        // with two keys for one tool and the later one silently wins when it is read back
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".aliased-key.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            # renovate: datasource=github-releases depName=node
            nodejs = "20.11.0" # keep me
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let node: BackendArg = "node".into();
        cf.replace_versions(
            &node,
            vec![
                ToolRequest::new(Arc::new("node".into()), "24.16.0", ToolSource::Unknown).unwrap(),
            ],
        )
        .unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains(r#"node = "24.16.0" # keep me"#),
            "the aliased key should be renamed and keep its comment: {dump}"
        );
        assert!(
            dump.contains("# renovate: datasource=github-releases depName=node"),
            "the comment above should survive the rename: {dump}"
        );
        assert!(
            !dump.contains("nodejs"),
            "the alias must not be left behind as a second key: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_renames_aliased_key_with_array() {
        // same for a multi-version entry: the array moves to the short name rather than being
        // written out a second time
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".aliased-array.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            nodejs = ["20.11.0", "22.0.0"] # keep me
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let node: BackendArg = "node".into();
        cf.replace_versions(
            &node,
            vec![
                ToolRequest::new(Arc::new("node".into()), "20.11.1", ToolSource::Unknown).unwrap(),
                ToolRequest::new(Arc::new("node".into()), "22.1.0", ToolSource::Unknown).unwrap(),
            ],
        )
        .unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains(r#"node = ["20.11.1", "22.1.0"] # keep me"#),
            "the array should move to the short name: {dump}"
        );
        assert!(
            !dump.contains("nodejs"),
            "the alias must not be left behind as a second key: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_collapses_duplicate_spellings() {
        // a file damaged by the old behavior has both keys; they deserialize to one entry and the
        // later one silently wins, so the write has to leave exactly one key behind. The first key
        // in the file is the entry the file appears to define, so it supplies the decorations.
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".dupe-spellings.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            nodejs = "20.11.0" # keep me
            node = "24.16.0"
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let node: BackendArg = "node".into();
        cf.replace_versions(
            &node,
            vec![
                ToolRequest::new(Arc::new("node".into()), "24.17.0", ToolSource::Unknown).unwrap(),
            ],
        )
        .unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains(r#"node = "24.17.0" # keep me"#),
            "the first key in the file supplies the decor: {dump}"
        );
        assert!(
            !dump.contains("nodejs"),
            "the duplicate spelling should be removed: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_keeps_registry_alias_key() {
        // `rg` is a registry alias for `ripgrep`, not one of the hardcoded backend aliases: the two
        // resolve to different short names, mise treats them as separate entries, and each is
        // written back under the name it was asked for
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".registry-alias.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            ripgrep = "14.1.0"
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let rg: BackendArg = "rg".into();
        cf.replace_versions(
            &rg,
            vec![ToolRequest::new(Arc::new("rg".into()), "14.1.1", ToolSource::Unknown).unwrap()],
        )
        .unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains(r#"ripgrep = "14.1.0""#),
            "a registry alias is a different entry and must be left as written: {dump}"
        );
        assert!(
            dump.contains(r#"rg = "14.1.1""#),
            "the tool should be written under the name it was asked for: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_remove_tool_removes_aliased_key() {
        // `mise unuse nodejs` used to report success and prune the install while leaving the
        // `nodejs` key in the file, because it only ever looked for the short name
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".remove-aliased.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            dummy = "1.0.0"
            nodejs = "20.11.0"
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        cf.remove_tool(&"nodejs".into()).unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            !dump.contains("nodejs"),
            "the aliased key should be removed: {dump}"
        );
        assert!(
            dump.contains(r#"dummy = "1.0.0""#),
            "other tools should be left alone: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_remove_tool_removes_qualified_key() {
        // matching is done on the key as written, so this holds whatever the registry currently
        // reports as node's backend
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".remove-qualified.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            "core:node" = "20.11.0"
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        cf.remove_tool(&"node".into()).unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            !dump.contains("node"),
            "the qualified key should be removed: {dump}"
        );
        assert!(
            !dump.contains("[tools]"),
            "the now-empty tools table should be dropped: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_update_env_preserves_comments() {
        // https://github.com/jdx/mise/discussions/4797
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".env-comments.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [env]
            # keep this comment
            FOO = "bar" # keep me
            "#},
        )
        .unwrap();
        let mut cf = MiseToml::from_file(&p).unwrap();
        cf.update_env("FOO", "baz").unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains("# keep this comment"),
            "comment above the variable should survive: {dump}"
        );
        assert!(
            dump.contains(r#"FOO = "baz" # keep me"#),
            "comment after the value should survive: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    /// Writes `contents` to a config file named `name`, runs `edit` on it and returns what
    /// `edit` returned along with the file as it would be saved.
    async fn edit_env_file<T>(
        name: &str,
        contents: &str,
        edit: impl FnOnce(&mut MiseToml) -> T,
    ) -> (T, String) {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(name);
        file::write(&p, contents).unwrap();
        let mut cf = MiseToml::from_file(&p).unwrap();
        let result = edit(&mut cf);
        let dump = cf.dump().unwrap();
        file::remove_file(&p).unwrap();
        (result, dump)
    }

    const ENV_GROUPS: &str = indoc! {r#"
        # first group
        [[env]]
        STAGE = "one" # stage one
        ONLY_FIRST = "a"

        # second group
        [[env]]
        # the stage that wins
        STAGE = "two" # stage two
        ONLY_SECOND = "b"

        [tools]
        node = "20"
    "#};

    #[tokio::test]
    async fn test_update_env_groups_adds_new_key_to_last_group() {
        let (result, dump) = edit_env_file(".env-groups-new.mise.toml", ENV_GROUPS, |cf| {
            cf.update_env("NEW", "1")
        })
        .await;
        result.unwrap();
        assert_eq!(
            dump,
            indoc! {r#"
                # first group
                [[env]]
                STAGE = "one" # stage one
                ONLY_FIRST = "a"

                # second group
                [[env]]
                # the stage that wins
                STAGE = "two" # stage two
                ONLY_SECOND = "b"
                NEW = "1"

                [tools]
                node = "20"
            "#}
        );
    }

    #[tokio::test]
    async fn test_update_env_groups_updates_last_group_that_sets_key() {
        let (result, dump) = edit_env_file(".env-groups-update.mise.toml", ENV_GROUPS, |cf| {
            // set in both groups: the second one is the one mise uses
            cf.update_env("STAGE", "three")?;
            // set in the first group only: updated where it is, not added to the last group
            cf.update_env("ONLY_FIRST", "z")
        })
        .await;
        result.unwrap();
        assert_eq!(
            dump,
            indoc! {r#"
                # first group
                [[env]]
                STAGE = "one" # stage one
                ONLY_FIRST = "z"

                # second group
                [[env]]
                # the stage that wins
                STAGE = "three" # stage two
                ONLY_SECOND = "b"

                [tools]
                node = "20"
            "#}
        );
    }

    #[tokio::test]
    async fn test_update_env_age_groups() {
        let (result, dump) = edit_env_file(".env-groups-age.mise.toml", ENV_GROUPS, |cf| {
            cf.update_env_age("STAGE", "ciphertext", None)
        })
        .await;
        result.unwrap();
        assert!(
            dump.contains(r#"STAGE = "one" # stage one"#),
            "the first group should be left alone: {dump}"
        );
        assert!(
            dump.contains(r#"STAGE = { age = "ciphertext" } # stage two"#),
            "the second group should hold the encrypted value: {dump}"
        );
    }

    /// The entries for `key` in `dump`, as mise loads them.
    fn loaded_env(dump: &str, key: &str) -> Vec<EnvDirective> {
        let doc = dump.parse::<DocumentMut>().unwrap();
        let entries = load_env(&doc).unwrap().0.into_iter();
        entries
            .filter(|entry| match entry {
                EnvDirective::Val(k, ..) | EnvDirective::Age { key: k, .. } => k == key,
                _ => false,
            })
            .collect()
    }

    /// `STAGE` has `tools = true` in the first group and is plain in the second. mise applies
    /// the first group's entry last, so `early` is the value it exports.
    const ENV_GROUPS_TOOLS: &str = indoc! {r#"
        [[env]]
        STAGE = { value = "early", tools = true } # after the tools load

        [[env]]
        STAGE = "late"
    "#};

    #[tokio::test]
    async fn test_update_env_groups_updates_the_tools_entry() {
        let (result, dump) = edit_env_file(".env-groups-tools.mise.toml", ENV_GROUPS_TOOLS, |cf| {
            cf.update_env("STAGE", "written")
        })
        .await;
        result.unwrap();
        assert_eq!(
            dump,
            indoc! {r#"
                [[env]]
                STAGE = { value = "written", tools = true } # after the tools load

                [[env]]
                STAGE = "late"
            "#}
        );
    }

    #[tokio::test]
    async fn test_update_env_groups_updates_the_last_tools_entry() {
        let contents = indoc! {r#"
            [[env]]
            STAGE = { value = "one", tools = true }

            [[env]]
            STAGE = { value = "two", tools = true }
            OTHER = "kept"

            [[env]]
            STAGE = "three"
        "#};
        let (result, dump) = edit_env_file(".env-groups-tools-last.mise.toml", contents, |cf| {
            cf.update_env("STAGE", "written")?;
            // no group sets it with `tools = true`: the last group that sets it, as before
            cf.update_env("OTHER", "plain")?;
            cf.update_env("NEW", "1")
        })
        .await;
        result.unwrap();
        assert_eq!(
            dump,
            indoc! {r#"
                [[env]]
                STAGE = { value = "one", tools = true }

                [[env]]
                STAGE = { value = "written", tools = true }
                OTHER = "plain"

                [[env]]
                STAGE = "three"
                NEW = "1"
            "#}
        );
    }

    #[tokio::test]
    async fn test_update_env_keeps_tools_in_a_single_table() {
        let contents = "[env]\nSTAGE = { value = \"one\", tools = true }\n";
        let (result, dump) = edit_env_file(".env-tools-single.mise.toml", contents, |cf| {
            cf.update_env("STAGE", "two")
        })
        .await;
        result.unwrap();
        assert_eq!(dump, "[env]\nSTAGE = { value = \"two\", tools = true }\n");
    }

    #[tokio::test]
    async fn test_update_env_age_groups_updates_the_tools_entry() {
        // every shape `mise set --age-encrypt` writes has to load as `tools = true`, and be
        // found as the entry to rewrite by the next edit
        for (format, written) in [
            (None, r#"{ age = "ciphertext", tools = true }"#),
            (
                Some(AgeFormat::Zstd),
                r#"{ age = { value = "ciphertext", format = "zstd", tools = true } }"#,
            ),
        ] {
            let (result, dump) =
                edit_env_file(".env-groups-tools-age.mise.toml", ENV_GROUPS_TOOLS, |cf| {
                    cf.update_env_age("STAGE", "ciphertext", format)
                })
                .await;
            result.unwrap();
            let rewritten = formatdoc! {r#"
                [[env]]
                STAGE = {written} # after the tools load

                [[env]]
                STAGE = "late"
            "#};
            assert_eq!(dump, rewritten);
            let loaded = loaded_env(&dump, "STAGE");
            assert!(
                matches!(&loaded[0], EnvDirective::Age { value, options, .. }
                    if value == "ciphertext" && options.tools),
                "the first group should load as an encrypted `tools = true` entry: {loaded:?}"
            );

            let (result, dump) =
                edit_env_file(".env-groups-tools-age.mise.toml", &rewritten, |cf| {
                    cf.update_env("STAGE", "written")
                })
                .await;
            result.unwrap();
            assert_eq!(
                dump,
                indoc! {r#"
                    [[env]]
                    STAGE = { value = "written", tools = true } # after the tools load

                    [[env]]
                    STAGE = "late"
                "#}
            );
        }
    }

    #[tokio::test]
    async fn test_remove_env_groups_removes_key_from_every_group() {
        let (result, dump) = edit_env_file(".env-groups-remove.mise.toml", ENV_GROUPS, |cf| {
            cf.remove_env("STAGE")?;
            cf.remove_env("NOT_SET")
        })
        .await;
        result.unwrap();
        assert_eq!(
            dump,
            indoc! {r#"
                # first group
                [[env]]
                ONLY_FIRST = "a"

                # second group
                [[env]]
                ONLY_SECOND = "b"

                [tools]
                node = "20"
            "#}
        );
    }

    #[tokio::test]
    async fn test_remove_env_nested_key() {
        let contents = indoc! {r#"
            [[env]]
            _.path = "./bin"
            _.file = ".env"
            STAGE = "one"

            [[env]]
            "dotted.name" = "x"
            KEEP = "y"

            # set by `mise set _.path=./scripts`
            [env._]
            path = "./scripts"
        "#};
        let (result, dump) = edit_env_file(".env-remove-nested.mise.toml", contents, |cf| {
            // removed from both groups; the second group's `_` table has nothing left
            cf.remove_env("_.path")?;
            // a key whose name holds a `.` is still removed
            cf.remove_env("dotted.name")?;
            // not a table, so there is nothing below it to remove
            cf.remove_env("STAGE.nested")
        })
        .await;
        result.unwrap();
        assert_eq!(
            dump,
            indoc! {r#"
                [[env]]
                _.file = ".env"
                STAGE = "one"

                [[env]]
                KEEP = "y"
            "#}
        );
    }

    /// A variable can be named with a `.`, next to a table the same dots would descend into.
    const ENV_EXACT_NAME: &str = indoc! {r#"
        [[env]]
        "FOO.value" = "literal" # exact
        FOO = { value = "keep", redact = true }

        [[env]]
        FOO = { value = "kept", redact = true }
    "#};

    #[tokio::test]
    async fn test_remove_env_exact_name_wins_over_nested_key() {
        let (result, dump) = edit_env_file(".env-remove-exact.mise.toml", ENV_EXACT_NAME, |cf| {
            cf.remove_env("FOO.value")
        })
        .await;
        result.unwrap();
        // `value` inside `FOO` stays, in the group that had the exact name and the one without
        assert_eq!(
            dump,
            indoc! {r#"
                [[env]]
                FOO = { value = "keep", redact = true }

                [[env]]
                FOO = { value = "kept", redact = true }
            "#}
        );
    }

    #[tokio::test]
    async fn test_update_env_exact_name_wins_over_nested_key() {
        let (result, dump) = edit_env_file(".env-update-exact.mise.toml", ENV_EXACT_NAME, |cf| {
            cf.update_env("FOO.value", "changed")
        })
        .await;
        result.unwrap();
        assert_eq!(
            dump,
            indoc! {r#"
                [[env]]
                "FOO.value" = "changed" # exact
                FOO = { value = "keep", redact = true }

                [[env]]
                FOO = { value = "kept", redact = true }
            "#}
        );
    }

    #[tokio::test]
    async fn test_remove_env_nested_key_inline() {
        let contents = "env = { _ = { path = \"./bin\", file = \".env\" }, A = \"1\" }\n";
        let (result, dump) = edit_env_file(".env-remove-nested-inline.mise.toml", contents, |cf| {
            cf.remove_env("_.file")
        })
        .await;
        result.unwrap();
        assert_eq!(dump, "env = { _ = { path = \"./bin\" }, A = \"1\" }\n");

        let (result, dump) = edit_env_file(".env-remove-nested-inline.mise.toml", &dump, |cf| {
            cf.remove_env("_.path")
        })
        .await;
        result.unwrap();
        assert_eq!(dump, "env = { A = \"1\" }\n");
    }

    #[tokio::test]
    async fn test_update_env_nested_key_in_groups() {
        let contents = indoc! {r#"
            [[env]]
            _.path = "./bin"

            [[env]]
            STAGE = "two"
        "#};
        let (result, dump) = edit_env_file(".env-groups-nested.mise.toml", contents, |cf| {
            // `_.path` is set in the first group, `_.file` in none
            cf.update_env("_.path", "./scripts")?;
            cf.update_env("_.file", ".env")
        })
        .await;
        result.unwrap();
        assert_eq!(
            dump,
            indoc! {r#"
                [[env]]
                _.path = "./scripts"

                [[env]]
                STAGE = "two"

                [env._]
                file = ".env"
            "#}
        );
    }

    #[tokio::test]
    async fn test_update_env_inline_table() {
        let contents = "env = { STAGE = \"one\" }\n";
        let (result, dump) = edit_env_file(".env-inline.mise.toml", contents, |cf| {
            cf.update_env("STAGE", "two")?;
            cf.update_env("NEW", "1")?;
            cf.remove_env("NEW")?;
            cf.update_env("OTHER", "2")?;
            cf.update_env("_.file", ".env")
        })
        .await;
        result.unwrap();
        assert_eq!(
            dump,
            "env = { STAGE = \"two\", OTHER = \"2\", _ = { file = \".env\" } }\n"
        );
    }

    #[tokio::test]
    async fn test_update_env_inline_groups() {
        let contents = "env = [{ STAGE = \"one\", A = \"a\" }, { STAGE = \"two\" }]\n";
        let (result, dump) = edit_env_file(".env-inline-groups.mise.toml", contents, |cf| {
            cf.update_env("STAGE", "three")?;
            cf.update_env("NEW", "1")?;
            cf.remove_env("A")
        })
        .await;
        result.unwrap();
        assert_eq!(
            dump,
            "env = [{ STAGE = \"one\" }, { STAGE = \"three\", NEW = \"1\" }]\n"
        );
    }

    #[tokio::test]
    async fn test_update_env_empty_list_is_an_error() {
        let (result, dump) = edit_env_file(".env-empty-list.mise.toml", "env = []\n", |cf| {
            cf.remove_env("STAGE")?;
            cf.update_env("STAGE", "one")
        })
        .await;
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains(".env-empty-list.mise.toml") && err.contains("empty list"),
            "the error should name the file and the problem: {err}"
        );
        assert_eq!(dump, "env = []\n");
    }

    #[tokio::test]
    async fn test_update_env_through_a_value_is_an_error() {
        let contents = "[[env]]\nSTAGE = \"one\"\n";
        let (result, dump) = edit_env_file(".env-not-a-table.mise.toml", contents, |cf| {
            cf.update_env("STAGE.nested", "x")
        })
        .await;
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains(".env-not-a-table.mise.toml") && err.contains("`STAGE` is not a table"),
            "the error should name the file and the key: {err}"
        );
        assert_eq!(dump, contents);
    }

    /// Each `FOO` loads as written, and stops loading once `value` is taken out or put in.
    const ENV_OPTIONS: &str = indoc! {r#"
        [[env]]
        FOO = { value = "one", tools = true }

        [[env]]
        BAR = { required = true }
    "#};

    #[tokio::test]
    async fn test_remove_env_that_leaves_env_unloadable_is_an_error() {
        let (result, dump) = edit_env_file(".env-unset-unloadable.mise.toml", ENV_OPTIONS, |cf| {
            cf.remove_env("FOO.value")
        })
        .await;
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("cannot unset FOO.value in")
                && err.contains(".env-unset-unloadable.mise.toml")
                && err.contains("'FOO' has no value"),
            "the error should name the key, the file and the problem: {err}"
        );
        assert_eq!(dump, ENV_OPTIONS);

        // an option can go: what is left still loads
        let (result, dump) = edit_env_file(".env-unset-unloadable.mise.toml", ENV_OPTIONS, |cf| {
            cf.remove_env("FOO.tools")
        })
        .await;
        result.unwrap();
        assert_eq!(
            dump,
            indoc! {r#"
                [[env]]
                FOO = { value = "one" }

                [[env]]
                BAR = { required = true }
            "#}
        );
    }

    #[tokio::test]
    async fn test_update_env_that_leaves_env_unloadable_is_an_error() {
        let (result, dump) = edit_env_file(".env-set-unloadable.mise.toml", ENV_OPTIONS, |cf| {
            cf.update_env("BAR.value", "x")
        })
        .await;
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("cannot set BAR.value in")
                && err.contains(".env-set-unloadable.mise.toml")
                && err.contains("cannot have both 'value' and 'required'"),
            "the error should name the key, the file and the problem: {err}"
        );
        assert_eq!(dump, ENV_OPTIONS);
    }

    #[tokio::test]
    async fn test_set_alias_preserves_comments() {
        // https://github.com/jdx/mise/discussions/4797
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".alias-comments.mise.toml");
        let node: BackendArg = "node".into();
        let contents = formatdoc! {r#"
            [tool_alias.{node}.versions]
            # keep this comment
            lts = "20" # keep me
            "#};
        file::write(&p, contents).unwrap();
        let mut cf = MiseToml::from_file(&p).unwrap();
        cf.set_alias(&node, "lts", "22").unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains("# keep this comment"),
            "comment above the alias should survive: {dump}"
        );
        assert!(
            dump.contains(r#"lts = "22" # keep me"#),
            "comment after the alias should survive: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_set_shell_alias_preserves_comments() {
        // https://github.com/jdx/mise/discussions/4797
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".shell-alias.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [shell_alias]
            # keep this comment
            ll = "ls -l" # keep me
            "#},
        )
        .unwrap();
        let mut cf = MiseToml::from_file(&p).unwrap();
        cf.set_shell_alias("ll", "ls -la").unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains("# keep this comment"),
            "comment above the shell alias should survive: {dump}"
        );
        assert!(
            dump.contains(r#"ll = "ls -la" # keep me"#),
            "comment after the shell alias should survive: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_update_bootstrap_package_preserves_comments() {
        // https://github.com/jdx/mise/discussions/4797
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".bootstrap-comments.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [bootstrap.packages]
            # keep this comment
            "apt:curl" = "8.5.0" # keep me
            "#},
        )
        .unwrap();
        let mut cf = MiseToml::from_file(&p).unwrap();
        cf.update_bootstrap_package("apt:curl", "8.6.0").unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains("# keep this comment"),
            "comment above the package should survive: {dump}"
        );
        assert!(
            dump.contains(r#""apt:curl" = "8.6.0" # keep me"#),
            "comment after the package version should survive: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_update_bootstrap_brew_tap_preserves_comments() {
        // https://github.com/jdx/mise/discussions/4797
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".brew-tap-comments.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [bootstrap.brew.taps]
            # keep this comment
            "acme/tools" = "https://example.com/old.git" # keep me
            "#},
        )
        .unwrap();
        let mut cf = MiseToml::from_file(&p).unwrap();
        cf.update_bootstrap_brew_tap("acme/tools", "https://example.com/new.git")
            .unwrap();

        let dump = cf.dump().unwrap();
        assert!(
            dump.contains("# keep this comment"),
            "comment above the tap should survive: {dump}"
        );
        assert!(
            dump.contains(r#""acme/tools" = "https://example.com/new.git" # keep me"#),
            "comment after the tap url should survive: {dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_omits_empty_os() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".replace-empty-os.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            dummy = "1.0.0"
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let dummy = "dummy".into();
        let options = ToolVersionOptions {
            core: CoreToolOptions {
                os: Some(vec![]),
                ..Default::default()
            },
            ..Default::default()
        };

        cf.replace_versions(
            &dummy,
            vec![
                ToolRequest::new_with_options(
                    Arc::new("dummy".into()),
                    "1.0.1",
                    options,
                    ToolSource::Unknown,
                )
                .unwrap(),
            ],
        )
        .unwrap();

        let dump = cf.dump().unwrap();
        assert!(dump.contains(r#"dummy = "1.0.1""#));
        assert!(!dump.contains("os"), "empty os should not be written back");
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_keeps_scalar_option_types() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".replace-scalar-opts.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            dummy = {{ version = "1.0.0", flag = true, count = 3, name = "true" }}
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let dummy = "dummy".into();
        let mut options = ToolVersionOptions::default();
        for (k, v) in [("flag", "true"), ("count", "3"), ("name", "true")] {
            options
                .insert_option(k.to_string(), toml::Value::String(v.to_string()))
                .unwrap();
        }

        cf.replace_versions(
            &dummy,
            vec![
                ToolRequest::new_with_options(
                    Arc::new("dummy".into()),
                    "1.0.1",
                    options,
                    ToolSource::Unknown,
                )
                .unwrap(),
            ],
        )
        .unwrap();

        let dump = cf.dump().unwrap();
        assert!(dump.contains("flag = true"), "{dump}");
        assert!(dump.contains("count = 3"), "{dump}");
        assert!(dump.contains(r#"name = "true""#), "{dump}");
        file::remove_file(&p).unwrap();
    }

    fn string_options(pairs: &[(&str, &str)]) -> ToolVersionOptions {
        let mut options = ToolVersionOptions::default();
        for (k, v) in pairs {
            options
                .insert_option((*k).to_string(), toml::Value::String((*v).to_string()))
                .unwrap();
        }
        options
    }

    fn request(version: &str, options: ToolVersionOptions) -> ToolRequest {
        ToolRequest::new_with_options(
            Arc::new("dummy".into()),
            version,
            options,
            ToolSource::Unknown,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn test_replace_versions_scalar_options_stay_with_their_array_entry() {
        let _config = Config::get().await.unwrap();
        let p = CWD
            .as_ref()
            .unwrap()
            .join(".replace-array-scalars.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            dummy = [{{ version = "1", flag = true, count = 1_000 }}, {{ version = "2", flag = "true", count = 2 }}]
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        cf.replace_versions(
            &"dummy".into(),
            vec![
                request("1", string_options(&[("flag", "true"), ("count", "1000")])),
                request("2", string_options(&[("flag", "true"), ("count", "2")])),
            ],
        )
        .unwrap();
        let dump = cf.dump().unwrap();
        assert!(dump.contains("flag = true, count = 1_000"), "{dump}");
        assert!(dump.contains(r#"flag = "true", count = 2"#), "{dump}");
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_duplicate_versions_do_not_share_scalars() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".replace-dup-scalars.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            dummy = [{{ version = "1", count = 1 }}, {{ version = "1", count = "1" }}, {{ version = "2" }}]
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        cf.replace_versions(
            &"dummy".into(),
            vec![
                request("1", string_options(&[("count", "1")])),
                request("1", string_options(&[("count", "1")])),
            ],
        )
        .unwrap();
        let dump = cf.dump().unwrap();
        assert!(!dump.contains(r#"count = "1", count"#), "{dump}");
        assert_eq!(dump.matches("count = 1").count(), 0, "{dump}");
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_repeated_new_version_uses_position() {
        let _config = Config::get().await.unwrap();
        let p = CWD
            .as_ref()
            .unwrap()
            .join(".replace-repeat-scalars.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            dummy = [{{ version = "1", count = 1 }}, {{ version = "2", count = "1" }}]
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        cf.replace_versions(
            &"dummy".into(),
            vec![
                request("1", string_options(&[("count", "1")])),
                request("1", string_options(&[("count", "1")])),
            ],
        )
        .unwrap();
        let dump = cf.dump().unwrap();
        assert!(
            dump.contains(r#"{ version = "1", count = 1 }, { version = "1", count = "1" }"#),
            "{dump}"
        );
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_mixed_array_keeps_scalar_options() {
        let _config = Config::get().await.unwrap();
        let p = CWD
            .as_ref()
            .unwrap()
            .join(".replace-mixed-scalars.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            dummy = ["1", {{ version = "2", compile = true }}]
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        cf.replace_versions(
            &"dummy".into(),
            vec![
                request("1.1", ToolVersionOptions::default()),
                request("2.1", string_options(&[("compile", "true")])),
            ],
        )
        .unwrap();
        let dump = cf.dump().unwrap();
        assert!(dump.contains("compile = true"), "{dump}");
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_keeps_exponent_float_spelling() {
        let _config = Config::get().await.unwrap();
        let p = CWD
            .as_ref()
            .unwrap()
            .join(".replace-float-scalars.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools]
            dummy = {{ version = "1.0.0", ratio = 1e3 }}
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        cf.replace_versions(
            &"dummy".into(),
            vec![request("1.0.1", string_options(&[("ratio", "1000.0")]))],
        )
        .unwrap();
        let dump = cf.dump().unwrap();
        assert!(dump.contains("ratio = 1e3"), "{dump}");
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_replace_versions_standard_table_keeps_scalar_options() {
        let _config = Config::get().await.unwrap();
        let p = CWD
            .as_ref()
            .unwrap()
            .join(".replace-table-scalars.mise.toml");
        file::write(
            &p,
            formatdoc! {r#"
            [tools.dummy]
            version = "1.0.0"
            flag = true
            "#},
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        cf.replace_versions(
            &"dummy".into(),
            vec![request("1.0.1", string_options(&[("flag", "true")]))],
        )
        .unwrap();
        let dump = cf.dump().unwrap();
        assert!(dump.contains("flag = true"), "{dump}");
        file::remove_file(&p).unwrap();
    }

    #[tokio::test]
    async fn test_bootstrap_linux_systemd_units() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test.mise.toml");
        file::write(
            &p,
            r#"
        [bootstrap.linux.systemd.units.my-sync]
        description = "sync files"
        after = ["network-online.target"]
        wants = ["network-online.target"]
        requires = ["credentials.service"]
        exec_start = "~/.local/bin/my-sync --watch"
        type = "oneshot"
        remain_after_exit = true
        exec_stop = "~/.local/bin/my-sync --stop"
        timeout_start_sec = "120"
        timeout_stop_sec = "30"
        no_new_privileges = true
        private_tmp = true
        environment = { PATH = "/usr/bin:/bin" }
        environment_file = ["-%h/.config/my-sync.env"]
        nice = 10
        umask = "0007"
        working_directory = "~"
        restart = "on-failure"
        restart_sec = "5s"
        standard_output = "append:%h/.local/state/my-sync.log"
        wanted_by = ["default.target"]

        [bootstrap.linux.systemd.units.my-sync-timer]
        on_boot_sec = "2min"
        on_unit_active_sec = "10min"
        on_unit_inactive_sec = "5min"
        on_calendar = "hourly"
        randomized_delay_sec = "30s"
        accuracy_sec = "1s"
        persistent = true
        unit = "dev.mise.my-sync.service"
        "#,
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let system = cf.bootstrap_config().unwrap();
        let unit = system.linux.systemd.units.get("my-sync").unwrap();
        assert_eq!(unit.description.as_deref(), Some("sync files"));
        assert_eq!(unit.after, vec!["network-online.target"]);
        assert_eq!(unit.wants, vec!["network-online.target"]);
        assert_eq!(unit.requires, vec!["credentials.service"]);
        assert_eq!(
            unit.exec_start.as_deref(),
            Some("~/.local/bin/my-sync --watch")
        );
        assert_eq!(unit.service_type.as_deref(), Some("oneshot"));
        assert_eq!(unit.remain_after_exit, Some(true));
        assert_eq!(
            unit.exec_stop.as_deref(),
            Some("~/.local/bin/my-sync --stop")
        );
        assert_eq!(unit.timeout_start_sec.as_deref(), Some("120"));
        assert_eq!(unit.timeout_stop_sec.as_deref(), Some("30"));
        assert_eq!(unit.no_new_privileges, Some(true));
        assert_eq!(unit.private_tmp, Some(true));
        assert_eq!(
            unit.environment.get("PATH").map(String::as_str),
            Some("/usr/bin:/bin")
        );
        assert_eq!(unit.environment_file, vec!["-%h/.config/my-sync.env"]);
        assert_eq!(unit.nice, Some(10));
        assert_eq!(unit.umask.as_deref(), Some("0007"));
        assert_eq!(unit.working_directory.as_deref(), Some("~"));
        assert_eq!(unit.restart.as_deref(), Some("on-failure"));
        assert_eq!(unit.restart_sec.as_deref(), Some("5s"));
        assert_eq!(
            unit.standard_output.as_deref(),
            Some("append:%h/.local/state/my-sync.log")
        );
        assert_eq!(
            unit.wanted_by.as_deref(),
            Some(["default.target".to_string()].as_slice())
        );
        let timer = system.linux.systemd.units.get("my-sync-timer").unwrap();
        assert_eq!(timer.on_boot_sec.as_deref(), Some("2min"));
        assert_eq!(timer.on_unit_active_sec.as_deref(), Some("10min"));
        assert_eq!(timer.on_unit_inactive_sec.as_deref(), Some("5min"));
        assert_eq!(timer.on_calendar.as_deref(), Some("hourly"));
        assert_eq!(timer.randomized_delay_sec.as_deref(), Some("30s"));
        assert_eq!(timer.accuracy_sec.as_deref(), Some("1s"));
        assert_eq!(timer.persistent, Some(true));
        assert_eq!(timer.unit.as_deref(), Some("dev.mise.my-sync.service"));
        file::remove_file(&p).unwrap();
    }

    // Not Linux-only: every platform parses the section, so a shared config is checked anywhere.
    #[tokio::test]
    async fn test_bootstrap_linux_firewall() {
        let _config = Config::get().await.unwrap();
        let p = CWD.as_ref().unwrap().join(".test-firewall.mise.toml");
        file::write(
            &p,
            r#"
        [bootstrap.linux.firewall]
        backend = "nftables"
        state = "enabled"
        default_incoming = "deny"
        default_outgoing = "allow"
        exclusive = false

        [[bootstrap.linux.firewall.rules]]
        name = "https"
        port = 443
        protocol = "tcp"
        action = "allow"

        [[bootstrap.linux.firewall.rules]]
        name = "admin"
        port = "2200-2205"
        protocol = "tcp"
        source = "203.0.113.0/24"
        interface = "eth0"
        action = "allow"
        "#,
        )
        .unwrap();
        let cf = MiseToml::from_file(&p).unwrap();
        let firewall = cf.bootstrap_config().unwrap().linux.firewall.unwrap();
        assert_eq!(
            firewall.backend,
            Some(mise_config::firewall::FirewallBackend::Nftables)
        );
        assert_eq!(firewall.rules.len(), 2);
        assert_eq!(firewall.rules[0].name, "https");
        assert!(matches!(
            firewall.rules[0].port,
            Some(mise_config::firewall::FirewallPortToml::Single(443))
        ));
        assert!(matches!(
            firewall.rules[1].port,
            Some(mise_config::firewall::FirewallPortToml::Range(ref range))
                if range == "2200-2205"
        ));
        assert_eq!(firewall.rules[1].source.as_deref(), Some("203.0.113.0/24"));
        assert_eq!(firewall.rules[1].interface.as_deref(), Some("eth0"));
        file::remove_file(&p).unwrap();
    }
}
