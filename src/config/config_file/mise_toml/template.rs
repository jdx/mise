//! Rendering the Tera templates in a `mise.toml`, and turning its `[tools]` into a
//! [`ToolRequestSet`].

use std::path::Path;
use std::sync::Arc;

use indexmap::IndexMap;
use jdx_err::{WrapErr, err};
use tera::Context as TeraContext;

use crate::args::BackendArg;
use crate::backend::platform_target::PlatformTarget;
use crate::backend::static_helpers::{install_target, tera_for};
use crate::config::config_file::{ConfigFile, ToolOptionTemplate};
use crate::config::env_directive::{EnvDirective, EnvValue};
use crate::config::{Config, Settings, SettingsExt, is_global_config};
use crate::env;
use crate::env_diff::EnvMap;
use crate::file::display_path;
use crate::tera::{contains_template_syntax, get_tera, render_config_str};
use crate::toolset::platform_options::{
    PlatformOptions, only_prints_platform, written_for_platform,
};
use crate::toolset::{ToolRequest, ToolRequestSet, ToolSource, ToolVersionOptions};

use super::super::ensure_tool_request_count;
use super::deferred::{render_option_for_backend, shield_version_expressions};
use super::{MiseToml, MiseTomlTool};
use crate::config::env_directive::{add_caller_spellings, extend_env, remove_unset};
use mise_util::env::env_key_eq;

impl MiseToml {
    // Merge base OS env vars with env sections from this file,
    // so they are available for templating.
    // Note this only merges regular key-value variables; referenced files are not resolved.
    pub(super) fn update_context_env(&mut self, mut base_env: EnvMap) {
        for e in &self.env.0 {
            match e {
                EnvDirective::Val(key, value, _) => {
                    extend_env(&mut base_env, [(key.clone(), value.clone())]);
                }
                EnvDirective::Default(key, value, _) => {
                    let value = base_env
                        .iter()
                        .find(|(name, v)| env_key_eq(name, key) && !v.is_empty())
                        .map_or(value, |(_, v)| v)
                        .clone();
                    extend_env(&mut base_env, [(key.clone(), value)]);
                }
                _ => {}
            }
        }
        self.context.insert("env", &base_env);
    }

    pub(super) fn parse_template(&self, input: &str) -> jdx_err::Result<String> {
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
    pub(super) fn tool_template_context(&self) -> TeraContext {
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
            remove_unset(&mut env_vars, &env_results.env_remove);
            if let Some(envs) = self
                .template_view
                .get()
                .and_then(|view| view.environments.as_ref())
            {
                envs.insert_child_vars(&mut env_vars);
            }
            extend_env(
                &mut env_vars,
                env_results
                    .env
                    .iter()
                    .map(|(k, (v, _))| (k.clone(), v.clone())),
            );
            add_caller_spellings(&mut env_vars, &env_results.caller_env_keys);
            context.insert("env", &env_vars);
        }
        self.insert_resolved_vars(&mut context);
        context
    }

    /// Render the templates in a tool's backend options and `install_env`. Returns the options
    /// that depend on the platform, for [`ToolRequest::for_target`] to render for another one.
    pub(super) fn render_tool_options(
        &self,
        context: &TeraContext,
        ba: &BackendArg,
        options: &mut ToolVersionOptions,
    ) -> jdx_err::Result<Option<Arc<PlatformOptions>>> {
        // Add placeholder for version since it's not available at config load time
        // This preserves {{ version }} in the output for install-time rendering
        let mut opts_context = context.clone();
        opts_context.insert("version", &crate::tera::mark_deferred("{{ version }}"));
        // The http and s3 backends re-render their url/checksum_url per
        // target platform (host at install, any target during `mise
        // lock`), so only those two options defer os()/arch() instead of
        // resolving them now. Every other option (here and for other
        // backends) is resolved at config load, for the platform installs
        // download for (`MISE_OS`, `MISE_ARCH`), and again for each other
        // platform `mise lock` locks (`PlatformOptions`). Most are consumed
        // verbatim, so deferring them would leak raw `{{ os() }}`
        // fragments into consumers that never render again (e.g.
        // checksum_expr). `headers` are rendered again, but a deferred
        // `os()` can't be filtered or compared, which headers may do.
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
                *s = render_option_template(
                    &self.path,
                    &install_env_context,
                    s,
                    false,
                    &install_target(),
                )?;
            }
        }
        let target = install_target();
        let written = written_for_platform(&options.opts);
        for (k, v) in options.opts.iter_mut() {
            render_option_value(
                &self.path,
                &opts_context,
                Some(k),
                v,
                defer_os_arch,
                &target,
            )?;
        }
        let path = self.path.clone();
        Ok(PlatformOptions::new(
            written,
            |key| options.opts.get(key),
            !is_global_config(&self.path),
            move |key, value, target| {
                render_option_value(
                    &path,
                    &opts_context,
                    Some(key),
                    value,
                    defer_os_arch,
                    target,
                )
            },
        ))
    }

    /// The templates `replace_versions` can write back for `ba`: this file's, and those of the
    /// other loaded configs, which `mise use` copies options from. Each is rendered by the config
    /// that declares it. An inherited template is kept only for the options it renders the same
    /// way here: one that depends on its own file, such as `{{ config_root }}/bin`, means another
    /// path in this file, so its value is written rendered, keeping what it pointed to.
    ///
    /// This file was read without its includes, so the copy of it that has them merged lends the
    /// templates of the options they declare.
    ///
    /// Safe mode loads project config without trust, so there only global and system config
    /// lend their templates. Copied into another file, a project's template would render again
    /// in a later run without safe mode, which trusts that file.
    pub(super) fn templates_for_rewrite(&self, ba: &BackendArg) -> Vec<ToolOptionTemplate> {
        let mut templates = self.tool_option_templates(ba);
        let config = Config::maybe_get();
        let safe_mode = Settings::safe_mode();
        let loaded = config
            .iter()
            .flat_map(|config| config.config_files.values())
            .filter(|cf| match cf.get_path() == self.path {
                true => !cf.included_paths().is_empty(),
                false => !safe_mode || is_global_config(cf.get_path()),
            });
        let mut context = None;
        for cf in self.loaded_with_includes.get().into_iter().chain(loaded) {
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

    pub(super) fn build_tool_request_set(
        &self,
        include: impl Fn(&BackendArg, &MiseTomlTool) -> bool,
    ) -> jdx_err::Result<ToolRequestSet> {
        let source = ToolSource::MiseToml(self.path.clone());
        let mut trs = ToolRequestSet::new();
        let tools = self.tools.lock().unwrap();
        let count = tools.values().map(|tvp| tvp.0.len()).sum();
        ensure_tool_request_count(&self.path, count)?;
        let context = self.tool_template_context();
        for (ba, tvp) in tools.iter() {
            for tool in &tvp.0 {
                if !include(ba, tool) {
                    continue;
                }
                let version = self.parse_template_with_context(&context, &tool.request)?;
                // taken before `ba` is consumed below
                let short = ba.short.clone();
                let tvr = if let Some(mut options) = tool.options.clone() {
                    let platform_options = self
                        .render_tool_options(&context, ba, &mut options)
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
                            for (k, v) in ba.alias_opts_for_entry(inline).opts {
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
                    let mut request =
                        ToolRequest::new_with_options(ba.into(), &version, ba_opts, source.clone())
                            .wrap_err_with(|| {
                                self.tool_request_error_context(&short, tool, &version)
                            })?;
                    request.set_platform_options(platform_options);
                    request
                } else {
                    ToolRequest::new(ba.clone().into(), &version, source.clone())
                        .wrap_err_with(|| self.tool_request_error_context(&short, tool, &version))?
                };
                trs.add_version(tvr, &source);
            }
        }
        Ok(trs)
    }

    pub(super) fn parse_template_with_context(
        &self,
        context: &TeraContext,
        input: &str,
    ) -> jdx_err::Result<String> {
        if !contains_template_syntax(input) {
            return Ok(input.to_string());
        }
        let dir = self.path.parent();
        let mut tera = get_tera(dir);
        let output =
            render_config_str(&mut tera, input, context, &self.path).wrap_err_with(|| {
                let p = display_path(&self.path);
                err!("failed to parse template {input} in {p}")
            })?;
        Ok(output)
    }

    pub(super) fn template_context(&self) -> TeraContext {
        let mut context = self.context.clone();
        self.insert_resolved_vars(&mut context);
        context
    }

    fn insert_resolved_vars(&self, context: &mut TeraContext) {
        if let Some(view) = self.template_view.get() {
            context.insert("cwd", &view.cwd.to_string_lossy());
            context.insert("vars", &view.vars);
            if let Some(envs) = &view.environments {
                envs.apply_to(context);
            }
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
}

/// Render a tool-option template of the config at `path` for `target`: at config load the
/// platform installs download for (`MISE_OS`, `MISE_ARCH`), as where a backend renders an
/// option, so a `bin_path` names the directory of the build its `url` does.
///
/// With `defer_os_arch`, env/vars are resolved but `os()`/`arch()` are deferred
/// (re-emitted as `{{ os() }}`/`{{ arch() }}`) so backends can render them at install
/// time or for an arbitrary target during cross-platform `mise lock`.
fn render_option_template(
    path: &Path,
    context: &TeraContext,
    input: &str,
    defer_os_arch: bool,
    target: &PlatformTarget,
) -> jdx_err::Result<String> {
    if !contains_template_syntax(input) {
        return Ok(input.to_string());
    }
    let dir = path.parent();
    let mut tera = if defer_os_arch {
        crate::tera::get_tera_preserving_os_arch(dir)
    } else {
        tera_for(dir, target)
    };
    let output = render_config_str(&mut tera, input, context, path).wrap_err_with(|| {
        let p = display_path(path);
        err!("failed to parse template {input} in {p}")
    })?;
    Ok(output)
}

fn render_option_value(
    path: &Path,
    context: &TeraContext,
    key: Option<&str>,
    value: &mut toml::Value,
    defer_os_arch: bool,
    target: &PlatformTarget,
) -> jdx_err::Result<()> {
    match value {
        toml::Value::String(s) => {
            // A deferred `os()` is text, which a condition would compare as such.
            let preserve_os_arch = defer_os_arch
                && matches!(key, Some("url" | "checksum_url"))
                && only_prints_platform(s);
            *s = render_option_for_backend(shield_version_expressions(s), |shielded| {
                render_option_template(path, context, shielded, preserve_os_arch, target)
            })
            .wrap_err_with(|| format!("in tool option {}", key.unwrap_or("value")))?;
        }
        toml::Value::Array(values) => {
            for value in values {
                render_option_value(path, context, key, value, defer_os_arch, target)?;
            }
        }
        toml::Value::Table(table) => {
            for (key, value) in table.iter_mut() {
                render_option_value(path, context, Some(key), value, defer_os_arch, target)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Whether anything that selects or configures a tool is a template: its version,
/// a backend option, or an `install_env` value.
pub(super) fn tool_has_template(tool: &MiseTomlTool) -> bool {
    contains_template_syntax(&tool.request)
        || tool.options.as_ref().is_some_and(|options| {
            options.opts.values.values().any(toml_value_has_template)
                || options.core.install_env.values().any(
                    |value| matches!(value, EnvValue::String(s) if contains_template_syntax(s)),
                )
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
