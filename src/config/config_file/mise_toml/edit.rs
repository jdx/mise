//! Editing the TOML document of a `mise.toml`: aliases, shell aliases, skills and `[bootstrap]`
//! entries, keeping the comments and layout around what changes.

use jdx_err::err;
use once_cell::sync::OnceCell;
use std::sync::MutexGuard;
#[cfg(unix)]
use toml_edit::Array;
use toml_edit::{DocumentMut, InlineTable, Item, Key, Value, table, value};

use crate::args::BackendArg;
use crate::backend::unalias_backend;
use crate::file;
use mise_config::packages::PackageTomlConfig;

use super::MiseToml;

impl MiseToml {
    pub(super) fn doc(&self) -> jdx_err::Result<DocumentMut> {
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

    pub(super) fn doc_mut(&self) -> jdx_err::Result<MutexGuard<'_, OnceCell<DocumentMut>>> {
        self.doc()?;
        Ok(self.doc.lock().unwrap())
    }

    pub fn set_backend_alias(&mut self, fa: &BackendArg, to: &str) -> jdx_err::Result<()> {
        let mut doc = self.doc_mut()?;
        let aliases = doc
            .get_mut()
            .unwrap()
            .entry("tool_alias")
            .or_insert_with(table)
            .as_table_like_mut()
            .unwrap();
        // Keep the other keys of an entry written as a table.
        match aliases.get_mut(&fa.short) {
            Some(alias) if alias.is_table_like() => {
                insert_preserving_decor(alias, "backend", value(to));
            }
            _ => {
                aliases.insert(&fa.short, value(to));
            }
        }
        Ok(())
    }

    pub fn set_alias(&mut self, fa: &BackendArg, from: &str, to: &str) -> jdx_err::Result<()> {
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

    pub fn remove_backend_alias(&mut self, fa: &BackendArg) -> jdx_err::Result<()> {
        let mut doc = self.doc_mut()?;
        let doc = doc.get_mut().unwrap();
        // Remove from both tool_alias and deprecated alias sections
        for section in ["tool_alias", "alias"] {
            if let Some(aliases) = doc.get_mut(section).and_then(|v| v.as_table_like_mut()) {
                aliases.remove(&fa.short);
                if aliases.is_empty() {
                    doc.as_table_mut().remove(section);
                }
            }
        }
        Ok(())
    }

    pub fn remove_alias(&mut self, fa: &BackendArg, from: &str) -> jdx_err::Result<()> {
        // Remove from both tool_alias and deprecated alias in memory
        for alias_map in [&mut self.tool_alias, &mut self.alias] {
            if let Some(aliases) = alias_map.get_mut(&fa.short) {
                aliases.versions.shift_remove(from);
                if aliases.versions.is_empty()
                    && aliases.backend.is_none()
                    && aliases.metadata.is_empty()
                {
                    alias_map.shift_remove(&fa.short);
                }
            }
        }
        let mut doc = self.doc_mut()?;
        let doc = doc.get_mut().unwrap();
        // Remove from both tool_alias and deprecated alias sections in doc
        for section in ["tool_alias", "alias"] {
            if let Some(aliases) = doc.get_mut(section).and_then(|v| v.as_table_like_mut()) {
                if let Some(alias) = aliases
                    .get_mut(&fa.to_string())
                    .and_then(|v| v.as_table_like_mut())
                {
                    if let Some(versions) = alias
                        .get_mut("versions")
                        .and_then(|v| v.as_table_like_mut())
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

    pub fn set_shell_alias(&mut self, name: &str, command: &str) -> jdx_err::Result<()> {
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
    ) -> jdx_err::Result<()> {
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
                .ok_or_else(|| err!("`skills` is not a table"))?;
            let entry = skills.entry(&name).or_insert_with(|| {
                if inline {
                    value(InlineTable::new())
                } else {
                    table()
                }
            });
            let entry = entry
                .as_table_like_mut()
                .ok_or_else(|| err!("`skills.{name}` is not a table"))?;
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

    /// Set the `version` of `[skills.<name>]`, keeping the comment after it.
    /// Returns whether the entry has a `version` to set.
    pub fn set_skill_version(&mut self, name: &str, version: &str) -> jdx_err::Result<bool> {
        let Some(decl) = self.skills.get_mut(name).filter(|d| d.version.is_some()) else {
            return Ok(false);
        };
        decl.version = Some(version.to_string());
        let name = name.to_string();
        let version = version.to_string();
        self.edit_doc(move |doc| {
            let old = doc
                .get_mut("skills")
                .and_then(Item::as_table_like_mut)
                .and_then(|skills| skills.get_mut(&name))
                .and_then(Item::as_table_like_mut)
                .and_then(|entry| entry.get_mut("version"))
                .and_then(Item::as_value_mut)
                .ok_or_else(|| err!("`skills.{name}.version` is not a string"))?;
            let decor = old.decor().clone();
            *old = version.into();
            *old.decor_mut() = decor;
            Ok(())
        })?;
        Ok(true)
    }

    /// Replace `old` with `version` as the version of the
    /// `[bootstrap.plugins]` entry `name`. Returns whether it had `old`.
    pub fn set_bootstrap_plugin_version(
        &mut self,
        name: &str,
        old: &str,
        version: &str,
    ) -> jdx_err::Result<bool> {
        let mut found = false;
        self.edit_doc(|doc| {
            let value = doc
                .get_mut("bootstrap")
                .and_then(Item::as_table_like_mut)
                .and_then(|bootstrap| bootstrap.get_mut("plugins"))
                .and_then(Item::as_table_like_mut)
                .and_then(|plugins| plugins.get_mut(name))
                .and_then(Item::as_table_like_mut)
                .and_then(|plugin| plugin.get_mut("version"))
                .and_then(Item::as_value_mut)
                .filter(|value| value.as_str() == Some(old));
            if let Some(value) = value {
                let decor = value.decor().clone();
                *value = version.into();
                *value.decor_mut() = decor;
                found = true;
            }
            Ok(())
        })?;
        Ok(found)
    }

    /// Remove `[skills.<name>]`, and `[skills]` when that leaves it empty.
    /// Returns whether there was an entry.
    pub fn remove_skill(&mut self, name: &str) -> jdx_err::Result<bool> {
        let had = self.skills.shift_remove(name).is_some();
        let name = name.to_string();
        self.edit_doc(move |doc| {
            let Some(skills) = doc.get_mut("skills") else {
                return Ok(());
            };
            let skills = skills
                .as_table_like_mut()
                .ok_or_else(|| err!("`skills` is not a table"))?;
            skills.remove(&name);
            if skills.is_empty() {
                doc.remove("skills");
            }
            Ok(())
        })?;
        Ok(had)
    }

    pub fn remove_shell_alias(&mut self, name: &str) -> jdx_err::Result<()> {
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

    /// Runs `edit` on a copy of the document and keeps the copy only when `edit` succeeds, so
    /// an edit that fails part way changes nothing.
    pub(super) fn edit_doc(
        &self,
        edit: impl FnOnce(&mut DocumentMut) -> jdx_err::Result<()>,
    ) -> jdx_err::Result<()> {
        let mut doc = self.doc_mut()?;
        let doc = doc.get_mut().unwrap();
        let mut edited = doc.clone();
        edit(&mut edited)?;
        *doc = edited;
        Ok(())
    }

    /// Set `[bootstrap.packages]."<manager>:<package>" = "<version>"`,
    /// creating the tables as needed ("latest" means no pin)
    pub fn update_bootstrap_package(&mut self, spec: &str, version: &str) -> jdx_err::Result<()> {
        let packages = &mut self.bootstrap.get_or_insert_with(Default::default).packages;
        let (preserve_options, reset_absent) = match packages.get_mut(spec) {
            // writing a package replaces a `skip = true` entry
            Some(PackageTomlConfig::Options(options)) if !options.skip => {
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
    ) -> jdx_err::Result<()> {
        let is_missing = self
            .bootstrap
            .as_ref()
            .is_none_or(|bootstrap| !bootstrap.packages.contains_key(spec));
        if is_missing
            && let Some(PackageTomlConfig::Options(options)) = fallback
            && !options.skip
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
    pub fn update_bootstrap_brew_tap(&mut self, tap: &str, url: &str) -> jdx_err::Result<()> {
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
    pub fn remove_bootstrap_brew_tap(&mut self, tap: &str) -> jdx_err::Result<()> {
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
}

/// Returns a [`toml_edit::Key`] from the given `key`.
/// Preserves any surrounding whitespace (e.g. comments) if the key already exists in the provided [`toml_edit::Table`].
pub(super) fn get_key_with_decor(table: &toml_edit::Table, key: &str) -> Key {
    get_key_with_decor_from(table, key, key)
}

/// Same as [`get_key_with_decor`], but takes the decor from `existing` rather than from `key`.
/// The entry being replaced may be stored under a different key than the one written back, e.g. a
/// fully-qualified `"core:node"` that `mise use node` rewrites to `node`.
pub(super) fn get_key_with_decor_from(table: &toml_edit::Table, key: &str, existing: &str) -> Key {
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
pub(super) fn tool_keys_for(tools: &dyn toml_edit::TableLike, ba: &BackendArg) -> Vec<String> {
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
pub(super) fn get_value_decor(table: &toml_edit::Table, key: &str) -> Option<toml_edit::Decor> {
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
pub(super) fn set_value_decor(item: &mut Item, decor: &Option<toml_edit::Decor>) {
    if let (Some(decor), Some(value)) = (decor, item.as_value_mut()) {
        if let Some(prefix) = decor.prefix() {
            value.decor_mut().set_prefix(prefix.clone());
        }
        if let Some(suffix) = decor.suffix() {
            value.decor_mut().set_suffix(suffix.clone());
        }
    }
}
