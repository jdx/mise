//! Writing `[tools]` entries back into the document, as `mise use` and `mise upgrade --bump`
//! do, keeping how each entry was written.

use indexmap::IndexMap;
use itertools::Itertools;
use std::collections::HashMap;
use toml_edit::{Array, InlineTable, Item, Key, Value, value};

use crate::args::BackendArg;
use crate::config::config_file::ToolOptionTemplate;
use crate::toolset::{ToolRequest, ToolVersionOptions};

use super::MiseTomlToolList;
use super::edit::{get_key_with_decor, get_key_with_decor_from, get_value_decor, set_value_decor};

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
pub(super) fn written_scalar_options(item: Option<&Item>) -> Vec<(Option<String>, WrittenScalars)> {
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
pub(super) fn scalars_for<'a>(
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
pub(super) fn option_value_to_edit(
    key: &str,
    value: &toml::Value,
    written: Option<&WrittenScalars>,
) -> Value {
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

pub(super) fn insert_core_options(table: &mut InlineTable, options: ToolVersionOptions) {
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
pub(super) fn restore_option_templates(
    request: &mut ToolRequest,
    templates: &[ToolOptionTemplate],
) {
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

pub(super) fn update_standard_tool_table(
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

pub(super) fn replace_tool_entries_preserving_position(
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

pub(super) fn is_tools_sorted(tools: &IndexMap<BackendArg, MiseTomlToolList>) -> bool {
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
