//! A task's `tools`: turning them into tool requests and rendering their templates.

use super::Task;
use crate::args::{BackendArg, ToolArg};
use crate::backend::static_helpers::tera_for;
use crate::config::SettingsExt;
use crate::config::config_file::mise_toml::{render_option_for_backend, shield_raw_blocks};
use crate::tera::{
    TeraEngine, contains_template_syntax, render_str, render_str_with_env, render_untrusted_str,
};
use crate::toolset::platform_options::{PlatformOptions, written_for_platform};
use crate::toolset::{ToolRequest, ToolSource, ToolVersionOptions};
use jdx_err::{Result, WrapErr, err};
use mise_config::task::TaskToolValue;
use std::path::Path;
use std::sync::Arc;

/// Turning a task's tool declaration into a request, and rendering its templates, needs mise's
/// backends and tera engine, so it lives here rather than on the type in mise-config.
pub(crate) trait TaskToolValueExt {
    fn to_tool_arg(&self, tool: &str) -> Result<ToolArg>;
    fn has_template(&self) -> bool;
    fn render_templates(&mut self, tera: &mut TeraEngine, context: &tera::Context) -> Result<()>;
    /// The options that may depend on the platform, before [`Self::render_templates`].
    fn written_for_platform(&self) -> Vec<(String, toml::Value)>;
    /// The options of `written`, now rendered, with what renders them for another platform.
    /// `operators`: only the operator wrote the task, so its templates keep `env` in safe mode.
    fn platform_options(
        &self,
        written: Vec<(String, toml::Value)>,
        dir: &Path,
        context: &tera::Context,
        operators: bool,
    ) -> Option<Arc<PlatformOptions>>;
}

fn task_tool_value_has_template(value: &toml::Value) -> bool {
    match value {
        toml::Value::String(value) => contains_template_syntax(value),
        toml::Value::Array(values) => values.iter().any(task_tool_value_has_template),
        toml::Value::Table(values) => values.values().any(task_tool_value_has_template),
        _ => false,
    }
}

/// Render the templates in `value`, the option `key`, with `render`.
fn render_option(
    key: &str,
    value: &mut toml::Value,
    render: &mut dyn FnMut(&str) -> Result<String>,
) -> Result<()> {
    // A typed core option (`install_env`, `lazy_bins`, ...) is read as this render leaves it,
    // as it is for `[tools]`: nothing renders it again to undo an escape.
    let for_backend = !ToolVersionOptions::is_typed_core_option(key);
    render_value(value, for_backend, render).wrap_err_with(|| format!("in tool option {key}"))
}

/// `for_backend`: the option is rendered again by the backend.
fn render_value(
    value: &mut toml::Value,
    for_backend: bool,
    render: &mut dyn FnMut(&str) -> Result<String>,
) -> Result<()> {
    match value {
        // Backends render tool options again at install time: a raw block's body is
        // code for that render, and what this render substituted (an env var, a
        // command's output) stays data there, as for `[tools]` options.
        toml::Value::String(value) if contains_template_syntax(value) && for_backend => {
            *value =
                render_option_for_backend(shield_raw_blocks(value), |shielded| render(shielded))?;
        }
        toml::Value::String(value) if contains_template_syntax(value) => {
            *value = render(value)?;
        }
        toml::Value::Array(values) => {
            for value in values {
                render_value(value, for_backend, render)?;
            }
        }
        toml::Value::Table(values) => {
            for (_, value) in values.iter_mut() {
                render_value(value, for_backend, render)?;
            }
        }
        _ => {}
    }
    Ok(())
}

impl TaskToolValueExt for TaskToolValue {
    fn to_tool_arg(&self, tool: &str) -> Result<ToolArg> {
        match self {
            Self::String(version) => ToolArg::from_parts(tool, version),
            Self::Map(map) => {
                let mut task_options = ToolVersionOptions::default();
                for (key, value) in &map.opts {
                    task_options
                        .insert_option(key.clone(), value.clone())
                        .map_err(|err| err!(err))?;
                }

                let mut backend: BackendArg = tool.parse()?;
                let mut explicit_options = backend.explicit_opts().cloned().unwrap_or_default();
                explicit_options.apply_overrides(&task_options);
                if !explicit_options.is_empty() {
                    backend.set_opts(Some(explicit_options));
                }
                let backend = Arc::new(backend);
                let request =
                    ToolRequest::new(backend.clone(), &map.version, ToolSource::Argument)?;
                Ok(ToolArg {
                    short: backend.short.clone(),
                    ba: backend,
                    version: Some(map.version.clone()),
                    version_type: map.version.parse()?,
                    tvr: Some(request),
                })
            }
        }
    }

    fn has_template(&self) -> bool {
        match self {
            Self::String(version) => contains_template_syntax(version),
            Self::Map(map) => {
                contains_template_syntax(&map.version)
                    || map.opts.values().any(task_tool_value_has_template)
            }
        }
    }

    fn render_templates(&mut self, tera: &mut TeraEngine, context: &tera::Context) -> Result<()> {
        match self {
            Self::String(version) => {
                if contains_template_syntax(version) {
                    *version = render_str(tera, version, context)?;
                }
            }
            Self::Map(map) => {
                if contains_template_syntax(&map.version) {
                    map.version = render_str(tera, &map.version, context)?;
                }
                for (key, value) in map.opts.iter_mut() {
                    if task_tool_value_has_template(value) {
                        render_option(key, value, &mut |template| {
                            Ok(render_str(tera, template, context)?)
                        })?;
                    }
                }
            }
        }
        Ok(())
    }

    fn written_for_platform(&self) -> Vec<(String, toml::Value)> {
        match self {
            Self::String(_) => vec![],
            Self::Map(map) => written_for_platform(&map.opts),
        }
    }

    fn platform_options(
        &self,
        written: Vec<(String, toml::Value)>,
        dir: &Path,
        context: &tera::Context,
        operators: bool,
    ) -> Option<Arc<PlatformOptions>> {
        let Self::Map(map) = self else {
            return None;
        };
        if written.is_empty() {
            return None;
        }
        let dir = dir.to_path_buf();
        let context = context.clone();
        PlatformOptions::new(
            written,
            |key| map.opts.get(key),
            !operators,
            move |key, value, target| {
                let mut tera = tera_for(Some(&dir), target);
                render_option(key, value, &mut |template| {
                    // The task's own trust, whatever the work this render happens in.
                    Ok(if operators {
                        render_str_with_env(&mut tera, template, &context)?
                    } else {
                        render_untrusted_str(&mut tera, template, &context)?
                    })
                })
            },
        )
    }
}

impl Task {
    pub fn tool_args(&self) -> Result<Vec<ToolArg>> {
        let tools = self
            .tools
            .iter()
            .map(|(tool, value)| {
                let mut arg = value.to_tool_arg(tool)?;
                if let Some(options) = self.platform_tool_options.get(tool)
                    && let Some(request) = &mut arg.tvr
                {
                    request.set_platform_options(Some(options.clone()));
                }
                Ok(arg)
            })
            .collect::<Result<Vec<_>>>()?;
        // These are requests the task's config makes, though they are built as arguments, so
        // in safe mode they are recorded as that config's `[tools]` are
        // (`ToolRequest::record_safe_mode_credential_hosts`), whichever command resolves them:
        // a project task's tools get neither netrc credentials on the hosts they name nor
        // `env` in their templates. A task is the user's own as its templates are
        // (`Self::is_operators`).
        if crate::config::Settings::safe_mode() {
            let project = !self.is_operators();
            for tool in &tools {
                crate::config::record_safe_mode_tool(&tool.ba, project);
                if let Some(request) = &tool.tvr {
                    crate::toolset::record_safe_mode_credential_hosts(
                        &request.options().opts,
                        project,
                    );
                }
            }
        }
        Ok(tools)
    }
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;
    use pretty_assertions::assert_eq;

    #[tokio::test]
    async fn test_to_tool_arg_preserves_scalar_options() {
        use indexmap::IndexMap;

        use crate::config::Config;

        use crate::task::TaskToolValue;

        use super::TaskToolValueExt;

        use crate::task::TaskToolValueMap;

        let _config = Config::get().await.unwrap();

        let mut opts = IndexMap::new();
        opts.insert(
            "query".to_string(),
            toml::Value::String("first,second=value".to_string()),
        );
        opts.insert(
            "pattern".to_string(),
            toml::Value::String(r#"a"b"#.to_string()),
        );
        opts.insert(
            "bin_path".to_string(),
            toml::Value::String("bin[debug]".to_string()),
        );
        opts.insert("strip_components".to_string(), toml::Value::Integer(1));
        opts.insert(
            "github_attestations".to_string(),
            toml::Value::Boolean(true),
        );
        opts.insert("allow_builds".to_string(), toml::Value::Boolean(true));
        opts.insert(
            "numeric_string".to_string(),
            toml::Value::String("1e2".to_string()),
        );
        opts.insert("os".to_string(), toml::Value::String("linux".to_string()));
        opts.insert(
            "depends".to_string(),
            toml::Value::String("node".to_string()),
        );
        opts.insert(
            "targets".to_string(),
            toml::Value::Array(vec![toml::Value::String("x86_64".to_string())]),
        );
        opts.insert(
            "platforms".to_string(),
            toml::Value::Table(toml::map::Map::new()),
        );

        let tool = TaskToolValue::Map(TaskToolValueMap {
            version: "1.0.0".to_string(),
            opts,
        });

        let request = tool.to_tool_arg("http:hello").unwrap().tvr.unwrap();
        let options = request.options();
        assert_eq!(options.get("query"), Some("first,second=value"));
        assert_eq!(options.get("pattern"), Some(r#"a"b"#));
        assert_eq!(options.get("bin_path"), Some("bin[debug]"));
        assert_eq!(options.get_string("strip_components"), Some("1".into()));
        assert_eq!(
            options.opts.get("github_attestations"),
            Some(&toml::Value::String("true".to_string()))
        );
        assert_eq!(
            options.opts.get("allow_builds"),
            Some(&toml::Value::Boolean(true))
        );
        assert_eq!(options.get("numeric_string"), Some("1e2"));
        assert_eq!(
            options.opts.get("targets"),
            Some(&toml::Value::Array(vec![toml::Value::String(
                "x86_64".to_string()
            )]))
        );
        assert_eq!(
            options.opts.get("platforms"),
            Some(&toml::Value::Table(toml::map::Map::new()))
        );
        assert_eq!(options.os, Some(vec!["linux".to_string()]));
        assert_eq!(options.depends, Some(vec!["node".to_string()]));
    }

    #[test]
    fn test_task_tool_map_selectors() {
        use serde::Deserialize;

        use crate::task::TaskToolValue;

        #[derive(Deserialize)]
        struct TaskTools {
            tools: IndexMap<String, TaskToolValue>,
        }

        let parsed: TaskTools = toml::from_str(
            r#"
            [tools]
            node = { version = "20", backend_options = { nested = [1, true] } }
            go = { prefix = "1.22" }
            python = { ref = "main" }
            shellcheck = { path = "/opt/shellcheck" }
            "#,
        )
        .unwrap();

        for (tool, expected) in [
            ("node", "20"),
            ("go", "prefix:1.22"),
            ("python", "ref:main"),
            ("shellcheck", "path:/opt/shellcheck"),
        ] {
            let TaskToolValue::Map(value) = &parsed.tools[tool] else {
                panic!("expected mapped task tool for {tool}");
            };
            assert_eq!(value.version, expected);
        }

        let TaskToolValue::Map(node) = &parsed.tools["node"] else {
            panic!("expected mapped node task tool");
        };
        assert_eq!(
            node.opts["backend_options"]["nested"].as_array(),
            Some(&vec![toml::Value::Integer(1), toml::Value::Boolean(true)])
        );

        for (invalid, expected) in [
            (
                "[tools]\nnode = { version = \"20\", prefix = \"20\" }\n",
                "tool definition cannot specify both `version` and `prefix`",
            ),
            (
                "[tools]\nnode = { os = \"linux\" }\n",
                "tool definition must include exactly one of `version`, `path`, `prefix`, or `ref`",
            ),
            (
                "[tools]\nnode = { prefix = 20 }\n",
                "tool selector `prefix` must be a string",
            ),
        ] {
            let err = match toml::from_str::<TaskTools>(invalid) {
                Ok(_) => panic!("expected task tool selector validation to fail"),
                Err(err) => err,
            };
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    #[tokio::test]
    async fn test_to_tool_arg_preserves_structured_core_options() {
        use indexmap::IndexMap;

        use crate::config::Config;

        use crate::task::TaskToolValue;

        use super::TaskToolValueExt;

        use crate::task::TaskToolValueMap;

        let _config = Config::get().await.unwrap();
        let tool = TaskToolValue::Map(TaskToolValueMap {
            version: "1.0.0".to_string(),
            opts: IndexMap::from([
                (
                    "os".to_string(),
                    toml::Value::Array(vec![toml::Value::String("linux".to_string())]),
                ),
                (
                    "depends".to_string(),
                    toml::Value::Array(vec![toml::Value::String("node".to_string())]),
                ),
            ]),
        });

        let options = tool
            .to_tool_arg("http:task-tool-options")
            .unwrap()
            .tvr
            .unwrap()
            .options();

        assert_eq!(options.os, Some(vec!["linux".to_string()]));
        assert_eq!(options.depends, Some(vec!["node".to_string()]));
    }

    #[tokio::test]
    async fn test_task_tool_options_survive_toolset_build() {
        use indexmap::IndexMap;

        use crate::config::Config;
        use crate::toolset::ToolsetBuilder;

        use crate::task::TaskToolValue;

        use super::TaskToolValueExt;

        use crate::task::TaskToolValueMap;

        let config = Config::get().await.unwrap();
        let tool = TaskToolValue::Map(TaskToolValueMap {
            version: "1.0.0".to_string(),
            opts: IndexMap::from([(
                "query".to_string(),
                toml::Value::String("first,second=value".to_string()),
            )]),
        });
        let arg = tool.to_tool_arg("http:task-tool-options").unwrap();

        let toolset = ToolsetBuilder::new()
            .with_args(&[arg])
            .build(&config)
            .await
            .unwrap();
        let request = toolset
            .list_current_requests()
            .into_iter()
            .find(|request| request.ba().short == "http:task-tool-options")
            .unwrap();

        assert_eq!(request.options().get("query"), Some("first,second=value"));
    }

    #[tokio::test]
    async fn test_to_tool_arg_preserves_options_for_all_request_types() {
        use indexmap::IndexMap;

        use crate::config::Config;

        use crate::task::TaskToolValue;

        use super::TaskToolValueExt;

        use crate::task::TaskToolValueMap;

        let _config = Config::get().await.unwrap();
        for version in [
            "1.0.0",
            "prefix:1",
            "ref:main",
            "path:/tmp/task-tool-options",
            "sub-foo:1.0.0",
            "system",
        ] {
            let tool = TaskToolValue::Map(TaskToolValueMap {
                version: version.to_string(),
                opts: IndexMap::from([(
                    "query".to_string(),
                    toml::Value::String("value".to_string()),
                )]),
            });

            let request = tool
                .to_tool_arg("http:task-tool-options")
                .unwrap()
                .tvr
                .unwrap();

            assert_eq!(request.options().get("query"), Some("value"), "{version}");
        }
    }

    #[tokio::test]
    async fn test_task_tool_renders_nested_options() {
        use indexmap::IndexMap;

        use crate::task::TaskToolValue;

        use super::TaskToolValueExt;

        use crate::config::Config;
        use crate::task::TaskToolValueMap;
        use crate::tera::TeraEngine;

        let _config = Config::get().await.unwrap();

        let mut platform = toml::map::Map::new();
        platform.insert(
            "bin".to_string(),
            toml::Value::String("bin/{{ target }}".to_string()),
        );
        let mut platforms = toml::map::Map::new();
        platforms.insert("linux-x64".to_string(), toml::Value::Table(platform));

        let mut opts = IndexMap::new();
        opts.insert("platforms".to_string(), toml::Value::Table(platforms));
        opts.insert(
            "matching".to_string(),
            toml::Value::Array(vec![
                toml::Value::String("{{ target }}".to_string()),
                toml::Value::String("static".to_string()),
            ]),
        );
        let mut tool = TaskToolValue::Map(TaskToolValueMap {
            version: "{{ version }}".to_string(),
            opts,
        });

        let mut context = tera::Context::new();
        context.insert("target", "tool");
        context.insert("version", "1.0.0");
        let mut tera = TeraEngine::V2(Box::default());
        tool.render_templates(&mut tera, &context).unwrap();

        let request = tool.to_tool_arg("http:hello").unwrap().tvr.unwrap();
        assert_eq!(request.version(), "1.0.0");
        assert_eq!(
            request
                .options()
                .get_nested_string("platforms.linux-x64.bin"),
            Some("bin/tool".to_string())
        );
        assert_eq!(
            request.options().opts.get("matching"),
            Some(&toml::Value::Array(vec![
                toml::Value::String("tool".to_string()),
                toml::Value::String("static".to_string()),
            ]))
        );
    }

    #[test]
    fn test_task_tool_substituted_value_stays_data_for_the_backend_render() {
        use indexmap::IndexMap;

        use crate::task::TaskToolValue;

        use super::TaskToolValueExt;

        use crate::task::TaskToolValueMap;
        use crate::tera::{TeraEngine, render_str};

        let branch = "{{ exec(command='touch RAN') }}";
        let mut opts = IndexMap::new();
        opts.insert(
            "url".to_string(),
            toml::Value::String("https://e/{{ branch }}".to_string()),
        );
        let mut tool = TaskToolValue::Map(TaskToolValueMap {
            version: "1.0.0".to_string(),
            opts,
        });
        let mut context = tera::Context::new();
        context.insert("branch", branch);
        let mut tera = TeraEngine::V2(Box::default());
        tool.render_templates(&mut tera, &context).unwrap();
        let TaskToolValue::Map(map) = &tool else {
            panic!("tool is a map");
        };
        let url = map.opts["url"].as_str().unwrap();
        // the backend's render gives the substituted value back as text
        assert_eq!(
            render_str(&mut tera, url, &context).unwrap(),
            format!("https://e/{branch}")
        );
    }

    /// `install_env` reaches the installer as the task render leaves it, so a substituted value
    /// arrives as it is, not escaped for a backend render that never happens.
    #[test]
    fn test_task_tool_install_env_gets_the_substituted_value() {
        use indexmap::IndexMap;

        use crate::task::TaskToolValue;

        use super::TaskToolValueExt;

        use crate::config::env_directive::EnvValue;
        use crate::task::TaskToolValueMap;
        use crate::tera::TeraEngine;

        let mut install_env = toml::map::Map::new();
        install_env.insert(
            "FOO".to_string(),
            toml::Value::String("{{ branch }}".to_string()),
        );
        let opts = IndexMap::from([
            ("install_env".to_string(), toml::Value::Table(install_env)),
            (
                "install_env.BAR".to_string(),
                toml::Value::String("{{ branch }}".to_string()),
            ),
        ]);
        let mut tool = TaskToolValue::Map(TaskToolValueMap {
            version: "1.0.0".to_string(),
            opts,
        });
        let mut context = tera::Context::new();
        context.insert("branch", "{{ literal }}");
        let mut tera = TeraEngine::V2(Box::default());
        tool.render_templates(&mut tera, &context).unwrap();
        let arg = tool.to_tool_arg("node").unwrap();
        let options = arg.tvr.unwrap().options();
        assert_eq!(
            options.install_env.get("FOO"),
            Some(&EnvValue::String("{{ literal }}".to_string()))
        );
        assert_eq!(
            options.install_env.get("BAR"),
            Some(&EnvValue::String("{{ literal }}".to_string()))
        );
    }

    /// Every typed core option is read as the task render leaves it, so a substituted value
    /// such as a shim name ending in `{` arrives as it is, not escaped for a backend render.
    #[test]
    fn test_task_tool_typed_core_options_get_the_substituted_value() {
        use indexmap::IndexMap;

        use crate::task::TaskToolValue;

        use super::TaskToolValueExt;

        use crate::task::TaskToolValueMap;
        use crate::tera::TeraEngine;

        let opts = IndexMap::from([
            (
                "lazy_bins".to_string(),
                toml::Value::String("{{ name }}".to_string()),
            ),
            (
                "depends".to_string(),
                toml::Value::Array(vec![toml::Value::String("{{ dep }}".to_string())]),
            ),
            (
                "url".to_string(),
                toml::Value::String("https://e/{{ name }}".to_string()),
            ),
        ]);
        let mut tool = TaskToolValue::Map(TaskToolValueMap {
            version: "1.0.0".to_string(),
            opts,
        });
        let mut context = tera::Context::new();
        context.insert("name", "helper{");
        context.insert("dep", "x{{ y }}");
        let mut tera = TeraEngine::V2(Box::default());
        tool.render_templates(&mut tera, &context).unwrap();
        let options = tool.to_tool_arg("node").unwrap().tvr.unwrap().options();
        assert_eq!(options.lazy_bins, vec!["helper{".to_string()]);
        assert_eq!(options.depends, Some(vec!["x{{ y }}".to_string()]));
        // an option a backend renders again keeps the escape that its render undoes
        assert_eq!(options.get("url"), Some(r#"https://e/helper{{ "{" }}"#));
    }

    /// A task has no `version` at render time, so a raw block is how an option defers an
    /// expression on `version` to the backend. Its body stays code for the backend's render,
    /// next to substituted values that stay data.
    #[test]
    fn test_task_tool_raw_block_stays_code_for_the_backend_render() {
        use indexmap::IndexMap;

        use crate::task::TaskToolValue;

        use super::TaskToolValueExt;

        use crate::task::TaskToolValueMap;
        use crate::tera::{TeraEngine, render_str};

        let mut opts = IndexMap::new();
        opts.insert(
            "url".to_string(),
            toml::Value::String(
                "https://e/{{ branch }}/t-{% raw %}{{ version | replace(from='.', to='_') }}{% endraw %}.tgz"
                    .to_string(),
            ),
        );
        let mut tool = TaskToolValue::Map(TaskToolValueMap {
            version: "1.2.3".to_string(),
            opts,
        });
        let mut context = tera::Context::new();
        context.insert("branch", "{{ version }}");
        let mut tera = TeraEngine::V2(Box::default());
        tool.render_templates(&mut tera, &context).unwrap();
        let TaskToolValue::Map(map) = &tool else {
            panic!("tool is a map");
        };
        let mut backend_context = tera::Context::new();
        backend_context.insert("version", "1.2.3");
        assert_eq!(
            render_str(
                &mut tera,
                map.opts["url"].as_str().unwrap(),
                &backend_context
            )
            .unwrap(),
            "https://e/{{ version }}/t-1_2_3.tgz"
        );
    }
}
