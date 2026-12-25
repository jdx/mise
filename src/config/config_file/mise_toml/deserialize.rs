//! Deserializing a `mise.toml` through [`MiseTomlDecl`] into [`MiseToml`], and the `[tools]` and
//! `[tasks]` entries in it.

use indexmap::IndexMap;
use serde::Deserialize;
use serde::de;
use serde::de::Visitor;
use std::fmt::Formatter;
use std::sync::Mutex;

use crate::args::BackendArg;
use crate::config::settings::SettingsPartial;
use crate::redactions::Redactions;
use crate::task::Task;
use crate::toolset::{ToolRequest, ToolVersionOptions};
use mise_config::mise_toml::MiseTomlDecl;
use mise_config::task::TaskDecls;

use super::{MiseToml, MiseTomlTool, MiseTomlToolList, TaskTemplates, Tasks, declared_tool_names};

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
            daemon_templates: decl.daemon_templates,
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
            packages: decl.packages,
            deps: decl.deps,
            oci: decl.oci,
            bootstrap: decl.bootstrap,
            doctor: decl.doctor,
            dotfiles: decl.dotfiles,
            dotfile_groups: decl.dotfile_groups,
            history: decl.history,
            upgrade_prs: decl.upgrade_prs,
            flake: decl.flake,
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
