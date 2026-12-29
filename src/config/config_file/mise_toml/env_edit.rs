//! Editing `[env]` in a `mise.toml`, as `mise set` and `mise unset` do.

use jdx_err::{WrapErr, bail, err};
use serde::Deserialize;
use std::path::Path;
use toml_edit::{DocumentMut, Entry, InlineTable, Item, Key, TableLike, Value, table};

use crate::config::env_directive::AgeFormat;
use crate::file::display_path;

use super::edit::set_value_decor;
use super::{EnvList, MiseToml};

impl MiseToml {
    pub fn update_env<V: Into<Value>>(&mut self, key: &str, value: V) -> jdx_err::Result<()> {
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
    fn set_env_item(&mut self, key: &str, item: Item) -> jdx_err::Result<()> {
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
                err!(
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

    pub fn update_env_age(
        &mut self,
        key: &str,
        value: &str,
        format: Option<AgeFormat>,
    ) -> jdx_err::Result<()> {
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
    pub fn remove_env(&mut self, key: &str) -> jdx_err::Result<()> {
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
pub(super) fn load_env(doc: &DocumentMut) -> Result<EnvList, toml::de::Error> {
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
fn env_tables_mut<'a>(doc: &'a mut DocumentMut, path: &Path) -> jdx_err::Result<Vec<EnvTable<'a>>> {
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
