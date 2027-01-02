use crate::hook_dependencies::HookDependencyRecorder;
use mlua::Table;
use mlua::prelude::*;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub(crate) fn mod_cmd(lua: &Lua) -> LuaResult<()> {
    let package: Table = lua.globals().get("package")?;
    let loaded: Table = package.get("loaded")?;
    let cmd = lua.create_table_from(vec![
        ("exec", lua.create_function(exec)?),
        ("stream", lua.create_function(stream)?),
    ])?;
    loaded.set("cmd", cmd.clone())?;
    loaded.set("vfox.cmd", cmd)?;

    // Route Lua's `os.execute` and `os.getenv` through mise's sanitized env
    // (registry `mise_env`), matching cmd.exec. Stock `os.execute` inherits
    // mise's raw process env, which during a combined `mise install` can carry
    // stale `tools = true` values (e.g. a `CLOUDSDK_PYTHON` rendered before its
    // python dependency was installed). Plugins that shell out via `os.execute`
    // (e.g. vfox-gcloud's install.sh) would otherwise use the stale value and
    // fail. When `mise_env` is unset, `os.execute`/`os.getenv` behave like stock.
    // (#10282, #10711)
    //
    // Reuse the existing `os` table so `os.time`/`os.date`/etc. are preserved; only
    // create one if `os` is absent (`nil`). A non-table `os` propagates the error
    // rather than being silently overwritten.
    let globals = lua.globals();
    let os: Table = match globals.get::<Option<Table>>("os")? {
        Some(os) => os,
        None => {
            let os = lua.create_table()?;
            globals.set("os", os.clone())?;
            os
        }
    };
    os.set("execute", lua.create_function(os_execute)?)?;
    os.set("getenv", lua.create_function(os_getenv)?)?;
    super::popen::mod_popen(lua)?;
    Ok(())
}

/// The directory hook children start in when the hook has been detached from
/// the user's working directory (`Plugin::detach_cmds_from_cwd`), or `None` when
/// they start in mise's own working directory.
pub(super) fn detached_cwd(lua: &Lua) -> LuaResult<Option<String>> {
    lua.named_registry_value::<Option<String>>("mise_cmd_cwd")
}

/// Variables that point git at a repository whatever its working directory is.
const GIT_CONTEXT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
];

fn remove_git_context_env(cmd: &mut Command) {
    for key in GIT_CONTEXT_ENV {
        cmd.env_remove(key);
    }
}

/// Start `cmd` in the detached directory, without the variables that would
/// select a repository again, when the hook has one. Runs after the mise env is
/// applied and before the hook's own `cwd` and `env` options, which still win.
fn apply_detached_cwd(lua: &Lua, cmd: &mut Command) -> LuaResult<()> {
    if let Some(cwd) = detached_cwd(lua)? {
        start_in(cmd, &cwd);
    }
    Ok(())
}

/// Start `cmd` in `cwd`, with a `PWD` naming it rather than the directory mise
/// was started in, and without the variables that select a repository.
pub(super) fn start_in(cmd: &mut Command, cwd: &str) {
    cmd.current_dir(cwd);
    cmd.env("PWD", cwd);
    remove_git_context_env(cmd);
}

/// Parse the shared `(command)` / `(command, options)` signature.
fn parse_command_args(args: mlua::MultiValue, fn_name: &str) -> LuaResult<(String, Option<Table>)> {
    match args.len() {
        1 => {
            let command: String = args.into_iter().next().unwrap().to_string()?;
            Ok((command, None))
        }
        2 => {
            let mut iter = args.into_iter();
            let command: String = iter.next().unwrap().to_string()?;
            let options: Table = iter.next().unwrap().as_table().unwrap().clone();
            Ok((command, Some(options)))
        }
        _ => Err(mlua::Error::RuntimeError(format!(
            "{fn_name} takes 1 or 2 arguments: (command) or (command, options)"
        ))),
    }
}

/// How often a timed command is checked for exit.
const TIMEOUT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Read the `timeout` option, a positive number of seconds. Fractions are allowed.
fn timeout_from_options(options: Option<&Table>) -> LuaResult<Option<Duration>> {
    let Some(options) = options else {
        return Ok(None);
    };
    let Some(secs) = options.get::<Option<f64>>("timeout")? else {
        return Ok(None);
    };
    if !secs.is_finite() || secs <= 0.0 {
        return Err(mlua::Error::RuntimeError(format!(
            "timeout must be a positive number of seconds, got {secs}"
        )));
    }
    // `Duration::from_secs_f64` panics outside `Duration`'s range, and a plugin can
    // pass any finite Lua number, so the conversion has to be checked.
    Duration::try_from_secs_f64(secs).map(Some).map_err(|e| {
        mlua::Error::RuntimeError(format!("timeout of {secs} seconds is out of range: {e}"))
    })
}

/// When the commands of a hook have to be finished; see `Vfox::cmd_time_limit`.
pub(crate) struct CmdTimeLimit {
    limit: Duration,
    end: Option<Instant>,
}

impl CmdTimeLimit {
    pub(crate) fn from_now(limit: Duration) -> Self {
        Self {
            limit,
            // `None` is further away than an `Instant` can be
            end: Instant::now().checked_add(limit),
        }
    }
}

/// How long the next command may run: its own `timeout`, or what is left of the hook's
/// time if that is less. Fails once none is left.
fn limited_timeout(lua: &Lua, timeout: Option<Duration>) -> LuaResult<Option<Duration>> {
    let Some(limit) = lua.app_data_ref::<CmdTimeLimit>() else {
        return Ok(timeout);
    };
    let Some(end) = limit.end else {
        return Ok(timeout);
    };
    let left = end.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(mlua::Error::RuntimeError(format!(
            "the hook did not finish within {:?}",
            limit.limit
        )));
    }
    Ok(Some(timeout.map_or(left, |timeout| timeout.min(left))))
}

/// Read the `shell` option, falling back to [`cmd_shell`] when it is absent.
///
/// Anything but a list of strings naming a program raises: falling back would run
/// a command written for one shell in another.
fn shell_from_options(lua: &Lua, options: Option<&Table>) -> LuaResult<Vec<String>> {
    let value = match options {
        Some(options) => options.get::<mlua::Value>("shell")?,
        None => mlua::Value::Nil,
    };
    let table = match value {
        mlua::Value::Nil => return cmd_shell(lua),
        mlua::Value::Table(table) => table,
        other => return Err(invalid_shell(&format!("got a {}", other.type_name()))),
    };
    let mut entries = 0;
    for pair in table.pairs::<mlua::Value, mlua::Value>() {
        pair?;
        entries += 1;
    }
    // Indexing 1..=entries finds both named keys and holes, either of which would
    // otherwise drop arguments without a word.
    let shell = (1..=entries)
        .map(|index| match table.raw_get::<mlua::Value>(index)? {
            mlua::Value::String(arg) => Ok(arg.to_str()?.to_string()),
            mlua::Value::Nil => Err(invalid_shell("got a table that is not a list")),
            other => Err(invalid_shell(&format!(
                "item {index} is a {}",
                other.type_name()
            ))),
        })
        .collect::<LuaResult<Vec<_>>>()?;
    if shell.first().is_none_or(|program| program.is_empty()) {
        return Err(invalid_shell("it names no program"));
    }
    Ok(shell)
}

fn invalid_shell(problem: &str) -> mlua::Error {
    mlua::Error::RuntimeError(format!(
        "shell must be a list of strings such as {{ \"pwsh\", \"-Command\" }}, but {problem}"
    ))
}

/// A command that could not be started, naming the program, which the `shell`
/// option lets a plugin choose.
fn spawn_error(cmd: &Command, err: std::io::Error) -> mlua::Error {
    mlua::Error::RuntimeError(format!(
        "Failed to execute command with {}: {err}",
        cmd.get_program().to_string_lossy()
    ))
}

/// `Instant::now() + timeout`, which panics on overflow for a large enough timeout.
fn deadline_from(timeout: Duration) -> LuaResult<Instant> {
    Instant::now().checked_add(timeout).ok_or_else(|| {
        mlua::Error::RuntimeError(format!(
            "timeout of {} seconds is too far in the future",
            timeout.as_secs_f64()
        ))
    })
}

fn timed_out_error(command: &str, timeout: Duration) -> mlua::Error {
    mlua::Error::RuntimeError(format!(
        "Command timed out after {:.3}s: {command}",
        timeout.as_secs_f64()
    ))
}

/// Kill a timed-out child and reap it.
///
/// A `kill` failure is only benign when the child had already exited between the last
/// poll and the signal; otherwise it is reported rather than followed by a `wait` that
/// would block until the still-live child exits, past the deadline.
fn kill_child(child: &mut Child) -> LuaResult<()> {
    // `cmd` never becomes the command it runs, so on Windows that is always a process of its own,
    // which would outlive it.
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &child.id().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if let Err(kill_err) = child.kill() {
        return match child.try_wait() {
            Ok(Some(_)) => Ok(()),
            _ => Err(mlua::Error::RuntimeError(format!(
                "Failed to kill timed-out command: {kill_err}"
            ))),
        };
    }
    child
        .wait()
        .map(|_| ())
        .map_err(|e| mlua::Error::RuntimeError(format!("Failed to reap timed-out command: {e}")))
}

/// Wait for `child` until `deadline`, killing it if that passes first. `Ok(None)` means
/// it was killed on timeout.
///
/// Except on Windows, only the direct child is killed — the shell mise spawned. A command
/// that forks its own background processes can leave them running; mise's own timeouts signal
/// the whole process tree, which needs platform APIs this crate does not depend on.
fn wait_with_timeout(child: &mut Child, deadline: Instant) -> LuaResult<Option<ExitStatus>> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Some(status)),
            Ok(None) => {}
            Err(e) => {
                return Err(mlua::Error::RuntimeError(format!(
                    "Failed to wait for command: {e}"
                )));
            }
        }
        if Instant::now() >= deadline {
            kill_child(child)?;
            return Ok(None);
        }
        std::thread::sleep(TIMEOUT_POLL_INTERVAL);
    }
}

/// A thread draining one of the child's pipes, whose result is collected under the
/// command's deadline rather than by an unconditional join.
struct Drain {
    rx: mpsc::Receiver<Vec<u8>>,
    abandoned: Arc<AtomicBool>,
}

impl Drain {
    fn new<R: Read + Send + 'static>(reader: Option<R>, abandoned: Arc<AtomicBool>) -> Self {
        let (tx, rx) = mpsc::channel();
        let flag = abandoned.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut reader) = reader {
                let mut chunk = [0u8; 8192];
                loop {
                    match reader.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            // Stop accumulating once the call has given up: a surviving
                            // descendant that keeps writing would otherwise grow this
                            // buffer without bound long after the caller saw its error.
                            if flag.load(Ordering::Relaxed) {
                                break;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                        }
                    }
                }
            }
            let _ = tx.send(buf);
        });
        Self { rx, abandoned }
    }

    /// What the reader captured, or `None` if `deadline` passed first.
    fn collect(&self, deadline: Instant) -> Option<Vec<u8>> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.rx.recv_timeout(remaining).ok()
    }
}

/// Abandoning on drop rather than at each failure site means every way out of
/// [`output_with_timeout`] stops the readers accumulating — including an error from
/// the wait path, where a child that survived `kill` may still be writing. By the time
/// a successful collection drops these, the reader has already sent and exited.
impl Drop for Drain {
    fn drop(&mut self) {
        self.abandoned.store(true, Ordering::Relaxed);
    }
}

/// `Command::output()`, with an optional deadline.
///
/// stdout and stderr are drained on their own threads: a timed command that fills a
/// pipe would otherwise block forever instead of timing out. Collecting from those
/// threads is bounded by the same deadline, because the shell exiting does not close
/// the pipes if a descendant it forked still holds them open.
fn output_with_timeout(
    cmd: &mut Command,
    timeout: Option<Duration>,
    command: &str,
) -> LuaResult<Output> {
    let Some(timeout) = timeout else {
        return cmd.output().map_err(|e| spawn_error(cmd, e));
    };
    let deadline = deadline_from(timeout)?;
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| spawn_error(cmd, e))?;
    let abandoned = Arc::new(AtomicBool::new(false));
    let stdout = Drain::new(child.stdout.take(), abandoned.clone());
    let stderr = Drain::new(child.stderr.take(), abandoned.clone());

    let Some(status) = wait_with_timeout(&mut child, deadline)? else {
        return Err(timed_out_error(command, timeout));
    };
    let (Some(stdout), Some(stderr)) = (stdout.collect(deadline), stderr.collect(deadline)) else {
        return Err(timed_out_error(command, timeout));
    };
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// `Command::status()`, with an optional deadline.
fn status_with_timeout(
    cmd: &mut Command,
    timeout: Option<Duration>,
    command: &str,
) -> LuaResult<ExitStatus> {
    let Some(timeout) = timeout else {
        return cmd.status().map_err(|e| spawn_error(cmd, e));
    };
    let deadline = deadline_from(timeout)?;
    let mut child = cmd.spawn().map_err(|e| spawn_error(cmd, e))?;
    wait_with_timeout(&mut child, deadline)?.ok_or_else(|| timed_out_error(command, timeout))
}

/// Whether `key` names `PWD`, which Windows spells in any case.
fn is_pwd(key: &std::ffi::OsStr) -> bool {
    key == "PWD" || (cfg!(windows) && key.eq_ignore_ascii_case("PWD"))
}

/// Apply the `cwd` and `env` options. Explicit env vars override the mise env.
fn apply_options(cmd: &mut Command, options: Option<&Table>) -> LuaResult<()> {
    let Some(options) = options else {
        return Ok(());
    };
    if let Ok(cwd) = options.get::<String>("cwd") {
        cmd.current_dir(Path::new(&cwd));
        // A `PWD` set for the detached directory or by the hook environment
        // would name the wrong directory now: point it at `cwd`, or drop it
        // when `cwd` is relative and the child must work it out.
        if cmd
            .get_envs()
            .any(|(key, value)| value.is_some() && is_pwd(key))
        {
            if Path::new(&cwd).is_absolute() {
                cmd.env("PWD", &cwd);
            } else {
                cmd.env_remove("PWD");
            }
        }
    }
    if let Ok(env) = options.get::<Table>("env") {
        for pair in env.pairs::<String, String>() {
            let (key, value) = pair?;
            cmd.env(key, value);
        }
    }
    Ok(())
}

fn exec(lua: &Lua, args: mlua::MultiValue) -> LuaResult<String> {
    let (command, options) = parse_command_args(args, "cmd.exec")?;

    let shell = shell_from_options(lua, options.as_ref())?;
    let mut cmd = command_from_shell(&shell, &command)?;

    // Apply mise-constructed environment if available in Lua registry.
    // This ensures mise-managed tools are on PATH when called from env module hooks.
    let has_mise_env = apply_mise_env(lua, &mut cmd)?;
    debug!("[cmd.exec] command={command:?} shell={shell:?} has_mise_env={has_mise_env}");
    apply_detached_cwd(lua, &mut cmd)?;

    apply_options(&mut cmd, options.as_ref())?;

    // `Command::output()` defaults stdin to null, but an explicitly configured
    // stdin takes precedence over that default, so `raw` can still connect it.
    cmd.stdin(stdin_for(lua));

    let timeout = limited_timeout(lua, timeout_from_options(options.as_ref())?)?;
    let output = output_with_timeout(&mut cmd, timeout, &command)?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if output.status.success() {
        Ok(stdout.to_string())
    } else {
        Err(mlua::Error::RuntimeError(format!(
            "Command failed with status {}: {}",
            output.status, stderr
        )))
    }
}

/// `cmd.stream` — run a command that owns the terminal: stdin connected, stdout and
/// stderr streamed rather than captured, returning the exit status.
///
/// This is the supported way for a hook to run something interactive. `cmd.exec` and
/// `os.execute` deliberately detach stdin because installs run in parallel and no
/// single child owns the terminal (see [`stdin_for`]). `cmd.stream` resolves that by
/// taking exclusivity instead: mise pauses the progress renderer and takes the same
/// exclusive lock `--raw` uses, so no other mise command — and no other plugin's
/// `os.execute` — runs while the child has the terminal.
fn stream(lua: &Lua, args: mlua::MultiValue) -> LuaResult<i64> {
    let (command, options) = parse_command_args(args, "cmd.stream")?;
    let shell = shell_from_options(lua, options.as_ref())?;
    let mut cmd = command_from_shell(&shell, &command)?;
    let has_mise_env = apply_mise_env(lua, &mut cmd)?;
    debug!("[cmd.stream] command={command:?} shell={shell:?} has_mise_env={has_mise_env}");
    apply_detached_cwd(lua, &mut cmd)?;
    apply_options(&mut cmd, options.as_ref())?;

    // Interactive by definition, so all three descriptors go to the terminal.
    cmd.stdin(Stdio::inherit());
    cmd.stdout(Stdio::inherit());
    cmd.stderr(Stdio::inherit());

    let timeout = timeout_from_options(options.as_ref())?;
    run_under_terminal_lock(lua, cmd, true, timeout, &command)
}

/// Run `cmd` to completion under mise's terminal lock, returning its exit status.
///
/// The child is moved into a Lua function so mise can run it inside its own guards
/// and drop them deterministically when it returns. `exclusive` asks for sole use of
/// the terminal (`cmd.stream`) rather than merely not overlapping one (`os.execute`).
/// Without the registry hook — standalone `vfox-cli`, or unit tests — nothing else is
/// competing for the terminal, so the command simply runs.
fn run_under_terminal_lock(
    lua: &Lua,
    cmd: Command,
    exclusive: bool,
    timeout: Option<Duration>,
    command: &str,
) -> LuaResult<i64> {
    let slot = std::sync::Mutex::new(Some(cmd));
    let command = command.to_string();
    let body = lua.create_function(move |lua, ()| {
        let mut cmd = slot.lock().unwrap().take().ok_or_else(|| {
            mlua::Error::RuntimeError("terminal lock body invoked more than once".to_string())
        })?;
        // only now: waiting for the lock takes time off the hook's
        let timeout = limited_timeout(lua, timeout)?;
        let status = status_with_timeout(&mut cmd, timeout, &command)?;
        Ok(status.code().unwrap_or(-1) as i64)
    })?;

    match lua.named_registry_value::<mlua::Function>("mise_terminal_lock") {
        Ok(lock) => lock.call::<i64>((exclusive, body)),
        Err(_) => body.call::<i64>(()),
    }
}

/// Apply the mise-constructed environment (Lua registry `mise_env`) to `cmd`,
/// clearing the inherited environment first so the child sees exactly the env
/// mise built. Returns true if it was applied; when `mise_env` is absent the
/// command's inherited environment is left untouched (stock behavior).
pub(super) fn apply_mise_env(lua: &Lua, cmd: &mut Command) -> LuaResult<bool> {
    if let Ok(mise_env) = lua.named_registry_value::<Table>("mise_env") {
        cmd.env_clear();
        for pair in mise_env.pairs::<String, String>() {
            let (key, value) = pair?;
            cmd.env(key, value);
        }
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Whether mise's `raw` setting is on, as published by `Plugin::set_raw_stdio`.
fn raw_stdio(lua: &Lua) -> bool {
    lua.named_registry_value::<bool>("mise_raw_stdio")
        .unwrap_or(false)
}

/// Stdin for a hook child. Children get `/dev/null` by default: `mise install`
/// runs tools in parallel (`jobs`, default 8), so a child reading stdin would race
/// its siblings for the same descriptor, and its prompt would appear under progress
/// bars where the user cannot see it. The `raw` setting is the opt-in for connecting
/// stdio, and it serializes installs (`jobs = 1` plus an exclusive lock), which makes
/// inheriting meaningful again. Mirrors the asdf backend, which has nulled stdin
/// unless `raw` since it was written (`src/plugins/script_manager.rs`). (#13254)
fn stdin_for(lua: &Lua) -> Stdio {
    if raw_stdio(lua) {
        Stdio::inherit()
    } else {
        Stdio::null()
    }
}

/// Drop-in replacement for Lua's `os.execute` that applies mise's sanitized env
/// (see [`apply_mise_env`]) and runs through the same shell as cmd.exec, while
/// keeping `os.execute`'s streaming output (stdout/stderr go to the terminal
/// rather than being captured). Stdin follows [`stdin_for`] like `cmd.exec`:
/// `/dev/null` unless `raw` is set. Returns the process exit code (Lua 5.1 convention:
/// `0` on success); `os.execute()` with no argument reports shell availability.
/// (#10282)
fn os_execute(lua: &Lua, command: Option<String>) -> LuaResult<i64> {
    let Some(command) = command else {
        // `os.execute()` with no argument: report that a shell is available.
        return Ok(1);
    };
    let shell = cmd_shell(lua)?;
    let mut cmd = command_from_shell(&shell, &command)?;
    let has_mise_env = apply_mise_env(lua, &mut cmd)?;
    debug!("[os.execute] command={command:?} shell={shell:?} has_mise_env={has_mise_env}");
    apply_detached_cwd(lua, &mut cmd)?;
    cmd.stdin(stdin_for(lua));
    // Shared, not exclusive: concurrent `os.execute` calls may overlap each other
    // as they always have, but none of them may overlap a `cmd.stream` child that
    // owns the terminal.
    run_under_terminal_lock(lua, cmd, false, None, &command)
}

/// Drop-in replacement for Lua's `os.getenv` that reads from the same
/// mise-constructed environment as `os.execute` when one is available. This
/// keeps in-process env reads consistent with shell-outs from env module hooks
/// when the user's shell has not run `mise activate`. (#10711)
fn os_getenv(lua: &Lua, key: String) -> LuaResult<Option<String>> {
    let value = match lua.named_registry_value::<Table>("mise_env") {
        Ok(mise_env) => lookup_env_table(&mise_env, &key)?,
        Err(_) => std::env::var(&key).ok(),
    };
    // Report the read, so a caller caching the hook's result can tell when
    // a variable it depends on has changed.
    if let Some(recorder) = lua.app_data_ref::<HookDependencyRecorder>() {
        let mut deps = recorder.lock().unwrap();
        deps.env_reads.entry(key).or_insert_with(|| value.clone());
    }
    Ok(value)
}

fn lookup_env_table(env: &Table, key: &str) -> LuaResult<Option<String>> {
    let exact = env.get::<Option<String>>(key)?;
    if exact.is_some() || !cfg!(windows) {
        return Ok(exact);
    }
    for pair in env.pairs::<String, String>() {
        let (env_key, env_value) = pair?;
        if env_key.eq_ignore_ascii_case(key) {
            return Ok(Some(env_value));
        }
    }
    Ok(None)
}

pub(super) fn cmd_shell(lua: &Lua) -> LuaResult<Vec<String>> {
    if let Ok(shell) = lua.named_registry_value::<Table>("mise_cmd_shell") {
        return shell.sequence_values::<String>().collect();
    }
    Ok(default_cmd_shell())
}

fn default_cmd_shell() -> Vec<String> {
    if cfg!(target_os = "windows") {
        vec!["cmd".to_string(), "/C".to_string()]
    } else {
        vec!["sh".to_string(), "-c".to_string()]
    }
}

pub(super) fn command_from_shell(shell: &[String], command: &str) -> LuaResult<Command> {
    let (program, args) = shell.split_first().ok_or_else(|| {
        mlua::Error::RuntimeError("cmd.exec shell command cannot be empty".to_string())
    })?;
    let mut cmd = Command::new(program);

    // cmd.exe does not understand the `\"` escaping that std's Windows argument
    // quoting uses for inner double quotes. Hand cmd command bodies through as
    // raw arguments instead, wrapped in one outer quote pair that `/s` removes.
    // This preserves commands such as `node -e "console.log(2 + 2)"`.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        let is_cmd = Path::new(program).file_name().is_some_and(|name| {
            name.eq_ignore_ascii_case("cmd") || name.eq_ignore_ascii_case("cmd.exe")
        });
        let runs_command = args
            .iter()
            .any(|arg| arg.eq_ignore_ascii_case("/c") || arg.eq_ignore_ascii_case("/k"));

        if is_cmd && runs_command {
            if !args.iter().any(|arg| arg.eq_ignore_ascii_case("/s")) {
                cmd.raw_arg("/s");
            }
            for arg in args {
                cmd.raw_arg(arg);
            }
            cmd.raw_arg(format!("\"{command}\""));
            return Ok(cmd);
        }
    }

    cmd.args(args);
    cmd.arg(command);
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pwd_is_matched_in_any_case_only_on_windows() {
        assert!(is_pwd("PWD".as_ref()));
        assert_eq!(is_pwd("Pwd".as_ref()), cfg!(windows));
        assert!(!is_pwd("OLDPWD".as_ref()));
    }

    #[test]
    #[cfg(unix)]
    fn a_hook_time_limit_stops_its_commands() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        lua.set_app_data(CmdTimeLimit::from_now(Duration::from_millis(200)));
        let started = Instant::now();
        // a `pcall` cannot make the time longer
        let (own, later, execute): (String, String, String) = lua
            .load(
                r#"
                local cmd = require("cmd")
                local _, own = pcall(cmd.exec, "exec sleep 20", { timeout = 10 })
                local _, later = pcall(cmd.exec, "echo hi")
                local _, execute = pcall(os.execute, "echo hi")
                return tostring(own), tostring(later), tostring(execute)
            "#,
            )
            .eval()
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(own.contains("timed out"), "{own}");
        for err in [later, execute] {
            assert!(err.contains("did not finish within 200ms"), "{err}");
        }

        // the time can also run out while a command waits for the terminal
        let lock = lua
            .create_function(|_, (_, body): (bool, mlua::Function)| {
                std::thread::sleep(Duration::from_millis(60));
                body.call::<i64>(())
            })
            .unwrap();
        lua.set_named_registry_value("mise_terminal_lock", lock)
            .unwrap();
        for call in [
            r#"os.execute("echo hi")"#,
            r#"require("cmd").stream("echo hi")"#,
        ] {
            lua.set_app_data(CmdTimeLimit::from_now(Duration::from_millis(50)));
            let err = lua.load(call).exec().unwrap_err().to_string();
            assert!(err.contains("did not finish within 50ms"), "{err}");
        }

        lua.set_app_data(CmdTimeLimit::from_now(Duration::MAX));
        lua.load(r#"require("cmd").exec("echo hi")"#)
            .exec()
            .unwrap();
    }

    #[test]
    fn test_cmd() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        let expected = if cfg!(windows) {
            "hello world\r\n"
        } else {
            "hello world\n"
        };
        lua.load(mlua::chunk! {
            local cmd = require("cmd")
            local result = cmd.exec("echo hello world")
            assert(result == $expected)
        })
        .exec()
        .unwrap();
    }

    #[test]
    fn test_cmd_with_cwd() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let temp_path = temp_dir.path();
        // Canonicalize to resolve symlinks (e.g., /var -> /private/var on macOS)
        let temp_path_canonical = temp_path
            .canonicalize()
            .unwrap_or_else(|_| temp_path.to_path_buf());
        let temp_dir_str = temp_path_canonical.to_string_lossy().to_string();
        let print_cwd_command = if cfg!(windows) { "cd" } else { "pwd" };
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        let result: String = lua
            .load(mlua::chunk! {
                local cmd = require("cmd")
                return cmd.exec($print_cwd_command, {cwd = $temp_dir_str})
            })
            .eval()
            .unwrap();
        let actual_path = Path::new(result.trim())
            .canonicalize()
            .unwrap_or_else(|_| result.trim().into());
        assert_eq!(actual_path, temp_path_canonical);
        // TempDir automatically cleans up when dropped
    }

    #[test]
    fn test_cmd_with_env() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        let print_env_command = if cfg!(windows) {
            "echo %TEST_VAR%"
        } else {
            "echo $TEST_VAR"
        };
        lua.load(mlua::chunk! {
            local cmd = require("cmd")
            -- Test with environment variables
            local result = cmd.exec($print_env_command, {env = {TEST_VAR = "hello"}})
            assert(result:find("hello") ~= nil)
        })
        .exec()
        .unwrap();
    }

    #[test]
    fn test_cmd_windows_compatibility() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();

        let test_command = "echo hello world";

        lua.load(format!(
            r#"
            local cmd = require("cmd")
            local result = cmd.exec("{test_command}")
            assert(result:find("hello world") ~= nil)
        "#
        ))
        .exec()
        .unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn test_cmd_exec_preserves_inner_quotes_with_cmd() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();

        let result: String = lua
            .load(
                r#"
                local cmd = require("cmd")
                return cmd.exec('echo "hello world"')
            "#,
            )
            .eval()
            .unwrap();

        assert_eq!(result, "\"hello world\"\r\n");
    }

    // os.execute must honor the mise_env registry (env_clear + mise_env) so
    // plugins shelling out via os.execute get mise's sanitized env, not the raw
    // process env (which may carry stale tools=true values). (#10282)
    #[test]
    #[cfg(unix)]
    fn test_os_execute_applies_mise_env() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        let env = lua.create_table().unwrap();
        // env_clear wipes PATH, so re-supply it for `sh` to resolve.
        env.set("PATH", std::env::var("PATH").unwrap_or_default())
            .unwrap();
        env.set("MISE_OS_EXEC_MARKER", "yes").unwrap();
        lua.set_named_registry_value("mise_env", env).unwrap();
        lua.load(
            r#"
            local ok = os.execute('[ "$MISE_OS_EXEC_MARKER" = yes ]')
            assert(ok == 0, "mise_env not applied to os.execute: " .. tostring(ok))
            local bad = os.execute('[ "$MISE_OS_EXEC_MARKER" = no ]')
            assert(bad ~= 0, "expected non-zero exit on false test")
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn test_os_getenv_reports_reads() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        let env = lua.create_table().unwrap();
        env.set("MISE_OS_GETENV_MARKER", "yes").unwrap();
        lua.set_named_registry_value("mise_env", env).unwrap();
        let recorder = HookDependencyRecorder::default();
        lua.set_app_data(recorder.clone());
        lua.load(
            r#"
            os.getenv("MISE_OS_GETENV_MARKER")
            os.getenv("MISE_OS_GETENV_MISSING")
        "#,
        )
        .exec()
        .unwrap();
        let reads = recorder.lock().unwrap().env_reads.clone();
        assert_eq!(
            reads,
            std::collections::BTreeMap::from([
                ("MISE_OS_GETENV_MARKER".to_string(), Some("yes".to_string())),
                ("MISE_OS_GETENV_MISSING".to_string(), None),
            ])
        );
    }

    #[test]
    #[cfg(windows)]
    fn test_os_execute_preserves_inner_quotes_with_cmd() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        let temp_dir = tempfile::TempDir::new().unwrap();
        let marker = temp_dir.path().join("os-execute-output.txt");
        let command = format!(r#"echo "hello world"> "{}""#, marker.display());

        assert_eq!(os_execute(&lua, Some(command)).unwrap(), 0);

        let output = std::fs::read_to_string(marker).unwrap();
        assert_eq!(output, "\"hello world\"\r\n");
    }

    #[test]
    fn test_os_getenv_applies_mise_env() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        let env = lua.create_table().unwrap();
        env.set("MISE_OS_GETENV_MARKER", "yes").unwrap();
        lua.set_named_registry_value("mise_env", env).unwrap();
        lua.load(
            r#"
            assert(os.getenv("MISE_OS_GETENV_MARKER") == "yes")
            assert(os.getenv("MISE_OS_GETENV_MISSING") == nil)
        "#,
        )
        .exec()
        .unwrap();
    }

    // Hook children must not inherit stdin unless `raw` is set: installs run in
    // parallel, so a child reading stdin would race its siblings for it. (#13254)
    #[test]
    #[cfg(unix)]
    fn test_cmd_exec_nulls_stdin_by_default() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        lua.load(
            r#"
            local cmd = require("cmd")
            -- `read` exits non-zero on immediate EOF, which cmd.exec raises.
            local ok = pcall(cmd.exec, "read line")
            assert(not ok, "expected cmd.exec child to see EOF on stdin")
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn test_os_execute_nulls_stdin_by_default() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        lua.load(
            r#"
            local code = os.execute("read line")
            assert(code ~= 0, "expected os.execute child to see EOF on stdin, got " .. tostring(code))
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn test_raw_stdio_follows_registry_flag() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        // An absent flag means non-raw, so stdin is detached.
        assert!(!raw_stdio(&lua));
        lua.set_named_registry_value("mise_raw_stdio", true)
            .unwrap();
        assert!(raw_stdio(&lua));
        lua.set_named_registry_value("mise_raw_stdio", false)
            .unwrap();
        assert!(!raw_stdio(&lua));
    }

    #[test]
    #[cfg(unix)]
    fn test_cmd_stream_returns_exit_status() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        lua.load(
            r#"
            local cmd = require("cmd")
            assert(cmd.stream("exit 0") == 0, "expected 0")
            assert(cmd.stream("exit 7") == 7, "expected 7")
        "#,
        )
        .exec()
        .unwrap();
    }

    // When mise registers a terminal lock, both cmd.stream and os.execute must run
    // their child through it rather than spawning directly — that runner is what
    // holds the progress pause and the lock. (#13254)
    #[test]
    #[cfg(unix)]
    fn test_terminal_lock_is_used_and_exclusivity_differs() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let runner = lua
            .create_function(move |_, (exclusive, body): (bool, mlua::Function)| {
                counter.fetch_add(1, Ordering::SeqCst);
                recorded.lock().unwrap().push(exclusive);
                body.call::<i64>(())
            })
            .unwrap();
        lua.set_named_registry_value("mise_terminal_lock", runner)
            .unwrap();
        lua.load(
            r#"
            local cmd = require("cmd")
            assert(cmd.stream("exit 3") == 3, "expected 3")
            assert(os.execute("exit 4") == 4, "expected 4")
        "#,
        )
        .exec()
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // cmd.stream needs the terminal to itself; os.execute only needs to not
        // overlap one that does.
        assert_eq!(*seen.lock().unwrap(), vec![true, false]);
    }

    #[test]
    #[cfg(unix)]
    fn test_cmd_exec_times_out() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        let started = Instant::now();
        lua.load(
            r#"
            local cmd = require("cmd")
            local ok, err = pcall(cmd.exec, "sleep 8", { timeout = 0.2 })
            assert(not ok, "expected cmd.exec to raise on timeout")
            assert(tostring(err):find("timed out"), "unexpected error: " .. tostring(err))
        "#,
        )
        .exec()
        .unwrap();
        // The child must actually be killed rather than waited out.
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    #[cfg(unix)]
    fn test_cmd_exec_under_timeout_returns_output() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        lua.load(
            r#"
            local cmd = require("cmd")
            local out = cmd.exec("echo hi", { timeout = 30 })
            assert(out:find("hi"), "expected output, got " .. tostring(out))
        "#,
        )
        .exec()
        .unwrap();
    }

    // A command that outfills the pipe buffer must still time out rather than
    // blocking forever on an undrained pipe.
    #[test]
    #[cfg(unix)]
    fn test_cmd_exec_timeout_with_noisy_child() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        let started = Instant::now();
        lua.load(
            r#"
            local cmd = require("cmd")
            -- 2MB is far past the pipe buffer, without the CPU cost of a larger burst.
            local ok = pcall(cmd.exec, "yes 2>/dev/null | head -c 2000000; sleep 8", { timeout = 0.3 })
            assert(not ok, "expected timeout")
        "#,
        )
        .exec()
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    #[cfg(unix)]
    fn test_cmd_stream_times_out() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        let started = Instant::now();
        lua.load(
            r#"
            local cmd = require("cmd")
            local ok, err = pcall(cmd.stream, "sleep 8", { timeout = 0.2 })
            assert(not ok, "expected cmd.stream to raise on timeout")
            assert(tostring(err):find("timed out"), "unexpected error: " .. tostring(err))
        "#,
        )
        .exec()
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn test_timeout_from_options_rejects_nonpositive() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        let opts = lua.create_table().unwrap();
        assert_eq!(timeout_from_options(Some(&opts)).unwrap(), None);
        opts.set("timeout", 1.5).unwrap();
        assert_eq!(
            timeout_from_options(Some(&opts)).unwrap(),
            Some(Duration::from_millis(1500))
        );
        opts.set("timeout", 0).unwrap();
        assert!(timeout_from_options(Some(&opts)).is_err());
        opts.set("timeout", -1).unwrap();
        assert!(timeout_from_options(Some(&opts)).is_err());
    }

    // A finite Lua number can still be outside `Duration`'s range; converting it
    // unchecked panicked the host. (#13263)
    #[test]
    fn test_timeout_out_of_range_is_an_error_not_a_panic() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        let options = lua.create_table().unwrap();

        // Past `Duration::MAX` (~1.8e19 seconds) on every platform.
        for bad in [1e300_f64, 1e30_f64] {
            options.set("timeout", bad).unwrap();
            let err = timeout_from_options(Some(&options))
                .expect_err("expected a rejection")
                .to_string();
            assert!(
                err.contains("out of range"),
                "unexpected error for {bad}: {err}"
            );
        }

        // Representable as a `Duration`, so whether `Instant` can hold the deadline is
        // platform-specific — it overflows on Linux but not on Windows. Either answer
        // is fine; what matters is that neither one panics.
        options.set("timeout", 2f64.powi(63)).unwrap();
        if let Some(timeout) = timeout_from_options(Some(&options)).unwrap() {
            let _ = deadline_from(timeout);
        }
    }

    // The shell can exit inside the deadline while a process it forked keeps the
    // pipes open. Collecting output has to be bounded too, or the call blocks for as
    // long as that descendant runs — 20s under a 0.3s timeout, before this. (#13263)
    #[test]
    #[cfg(unix)]
    fn test_timeout_bounds_a_descendant_holding_the_pipes() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        let started = Instant::now();
        lua.load(
            r#"
            local cmd = require("cmd")
            local ok, err = pcall(cmd.exec, "sleep 8 &", { timeout = 0.3 })
            assert(not ok, "expected a timeout")
            assert(tostring(err):find("timed out"), "unexpected error: " .. tostring(err))
        "#,
        )
        .exec()
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "call outlived its timeout: {:?}",
            started.elapsed()
        );
    }

    // A descendant that keeps writing after the timeout must not keep the abandoned
    // reader appending to an unbounded buffer. (#13263)
    #[test]
    #[cfg(unix)]
    fn test_timeout_abandons_a_noisy_descendant() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        let started = Instant::now();
        lua.load(
            r#"
            local cmd = require("cmd")
            -- A descendant that writes steadily well past the deadline, but a bounded
            -- number of times: an unbounded writer would outlive the test as an
            -- orphan, since killing the shell does not kill what it forked.
            local writer = "(i=0; while [ $i -lt 60 ]; do echo abcdefghijklmnopqrstuvwxyz;"
                .. " i=$((i+1)); sleep 0.05; done) &"
            local ok = pcall(cmd.exec, writer .. " sleep 5", { timeout = 0.3 })
            assert(not ok, "expected a timeout")
        "#,
        )
        .exec()
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "call outlived its timeout: {:?}",
            started.elapsed()
        );
    }

    // Every exit from output_with_timeout must stop the readers accumulating, not
    // just the two timeout branches: an error from the wait path (a child that
    // survived `kill`) returns via `?` and would otherwise leave them running. Drop
    // is what makes that hold for every path. (#13263)
    #[test]
    fn test_drain_abandons_its_reader_on_drop() {
        let abandoned = Arc::new(AtomicBool::new(false));
        {
            let _drain = Drain::new(None::<std::io::Empty>, abandoned.clone());
            assert!(!abandoned.load(Ordering::Relaxed));
        }
        assert!(
            abandoned.load(Ordering::Relaxed),
            "dropping a Drain must signal its reader to stop accumulating"
        );
    }

    #[test]
    fn test_cmd_shell_from_registry() {
        let lua = Lua::new();
        let shell = lua
            .create_sequence_from(["custom-shell", "-custom-arg"])
            .unwrap();
        lua.set_named_registry_value("mise_cmd_shell", shell)
            .unwrap();

        assert_eq!(
            cmd_shell(&lua).unwrap(),
            vec!["custom-shell".to_string(), "-custom-arg".to_string()]
        );
    }

    #[test]
    fn test_command_from_shell_appends_command() {
        let shell = vec!["custom-shell".to_string(), "-custom-arg".to_string()];
        let command = command_from_shell(&shell, "echo hello").unwrap();

        assert_eq!(command.get_program(), "custom-shell");
        assert_eq!(
            command
                .get_args()
                .map(|arg| arg.to_string_lossy().to_string())
                .collect::<Vec<_>>(),
            vec!["-custom-arg".to_string(), "echo hello".to_string()]
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_shell_option_selects_the_shell() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        lua.load(
            r#"
            local cmd = require("cmd")
            -- `printf` stands in for a shell: the command reaches it as one argument.
            local out = cmd.exec("a $HOME b", { shell = { "printf", "[%s]" } })
            assert(out == "[a $HOME b]", "unexpected output: " .. out)
            local code = cmd.stream("exit 7", { shell = { "sh", "-e", "-c" } })
            assert(code == 7, "expected 7, got " .. tostring(code))
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn test_shell_option_selects_the_shell_on_windows() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        lua.load(
            r#"
            local cmd = require("cmd")
            local shell = { "powershell.exe", "-NoLogo", "-NoProfile", "-NonInteractive", "-Command" }
            local out = cmd.exec('$x = "a b"; Write-Output "[$x]"', { shell = shell })
            assert(out == "[a b]\r\n", "unexpected output: " .. out)
            local code = cmd.stream("exit 7", { shell = shell })
            assert(code == 7, "expected 7, got " .. tostring(code))
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn test_shell_option_rejects_anything_but_a_list_of_strings() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        lua.load(
            r#"
            local cmd = require("cmd")
            local bad = {
                "pwsh -Command",
                true,
                {},
                { "" },
                { "sh", 1 },
                { "sh", nil, "-c" },
                { "sh", flag = "-c" },
            }
            for i, shell in ipairs(bad) do
                for _, run in ipairs({ cmd.exec, cmd.stream }) do
                    local ok, err = pcall(run, "exit 0", { shell = shell })
                    assert(not ok, "case " .. i .. " was accepted")
                    assert(tostring(err):find("shell must be a list"), tostring(err))
                end
            end
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn test_shell_option_names_a_missing_program() {
        let lua = Lua::new();
        mod_cmd(&lua).unwrap();
        lua.load(
            r#"
            local cmd = require("cmd")
            local shell = { "mise-no-such-shell", "-c" }
            for _, options in ipairs({ { shell = shell }, { shell = shell, timeout = 5 } }) do
                for _, run in ipairs({ cmd.exec, cmd.stream }) do
                    local ok, err = pcall(run, "exit 0", options)
                    assert(not ok, "expected a spawn failure")
                    assert(tostring(err):find("mise%-no%-such%-shell"), tostring(err))
                end
            end
        "#,
        )
        .exec()
        .unwrap();
    }
}
