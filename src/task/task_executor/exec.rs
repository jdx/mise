use crate::cmd::CmdLineRunner;
use crate::config::{Config, Settings};
use crate::duration;
use crate::file::display_path;
use crate::sandbox::SandboxConfig;
use crate::task::TaskArtifactCache;
use crate::task::task_cache::CommandInput;
use crate::task::task_cache_sandbox::{self, SandboxUse};
use crate::task::task_lock;
use crate::task::task_output::{TaskOutput, trunc};
use crate::task::task_source_checker::{remove_auto_output, task_cwd};
use crate::task::{Task, TaskCacheAudit, TaskCacheOutput};
use crate::ui::style;
use duct::IntoExecutablePath;
use itertools::Itertools;
use jdx_err::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::io::IsTerminal;
use std::ops::Deref;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use xx::file;

use super::shard::keep_own_shard_env;
#[cfg(windows)]
use super::shell::{cmd_shell_cannot_use_dir, unc_working_dir_error};
use super::shell::{display_first_command, file_task_shell, ps1_shim, runs_without_a_shell};
use super::{RuntimeLockGuard, TaskExecContext, TaskExecutor, acquire_runtime_lock};
use crate::secrets::SpawnSecrets;

const COMMAND_INPUT_TIMEOUT: Duration = Duration::from_secs(30);
const COMMAND_INPUT_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// Whether output must go through the redactor: a configured `redact` entry, or a value this
/// task was granted. A task without a grant holds no inherited secret (M2 strips them), so a
/// nested run keeps stdin and the terminal.
fn needs_redaction(config_redactions: bool, has_values: bool) -> bool {
    config_redactions || has_values
}

/// Raw output cannot be forced on a task that receives secret values: it needs the task's
/// own `raw`/`interactive` and a real terminal on both ends.
fn task_raw(has_values: bool, wants_raw: bool, task_wants_raw: bool, attended: bool) -> bool {
    if has_values {
        task_wants_raw && attended
    } else {
        wants_raw
    }
}

/// Push a failure onto `failed`, returning whether an earlier one was already
/// there. See [`TaskExecutor::add_failed_task`].
/// `filter_env` reads allowed names back from mise's own environment, which holds the report
/// path of the `mise run` that started this one. `env` has that name only when the config or
/// the task set it, so a name `env` lacks came from there and is dropped.
pub(super) fn strip_inherited_report_file(
    env: &BTreeMap<String, String>,
    filtered: &mut BTreeMap<String, String>,
) {
    let report_env = crate::task::run_report::REPORT_FILE_ENV;
    if !env
        .keys()
        .any(|key| mise_util::env::env_key_eq(key, report_env))
    {
        filtered.retain(|key, _| !mise_util::env::env_key_eq(key, report_env));
    }
}

impl TaskExecutor {
    pub(super) async fn exec_script(
        &self,
        script: &str,
        args: &[String],
        ctx: TaskExecContext<'_>,
    ) -> Result<()> {
        let config = Config::get().await?;
        let script = script.trim_start();
        let display_script = self.display_script_with_args(script, args, ctx.task, &config)?;
        // For display, skip leading shebang/blank/`set ...` boilerplate and join
        // backslash-continued lines so the header shows the first real command as a
        // single logical line (see display_first_command). When show_full_cmd is set,
        // keep the whole script instead — the reduction would otherwise discard every
        // line past the first command, making the setting a no-op (#10469, #9844).
        let display_script = if Settings::get().task.show_full_cmd {
            display_script
        } else {
            display_first_command(&display_script)
        };
        let cmd = match display_script.is_empty() {
            true => "$".to_string(),
            false => format!("$ {display_script}"),
        };
        ctx.run_log.push(config.redact(&cmd).trim());
        if !self.quiet(Some(ctx.task)) {
            let msg = style::ebold(trunc(ctx.prefix, config.redact(&cmd).trim()))
                .bright()
                .to_string();
            self.eprint(ctx.task, ctx.prefix, &msg)
        }

        if script.starts_with("#!") {
            // The rendered script can hold secrets that templates put there, so
            // other users must not be able to enter its directory while it runs.
            #[cfg(unix)]
            let dir = {
                use std::os::unix::fs::PermissionsExt;
                tempfile::Builder::new()
                    .permissions(std::fs::Permissions::from_mode(0o700))
                    .tempdir()?
            };
            #[cfg(not(unix))]
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("script");
            tokio::fs::write(&file, script.as_bytes()).await?;
            file::make_executable(&file)?;
            self.exec(&file, args, ctx).await
        } else {
            let (program, shell_args, cmd_verbatim) =
                self.get_cmd_program_and_args(script, ctx.task, args)?;
            self.exec_program(
                &program,
                &shell_args,
                cmd_verbatim,
                Some((script, args)),
                None,
                ctx,
            )
            .await
        }
    }

    pub(super) async fn resolve_cache_command_inputs(
        &self,
        task: &Task,
        config: &Arc<Config>,
        resolved_env: &BTreeMap<String, String>,
        // A cleanup task's probes are part of it: the failure kill spares them too.
        allow_during_interruption: bool,
    ) -> Result<Vec<CommandInput>> {
        let cache = task.cache.as_ref().expect("cache must be configured");
        if cache.command_inputs.is_empty() {
            return Ok(Vec::new());
        }
        let root = task_cwd(task, config).await?;
        let sandbox = self
            .build_sandbox_for_task(task, config, SandboxUse::Probe)
            .await?;
        let filtered_env = if sandbox.is_active() {
            let mut filtered = sandbox.filter_env(resolved_env);
            // filter_env reads allowed names back from mise's own process
            // environment, which still holds inherited secrets. A task that receives
            // secrets has no artifact cache, so grants never reach command inputs.
            mise_util::env::strip_inherited_secrets_for_child(&mut filtered, &mut BTreeSet::new());
            strip_inherited_report_file(resolved_env, &mut filtered);
            filtered
        } else {
            resolved_env.clone()
        };
        let timeout = task
            .timeout
            .as_ref()
            .and_then(|value| match duration::parse_duration(value) {
                Ok(timeout) => Some(timeout),
                Err(err) => {
                    warn!("invalid timeout {:?} for task {}: {err}", value, task.name);
                    None
                }
            })
            .unwrap_or(COMMAND_INPUT_TIMEOUT);
        let mut inputs = Vec::with_capacity(cache.command_inputs.len());
        for command in &cache.command_inputs {
            if command.trim().is_empty() {
                jdx_err::bail!(
                    "task {} cache command input must not be empty: {command:?}",
                    task.name
                );
            }
            let (program, args, cmd_verbatim) =
                self.get_cmd_program_and_args(command, task, &[])?;
            // The same refusal as in `exec_program`, and it matters more here: these commands feed
            // the cache key, so running them from C:\Windows would hash the wrong directory's
            // answer. Measured on 2026.8.6 with the project on a UNC share — a `command_inputs`
            // entry reading a file that exists in the project fails, while the same config on a
            // local path succeeds. `--dry-run` does not reach here (see the cache branch in
            // `run_task`), so there is nothing to exempt.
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
            let mut runner = runner
                .current_dir(&root)
                .env_clear()
                .envs(&filtered_env)
                .with_timeout(timeout)
                .with_sandbox(sandbox.clone())
                .spare_from_failure_kill(allow_during_interruption)
                .stop_waiting_if(self.run_failing(allow_during_interruption))
                .optimize_inline(command, &[], self.implicit_inline_shell(task));
            runner.apply_sandbox().await?;
            let (stdout_hash, stderr_hash) = runner
                .execute_hashes_async(COMMAND_INPUT_MAX_OUTPUT_BYTES)
                .await
                .wrap_err_with(|| {
                    format!("task {} cache command input failed: {command:?}", task.name)
                })?;
            inputs.push(CommandInput {
                command: command.clone(),
                stdout_hash,
                stderr_hash,
            });
        }
        Ok(inputs)
    }

    /// Run the task on the host of `mise run --on`: send what it reads, run it there with
    /// its output handled like a local task's, and bring its declared outputs back.
    pub(super) async fn exec_on_host(
        &self,
        config: &Arc<Config>,
        host: &crate::task::task_remote_exec::RemoteExec,
        dependencies: &[Task],
        guard: &mut Option<RuntimeLockGuard<'static>>,
        ctx: TaskExecContext<'_>,
    ) -> Result<()> {
        let task = ctx.task;
        let header = format!("$ mise run {} (on {})", task.display_name, host.name());
        ctx.run_log.push(config.redact(&header).trim());
        if !self.quiet(Some(task)) {
            let cmd = style::ebold(&header).bright().to_string();
            let cmd = trunc(ctx.prefix, config.redact(&cmd).trim());
            self.eprint(task, ctx.prefix, &cmd);
        }
        if guard.is_none() && !ctx.covered.is_covered() {
            *guard = Some(acquire_runtime_lock(task.interactive).await);
        }
        remove_auto_output(task, config).await?;
        let job = host.start(config, task, dependencies, ctx.env).await?;
        let on_host = TaskExecContext {
            on_host: true,
            ..ctx
        };
        if let Err(err) = self
            .exec_program(&job.program, &job.args, false, None, None, on_host)
            .await
        {
            // What ended is the SSH client. A `timeout` ends it alone, so the task may
            // still run on the host, in the directory a next attempt and the other
            // tasks of the run use. An interrupted run stops them all as it closes.
            if !crate::ui::ctrlc::is_cancelled() {
                host.stop(&job).await;
            }
            return Err(err);
        }
        Self::check_interruption(ctx.allow_during_interruption)?;
        // What a host built is not what any cache key of this machine describes, also
        // when this run does not look at the cache (`--task-cache off`) and so has no
        // key to clear the marker through. Before the outputs are replaced: with the
        // marker left, a later run would take the host's outputs for its own.
        TaskArtifactCache::forget_current(task, config)
            .await
            .wrap_err_with(|| {
                format!(
                    "task {} ran on {}, but its artifact cache state could not be cleared, so its outputs were not fetched",
                    task.name,
                    host.name()
                )
            })?;
        host.finish(config, task, job).await?;
        Ok(())
    }

    pub(super) async fn exec_file(
        &self,
        config: &Arc<Config>,
        file: &Path,
        guard: &mut Option<RuntimeLockGuard<'static>>,
        ctx: TaskExecContext<'_>,
    ) -> Result<()> {
        let args = ctx.task.args.iter().cloned().collect_vec();

        let header = format!("$ {} {}", display_path(file), args.join(" "));
        ctx.run_log.push(config.redact(&header).trim());
        if !self.quiet(Some(ctx.task)) {
            let cmd = format!("{} {}", display_path(file), args.join(" "))
                .trim()
                .to_string();
            let cmd = style::ebold(format!("$ {cmd}")).bright().to_string();
            let cmd = trunc(ctx.prefix, config.redact(&cmd).trim());
            self.eprint(ctx.task, ctx.prefix, &cmd);
        }

        if guard.is_none() && !ctx.covered.is_covered() {
            *guard = Some(acquire_runtime_lock(ctx.task.interactive).await);
        }
        self.exec(file, &args, ctx).await
    }

    async fn exec(&self, file: &Path, args: &[String], ctx: TaskExecContext<'_>) -> Result<()> {
        if runs_without_a_shell(file) {
            let program = file.display().to_string();
            return self
                .exec_program(&program, args, false, None, Some(file), ctx)
                .await;
        }
        // Resolved once, from the file the user wrote, and then used for both decisions below.
        let shell = file_task_shell(file, ctx.task)?;
        // Held, not dropped: the copy has to outlive the spawn below, and binding it here
        // is what keeps it on disk for exactly that long. See [`ps1_shim`].
        let shim = ps1_shim(file, &shell)?;
        let script = shim.as_deref().unwrap_or(file);
        let (program, args) = self.get_file_program_and_args(script, &shell, args)?;
        self.exec_program(&program, &args, false, None, Some(script), ctx)
            .await
    }

    async fn exec_program(
        &self,
        program: &str,
        args: &[String],
        cmd_verbatim: bool,
        inline: Option<(&str, &[String])>,
        // The file mise runs, when the task is one: a task file, or the copy
        // of a `#!` run script. `program` is its interpreter when a shell runs it.
        script_file: Option<&Path>,
        ctx: TaskExecContext<'_>,
    ) -> Result<()> {
        let TaskExecContext {
            task,
            env,
            env_remove,
            prefix,
            output_capture,
            run_log,
            allow_during_interruption,
            otel_span_cx,
            usage,
            secrets,
            mut fallbacks,
            covered: _,
            sandbox_tmp,
            on_host,
            on_spawn,
            retry,
        } = ctx;

        let sandbox_tmp = sandbox_tmp.filter(|_| !on_host).map(|dir| dir.path());
        #[cfg(not(windows))]
        let _ = cmd_verbatim;
        // `program` is shadowed several times below — `to_executable`, POSIX-shell resolution,
        // audit wrapping — so keep the shell mise was asked to spawn for the working-directory
        // check further down. `cmd_verbatim` is not a substitute: it is only set for inline
        // scripts, and a file task can reach cmd.exe through windows_default_file_shell_args.
        #[cfg(windows)]
        let requested_program = program.to_string();
        let config = Config::get().await?;
        let program = program.to_executable();
        // Granted values were registered with the redactor when they were resolved.
        let redactions = config.redactions();
        let has_values = secrets.is_some_and(SpawnSecrets::has_values);
        let needs_redaction = needs_redaction(crate::config::has_config_redactions(), has_values);
        let wants_raw = self.raw(Some(task));
        let raw = task_raw(
            has_values,
            wants_raw,
            task.raw || task.interactive,
            console::user_attended() && console::user_attended_stderr(),
        );
        if has_values && wants_raw && !raw {
            if task.raw || task.interactive {
                let setting = if task.interactive {
                    "interactive"
                } else {
                    "raw"
                };
                warn_once!(
                    "task {} sets {setting} = true, but its output is not a terminal, so mise redacts its output and does not connect stdin",
                    task.name
                );
            } else {
                warn_once!(
                    "task {} receives secrets, so mise ignores --raw and the raw setting for it and redacts its output; set raw = true or interactive = true on the task to hand it the terminal (then its output is not redacted)",
                    task.name
                );
            }
        }
        let (mut sandbox, output_dirs) = if on_host {
            // The sandbox is for the task, not for the SSH client that reaches it.
            (SandboxConfig::default(), Vec::new())
        } else {
            Box::pin(self.build_sandbox_and_output_dirs(task, &config, SandboxUse::Run)).await?
        };
        // The sandbox does not grant the flake shell's inputs yet, so the
        // task could not run what the shell puts on its PATH.
        jdx_err::ensure!(
            self.context_builder.flake.is_none() || !sandbox.is_active(),
            "task {} has sandbox restrictions, which --flake cannot be combined with yet",
            task.name
        );
        let _created_output_dirs = task_cache_sandbox::CreatedDirs::create(&output_dirs)?;
        // Under `cache.sandbox` the shared temp directory is closed and the task
        // writes to its own. A `#!` run script is a file mise wrote to the
        // shared one, which the task has to read to start, whether it runs
        // directly or as the argument of a shell. Only that file is added: a
        // shell outside the system directories needs `allow_read`, which puts
        // it in the cache key.
        if let Some(dir) = sandbox_tmp {
            if let Some(script) = script_file {
                sandbox
                    .allow_read
                    .push(dunce::canonicalize(script).unwrap_or_else(|_| script.to_path_buf()));
            }
            sandbox.allow_write.push(dunce::canonicalize(dir)?);
        }
        if let Some(secrets) = secrets
            && sandbox.effective_deny_read()
        {
            // as_file secrets live in files mise wrote for this task
            sandbox.allow_read.extend(
                secrets
                    .file_paths()
                    .map(|p| dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())),
            );
        }
        let sandbox_env;
        let env = if sandbox.is_active() {
            let mut filtered = sandbox.filter_env(env);
            // Lock names, not a secret: without them a nested `mise run` waits on its own
            // parent's lock.
            if let Some(locks) = env.get(task_lock::LOCKS_ENV) {
                filtered.insert(task_lock::LOCKS_ENV.to_string(), locks.clone());
            }
            keep_own_shard_env(env, &mut filtered);
            // filter_env reads allowed names back from mise's own process
            // environment, which still holds inherited secrets. `env_remove`
            // cannot undo this because the runner sets `env` afterwards.
            mise_util::env::strip_inherited_secrets_for_child(&mut filtered, &mut BTreeSet::new());
            strip_inherited_report_file(env, &mut filtered);
            if let Some(dir) = sandbox_tmp {
                filtered.insert("TMPDIR".to_string(), dir.to_string_lossy().into_owned());
            }
            sandbox_env = filtered;
            &sandbox_env
        } else {
            env
        };
        // Grants go in last, after the sandbox filter and the inherited-secret strip: a
        // granted key that shares a name with an inherited one must survive both. The
        // marker carries names only, so it survives `deny_env` too.
        let granted_env;
        let granted_env_remove;
        let changes = secrets.is_some() || self.secrets_denied.is_some() || sandbox.is_active();
        let (env, env_remove) = if changes {
            let mut e = env.clone();
            let mut r = env_remove.clone();
            fallbacks.retract(&mut e, &mut r, sandbox.effective_deny_env());
            // a nested `mise run` keeps refusing grants, as it does under hooks
            if let Some(denied) = self.secrets_denied {
                e.insert(
                    crate::secrets::DENIED_MARKER.to_string(),
                    denied.marker().to_string(),
                );
            }
            if let Some(secrets) = secrets {
                secrets.apply(&mut e, &mut r);
                if has_values {
                    r.remove(mise_util::env::SECRET_KEYS_MARKER);
                    e.insert(
                        mise_util::env::SECRET_KEYS_MARKER.to_string(),
                        secrets.marker_value(),
                    );
                }
            }
            fallbacks.decide(&mut e, &mut r);
            granted_env = e;
            granted_env_remove = r;
            (&granted_env, &granted_env_remove)
        } else {
            (env, env_remove)
        };
        // On Windows, resolve a POSIX shell to an absolute path before spawning it, so which
        // `bash` runs does not depend on how Win32 searches PATH. See discussion #6513.
        #[cfg(windows)]
        let program =
            crate::path::resolve_posix_shell_program_path(&program, env).unwrap_or(program);
        // strace records descendant argv, which would carry values
        let audit = if raw || self.dry_run || secrets.is_some() || on_host {
            None
        } else {
            TaskCacheAudit::prepare(task, &config).await?
        };
        let (program, args) = if let Some(audit) = &audit {
            audit.wrap(program, args)
        } else {
            (program, args.to_vec())
        };
        // Another task can fail while this one prepares its command. The sweep that stops
        // running tasks finds nothing of this one then, so it is held back here instead, and
        // counts as cancelled like a task the sweep stopped. A retry fails like the attempt
        // before it: the task ran, and its cleanup and history still apply. A failure
        // between this check and the spawn is caught once the command is registered.
        let run_failing = self.run_failing(allow_during_interruption);
        if run_failing() {
            if retry {
                bail!("not retried: the run is stopping because another task failed");
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                mise_util::errors::StoppedBeforeStart,
            )
            .into());
        }
        if let Some(on_spawn) = on_spawn {
            on_spawn();
        }
        let runner = CmdLineRunner::new(program.clone());
        // On Windows, `cmd_verbatim` means `args` are already wrapped for cmd.exe
        // and must be appended to the command line without std's MSVCRT-style
        // quoting (which would escape inner `"` as `\"` and break the command).
        // See `get_cmd_program_and_args` and discussion #9355.
        #[cfg(windows)]
        let runner = if cmd_verbatim {
            let runner = args.iter().fold(runner, |r, a| r.raw_arg(a));
            // The command line holds each forwarded arg escaped for cmd, which the redactor
            // cannot match, so it is shown as built from the redacted args.
            match inline {
                Some((script, forwarded)) if audit.is_none() && !forwarded.is_empty() => {
                    let redacted = forwarded.iter().map(|a| config.redact(a)).collect_vec();
                    runner.display_args(crate::path::cmd_verbatim_display_args(
                        &args, script, &redacted,
                    ))
                }
                _ => runner,
            }
        } else {
            runner.args(&args)
        };
        #[cfg(not(windows))]
        let runner = runner.args(&args);
        // Command inherits the current process environment in addition to the
        // explicit task env, so remove usage_* keys that argument parsing
        // intentionally cleared from the task env.
        let inherited_usage_keys = std::env::vars_os()
            .filter(|(key, _)| {
                let key = key.to_string_lossy();
                crate::task::is_usage_env_key(&key) && !crate::task::env_contains_key(env, &key)
            })
            .map(|(key, _)| key);
        let runner = inherited_usage_keys.fold(runner, |runner, key| runner.env_remove(key));
        let runner = env_remove
            .iter()
            .fold(runner, |runner, key| runner.env_remove(key));
        let mut cmd = runner
            .envs(env)
            .redact(redactions.deref().clone())
            .raw(raw)
            .with_sandbox(sandbox);
        if has_values && !raw {
            // redaction cannot be bypassed by the global raw setting
            cmd = cmd.never_raw();
        }
        if let Some((body, forwarded)) = inline {
            cmd = cmd
                .current_dir(task_cwd(task, &config).await?)
                .optimize_inline(
                    body,
                    forwarded,
                    audit.is_none() && self.implicit_inline_shell(task),
                );
        }
        if raw && needs_redaction {
            if task.interactive && !task.raw && !Settings::get().raw {
                hint!(
                    "interactive_redactions",
                    "interactive tasks bypass redactions—secrets may appear in terminal output",
                    ""
                );
            } else {
                hint!(
                    "raw_redactions",
                    "--raw will prevent mise from being able to use redactions",
                    ""
                );
            }
        }
        let output = self.output(Some(task));
        cmd.with_pass_signals();

        // Only tee output into the OTLP log pipeline when it is meant to be
        // seen and this process reads it. Under `raw` the child gets the
        // terminal directly, so the observers would never fire and the claim
        // path would invite a nested `mise run` to take over a stream nobody
        // is reading. The silent style is not exported either, whatever
        // selected it (`silent = true`, `--silent`, `--output silent`, a
        // task's `output`, or the `task.output` setting): the task cache and
        // the task log still pipe its streams, and the observers would fire.
        let forwards_output =
            self.output_forwarder.is_some() && !raw && output != TaskOutput::Silent;
        // Holds the claim directory for the lifetime of the command; dropping
        // it cleans up. See `otel::log_claim` for the hand-off protocol.
        // Failing to create it only costs the nested-run hand-off, which is no
        // reason to fail the task: nested output is then exported twice.
        let otel_claim_dir = forwards_output
            .then(|| {
                tempfile::tempdir()
                    .inspect_err(|err| debug!("otel: failed to create log claim dir: {err}"))
                    .ok()
            })
            .flatten();
        if forwards_output {
            let redacted_args: Vec<String> = task.args.iter().map(|a| config.redact(a)).collect();
            cmd = crate::otel::TaskOutputForwarder::attach_hooks(
                self.output_forwarder.as_ref(),
                &task.name,
                &redacted_args,
                otel_span_cx,
                otel_claim_dir
                    .as_ref()
                    .map(|dir| crate::otel::LogClaimWatcher::new(dir.path().to_path_buf())),
                crate::otel::ExportStreams {
                    stdout: !task.silent.suppresses_stdout(),
                    stderr: !task.silent.suppresses_stderr(),
                },
                cmd,
            );
        }

        // Task logs are opt-in (`task.logs`); off, nothing is piped or kept for them. On, the
        // log reads the streams only where mise already pipes them. `interleave` hands a task
        // without redactions the terminal itself, and piping it just to keep a log would
        // change what the task sees (colors, progress bars, isatty checks).
        let logs_output = Settings::get().task.logs
            && !raw
            && (!matches!(output, TaskOutput::Interleave | TaskOutput::Quiet)
                || needs_redaction
                || output_capture.is_some()
                || forwards_output);
        let captures_output = output_capture.is_some() || logs_output;

        match output {
            TaskOutput::Prefix => {
                if !task.silent.suppresses_stdout() {
                    cmd = cmd.with_on_stdout(|line| {
                        if console::colors_enabled() {
                            prefix_println!(prefix, "{line}\x1b[0m");
                        } else {
                            prefix_println!(prefix, "{line}");
                        }
                    });
                } else if captures_output {
                    cmd = cmd.with_on_stdout(|_| {});
                } else {
                    cmd = cmd.stdout(Stdio::null());
                }
                if !task.silent.suppresses_stderr() {
                    cmd = cmd.with_on_stderr(|line| {
                        if console::colors_enabled() {
                            self.eprint(task, prefix, &format!("{line}\x1b[0m"));
                        } else {
                            self.eprint(task, prefix, &line);
                        }
                    });
                } else if captures_output {
                    cmd = cmd.with_on_stderr(|_| {});
                } else {
                    cmd = cmd.stderr(Stdio::null());
                }
            }
            TaskOutput::Summary => {
                if !task.silent.suppresses_stdout() {
                    let handler = self.output_handler.clone();
                    let task_clone = task.clone();
                    let prefix_str = prefix.to_string();
                    cmd = cmd.with_on_stdout(move |line| {
                        handler.summary_stdout(&task_clone, &prefix_str, &line);
                    });
                } else if captures_output {
                    cmd = cmd.with_on_stdout(|_| {});
                } else {
                    cmd = cmd.stdout(Stdio::null());
                }
                if !task.silent.suppresses_stderr() {
                    let handler = self.output_handler.clone();
                    let task_clone = task.clone();
                    let prefix_str = prefix.to_string();
                    cmd = cmd.with_on_stderr(move |line| {
                        handler.summary_stderr(&task_clone, &prefix_str, &line);
                    });
                } else if captures_output {
                    cmd = cmd.with_on_stderr(|_| {});
                } else {
                    cmd = cmd.stderr(Stdio::null());
                }
            }
            TaskOutput::KeepOrder => {
                if !task.silent.suppresses_stdout() {
                    let state = self.output_handler.keep_order_state.clone();
                    let task_clone = task.clone();
                    let prefix_str = prefix.to_string();
                    cmd = cmd.with_on_stdout(move |line| {
                        state
                            .lock()
                            .unwrap()
                            .on_stdout(&task_clone, prefix_str.clone(), line);
                    });
                } else if captures_output {
                    cmd = cmd.with_on_stdout(|_| {});
                } else {
                    cmd = cmd.stdout(Stdio::null());
                }
                if !task.silent.suppresses_stderr() {
                    let state = self.output_handler.keep_order_state.clone();
                    let task_clone = task.clone();
                    let prefix_str = prefix.to_string();
                    cmd = cmd.with_on_stderr(move |line| {
                        state
                            .lock()
                            .unwrap()
                            .on_stderr(&task_clone, prefix_str.clone(), line);
                    });
                } else if captures_output {
                    cmd = cmd.with_on_stderr(|_| {});
                } else {
                    cmd = cmd.stderr(Stdio::null());
                }
            }
            TaskOutput::Replacing => {
                // Replacing mode shows a progress indicator unless both streams are suppressed
                if task.silent.suppresses_stdout() {
                    if captures_output {
                        cmd = cmd.with_on_stdout(|_| {});
                    } else {
                        cmd = cmd.stdout(Stdio::null());
                    }
                }
                if task.silent.suppresses_stderr() {
                    if captures_output {
                        cmd = cmd.with_on_stderr(|_| {});
                    } else {
                        cmd = cmd.stderr(Stdio::null());
                    }
                }
                // Show progress indicator except when both streams are fully suppressed
                if !task.silent.suppresses_both() {
                    let pr = self.output_handler.get_or_init_task_pr(task);
                    cmd = cmd.with_pr_arc(pr);
                }
            }
            TaskOutput::Timed => {
                if !task.silent.suppresses_stdout() {
                    let timed_outputs = self.output_handler.timed_outputs.clone();
                    cmd = cmd.with_on_stdout(move |line| {
                        timed_outputs
                            .lock()
                            .unwrap()
                            .insert(prefix.to_string(), (SystemTime::now(), vec![line]));
                    });
                } else if captures_output {
                    cmd = cmd.with_on_stdout(|_| {});
                } else {
                    cmd = cmd.stdout(Stdio::null());
                }
                if !task.silent.suppresses_stderr() {
                    cmd = cmd.with_on_stderr(|line| {
                        if console::colors_enabled() {
                            self.eprint(task, prefix, &format!("{line}\x1b[0m"));
                        } else {
                            self.eprint(task, prefix, &line);
                        }
                    });
                } else if captures_output {
                    cmd = cmd.with_on_stderr(|_| {});
                } else {
                    cmd = cmd.stderr(Stdio::null());
                }
            }
            TaskOutput::Silent => {
                if captures_output {
                    cmd = cmd.with_on_stdout(|_| {}).with_on_stderr(|_| {});
                } else {
                    cmd = cmd.stdout(Stdio::null()).stderr(Stdio::null());
                }
            }
            // `Quiet` is no longer returned by `output()` (verbosity is decoupled
            // from style; it maps to `Interleave`), but the variant still exists as
            // a config value so it's kept here for match exhaustiveness.
            TaskOutput::Quiet | TaskOutput::Interleave => {
                if has_values && !raw && std::io::stdin().is_terminal() {
                    let task_name = &task.name;
                    hint!(
                        "task_secrets_stdin",
                        "task {task_name} receives secrets, so mise redacts its output and does not connect stdin; set interactive = true on the task if it needs the terminal (its output is then not redacted)",
                        ""
                    );
                }
                if raw || !needs_redaction {
                    cmd = cmd.stdin(Stdio::inherit());
                }
                if output_capture.is_some() {
                    if task.silent.suppresses_stdout() {
                        cmd = cmd.with_on_stdout(|_| {});
                    }
                    if task.silent.suppresses_stderr() {
                        cmd = cmd.with_on_stderr(|_| {});
                    }
                } else if raw || !needs_redaction {
                    // Inheriting stdio hands the child the terminal directly,
                    // which would bypass the observer that tees lines to the
                    // collector — keep the pipe when log export is active.
                    if task.silent.suppresses_stdout() {
                        cmd = cmd.stdout(Stdio::null());
                    } else if !cmd.has_stdout_observer() {
                        cmd = cmd.stdout(Stdio::inherit());
                    }
                    if task.silent.suppresses_stderr() {
                        cmd = cmd.stderr(Stdio::null());
                    } else if !cmd.has_stderr_observer() {
                        cmd = cmd.stderr(Stdio::inherit());
                    }
                }
            }
        }
        // Keep the task's lines in the order it wrote them. Only for the styles that
        // print both streams alike, and not where stdout and stderr are kept apart
        // (the artifact cache and exported logs). Nor where a line is scrubbed of
        // secrets or URL credentials (redaction and the task log), which a write to
        // the other stream in the middle of one would break.
        #[cfg(unix)]
        if matches!(
            output,
            TaskOutput::Prefix | TaskOutput::KeepOrder | TaskOutput::Summary
        ) && !needs_redaction
            && !task.silent.suppresses_stdout()
            && !task.silent.suppresses_stderr()
            && output_capture.is_none()
            && !forwards_output
            && !logs_output
        {
            cmd = cmd.share_output_pipe();
        }
        if logs_output {
            let stdout = run_log.clone();
            let stderr = run_log.clone();
            cmd = cmd
                .with_stdout_observer(move |line| stdout.push(line))
                .with_stderr_observer(move |line| stderr.push(line));
        }
        if let Some(output_capture) = output_capture {
            let stdout = output_capture.clone();
            let stderr = output_capture.clone();
            cmd = cmd
                .with_stdout_observer(move |line| {
                    stdout
                        .lock()
                        .unwrap()
                        .push(TaskCacheOutput::Stdout(line.to_string()));
                })
                .with_stderr_observer(move |line| {
                    stderr
                        .lock()
                        .unwrap()
                        .push(TaskCacheOutput::Stderr(line.to_string()));
                });
        }
        let dir = task_cwd(task, &config).await?;
        if !dir.exists() {
            self.eprint(
                task,
                prefix,
                &format!(
                    "{} task directory does not exist: {}",
                    style::eyellow("WARN"),
                    display_path(&dir)
                ),
            );
        }
        // Not under `--dry-run`: nothing is spawned there, so a preview of what *would* run has no
        // reason to fail on where it would have run.
        #[cfg(windows)]
        if !self.dry_run && cmd_shell_cannot_use_dir(&requested_program, &dir) {
            jdx_err::bail!("{}", unc_working_dir_error(&dir));
        }
        cmd = cmd.current_dir(dir);
        if self.dry_run {
            return Ok(());
        }
        let effective_timeout =
            task.timeout
                .as_ref()
                .and_then(|s| match duration::parse_duration(s) {
                    Ok(d) => Some(d),
                    Err(e) => {
                        warn!("invalid timeout {:?} for task {}: {e}", s, task.name);
                        None
                    }
                });
        if let Some(timeout) = effective_timeout {
            cmd = cmd.with_timeout(timeout);
        }
        if let Some(usage) = usage {
            cmd = cmd.record_usage(usage.clone());
        }
        // Apply sandbox async (DNS resolution for macOS) before spawning.
        cmd.apply_sandbox().await?;
        // The run replaces the task's log only once its process started: a run cancelled
        // first, or whose program is missing or not executable, keeps the last log.
        let spawned_log = run_log.clone();
        #[cfg(unix)]
        let terminal_owner = raw && mise_ui::terminal_host::enabled();
        #[cfg(unix)]
        let _direct =
            (!raw && output == TaskOutput::Interleave && mise_ui::terminal_host::enabled())
                .then(mise_ui::terminal_host::direct_output);
        #[cfg(unix)]
        let _pause = terminal_owner
            .then(|| mise_ui::multi_progress_report::MultiProgressReport::get().pause_progress());
        #[cfg(unix)]
        let activity = {
            use clx::execution::protocol;
            // A task may only check the protocol version before writing to
            // the descriptor. Never hand it a stale fd or a partial context.
            let fd = protocol::descriptor().filter(|_| {
                !terminal_owner
                    && protocol::attached()
                    && self.output_handler.show_progress(task, output)
            });
            if let Some(fd) = fd {
                let activity = mise_ui::activity::Activity::start(&task.name, None);
                let parent = activity
                    .as_ref()
                    .map_or_else(protocol::parent, |a| a.id().to_owned());
                cmd = cmd
                    .env("CLX_PROGRESS_FD", fd.to_string())
                    .env("CLX_PROTOCOL_VERSION", protocol::VERSION)
                    .env("CLX_PARENT_ID", parent);
                activity
            } else {
                cmd = cmd
                    .env_remove("CLX_PROGRESS_FD")
                    .env_remove("CLX_PROTOCOL_VERSION")
                    .env_remove("CLX_PARENT_ID");
                None
            }
        };
        let result = cmd
            // Cleanup the run owes keeps running when another task fails.
            .spare_from_failure_kill(allow_during_interruption)
            .stop_once_registered_if(run_failing)
            .with_on_spawn(move || spawned_log.mark_spawned(logs_output))
            .execute_async_with_cancel_check(|| {
                !allow_during_interruption && crate::ui::ctrlc::is_cancelled()
            })
            .await;
        #[cfg(unix)]
        if let Some(activity) = activity {
            activity.finish(result.is_ok());
        }
        if let Some(audit) = audit {
            audit.report(task).await;
        }
        result?;
        trace!("{prefix} exited successfully");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env_diff::EnvDiff;

    #[test]
    fn needs_redaction_truth_table() {
        for (cfg, values, want) in [
            (false, false, false),
            (true, false, true),
            (false, true, true),
            (true, true, true),
        ] {
            assert_eq!(needs_redaction(cfg, values), want);
        }
    }

    #[test]
    fn raw_decision_table() {
        // (has_values, flag/setting wants raw, task.raw or interactive, terminal) -> raw
        for (has_values, wants_raw, task_raw_flag, tty, want) in [
            // without grants the usual rule applies
            (false, true, false, false, true),
            (false, false, false, true, false),
            // with grants a global flag or setting cannot take redaction away
            (true, true, false, true, false),
            (true, true, false, false, false),
            // the task's own raw/interactive works on a terminal only
            (true, true, true, true, true),
            (true, true, true, false, false),
            (true, false, true, true, true),
            (true, false, false, true, false),
        ] {
            assert_eq!(
                task_raw(has_values, wants_raw, task_raw_flag, tty),
                want,
                "{has_values} {wants_raw} {task_raw_flag} {tty}"
            );
        }
    }

    #[test]
    fn applying_grants_leaves_mise_diff_alone() {
        let original = crate::env_diff::EnvMap::from([("PATH".to_string(), "/bin".to_string())]);
        let mut final_env = original.clone();
        final_env.insert("FOO".into(), "bar".into());
        let diff = EnvDiff::from_final_env(&original, &final_env)
            .serialize()
            .unwrap();
        let mut env = final_env;
        env.insert("__MISE_DIFF".into(), diff.clone());
        let mut env_remove = BTreeSet::from(["DEPLOY_KEY".to_string()]);
        let secrets = SpawnSecrets::for_test(&[("DEPLOY_KEY", "deploy-s3cr3t")]);
        secrets.apply(&mut env, &mut env_remove);
        assert_eq!(env["__MISE_DIFF"], diff);
        assert_eq!(env["DEPLOY_KEY"], "deploy-s3cr3t");
        assert!(!env_remove.contains("DEPLOY_KEY"));
        let decoded = EnvDiff::deserialize(&env["__MISE_DIFF"]).unwrap();
        let keys: Vec<String> = decoded
            .to_patches()
            .iter()
            .map(|p| format!("{p:?}"))
            .collect();
        assert!(keys.iter().all(|k| !k.contains("DEPLOY_KEY")), "{keys:?}");
    }
}
