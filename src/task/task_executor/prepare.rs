use crate::config::{Config, Settings};
use crate::env_diff::EnvDiff;
use crate::task::Task;
use crate::task::TaskTemplateExtras;
use crate::task::task_cache_sandbox::SandboxUse;
use crate::task::task_context_builder::TaskContextBuilder;
use crate::task::task_script_parser::subcommand_name_from_parse;
use crate::task::task_tool_scope;
use crate::toolset::env_cache::CachedEnv;
use crate::toolset::{PROJECT_TOOLS_ONLY_ENV, ProjectToolsOnly};
use eyre::{Result, eyre};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::iter::once;
use std::path::PathBuf;
use std::sync::Arc;

use super::{PreparedTaskContext, TaskExecutor, task_env_path};

impl TaskExecutor {
    fn insert_env_excluded_from_nested_mise_diff(
        env: &mut BTreeMap<String, String>,
        excluded_keys: &mut HashSet<String>,
        key: &str,
        value: String,
    ) {
        env.insert(key.to_string(), value);
        if key != crate::env::PATH_KEY.as_str() {
            excluded_keys.insert(key.to_string());
        }
    }

    fn env_for_nested_mise_diff(
        &self,
        env: &BTreeMap<String, String>,
        excluded_keys: &HashSet<String>,
    ) -> BTreeMap<String, String> {
        let mut env = env.clone();
        for key in excluded_keys {
            env.remove(key);
        }
        env
    }

    pub(super) async fn prepare_task_context(
        &self,
        config: &Arc<Config>,
        task: &Task,
        package_environment: Option<&jdix_core::PackageEnvironment>,
        otel_span_cx: Option<&opentelemetry::trace::SpanContext>,
    ) -> Result<PreparedTaskContext> {
        let mut tools = self.tool.clone();
        tools.extend(task.tool_args()?);
        let task_tool_args_env = crate::shims::task_tool_args_env(&tools)?;
        let ts_build_start = std::time::Instant::now();

        // A task that ran before this one may have installed or removed a
        // tool, in a process of its own that cannot tell this one.
        crate::toolset::install_state::forget_installed_checks();

        // Remote tasks need tools from the full config hierarchy rather than a
        // config file rooted at their downloaded source.
        let task_cf = if task.is_remote() {
            None
        } else {
            task.cf(config)
        };
        let project_tools_only = if task.global {
            ProjectToolsOnly::Off
        } else {
            ProjectToolsOnly::FromConfig
        };
        let mut toolset = Box::pin(self.context_builder.build_toolset_for_task(
            config,
            task,
            task_cf,
            &tools,
            project_tools_only,
        ))
        .await?;
        if task.enable_tools.is_some() {
            let task_aliases = Box::pin(
                self.context_builder
                    .toolset_backend_aliases(config, task, task_cf),
            )
            .await?;
            task_tool_scope::apply(config, task, &task_aliases, &tools, &mut toolset);
        }
        // The flake shell's variables are there for the task's env templates
        // to read. An explicit one's PATH entries lead the task's PATH.
        toolset.flake = self.context_builder.flake.clone();
        if let Some((shells, selection)) =
            Box::pin(self.context_builder.project_shell(config, task, task_cf)).await?
        {
            // Before the shell is prepared: a task that goes without it must
            // not fail with it.
            let (sandbox, _) =
                Box::pin(self.build_sandbox_and_output_dirs(task, config, SandboxUse::EnvOnly))
                    .await?;
            if sandbox.is_active() {
                crate::flake::left_out_of_sandbox(&format!("task {}", task.name));
            } else {
                toolset.flake = Box::pin(shells.get(config, selection)).await?;
            }
        }
        trace!(
            "task {} ToolsetBuilder::build took {}ms",
            task.name,
            ts_build_start.elapsed().as_millis()
        );

        crate::shims::ensure_command_wrapper_shims(config, &toolset)?;

        let env_render_start = std::time::Instant::now();
        // extra_vars contains resolved vars from the task's config hierarchy.
        let (mut env, task_env, extra_vars, mut env_remove, env_keys) = if task_cf.is_some()
            || task.mise_env().is_some()
        {
            Box::pin(
                self.context_builder
                    .resolve_task_env_with_config(config, task, task_cf, &toolset),
            )
            .await?
        } else {
            let env_config = TaskContextBuilder::env_config(config, task).await?;
            let (env, task_env, env_remove, keys) = task.render_env(&env_config, &toolset).await?;
            (env, task_env, None, env_remove, keys)
        };
        trace!(
            "task {} render_env took {}ms",
            task.name,
            env_render_start.elapsed().as_millis()
        );
        let mut nested_mise_diff_exclude_keys: HashSet<String> = task_env
            .iter()
            .map(|(key, _)| key.clone())
            .filter(|key| key.as_str() != crate::env::PATH_KEY.as_str())
            .chain(once("__MISE_DIFF".to_string()))
            .collect();
        if !self.timings || self.no_timings {
            Self::insert_env_excluded_from_nested_mise_diff(
                &mut env,
                &mut nested_mise_diff_exclude_keys,
                "MISE_TASK_TIMINGS",
                "0".to_string(),
            );
        }
        let mise_env_vars = match task.environments() {
            Some(envs) => envs.env_for_child(),
            None => crate::env::mise_env_for_child(),
        };
        for (key, value) in mise_env_vars {
            Self::insert_env_excluded_from_nested_mise_diff(
                &mut env,
                &mut nested_mise_diff_exclude_keys,
                key,
                value,
            );
        }
        if let Some(span_cx) = otel_span_cx {
            // Propagate trace context via the W3C env-carriers spec so
            // nested `mise run` and any OTEL-instrumented tools the task
            // invokes automatically join this distributed trace.
            // https://opentelemetry.io/docs/specs/otel/context/env-carriers/
            let mut carrier = BTreeMap::new();
            crate::otel::task_run_telemetry::inject_otel_context(&mut carrier, span_cx);
            // A TRACESTATE inherited from an upstream trace belongs to that
            // trace's span, not this one, so don't pass it on alongside the
            // new TRACEPARENT.
            if !carrier.contains_key("TRACESTATE") {
                env.remove("TRACESTATE");
                env_remove.insert("TRACESTATE".to_string());
            }
            for (key, value) in carrier {
                // Kept out of __MISE_DIFF so a nested `mise hook-env` doesn't
                // treat them as mise-managed env and unset the trace context.
                Self::insert_env_excluded_from_nested_mise_diff(
                    &mut env,
                    &mut nested_mise_diff_exclude_keys,
                    &key,
                    value,
                );
            }
        }
        if toolset.project_tools_only {
            Self::insert_env_excluded_from_nested_mise_diff(
                &mut env,
                &mut nested_mise_diff_exclude_keys,
                PROJECT_TOOLS_ONLY_ENV,
                "1".to_string(),
            );
        } else {
            // a task without the option may be started by one with it
            env.remove(PROJECT_TOOLS_ONLY_ENV);
            env_remove.insert(PROJECT_TOOLS_ONLY_ENV.to_string());
        }
        // The directory mise started in, before `--cd`/`MISE_CD` moved it.
        if let Some(cwd) = crate::env::original_cwd() {
            Self::insert_env_excluded_from_nested_mise_diff(
                &mut env,
                &mut nested_mise_diff_exclude_keys,
                "MISE_ORIGINAL_CWD",
                task_env_path(&cwd),
            );
        }

        // Prefer the task's own config root for project tasks. Global and
        // remote tasks retain the invoking project's root.
        let project_root = if task.global || task.is_remote() {
            config.project_root.clone().or(task.config_root.clone())
        } else {
            task.config_root.clone().or(config.project_root.clone())
        };
        if let Some(root) = project_root {
            Self::insert_env_excluded_from_nested_mise_diff(
                &mut env,
                &mut nested_mise_diff_exclude_keys,
                "MISE_PROJECT_ROOT",
                task_env_path(&root),
            );
        }
        if let Some(monorepo_root) = config.monorepo_root() {
            Self::insert_env_excluded_from_nested_mise_diff(
                &mut env,
                &mut nested_mise_diff_exclude_keys,
                "MISE_MONOREPO_ROOT",
                task_env_path(&monorepo_root),
            );
        }
        Self::insert_env_excluded_from_nested_mise_diff(
            &mut env,
            &mut nested_mise_diff_exclude_keys,
            "MISE_TASK_NAME",
            // The name `mise tasks ls` shows, so a file task `build.sh` sees `build`.
            task.shown_name().to_string(),
        );
        // Outside `--affected` these are left as inherited, so a `mise run` that an affected
        // task starts passes them on. Its own `--affected` reads the base and head.
        if let Some(revisions) = &self.affected {
            for (key, value) in [
                ("MISE_AFFECTED", "1"),
                ("MISE_AFFECTED_BASE", revisions.base.as_str()),
                ("MISE_AFFECTED_HEAD", revisions.head.as_str()),
            ] {
                Self::insert_env_excluded_from_nested_mise_diff(
                    &mut env,
                    &mut nested_mise_diff_exclude_keys,
                    key,
                    value.to_string(),
                );
            }
        }
        let task_color = self.output_handler.task_prefix_color(task);
        Self::insert_env_excluded_from_nested_mise_diff(
            &mut env,
            &mut nested_mise_diff_exclude_keys,
            "MISE_TASK_COLOR",
            task_color,
        );
        let task_file = task
            .file_path(config)
            .await?
            .unwrap_or(task.config_source.clone());
        Self::insert_env_excluded_from_nested_mise_diff(
            &mut env,
            &mut nested_mise_diff_exclude_keys,
            "MISE_TASK_FILE",
            task_env_path(&task_file),
        );
        if let Some(dir) = task_file.parent() {
            Self::insert_env_excluded_from_nested_mise_diff(
                &mut env,
                &mut nested_mise_diff_exclude_keys,
                "MISE_TASK_DIR",
                task_env_path(dir),
            );
        }
        if let Some(config_root) = &task.config_root {
            Self::insert_env_excluded_from_nested_mise_diff(
                &mut env,
                &mut nested_mise_diff_exclude_keys,
                "MISE_CONFIG_ROOT",
                task_env_path(config_root),
            );
        }
        if let Some(task_tool_args) = task_tool_args_env {
            Self::insert_env_excluded_from_nested_mise_diff(
                &mut env,
                &mut nested_mise_diff_exclude_keys,
                crate::shims::TASK_TOOL_ARGS_ENV,
                task_tool_args,
            );
        } else {
            env.remove(crate::shims::TASK_TOOL_ARGS_ENV);
            env_remove.insert(crate::shims::TASK_TOOL_ARGS_ENV.to_string());
        }
        // The report this run writes is not the report of a `mise run` the task starts, which
        // would otherwise overwrite it. A value the config or the task's env sets is passed
        // on, even one equal to the inherited value.
        let report_env = crate::task::run_report::REPORT_FILE_ENV;
        if std::env::var_os(report_env).is_some()
            && !env_keys
                .mise
                .iter()
                .any(|key| mise_util::env::env_key_eq(key, report_env))
        {
            env.retain(|key, _| !mise_util::env::env_key_eq(key, report_env));
            env_remove.insert(report_env.to_string());
        }
        if Settings::get().env_cache {
            let key = CachedEnv::ensure_encryption_key();
            Self::insert_env_excluded_from_nested_mise_diff(
                &mut env,
                &mut nested_mise_diff_exclude_keys,
                "__MISE_ENV_CACHE_KEY",
                key,
            );
        }

        let mut mise_env_keys = env_keys.mise;
        mise_env_keys.extend(nested_mise_diff_exclude_keys.iter().cloned());
        let rendered_defaults = env_keys.rendered_defaults;

        // Overlay the private child copy after both env resolution paths.
        // A nested mise inherits task env, including any search paths the
        // task set itself, but must undo our additions to those paths.
        // A nested mise cannot compose an explicit flake shell again, so it
        // inherits the shell's values rather than undoing them.
        let mut pristine = std::borrow::Cow::Borrowed(&*crate::env::PRISTINE_ENV);
        for (key, value) in crate::packages::activation::paths_for_child(
            package_environment,
            &mut env,
            &mut env_remove,
        )? {
            if nested_mise_diff_exclude_keys.contains(&key)
                && let Some(original) = env.get(&key)
            {
                // The diff stores originals in plaintext. Keep a redacted
                // task path out of __MISE_DIFF while still applying package paths;
                // a nested mise without packages intentionally retains the outer
                // package directories for that redacted variable rather than
                // persisting the redacted original in __MISE_DIFF.
                if config.redact(original) == *original {
                    nested_mise_diff_exclude_keys.remove(&key);
                    pristine.to_mut().insert(key.clone(), original.clone());
                }
            }
            mise_env_keys.insert(key.clone());
            env.insert(key, value);
        }
        // An explicit flake shell goes above the task's own environment and
        // the package paths composed for it. Apply the same precedence to the
        // diff baseline so nested mise inherits explicit flake values.
        if let Some(layer) = &self.context_builder.flake {
            layer.apply(&mut env, &mut env_remove)?;
            layer.mark(&mut env, &mut env_remove);
            pristine = std::borrow::Cow::Owned(layer.over(&pristine)?);
        }
        let mut certificates = toolset.certificates(config);
        certificates.decide(&mut env, &mut env_remove);
        let env_for_diff = self.env_for_nested_mise_diff(&env, &nested_mise_diff_exclude_keys);
        if let Ok(serialized) = EnvDiff::from_final_env(&pristine, &env_for_diff).serialize() {
            env.insert("__MISE_DIFF".into(), serialized);
        }

        // PRISTINE_ENV already lacks the inherited keys, so any that `env` holds were set by
        // mise itself
        let mise_set_inherited: BTreeSet<String> = mise_util::env::INHERITED_SECRET_KEYS
            .iter()
            .filter(|k| env.keys().any(|e| mise_util::env::env_key_eq(e, k)))
            .cloned()
            .collect();
        mise_util::env::strip_inherited_secrets_for_child(&mut env, &mut env_remove);

        // The task's `run` scripts see the tools it runs with, its own `tools` included, as
        // its env templates do.
        let template_extras = TaskTemplateExtras {
            vars: extra_vars,
            tools: Some(Arc::new(toolset.build_tools_tera_map(config))),
        };

        Ok(PreparedTaskContext {
            toolset,
            env,
            env_remove,
            task_env,
            template_extras,
            mise_set_inherited,
            mise_env_keys,
            rendered_defaults,
            certificates,
        })
    }

    pub(super) async fn parse_task_usage(
        &self,
        config: &Arc<Config>,
        task: &Task,
        env: &mut BTreeMap<String, String>,
        extras: TaskTemplateExtras,
    ) -> Result<Option<PathBuf>> {
        let task_file = task.file_path(config).await?;
        if let Some(file) = &task_file {
            task.ensure_linked_script_can_run(file)?;
        }
        let usage_args = || {
            if let Some(file) = &task_file {
                once(file.to_string_lossy().to_string())
                    .chain(task.args.iter().cloned())
                    .collect()
            } else {
                once(String::new())
                    .chain(task.args.iter().cloned())
                    .collect()
            }
        };
        let script = task_file.clone().map(crate::task::TaskScript::read);
        self.parse_usage_spec_and_init_env(config, task, env, usage_args, extras, script)
            .await?;
        Ok(task_file)
    }

    /// Parse `task`'s usage spec into `env`. `script` is the script [`Task::file_path`]
    /// resolved and the caller checked, the one the task then runs, so the spec is not read
    /// from whatever the `file` template renders a second time.
    async fn parse_usage_spec_and_init_env(
        &self,
        config: &Arc<Config>,
        task: &Task,
        env: &mut BTreeMap<String, String>,
        get_args: impl Fn() -> Vec<String>,
        extras: TaskTemplateExtras,
        script: Option<crate::task::TaskScript>,
    ) -> Result<()> {
        let bypass_usage_parser = task.should_bypass_usage_parser();
        if !task.raw_args {
            // usage_* variables are outputs of this task's argument parser,
            // so they must not influence spec discovery or parsing.
            crate::task::clear_usage_env(env);
        }
        let parsed = task
            .parse_usage_spec_with_file(config, self.cd.clone(), env, extras, script)
            .await;
        if bypass_usage_parser {
            // The spec is not used, so a broken one must not stop the task. Parsing still
            // runs first so task-variable redactions get registered; rendering the scripts
            // reports the broken spec.
            if let Err(err) = &parsed {
                trace!("Usage parser bypassed, spec failed to load: {err}");
            }
            trace!("Usage parser bypassed");
            return Ok(());
        }
        let (spec, _) = parsed?;
        let args = get_args();
        self.parse_usage_spec_and_init_env_from_spec(task, env, &args, &spec)
    }

    pub(super) fn parse_usage_spec_and_init_env_from_spec(
        &self,
        task: &Task,
        env: &mut BTreeMap<String, String>,
        args: &[String],
        spec: &usage::Spec,
    ) -> Result<()> {
        if !spec.cmd.args.is_empty()
            || !spec.cmd.flags.is_empty()
            || !spec.cmd.subcommands.is_empty()
        {
            let args = task.args_for_usage_parser(spec, args);
            trace!("Parsing usage spec for {:?}", args);
            // Pass env vars to Parser so it can resolve env= defaults in usage specs
            let env_map: std::collections::HashMap<String, String> =
                env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            let po = usage::Parser::new(spec)
                .with_env(env_map)
                .parse(&args)
                .map_err(|err| eyre!(err))?;
            for (k, v) in po.as_env() {
                trace!("Adding key {} value {} in env", k, v);
                env.insert(k, v);
            }
            // always export $usage_cmd when spec has subcommands so
            // shell scripts with `set -u` don't fail when none is chosen
            if !spec.cmd.subcommands.is_empty() {
                env.entry("usage_cmd".to_string()).or_default();
            }
            if let Some(subcmd) = subcommand_name_from_parse(&po.cmds) {
                trace!("Adding key usage_cmd value {} in env", subcmd);
                env.insert("usage_cmd".to_string(), subcmd);
            }
        } else {
            trace!("Usage spec has no args, flags, or subcommands");
        }

        Ok(())
    }
}
