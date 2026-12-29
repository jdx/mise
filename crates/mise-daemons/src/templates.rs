//! `[daemon_templates]`: keys a daemon inherits with `extends`.

use std::path::{Path, PathBuf};

use jdx_err::{Result, bail};

use super::Declaration;
use super::host::{self, ConfigFileView};

/// Tables merged key by key; any other key of the daemon replaces the template's.
const MERGED: &[&str] = &["env", "ports", "options"];
/// Keys that say which daemon this is rather than how it runs.
const NOT_IN_TEMPLATES: &[&str] = &["extends", "project", "provider", "resource"];

#[derive(Debug, Clone)]
struct Template {
    name: String,
    /// The project that declares it; `None` for global config.
    root: Option<PathBuf>,
    /// From a global override file, which beats every project's.
    overrides: bool,
    table: toml::Table,
}

/// The templates of the loaded config files. Those of one directory, and the global
/// ones, are lowest precedence first.
#[derive(Debug, Clone, Default)]
pub(crate) struct Templates(Vec<Template>);

impl Templates {
    /// Add one file's templates. Files are added lowest precedence first.
    pub(crate) fn add(&mut self, cf: &dyn ConfigFileView) {
        let templates = cf.daemon_templates();
        if templates.is_empty() {
            return;
        }
        let global = host::is_global_config(cf.get_path());
        if host::safe_mode() && !global {
            return;
        }
        let overrides = host::is_override_config(cf.get_path());
        let root = (!global).then(|| cf.project_root().unwrap_or_else(|| cf.config_root()));
        self.0
            .extend(templates.into_iter().map(|(name, table)| Template {
                name,
                root: root.clone(),
                overrides,
                table,
            }));
    }

    /// The templates global config declares.
    pub(crate) fn global(&self) -> Self {
        Self(
            self.0
                .iter()
                .filter(|t| t.root.is_none())
                .cloned()
                .collect(),
        )
    }

    /// Fill in the template a declaration `extends`. A daemon sees the templates of
    /// global config, its own project and the directories above it, never those of
    /// a directory below, so a daemon runs the same wherever it is loaded from.
    pub(crate) fn expand(
        &self,
        daemon: &str,
        declaration: Declaration,
        root: &Path,
    ) -> Result<Declaration> {
        let Declaration::Definition(mut table) = declaration else {
            return Ok(declaration);
        };
        let Some(extends) = table.remove("extends") else {
            return Ok(Declaration::Definition(table));
        };
        let Some(extends) = extends.as_str() else {
            bail!("[daemons.{daemon}].extends must be the name of a daemon template");
        };
        if let Some(key) = ["project", "provider", "resource"]
            .iter()
            .find(|key| table.contains_key(**key))
        {
            bail!("[daemons.{daemon}] sets {key}, so it cannot also set extends");
        }
        // As config loading ranks them: global overrides, then the nearest directory,
        // then global config. `max_by_key` keeps the last of equals.
        let visible = self.0.iter().filter(|t| {
            t.name == extends
                && t.root
                    .as_deref()
                    .is_none_or(|template_root| root.starts_with(template_root))
        });
        let Some(template) =
            visible.max_by_key(|t| (t.overrides, t.root.as_ref().map(|r| r.components().count())))
        else {
            bail!(
                "[daemons.{daemon}].extends names {extends:?}, but no [daemon_templates] entry of that name is declared in this project, a parent directory or global config"
            );
        };
        if let Some(key) = NOT_IN_TEMPLATES
            .iter()
            .find(|key| template.table.contains_key(**key))
        {
            bail!("[daemon_templates.{extends}] cannot set {key}; set it on the daemon");
        }
        let mut merged = template.table.clone();
        for (key, value) in table {
            match (merged.get_mut(&key), value) {
                (Some(toml::Value::Table(inherited)), toml::Value::Table(own))
                    if MERGED.contains(&key.as_str()) =>
                {
                    inherited.extend(own);
                }
                (_, value) => {
                    merged.insert(key, value);
                }
            }
        }
        Ok(Declaration::Definition(merged))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn templates(entries: &[(Option<&str>, &str)]) -> Templates {
        Templates(
            entries
                .iter()
                .map(|(root, source)| Template {
                    name: "base".into(),
                    root: root.map(PathBuf::from),
                    overrides: false,
                    table: toml::from_str(source).unwrap(),
                })
                .collect(),
        )
    }

    fn expand(templates: &Templates, source: &str, root: &str) -> Result<toml::Table> {
        let table = toml::from_str(source).unwrap();
        let declaration =
            templates.expand("db", Declaration::Definition(table), Path::new(root))?;
        let Declaration::Definition(table) = declaration else {
            panic!("expected a table");
        };
        Ok(table)
    }

    #[test]
    fn daemon_keys_replace_and_named_tables_merge() {
        let templates = templates(&[(
            None,
            "init = ['a', 'b']\nport = 1\nenv = { A = '1', B = '2' }",
        )]);
        let table = expand(
            &templates,
            "extends = 'base'\ninit = 'c'\nenv = { B = '3' }",
            "/work/app",
        )
        .unwrap();
        let expected: toml::Table =
            toml::from_str("init = 'c'\nport = 1\nenv = { A = '1', B = '3' }").unwrap();
        assert_eq!(table, expected);
    }

    #[test]
    fn a_template_below_the_daemon_is_not_seen() {
        let templates = templates(&[
            (None, "port = 1"),
            (Some("/work"), "port = 2"),
            (Some("/work/app/child"), "port = 3"),
        ]);
        let port = |root| expand(&templates, "extends = 'base'", root).unwrap()["port"].clone();
        assert_eq!(port("/work/app"), toml::Value::Integer(2));
        assert_eq!(port("/work/app/child"), toml::Value::Integer(3));
        assert_eq!(port("/elsewhere"), toml::Value::Integer(1));
    }

    #[test]
    fn precedence_does_not_follow_the_order_files_were_added_in() {
        let mut templates = templates(&[
            (Some("/work/app"), "port = 1"),
            (Some("/work"), "port = 2"),
            (None, "port = 3"),
        ]);
        let port = |templates: &Templates| {
            expand(templates, "extends = 'base'", "/work/app").unwrap()["port"].clone()
        };
        assert_eq!(port(&templates), toml::Value::Integer(1));
        templates.0[2].overrides = true;
        assert_eq!(port(&templates), toml::Value::Integer(3));
    }

    #[test]
    fn unknown_and_nested_templates_are_errors() {
        let err = expand(&Templates::default(), "extends = 'base'", "/work").unwrap_err();
        assert!(err.to_string().contains("no [daemon_templates]"), "{err}");
        let nested = templates(&[(None, "extends = 'other'")]);
        let err = expand(&nested, "extends = 'base'", "/work").unwrap_err();
        assert!(err.to_string().contains("cannot set extends"), "{err}");
        let err = expand(&nested, "extends = 'base'\nproject = '../x'", "/work").unwrap_err();
        assert!(err.to_string().contains("sets project"), "{err}");
    }
}
