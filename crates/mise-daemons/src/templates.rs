//! `[daemon_templates]`: daemon declarations a daemon takes with `extends`.
//!
//! A template is merged into the declaration before anything else reads it, so
//! the daemon belongs to the project that declares it, exactly as if it were
//! written out there.

use std::path::{Path, PathBuf};

use eyre::{Result, bail};
use mise_util::file;

use super::Declaration;
use super::host::{self, ConfigFileView, ConfigMap};

/// Tables merged key by key; every other key of a daemon replaces the template's.
const MERGED_TABLES: [&str; 3] = ["env", "options", "ports"];

#[derive(Debug, Clone)]
struct Template {
    name: String,
    table: toml::Table,
    source: PathBuf,
    root: PathBuf,
    global: bool,
}

impl Template {
    /// Whether a daemon of the project at `root` can take this template.
    fn visible_from(&self, root: &Path) -> bool {
        self.global || root.starts_with(&self.root)
    }
}

/// The templates of some config files, lowest precedence first.
#[derive(Debug, Clone, Default)]
pub(super) struct Templates(Vec<Template>);

impl Templates {
    /// The templates of `files` and `available`, each highest precedence first.
    /// `available` sets the precedence; a file only in `files` comes before it.
    pub(super) fn collect(files: &ConfigMap, available: &ConfigMap) -> Self {
        let mut templates = Self::default();
        for cf in available.values().rev() {
            templates.add(cf.as_ref());
        }
        for (path, cf) in files.iter().rev() {
            if !available.contains_key(path) {
                templates.add(cf.as_ref());
            }
        }
        templates
    }

    /// One set for each template `declaration` could take from `root`, holding
    /// just that one. These templates unchanged when there is no such choice.
    pub(super) fn choices(&self, root: &Path, declaration: &Declaration) -> Vec<Self> {
        let name = match declaration {
            Declaration::Definition(table) => table.get("extends").and_then(toml::Value::as_str),
            Declaration::Preset(_) => None,
        };
        let choices: Vec<Self> = self
            .0
            .iter()
            .filter(|t| Some(t.name.as_str()) == name && t.visible_from(root))
            .map(|t| Self(vec![t.clone()]))
            .collect();
        if choices.is_empty() {
            vec![self.clone()]
        } else {
            choices
        }
    }

    /// The templates every project can use: those of the override files, which
    /// outrank project config, and those of the rest of global config, which do
    /// not.
    pub(super) fn global_tiers(&self) -> (Self, Self) {
        let (overrides, rest) = self
            .0
            .iter()
            .filter(|t| t.global)
            .cloned()
            .partition(|t| host::is_override_config(&t.source));
        (Self(overrides), Self(rest))
    }

    /// Put `other` above these in precedence.
    pub(super) fn extend(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    /// Add a file that takes precedence over those added before it.
    pub(super) fn add(&mut self, cf: &dyn ConfigFileView) {
        let global = host::is_global_config(cf.get_path());
        if host::safe_mode() && !global {
            return;
        }
        // A project path linked to a global file is that file, which is here
        // already at its own precedence.
        let path = cf.get_path();
        if !global && path.is_symlink() {
            let target = file::desymlink_path(path);
            if self
                .0
                .iter()
                .any(|t| t.global && file::desymlink_path(&t.source) == target)
            {
                return;
            }
        }
        let root = cf.project_root().unwrap_or_else(|| cf.config_root());
        for (name, table) in cf.daemon_templates() {
            self.0.push(Template {
                name,
                table,
                source: cf.get_path().to_path_buf(),
                root: root.clone(),
                global,
            });
        }
    }

    /// Merge the template `declaration` extends into it, and return the file the
    /// template came from.
    ///
    /// A daemon sees global templates and those declared at or above its own
    /// root, so it means the same from every directory that loads it.
    pub(super) fn apply(
        &self,
        daemon: &str,
        root: &Path,
        declaration: Declaration,
    ) -> Result<(Declaration, Option<PathBuf>)> {
        let mut table = match declaration {
            Declaration::Definition(table) if table.contains_key("extends") => table,
            other => return Ok((other, None)),
        };
        let Some(toml::Value::String(name)) = table.remove("extends") else {
            bail!("[daemons.{daemon}].extends must be the name of a daemon template");
        };
        let Some(template) = self
            .0
            .iter()
            .rev()
            .find(|t| t.name == name && t.visible_from(root))
        else {
            bail!(
                "[daemons.{daemon}] extends {name:?}, which is not a daemon template; define [daemon_templates.{name}] in this project's config or your global config"
            );
        };
        if template.table.contains_key("extends") {
            bail!("[daemon_templates.{name}] cannot extend another template");
        }
        Ok((
            Declaration::Definition(merge(template.table.clone(), table)),
            Some(template.source.clone()),
        ))
    }
}

fn merge(mut base: toml::Table, over: toml::Table) -> toml::Table {
    for (key, value) in over {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(base)), toml::Value::Table(over))
                if MERGED_TABLES.contains(&key.as_str()) =>
            {
                base.extend(over);
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
    base
}
