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
mod tests;
