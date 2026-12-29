use crate::cmd::CmdLineRunner;
use crate::config::env_directive::EnvDirective;
use crate::config::{Config, Settings, SettingsExt};
use crate::duration;
use crate::task::Task;
use crate::task::task_cache_sandbox::SandboxUse;
use crate::task::task_source_checker::task_cwd;
use crate::tera::{contains_template_syntax, render_str};
use crate::ui::prompt::Confirmation;
use duct::IntoExecutablePath;
use jdx_err::{Context, Result, err};
use std::collections::{BTreeMap, BTreeSet};
use std::iter::once;
use std::process::Stdio;
use std::sync::Arc;

use super::TaskExecutor;
use super::exec::strip_inherited_report_file;
use super::shard::keep_own_shard_env;
#[cfg(windows)]
use super::shell::{cmd_shell_cannot_use_dir, unc_working_dir_error};

impl TaskExecutor {
    fn parse_confirm_default(default: &str) -> Result<bool> {
        match default.trim().to_ascii_lowercase().as_str() {
            "yes" | "y" | "true" => Ok(true),
            "no" | "n" | "false" => Ok(false),
            _ => Err(err!(
                "invalid task confirm default: {default:?}, expected one of yes/no/y/n/true/false"
            )),
        }
    }

    /// The template engine and context for task text rendered at run time, after the task's
    /// arguments are parsed: `{{ usage.* }}` reads the values `parse_task_usage` put in `env`.
    async fn usage_tera(
        config: &Arc<Config>,
        task: &Task,
        env: &BTreeMap<String, String>,
    ) -> Result<(crate::tera::TeraEngine, tera::Context)> {
        let config_root = task.config_root.clone().unwrap_or_default();
        let tera = crate::tera::get_tera(Some(&config_root));
        let mut tera_ctx = task.tera_ctx_for_usage(config).await?;
        let mut usage_ctx = std::collections::HashMap::new();
        for (key, value) in env {
            if let Some(usage_key) = key.strip_prefix("usage_") {
                usage_ctx.insert(usage_key.to_string(), tera::Value::from(value.clone()));
            }
        }
        tera_ctx.insert("usage", &usage_ctx);
        Ok((tera, tera_ctx))
    }

    /// Run the task's `skip_if` command and report whether it exited 0.
    ///
    /// Any other exit status means the task runs, like the condition of a shell `if`. A command
    /// that cannot start, times out, or ends on a signal fails the task: none of those says
    /// whether the work is already done. The command runs where the task would, under its shell,
    /// env and sandbox, with its output discarded and no stdin, so it cannot prompt.
    pub(super) async fn skip_if_met(
        &self,
        config: &Arc<Config>,
        task: &Task,
        env: &BTreeMap<String, String>,
        // A cleanup task's check is part of it: the failure kill spares it too.
        allow_during_interruption: bool,
    ) -> Result<bool> {
        let Some(command) = &task.skip_if else {
            return Ok(false);
        };
        let command = if contains_template_syntax(command) {
            let (mut tera, tera_ctx) = Self::usage_tera(config, task, env).await?;
            render_str(&mut tera, command, &tera_ctx)?
        } else {
            command.clone()
        };
        if command.trim().is_empty() {
            jdx_err::bail!("task {} skip_if must not be empty", task.name);
        }
        let root = task_cwd(task, config).await?;
        let sandbox = self
            .build_sandbox_for_task(task, config, SandboxUse::Probe)
            .await?;
        let filtered_env = if sandbox.is_active() {
            let mut filtered = sandbox.filter_env(env);
            // The same strip as for cache command inputs: filter_env reads allowed names back
            // from mise's own environment, which still holds inherited secrets.
            mise_util::env::strip_inherited_secrets_for_child(&mut filtered, &mut BTreeSet::new());
            strip_inherited_report_file(env, &mut filtered);
            keep_own_shard_env(env, &mut filtered);
            filtered
        } else {
            env.clone()
        };
        let (program, args, cmd_verbatim) = self.get_cmd_program_and_args(&command, task, &[])?;
        #[cfg(windows)]
        if cmd_shell_cannot_use_dir(&program, &root) {
            jdx_err::bail!("{}", unc_working_dir_error(&root));
        }
        #[cfg(not(windows))]
        let _ = cmd_verbatim;
        let program = program.to_executable();
        #[cfg(windows)]
        let program = crate::path::resolve_posix_shell_program_path(&program, &filtered_env)
            .unwrap_or(program);
        let runner = CmdLineRunner::new(program);
        #[cfg(windows)]
        let runner = if cmd_verbatim {
            args.iter().fold(runner, |runner, arg| runner.raw_arg(arg))
        } else {
            runner.args(&args)
        };
        #[cfg(not(windows))]
        let runner = runner.args(&args);
        // `optimize_inline` resets stdio, so the null streams come after it. `never_raw` keeps
        // `raw = true` from handing the check mise's own terminal.
        let mut runner = runner
            .current_dir(&root)
            .env_clear()
            .envs(&filtered_env)
            .with_sandbox(sandbox)
            .spare_from_failure_kill(allow_during_interruption)
            .stop_waiting_if(self.run_failing(allow_during_interruption))
            .optimize_inline(&command, &[], self.implicit_inline_shell(task))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .never_raw();
        if let Some(timeout) = task.timeout.as_ref().and_then(|value| {
            duration::parse_duration(value)
                .inspect_err(|err| {
                    warn!("invalid timeout {:?} for task {}: {err}", value, task.name)
                })
                .ok()
        }) {
            runner = runner.with_timeout(timeout);
        }
        runner.apply_sandbox().await?;
        // `execute_async` rather than `read`: its timeout stops the whole process tree, where
        // `read` kills only the shell and leaves the command it started running.
        match runner.execute_async().await {
            Ok(()) => Ok(true),
            Err(err) if crate::errors::ProcessError::get_exit_status(&err).is_some() => Ok(false),
            Err(err) => {
                Err(err.wrap_err(format!("task {} skip_if failed: {command:?}", task.name)))
            }
        }
    }

    pub(super) async fn check_confirmation(
        &self,
        config: &Arc<Config>,
        task: &Task,
        env: &BTreeMap<String, String>,
    ) -> Result<()> {
        if let Some(confirm) = &task.confirm
            && !Settings::get().yes
        {
            let texts = [
                Some(confirm.message()),
                confirm.yes_label(),
                confirm.no_label(),
            ];
            let mut rendered: Vec<Option<String>> =
                texts.iter().map(|t| t.map(str::to_string)).collect();
            if texts.iter().flatten().any(|t| contains_template_syntax(t)) {
                let (mut tera, tera_ctx) = Self::usage_tera(config, task, env).await?;
                for (slot, text) in rendered.iter_mut().zip(texts) {
                    if let Some(text) = text
                        && contains_template_syntax(text)
                    {
                        *slot = Some(render_str(&mut tera, text, &tera_ctx)?);
                    }
                }
            }
            let [message, yes_label, no_label]: [Option<String>; 3] =
                rendered.try_into().expect("three confirm texts");
            let message = message.unwrap_or_default();
            let default_yes = match confirm.default_value() {
                Some(default) => Self::parse_confirm_default(default)?,
                None => true, // keep backwards compatible default of yes if not specified
            };
            match crate::ui::prompt::confirm_with_labels(
                &message,
                default_yes,
                yes_label.as_deref(),
                no_label.as_deref(),
            ) {
                Ok(Confirmation::Yes) => {}
                Ok(Confirmation::No) => return Err(err!("aborted by user")),
                Ok(Confirmation::Unanswered) => {
                    return Err(err!(
                        "task requires confirmation but stdin ended before an answer; pass --yes to accept"
                    ));
                }
                Ok(Confirmation::Unavailable) => {
                    return Err(err!(
                        "task requires confirmation but there was nobody to ask; pass --yes to accept"
                    ));
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    /// Checks every grant in the task graph before the scheduler starts: static problems
    /// first, then one describe per distinct source. Every problem comes back in one error.
    /// Under `--dry-run` only the static checks run and fnox is never spawned.
    pub async fn preflight_secrets(
        &self,
        config: &Arc<Config>,
        tasks: impl Iterator<Item = &Task>,
    ) -> Result<()> {
        let mut items = vec![];
        let mut problems = vec![];
        let mut privilege_problem = false;
        let root_env_view = crate::secrets::EnvView::load(config).await;
        for task in tasks {
            let (grant, mut found) =
                crate::secrets::effective_grant(task, self.cli_secrets.as_ref(), false);
            // a task without a grant never needs the view (and must not pay for it)
            let env_view = if grant.is_empty() {
                root_env_view.clone()
            } else {
                root_env_view
                    .for_task(config, &self.context_builder, task, true)
                    .await
            };
            found.extend(crate::secrets::static_problems(
                task,
                &grant,
                self.secrets_denied,
                &env_view,
            ));
            // plaintext an age value decrypts to can read a composed key; found before fnox
            // is asked anything
            let age = crate::secrets::age_read_problems(task, &grant).await;
            privilege_problem |= !age.is_empty();
            found.extend(age);
            privilege_problem |= found.iter().any(|p| {
                matches!(
                    p.kind,
                    crate::secrets::ProblemKind::Remote | crate::secrets::ProblemKind::Denied
                )
            });
            if !grant.is_empty() && !self.dry_run {
                // the sandbox and a plainly declared env var decide before anything runs
                let sandbox = self
                    .build_sandbox_for_task(task, config, SandboxUse::EnvOnly)
                    .await?;
                let declared = env_view.declared_keys(task);
                found.extend(crate::secrets::sandbox_and_collision_problems(
                    task, &grant, &sandbox, &declared,
                ));
            }
            problems.extend(found);
            if !grant.is_empty() {
                items.push((task, grant));
            }
        }
        if items.is_empty() && problems.is_empty() {
            return Ok(());
        }
        if !items.is_empty() {
            Settings::get().ensure_experimental(mise_config::experimental::SECRETS.what)?;
            Settings::ensure_not_safe("mise secrets")?;
        }
        if !self.dry_run && !privilege_problem {
            let items: Vec<_> = items
                .iter()
                .map(|(task, grant)| (crate::secrets::Grantee::Task(task), grant.clone()))
                .collect();
            problems.extend(
                self.secrets
                    .preflight(config, &self.context_builder, &items)
                    .await?,
            );
        }
        if problems.is_empty() {
            return Ok(());
        }
        Err(crate::secrets::aggregate_error(&problems))
    }

    /// Validate a task invocation before the scheduler starts any task commands.
    /// Runtime execution repeats this work so configuration changes made while
    /// dependencies run are still detected.
    pub async fn preflight_task_usage(&self, config: &Arc<Config>, task: &Task) -> Result<()> {
        // A task `task.skip` names does not run, so nothing about it can stop the run, nor is its
        // script read.
        if task.skipped_by_setting() || task.should_bypass_usage_parser() {
            return Ok(());
        }

        // This path must remain side-effect free: a dependency may create an
        // env file consumed by this task, and source/plugin env hooks must not
        // run once here and again during execution. The display parser extracts
        // the usage declaration without resolving the complete task environment.
        let dynamic_usage = contains_template_syntax(&task.usage)
            || (task.usage.trim().is_empty()
                && task
                    .run_script_strings()
                    .iter()
                    .any(|script| contains_template_syntax(script)));
        if contains_template_syntax(&task.usage) {
            task.validate_template_syntax_for_preflight(&task.usage)
                .wrap_err_with(|| format!("invalid usage template for task {}", task.name))?;
        }
        if task.usage.trim().is_empty() {
            for script in task
                .run_script_strings()
                .into_iter()
                .filter(|script| contains_template_syntax(script))
            {
                task.validate_template_syntax_for_preflight(&script)
                    .wrap_err_with(|| {
                        format!("invalid task script template for task {}", task.name)
                    })?;
            }
        }
        if dynamic_usage {
            // The side-effect-free context intentionally omits task/subproject
            // env and vars. A dynamic template can still render successfully
            // with those empty maps while producing a different spec from the
            // runtime context, so only its syntax is safe to validate here.
            debug!(
                "deferring dynamic usage argument validation for task {} until execution",
                task.name
            );
            return Ok(());
        }
        if task.file_is_template() {
            // Rendering `file` takes the task's full context, its vars and env directives, and
            // runs an `exec` in the template, none of which may run here. Execution renders the
            // path and refuses a linked script before it reads it. The raw path is not a file to
            // read in its place.
            debug!(
                "deferring usage validation for task {} with a templated file until execution",
                task.name
            );
            return Ok(());
        }
        let spec = task.parse_usage_spec_for_preflight(config).await?;

        let mut env = crate::env::PRISTINE_ENV.clone();
        for directive in task.inherited_env.0.iter().chain(task.env.0.iter()) {
            Self::apply_literal_preflight_env(&mut env, directive);
        }
        for (directive, _) in &task.overlay_env {
            Self::apply_literal_preflight_env(&mut env, directive);
        }

        let task_file = task.file_path_raw();
        let usage_args: Vec<String> = if let Some(file) = &task_file {
            once(file.to_string_lossy().to_string())
                .chain(task.args.iter().cloned())
                .collect()
        } else {
            once(String::new())
                .chain(task.args.iter().cloned())
                .collect()
        };
        match self.parse_usage_spec_and_init_env_from_spec(task, &mut env, &usage_args, &spec) {
            Ok(()) => Ok(()),
            Err(_) if Self::has_unavailable_required_env_input(&spec.cmd, &env) => {
                let mut probe_env = env.clone();
                Self::fill_unavailable_required_env_inputs(&spec.cmd, &mut probe_env);
                match self.parse_usage_spec_and_init_env_from_spec(
                    task,
                    &mut probe_env,
                    &usage_args,
                    &spec,
                ) {
                    Ok(()) => {
                        debug!(
                            "deferring environment-backed usage validation for task {} until execution",
                            task.name
                        );
                        Ok(())
                    }
                    Err(independent_err) => Err(independent_err),
                }
            }
            Err(err) => Err(err),
        }
    }

    fn apply_literal_preflight_env(env: &mut BTreeMap<String, String>, directive: &EnvDirective) {
        match directive {
            EnvDirective::Val(key, value, _) if !contains_template_syntax(value) => {
                env.insert(key.clone(), value.clone());
            }
            EnvDirective::Default(key, value, _)
                if !contains_template_syntax(value)
                    && env.get(key).is_none_or(|current| current.is_empty()) =>
            {
                env.insert(key.clone(), value.clone());
            }
            EnvDirective::Rm(key, _) => {
                env.remove(key);
            }
            _ => {}
        }
    }

    fn has_unavailable_required_env_input(
        cmd: &usage::SpecCommand,
        env: &BTreeMap<String, String>,
    ) -> bool {
        cmd.args
            .iter()
            .any(|arg| arg.required && arg.env.as_ref().is_some_and(|key| !env.contains_key(key)))
            || cmd.flags.iter().any(|flag| {
                flag.required && flag.env.as_ref().is_some_and(|key| !env.contains_key(key))
            })
            || cmd
                .subcommands
                .values()
                .any(|subcmd| Self::has_unavailable_required_env_input(subcmd, env))
    }

    fn fill_unavailable_required_env_inputs(
        cmd: &usage::SpecCommand,
        env: &mut BTreeMap<String, String>,
    ) {
        for key in cmd
            .args
            .iter()
            .filter(|arg| arg.required)
            .filter_map(|arg| arg.env.as_ref())
            .chain(
                cmd.flags
                    .iter()
                    .filter(|flag| flag.required)
                    .filter_map(|flag| flag.env.as_ref()),
            )
        {
            env.entry(key.clone())
                .or_insert_with(|| "__MISE_PREFLIGHT_ENV_INPUT__".to_string());
        }
        for subcmd in cmd.subcommands.values() {
            Self::fill_unavailable_required_env_inputs(subcmd, env);
        }
    }
}
