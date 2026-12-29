//! Writing `[tools]` entries back into the document, as `mise use` and `mise upgrade --bump`
//! do, keeping how each entry was written.

use indexmap::IndexMap;
use itertools::Itertools;
use std::collections::HashMap;
use toml_edit::{Array, InlineTable, Item, Key, Value, value};

use crate::args::BackendArg;
use crate::config::config_file::{ToolOptionTemplate, ensure_versions_are_not_templates};
use crate::config::{Settings, SettingsExt};
use crate::file::display_path;
use crate::registry::REGISTRY;
use crate::toolset::{ToolRequest, ToolVersionOptions};
use toml_edit::table;

use super::edit::{
    get_key_with_decor, get_key_with_decor_from, get_value_decor, set_value_decor, tool_keys_for,
};
use super::unlent_templates::drop_unlent_templates;
use super::{MiseToml, MiseTomlTool, MiseTomlToolList};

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

/// Whether two values are the same data, however each is laid out.
fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::String(a), Value::String(b)) => a.value() == b.value(),
        (Value::Integer(a), Value::Integer(b)) => a.value() == b.value(),
        (Value::Float(a), Value::Float(b)) => a.value().to_bits() == b.value().to_bits(),
        (Value::Boolean(a), Value::Boolean(b)) => a.value() == b.value(),
        (Value::Datetime(a), Value::Datetime(b)) => a.value() == b.value(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(a, b)| same_value(a, b))
        }
        (Value::InlineTable(a), Value::InlineTable(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, a)| b.get(k).is_some_and(|b| same_value(a, b)))
        }
        _ => false,
    }
}

/// [`same_value`] for an item of a `[tools.<name>]` table, which may be a sub-table.
fn same_item(item: &Item, value: &Value) -> bool {
    match (item, value) {
        (Item::Value(item), _) => same_value(item, value),
        (Item::Table(t), Value::InlineTable(v)) => {
            t.len() == v.len()
                && t.iter()
                    .all(|(k, item)| v.get(k).is_some_and(|v| same_item(item, v)))
        }
        _ => false,
    }
}

/// An entry's options as mise would write them from scratch. For the options an entry was loaded
/// with, this says what the file means where it spells it another way (`os = "linux"`).
fn options_as_written(options: Option<&ToolVersionOptions>) -> InlineTable {
    let mut table = InlineTable::new();
    if let Some(options) = options {
        for (k, v) in &options.opts {
            table.insert(k, toml_value_to_edit(v.clone()));
        }
        insert_core_options(&mut table, options.clone());
    }
    table
}

/// Whether `new` is the value `old` holds, so writing it would only reformat it.
fn is_unchanged(old: &InlineTable, key: &str, new: &Value) -> bool {
    old.get(key).is_some_and(|old| same_value(old, new))
}

/// Whether the entry was loaded with this value for the `install_env` variable.
fn is_unchanged_env(old: &InlineTable, name: &str, new: &Value) -> bool {
    old.get("install_env")
        .and_then(Value::as_inline_table)
        .is_some_and(|env| is_unchanged(env, name, new))
}

/// Give each variable of `fresh.install_env` that the file spells as a flat
/// `"install_env.NAME"` key that spelling too. It stays in the nested table only
/// when the file has it there as well: either spelling can be the one mise reads,
/// so both get a changed value. An unchanged variable keeps what each spelling says.
fn keep_flat_install_env(entry: &InlineTable, fresh: &mut InlineTable, old: &InlineTable) {
    let Some(Value::InlineTable(mut env)) = fresh.remove("install_env") else {
        return;
    };
    let nested = entry.get("install_env").and_then(Value::as_inline_table);
    for (key, written) in entry.iter() {
        let Some(name) = key.strip_prefix("install_env.") else {
            continue;
        };
        let Some(value) = env.get(name).cloned() else {
            continue;
        };
        let unchanged = is_unchanged_env(old, name, &value);
        match nested.and_then(|nested| nested.get(name)) {
            Some(shadowed) if unchanged => {
                env.insert(name, shadowed.clone());
            }
            Some(_) => {}
            None => {
                env.remove(name);
            }
        }
        fresh.insert(key, if unchanged { written.clone() } else { value });
    }
    if !env.is_empty() {
        fresh.insert("install_env", env.into());
    }
}

/// Write `fresh`, a newly built entry for `request`, into the inline table the file already has,
/// touching only the values that differ so that layout, key order and comments survive.
fn merge_inline_entry(
    mut entry: InlineTable,
    mut fresh: InlineTable,
    request: &ToolRequest,
    old: &InlineTable,
) -> InlineTable {
    let (selector, selector_value) = tool_request_selector(request);
    fresh.remove("version");
    keep_flat_install_env(&entry, &mut fresh, old);
    let existing_selector = TOOL_SELECTOR_KEYS
        .iter()
        .find(|key| entry.contains_key(key))
        .copied();
    let mut merged = InlineTable::new();
    *merged.decor_mut() = entry.decor().clone();
    merged.set_dotted(entry.is_dotted());
    let trailing_comma = entry.trailing_comma();
    merged.set_trailing(entry.trailing().clone());
    let names = entry.iter().map(|(k, _)| k.to_string()).collect_vec();
    // the space before the closing brace belongs to whichever value comes last
    let last_name = names.last().cloned().unwrap_or_default();
    let closing = entry
        .iter()
        .last()
        .and_then(|(_, v)| v.decor().suffix().cloned());
    for name in names {
        let Some((key, value)) = entry.remove_entry(&name) else {
            continue;
        };
        if Some(name.as_str()) == existing_selector {
            let mut new = Value::from(selector_value.clone());
            *new.decor_mut() = value.decor().clone();
            let key = if name == selector {
                key
            } else {
                Key::from(selector)
                    .with_leaf_decor(key.leaf_decor().clone())
                    .with_dotted_decor(key.dotted_decor().clone())
            };
            merged.insert_formatted(&key, new);
        } else if TOOL_SELECTOR_KEYS.contains(&name.as_str()) {
            continue;
        } else if let Some(mut new) = fresh.remove(&name) {
            if same_value(&value, &new) || is_unchanged(old, &name, &new) {
                merged.insert_formatted(&key, value);
            } else {
                *new.decor_mut() = value.decor().clone();
                merged.insert_formatted(&key, new);
            }
        }
    }
    let last_was_dropped =
        !merged.contains_key(&last_name) && !TOOL_SELECTOR_KEYS.contains(&last_name.as_str());
    if let (true, Some(closing), Some((_, last))) =
        (last_was_dropped, closing, merged.iter_mut().last())
    {
        last.decor_mut().set_suffix(closing);
    }
    for (key, value) in fresh.iter() {
        if is_unchanged(old, key, value) {
            continue;
        }
        let mut value = value.clone();
        // the space before the closing brace belongs to the last value, so it moves along
        if let Some((_, last)) = merged.iter_mut().last() {
            let suffix = last.decor().suffix().cloned().unwrap_or_default();
            last.decor_mut().set_suffix("");
            value.decor_mut().set_prefix(" ");
            value.decor_mut().set_suffix(suffix);
        }
        merged.insert(key, value);
    }
    merged.set_trailing_comma(trailing_comma);
    merged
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

fn update_install_env_table(
    table: &mut toml_edit::Table,
    options: &ToolVersionOptions,
    old: &InlineTable,
) {
    // a variable the table spells as a flat `"install_env.NAME"` key stays one, and is
    // written to the nested table too only when it is already there
    let in_nested: Vec<String> = table
        .get("install_env")
        .and_then(Item::as_table_like)
        .map(|env| env.iter().map(|(name, _)| name.to_string()).collect())
        .unwrap_or_default();
    let mut nested = options.install_env.clone();
    nested.retain(|name, env_value| {
        let flat = format!("install_env.{name}");
        let Some(item) = table.get(&flat) else {
            return true;
        };
        let new = Value::from(env_value.clone());
        if !same_item(item, &new) && !is_unchanged_env(old, name, &new) {
            insert_table_item_preserving_decor(table, &flat, Item::Value(new));
        }
        in_nested.contains(name)
    });
    if nested.is_empty() {
        return;
    }

    match table.get_mut("install_env") {
        Some(Item::Table(env)) => {
            for (key, env_value) in &nested {
                let new = Value::from(env_value.clone());
                if env.get(key).is_some_and(|item| same_item(item, &new))
                    || (env.contains_key(key) && is_unchanged_env(old, key, &new))
                {
                    continue;
                }
                insert_table_item_preserving_decor(env, key, value(env_value.clone()));
            }
        }
        Some(Item::Value(Value::InlineTable(env))) => {
            for (key, env_value) in &nested {
                let new = Value::from(env_value.clone());
                if is_unchanged(env, key, &new)
                    || (env.contains_key(key) && is_unchanged_env(old, key, &new))
                {
                    continue;
                }
                insert_inline_value_preserving_decor(env, key, new);
            }
        }
        _ => {
            let mut env = InlineTable::new();
            for (key, env_value) in &nested {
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

fn update_explicit_tool_options(
    table: &mut toml_edit::Table,
    options: &ToolVersionOptions,
    old: &InlineTable,
) {
    let written = scalars_of(table.iter().filter_map(|(k, v)| Some((k, v.as_value()?))));
    let mut new = options_as_written(Some(options));
    for (key, value) in &options.opts {
        new.insert(key, option_value_to_edit(key, value, Some(&written)));
    }
    // updated key by key below
    new.remove("install_env");
    for (key, value) in new.iter() {
        if table.get(key).is_some_and(|item| same_item(item, value))
            || (table.contains_key(key) && is_unchanged(old, key, value))
        {
            continue;
        }
        insert_table_item_preserving_decor(table, key, Item::Value(value.clone()));
    }
    update_install_env_table(table, options, old);
}

fn update_standard_tool_table(
    table: &mut toml_edit::Table,
    request: &ToolRequest,
    explicit_options: Option<&ToolVersionOptions>,
    old: &InlineTable,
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
        update_explicit_tool_options(table, options, old);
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

impl MiseToml {
    /// `ConfigFile::remove_tool` for a `mise.toml`: drops every key in `[tools]` that names `fa`.
    pub(super) fn remove_tool_entry(&self, fa: &BackendArg) -> jdx_err::Result<()> {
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

    /// `ConfigFile::replace_versions` for a `mise.toml`: writes `versions` as the `[tools]`
    /// entry for `ba`.
    pub(super) fn write_tool_versions(
        &self,
        ba: &BackendArg,
        mut versions: Vec<ToolRequest>,
    ) -> jdx_err::Result<()> {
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
        // what each entry the file has now was loaded with, to tell which options changed
        let old_options: Vec<InlineTable> = existing
            .0
            .iter()
            .map(|tool| options_as_written(tool.options.as_ref()))
            .collect();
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
        let existing_inline = tools
            .get(&effective)
            .and_then(Item::as_inline_table)
            .cloned();
        let old_entry_options =
            |i: usize| old_options.get(i).cloned().unwrap_or_else(InlineTable::new);
        let existing_arr = tools
            .get(&effective)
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
            update_standard_tool_table(
                &mut table,
                &versions[0],
                Some(&explicit_options),
                &old_entry_options(0),
            );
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
            let mut item = if existing_inline.is_none() && output_empty_opts(&options) {
                value(versions[0].version())
            } else {
                let mut table = InlineTable::new();
                table.insert("version", versions[0].version().into());
                let scalars = scalars_for(&written_scalars, 0, 1, &versions[0].version(), false);
                for (k, v) in &options.opts {
                    table.insert(k, option_value_to_edit(k, v, scalars));
                }
                insert_core_options(&mut table, options);
                if let Some(entry) = existing_inline {
                    table = merge_inline_entry(entry, table, &versions[0], &old_entry_options(0));
                }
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
                let slot_table = reusing
                    .then(|| arr.get(i).and_then(Value::as_inline_table).cloned())
                    .flatten();
                let val: Value = if slot_table.is_none() && output_empty_opts(&tr.options()) {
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
                    if let Some(entry) = slot_table {
                        table = merge_inline_entry(entry, table, &tr, &old_entry_options(i));
                    }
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
}
