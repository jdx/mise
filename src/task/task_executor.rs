use crate::args::ToolArg;
use crate::cmd::CmdLineRunner;
use crate::config::env_directive::{EnvDirective, Rendered};
use crate::config::{Config, Settings, SettingsExt};
use crate::duration;
use crate::env_diff::EnvDiff;
use crate::file::{can_execute_directly, display_path, replace_path, strip_utf8_bom};
use crate::sandbox::SandboxConfig;
use crate::task::RunEntryExt;
use crate::task::TaskArtifactCache;
use crate::task::TaskRunPhase;
use crate::task::task_cache::{
    CommandInput, TaskCacheContext, TaskCacheMissReason, TaskCacheRestore,
};
use crate::task::task_cache_sandbox::{self, SandboxUse};
use crate::task::task_context_builder::TaskContextBuilder;
use crate::task::task_helpers::task_gets_keep_order_slot;
use crate::task::task_list::split_task_spec;
use crate::task::task_lock;
use crate::task::task_output::{TaskOutput, trunc};
use crate::task::task_output_handler::OutputHandler;
use crate::task::task_run_log::TaskRunLog;
use crate::task::task_scheduler::{Cover, SchedMsg};
use crate::task::task_script_parser::subcommand_name_from_parse;
use crate::task::task_source_checker::{
    dependencies_covered_by_sources, dependency_snapshot, remove_auto_output, save_checksum,
    sources_are_fresh, task_cwd, unkeyed_dependency_inputs,
};
use crate::task::task_sources::TaskOutputsExt;
use crate::task::task_tool_scope;
use crate::task::workspace::git::WorkspaceGitRevisions;
use crate::task::{
    Deps, FailedTasks, GetMatchingExt, Task, TaskCacheAudit, TaskCacheMode, TaskCacheOutput,
};
use crate::task::{TaskCompletionState, TaskDependencyState, TaskTemplateExtras};
use crate::tera::{contains_template_syntax, render_str};
use crate::toolset::Toolset;
use crate::toolset::env_cache::CachedEnv;
use crate::ui::prompt::Confirmation;
use crate::ui::{style, time};
use duct::IntoExecutablePath;
use eyre::{Context, Report, Result, bail, ensure, eyre};
use indexmap::IndexMap;
#[cfg(windows)]
use indoc::formatdoc;
use itertools::Itertools;
#[cfg(unix)]
use nix::errno::Errno;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::IsTerminal;
use std::iter::once;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, Weak};
use std::time::{Duration, SystemTime};
use tokio::sync::Mutex;
use tokio::sync::RwLock;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError, mpsc, oneshot};
use xx::file;

use crate::secrets::{SecretBroker, SecretsDenied, SpawnSecrets};

/// Global lock for interactive task exclusivity.
/// Interactive tasks acquire a write lock (exclusive), non-interactive tasks acquire a read lock (shared).
static TASK_RUNTIME_LOCK: LazyLock<RwLock<()>> = LazyLock::new(|| RwLock::new(()));
type TaskOutputCapture = Arc<StdMutex<Vec<TaskCacheOutput>>>;

const COMMAND_INPUT_TIMEOUT: Duration = Duration::from_secs(30);
const COMMAND_INPUT_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

pub struct TaskRunContext<'a> {
    pub task: &'a Task,
    pub config: &'a Arc<Config>,
    pub sched_tx: Arc<mpsc::UnboundedSender<SchedMsg>>,
    pub completion_state: TaskCompletionState,
    pub dependency_state: TaskDependencyState,
    pub semaphore: Arc<Semaphore>,
    pub permit: &'a mut Option<OwnedSemaphorePermit>,
    pub allow_during_interruption: bool,
    /// Context of this task's live OpenTelemetry span, when trace export is on.
    pub otel_span_cx: Option<opentelemetry::trace::SpanContext>,
    /// Collects what the task's commands used, for its span.
    pub usage: Option<Arc<crate::cmd::UsageRecorder>>,
    /// A task another task's run entry started. It never receives a command-line grant.
    pub injected: bool,
    /// Started by a run entry of a task that holds task locks: it runs under that task's
    /// `--jobs` permit and terminal and never takes either itself.
    pub covered: Cover,
    /// Set once the task's env has been resolved and its secrets registered for redaction.
    pub env_resolved: Option<Arc<AtomicBool>>,
    /// This execution's entry in the run report, when the run writes one.
    pub report_id: Option<usize>,
}

#[derive(Clone, Copy)]
struct TaskExecContext<'a> {
    task: &'a Task,
    env: &'a BTreeMap<String, String>,
    env_remove: &'a BTreeSet<String>,
    prefix: &'a str,
    output_capture: Option<&'a TaskOutputCapture>,
    /// This run's output, kept for `mise tasks log`.
    run_log: &'a Arc<TaskRunLog>,
    allow_during_interruption: bool,
    /// Context of this task's live OpenTelemetry span, used to correlate
    /// exported log records with the task that produced them.
    otel_span_cx: Option<&'a opentelemetry::trace::SpanContext>,
    /// Collects what the task's run entries used, for its span.
    usage: Option<&'a Arc<crate::cmd::UsageRecorder>>,
    /// The values this task was granted. Added to the child's env only inside `exec_program`,
    /// after every render and after `__MISE_DIFF` was computed.
    secrets: Option<&'a SpawnSecrets>,
    /// Runs under its locked parent's terminal, so it never takes the runtime lock.
    covered: Cover,
    /// The private temp directory of a task that runs under `cache.sandbox`,
    /// shared by all of its run entries.
    sandbox_tmp: Option<&'a Arc<tempfile::TempDir>>,
    /// The program is the SSH client of `mise run --on`: the task itself runs on the host,
    /// where the host's mise sandboxes and audits it.
    on_host: bool,
    /// Called as each of the task's commands is about to start, to count its attempt.
    on_spawn: Option<&'a (dyn Fn() + Sync)>,
    /// The commands run for a retry, which a run stopping because another task failed does
    /// not start.
    retry: bool,
}

struct TaskRunEntriesContext<'a> {
    config: &'a Arc<Config>,
    exec: TaskExecContext<'a>,
    task_env: &'a [(String, String)],
    sched_tx: Arc<mpsc::UnboundedSender<SchedMsg>>,
    /// The task's hold on the terminal, taken here if it has none. Left with the caller, so
    /// a retry runs under the same hold.
    guard: &'a mut Option<RuntimeLockGuard<'static>>,
    completion_state: &'a TaskCompletionState,
    semaphore: Arc<Semaphore>,
    permit: &'a mut Option<OwnedSemaphorePermit>,
    /// The task holds task locks, so it keeps its permit and terminal while tasks its run
    /// entries start run under them.
    holds_locks: bool,
    /// The `tools` map of the toolset the task runs with, for its templated run entries.
    template_extras: &'a TaskTemplateExtras,
    /// What the command line granted the task, which its parallel scripts also receive.
    cli_grant: Option<crate::secrets::SecretGrant>,
}

struct PreparedTaskContext {
    toolset: Toolset,
    env: BTreeMap<String, String>,
    env_remove: BTreeSet<String>,
    task_env: Vec<(String, String)>,
    /// Vars from the task's config hierarchy and the task toolset's `tools`, for rendering
    /// its usage spec and `run` scripts.
    template_extras: TaskTemplateExtras,
    /// Inherited secret keys that mise's own config set for this task. M2's strip removes
    /// them from `env`, so G11 needs them recorded first.
    mise_set_inherited: BTreeSet<String>,
    /// Every key mise itself sets for this task, whatever its value.
    mise_env_keys: BTreeSet<String>,
    /// keys whose task-env `default` rendered
    rendered_defaults: BTreeSet<String>,
}

/// Format a task path for a child process without leaking the mixture of `/` and `\` that
/// `PathBuf` preserves when a Windows root is joined to a multi-component config pattern.
///
/// Extended-length paths are exempt: `/` is an ordinary character after the `\\?\` prefix, so
/// rewriting it there could change which file the value names. Unix paths are returned unchanged.
pub(super) fn task_env_path(path: &Path) -> String {
    let path = path.display().to_string();
    #[cfg(windows)]
    {
        if path.starts_with(r"\\?\") {
            path
        } else {
            path.replace('/', "\\")
        }
    }
    #[cfg(not(windows))]
    {
        path
    }
}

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

/// Takes the terminal for fnox's prompt, exactly as an `interactive = true` task does.
struct TaskTerminal<'a> {
    executor: &'a TaskExecutor,
    task: &'a Task,
    prefix: &'a str,
    /// the task already holds the write guard (`confirm_guard`)
    holds_write: bool,
}

#[async_trait::async_trait]
impl crate::secrets::TerminalAccess for TaskTerminal<'_> {
    async fn acquire(
        &self,
        pending: &crate::secrets::Pending,
    ) -> Option<tokio::sync::RwLockWriteGuard<'static, ()>> {
        self.executor.eprint(
            self.task,
            self.prefix,
            &format!("secrets: asking fnox for {}", pending.describe()),
        );
        if self.holds_write {
            return None;
        }
        match TASK_RUNTIME_LOCK.try_write() {
            Ok(guard) => Some(guard),
            Err(_) => {
                self.executor.eprint(
                    self.task,
                    self.prefix,
                    &format!(
                        "task {}: waiting for running tasks to finish so fnox can use the terminal",
                        self.task.name
                    ),
                );
                Some(TASK_RUNTIME_LOCK.write().await)
            }
        }
    }
}

#[derive(Clone, Copy)]
struct TaskInjectionContext<'a> {
    config: &'a Arc<Config>,
    /// The task whose run entry is injecting these tasks. keep-order anchors the
    /// injected blocks at this task's position.
    parent: &'a Task,
    task_env: &'a [(String, String)],
    sched_tx: &'a Arc<mpsc::UnboundedSender<SchedMsg>>,
    completion_state: &'a TaskCompletionState,
    allow_during_interruption: bool,
    /// The injected tasks run under the parent's permit and terminal.
    covered: Cover,
}

#[allow(dead_code)] // Guards are held for their Drop impl, not read
enum RuntimeLockGuard<'a> {
    Read(tokio::sync::RwLockReadGuard<'a, ()>),
    Write(tokio::sync::RwLockWriteGuard<'a, ()>),
}

async fn acquire_runtime_lock(interactive: bool) -> RuntimeLockGuard<'static> {
    if interactive {
        RuntimeLockGuard::Write(TASK_RUNTIME_LOCK.write().await)
    } else {
        RuntimeLockGuard::Read(TASK_RUNTIME_LOCK.read().await)
    }
}

fn resolve_task_sandbox_path(p: &Path, task_base: Option<&Path>) -> PathBuf {
    if p.as_os_str().is_empty() {
        return PathBuf::new();
    }
    let p = replace_path(p);
    if p.is_absolute() {
        p
    } else if let Some(base) = task_base {
        base.join(p)
    } else {
        p
    }
}

/// Build the single-line command shown in a task's header (the `$ ...` line).
///
/// Skips leading shebang/blank/`set ...` boilerplate so the first real command is
/// shown, and joins backslash-continued lines into one logical line. Without the
/// join, a command wrapped across physical lines would display only its first line
/// ending in `\`, and any extra CLI args would be glued onto that dangling
/// backslash (e.g. `$ echo foo \ --bar`). Returns the whole script if it contains
/// only boilerplate.
///
/// A trailing backslash with no following line is left untouched, so a literal
/// trailing backslash that is data rather than a continuation (e.g. a Windows path
/// like `echo C:\tmp\`) is shown as-is. The remaining ambiguity — a literal `\` at
/// the end of a line that *is* followed by another line — is still treated as a
/// continuation, which is acceptable for a display-only string.
fn display_first_command(script: &str) -> String {
    let mut lines = script.lines();
    let Some(first) = lines.find(|line| {
        let t = line.trim_start();
        !t.is_empty() && !t.starts_with("#!") && t != "set" && !t.starts_with("set ")
    }) else {
        return script.to_string();
    };
    let mut cmd = first.to_string();
    while cmd.trim_end().ends_with('\\') {
        let Some(next) = lines.next() else {
            // Trailing backslash with no continuation line: keep it (literal data).
            break;
        };
        let truncated = cmd.trim_end();
        let base = truncated[..truncated.len() - 1].trim_end().to_string();
        let next = next.trim();
        cmd = if base.is_empty() || next.is_empty() {
            format!("{base}{next}")
        } else {
            format!("{base} {next}")
        };
    }
    cmd
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
enum InlineArgsStyle {
    PosixCommandText,
    /// fish takes its arguments in the command text as the POSIX shells do, but not their
    /// quoting: inside `'...'` it reads `\'` as a quote and `\\` as a backslash. POSIX quoting
    /// writes a `'` as `'\''` and copies a backslash through, so an argument holding `\'` would
    /// end its own string there and the rest of it would run as commands.
    FishCommandText,
    /// mise's built-in shell takes its arguments in the command text, but reads no `\'` outside
    /// quotes, which is how POSIX quoting writes a `'`.
    BuiltinShellText,
    CmdCommandText,
    SeparateArgv,
    /// An `env` wrapper whose program mise cannot tell, or one that starts cmd, whose quoting is
    /// for a command line mise hands cmd itself. The shell may read any quoting, so only
    /// arguments that no shell quotes go in, as they are.
    Unknown,
}

/// Whether the shell mise is about to spawn cannot use `dir` as its working directory.
///
/// cmd.exe refuses a UNC working directory. It says so on stderr, starts in `C:\Windows` instead,
/// and carries on — so the task runs somewhere the user never asked for while mise reports success.
/// Reuses [`crate::path::is_cmd_shell_program`] and [`crate::file::is_unc_path`]; both already know
/// the shapes involved, including `cmd`/`cmd.exe`/`CMD.EXE` and the verbatim `\\?\UNC\` form.
#[cfg(windows)]
fn cmd_shell_cannot_use_dir(program: &str, dir: &Path) -> bool {
    crate::path::is_cmd_shell_program(Path::new(program)) && crate::file::is_unc_path(dir)
}

/// What to say when it cannot. Names both ways out, because neither setting is guessable.
#[cfg(windows)]
fn unc_working_dir_error(dir: &Path) -> String {
    formatdoc! {r#"
        cmd.exe cannot use a UNC path as a working directory

          working directory: {dir}

        It would start in C:\Windows instead and run the command there, so mise stops rather
        than running it somewhere you did not ask for.

        Use a shell that accepts UNC paths, either for this task:

          shell = "pwsh -c"

        or for every task:

          mise settings windows_default_inline_shell_args="pwsh -c"

        A file task takes its shell from windows_default_file_shell_args instead."#,
        dir = display_path(dir),
    }
}

fn inline_args_style(program: &str, shell_args: &[String]) -> InlineArgsStyle {
    inline_args_style_on(program, shell_args, cfg!(windows))
}

/// [`inline_args_style`] on Windows or elsewhere, so that the Windows rules are tested anywhere.
fn inline_args_style_on(program: &str, shell_args: &[String], windows: bool) -> InlineArgsStyle {
    if !super::task_script_parser::is_env(program) {
        return launched_shell_args_style(program, shell_args, windows);
    }
    // mise starts `env`, and the program `env` starts reads the arguments, so they are quoted for
    // that program, as the template functions quote theirs.
    let shell = once(program.to_string())
        .chain(shell_args.iter().cloned())
        .collect_vec();
    let Some(command) = super::task_script_parser::resolve_env(
        &shell,
        super::task_script_parser::EnvWords::Separate,
    ) else {
        return InlineArgsStyle::Unknown;
    };
    let Some((program, shell_args)) = command.split_first() else {
        return InlineArgsStyle::Unknown;
    };
    match launched_shell_args_style(program, shell_args, windows) {
        // cmd's rules shape the command line mise hands cmd itself, which `env` would get.
        InlineArgsStyle::CmdCommandText => InlineArgsStyle::Unknown,
        style => style,
    }
}

/// The style for `program` when mise starts it itself.
fn launched_shell_args_style(
    program: &str,
    shell_args: &[String],
    windows: bool,
) -> InlineArgsStyle {
    // The built-in shell reads its arguments from the command text on every platform.
    if super::builtin_shell::is_builtin_shell(program, shell_args) {
        return InlineArgsStyle::BuiltinShellText;
    }
    if crate::path::program_stem(Path::new(program)).as_deref() == Some("fish") {
        return InlineArgsStyle::FishCommandText;
    }
    if windows {
        let runs_command = shell_args
            .iter()
            .any(|f| f.eq_ignore_ascii_case("/c") || f.eq_ignore_ascii_case("/k"));
        if crate::path::is_cmd_shell_program(Path::new(program)) && runs_command {
            return InlineArgsStyle::CmdCommandText;
        }
        if !crate::path::is_posix_shell_program(Path::new(program)) {
            return InlineArgsStyle::SeparateArgv;
        }
    }
    InlineArgsStyle::PosixCommandText
}

/// `script` with `args` appended for `style`. `None` when the style is
/// [`InlineArgsStyle::Unknown`] and an argument needs quoting in some shell.
fn append_inline_args(script: &str, args: &[String], style: InlineArgsStyle) -> Option<String> {
    let args = match style {
        InlineArgsStyle::PosixCommandText => shell_words::join(args),
        InlineArgsStyle::FishCommandText => args
            .iter()
            .map(|arg| crate::shell::fish_escape(arg.into()))
            .join(" "),
        InlineArgsStyle::BuiltinShellText => super::builtin_shell::join_args(args),
        InlineArgsStyle::CmdCommandText => args
            .iter()
            .map(|arg| crate::path::escape_arg_for_cmd_line(arg))
            .join(" "),
        InlineArgsStyle::SeparateArgv => return Some(script.to_string()),
        InlineArgsStyle::Unknown => {
            if !args
                .iter()
                .all(|arg| super::task_script_parser::no_shell_quotes(arg))
            {
                return None;
            }
            args.join(" ")
        }
    };
    Some(match (script.is_empty(), args.is_empty()) {
        (true, true) => String::new(),
        (true, false) => args,
        (false, true) => script.to_string(),
        (false, false) => format!("{script} {args}"),
    })
}

/// The refusal of a task's arguments when mise cannot tell which shell reads them.
fn unknown_inline_shell_error(task: &Task, shell: &[String]) -> eyre::Report {
    eyre!(
        "task {}: mise cannot tell which program its shell `{}` starts, so it cannot quote the \
         task's arguments for it. Name the program after `env` and its options, for example \
         `env bash -c`.",
        task.name,
        shell.join(" "),
    )
}

/// Refuse an argument whose `"` or `%` cmd might read as syntax because it lands on a side of a
/// pipe. See [`crate::path::cmd_arg_unsafe_in_pipe`].
fn check_cmd_pipe_args(task: &Task, script: &str, args: &[String]) -> Result<()> {
    if crate::path::cmd_arg_unsafe_in_pipe(script, args).is_some() {
        bail!(
            "task {}: an argument contains `\"` or `%` and would land on a side of a pipe in \
             cmd.exe, which cmd may parse a second time, so mise cannot escape it safely. Move \
             the pipe into a script file, or use another shell, for example \
             `shell = \"pwsh -c\"`.",
            task.name,
        );
    }
    Ok(())
}

/// Push a failure onto `failed`, returning whether an earlier one was already
/// there. See [`TaskExecutor::add_failed_task`].
/// `filter_env` reads allowed names back from mise's own environment, which holds the report
/// path of the `mise run` that started this one. `env` has that name only when the config or
/// the task set it, so a name `env` lacks came from there and is dropped.
fn strip_inherited_report_file(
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

fn record_failed_task(failed: &FailedTasks, task: Task, status: Option<i32>) -> bool {
    let mut failed = failed.lock().unwrap();
    let was_stopping = !failed.is_empty();
    failed.push((task, status.or(Some(1))));
    was_stopping
}

/// Configuration for TaskExecutor
pub struct TaskExecutorConfig {
    pub force: bool,
    pub cd: Option<PathBuf>,
    pub shell: Option<String>,
    pub tool: Vec<ToolArg>,
    pub timings: bool,
    pub no_timings: bool,
    pub continue_on_error: bool,
    pub dry_run: bool,
    pub skip_deps: bool,
    pub task_cache: TaskCacheMode,
    pub task_cache_explain: bool,
    pub task_cache_explain_json: bool,
    /// `mise run --lock-timeout` or `task.lock_timeout`: how long a task waits for a lock.
    pub lock_timeout: Option<Duration>,
    /// CLI-level sandbox overrides (merged with task-level sandbox config)
    pub sandbox: crate::sandbox::SandboxConfig,
    /// Where `as_file` secrets are written for this run (0700, removed with the run).
    pub secrets_file_dir: PathBuf,
    /// Set by launchers that start tasks without a person asking for them.
    pub secrets_denied: Option<SecretsDenied>,
    /// `mise run --secrets` and `--secrets-all`: what the tasks named on the command line get.
    pub cli_secrets: Option<crate::secrets::CliSecretGrant>,
    /// The revisions `mise run --affected` compares, passed on to every task of the run.
    pub affected: Option<WorkspaceGitRevisions>,
    /// `mise run --shard`: the slice of each task's `shard` files this run executes.
    pub shard: Option<crate::task::task_shard::Shard>,
    /// `mise run --retry`: replaces every task's own `retry`.
    pub retry: Option<u32>,
}

/// The tasks that failed and then passed on a retry, with the attempt that passed.
pub type FlakyTasks = Arc<StdMutex<Vec<(Task, u32)>>>;

/// Executes tasks with proper context, environment, and output handling
pub struct TaskExecutor {
    pub context_builder: TaskContextBuilder,
    pub output_handler: OutputHandler,
    pub failed_tasks: FailedTasks,
    pub flaky_tasks: FlakyTasks,
    pub cache_stats: Arc<StdMutex<TaskCacheStats>>,
    interrupted: AtomicBool,

    // CLI flags
    pub force: bool,
    pub cd: Option<PathBuf>,
    pub shell: Option<String>,
    pub tool: Vec<ToolArg>,
    pub timings: bool,
    pub no_timings: bool,
    pub continue_on_error: bool,
    pub dry_run: bool,
    pub skip_deps: bool,
    pub task_cache: TaskCacheMode,
    pub task_cache_explain: bool,
    pub task_cache_explain_json: bool,
    pub lock_timeout: Option<Duration>,
    pub sandbox: crate::sandbox::SandboxConfig,
    secrets: Arc<SecretBroker>,
    secrets_file_dir: PathBuf,
    secrets_denied: Option<SecretsDenied>,
    cli_secrets: Option<crate::secrets::CliSecretGrant>,
    affected: Option<WorkspaceGitRevisions>,
    shard: Option<crate::task::task_shard::Shard>,
    retry: Option<u32>,
    /// Forwards task stdout/stderr to the OTEL log pipeline (when enabled).
    pub output_forwarder: Option<crate::otel::TaskOutputForwarder>,
    /// What `mise run --report-file` writes; tasks a `run` entry injects are listed in it.
    pub run_report: Option<Arc<crate::task::run_report::RunReport>>,
    /// `mise run --on`: the host every task's commands run on instead of this machine.
    pub remote: Option<Arc<crate::task::task_remote_exec::RemoteExec>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskRunOutcome {
    pub did_work: bool,
    pub cache_key: Option<String>,
    /// The task's result came from the artifact cache instead of running it.
    pub restored: bool,
    /// How many times its commands ran: 0 when they did not run, more than 1 when they
    /// passed only on a retry.
    pub attempts: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub restored_bytes: u64,
    pub time_saved: Duration,
}

impl TaskCacheStats {
    fn record_hit(&mut self, restored_bytes: u64, time_saved: Duration) {
        self.hits = self.hits.saturating_add(1);
        self.restored_bytes = self.restored_bytes.saturating_add(restored_bytes);
        self.time_saved = self.time_saved.saturating_add(time_saved);
    }

    fn record_miss(&mut self) {
        self.misses = self.misses.saturating_add(1);
    }
}

impl TaskExecutor {
    pub fn new(
        context_builder: TaskContextBuilder,
        output_handler: OutputHandler,
        config: TaskExecutorConfig,
    ) -> Self {
        Self {
            context_builder,
            output_handler,
            failed_tasks: Arc::new(StdMutex::new(Vec::new())),
            flaky_tasks: Arc::new(StdMutex::new(Vec::new())),
            cache_stats: Arc::new(StdMutex::new(TaskCacheStats::default())),
            interrupted: AtomicBool::new(false),
            force: config.force,
            cd: config.cd,
            shell: config.shell,
            tool: config.tool,
            timings: config.timings,
            no_timings: config.no_timings,
            continue_on_error: config.continue_on_error,
            dry_run: config.dry_run,
            skip_deps: config.skip_deps,
            task_cache: config.task_cache,
            task_cache_explain: config.task_cache_explain,
            task_cache_explain_json: config.task_cache_explain_json,
            lock_timeout: config.lock_timeout,
            sandbox: config.sandbox,
            secrets: Arc::new(SecretBroker::default()),
            secrets_file_dir: config.secrets_file_dir,
            secrets_denied: Self::secrets_denied_from(config.secrets_denied),
            cli_secrets: config.cli_secrets,
            affected: config.affected,
            shard: config.shard,
            retry: config.retry,
            output_forwarder: None,
            run_report: None,
            remote: None,
        }
    }

    /// `__MISE_SECRETS_DENIED` first (an unknown value fails closed), then the pitchfork
    /// daemon marker, then what the launcher said.
    fn secrets_denied_from(configured: Option<SecretsDenied>) -> Option<SecretsDenied> {
        crate::secrets::denied_from_env().or(configured)
    }

    /// How many times a failed task's commands run again: `mise run --retry`, else its own
    /// `retry`. A task that runs other tasks (`{ task }`, `{ tasks }` or `{ parallel }`
    /// entries) is not retried: those tasks retry on their own, and a failure of theirs has
    /// already failed the run. An interactive task is not retried either, as the person at
    /// the terminal is there to see it fail; nor is a dry run, which runs nothing.
    fn retries(&self, task: &Task, is_file: bool) -> u32 {
        let retries = self.retry.or(task.retry).unwrap_or(0);
        if retries == 0
            || self.dry_run
            || task.interactive
            || (!is_file
                && !task
                    .run()
                    .iter()
                    .all(|entry| matches!(entry, crate::task::RunEntry::Script(_))))
        {
            return 0;
        }
        retries
    }

    /// Whether a failed attempt may run again. Not once the run is stopping: after Ctrl-C,
    /// `--timeout`, or another task failing without `--continue-on-error`, the failure is
    /// mise stopping the task, and a new attempt would only be stopped again. A
    /// `depends_post` cleanup that runs after a failure (`allow_during_interruption`) is
    /// spared from that failure's kill, so it still retries.
    fn may_retry(&self, err: &Report, allow_during_interruption: bool) -> bool {
        !crate::errors::Error::is_sigint(err)
            && !crate::errors::Error::is_task_interrupted_before_start(err)
            && Self::check_interruption(allow_during_interruption).is_ok()
            && !crate::ui::ctrlc::is_cancelled()
            && !CmdLineRunner::is_terminating()
            && !self.is_interrupted()
            && (self.continue_on_error
                || allow_during_interruption
                || self.failed_tasks.lock().unwrap().is_empty())
    }

    pub fn is_stopping(&self) -> bool {
        self.is_interrupted() || !self.failed_tasks.lock().unwrap().is_empty()
    }

    pub fn is_interrupted(&self) -> bool {
        self.interrupted.load(Ordering::Relaxed)
    }

    pub fn mark_interrupted(&self) {
        self.interrupted.store(true, Ordering::Relaxed);
    }

    fn check_interruption(allow_during_interruption: bool) -> Result<()> {
        if !allow_during_interruption && crate::ui::ctrlc::is_cancelled() {
            return Err(crate::errors::ProcessError::TaskInterrupted.into());
        }
        Ok(())
    }

    /// Record a failed task, returning whether the run was already stopping
    /// because an earlier task had failed.
    ///
    /// Unless `continue_on_error` is set, the first failure SIGTERMs every
    /// sibling, so a later failure is almost always collateral damage. The
    /// check and the push share one lock so two tasks failing at the same
    /// time can't both see an empty list and both claim to be the cause.
    pub fn add_failed_task(&self, task: Task, status: Option<i32>) -> bool {
        record_failed_task(&self.failed_tasks, task, status)
    }

    /// `mise run --shard`: the slice of its `shard` files a task runs, `None` inside when it
    /// runs unsliced. The outer `None` means this shard has no files and the task skips.
    async fn choose_shard_slice(
        &self,
        config: &Arc<Config>,
        task: &Task,
        prefix: &str,
        parallel_script: bool,
    ) -> Result<Option<Option<Arc<(crate::task::task_shard::Shard, Vec<String>)>>>> {
        let shard = match self.shard {
            _ if parallel_script => return Ok(Some(task.parallel_parent.shard_slice.clone())),
            Some(shard) if !task.shard.is_empty() => shard,
            _ => return Ok(Some(None)),
        };
        let files = crate::task::task_shard::shard_files(task, config).await?;
        let total = files.len();
        // Every shard would skip, and the whole CI matrix pass without running it.
        if total == 0 {
            bail!(
                "task {}: its `shard` patterns match no files, so --shard {shard} has nothing to run",
                task.name
            );
        }
        let slice = shard.slice(files);
        // An empty list could make a test runner run everything.
        if slice.is_empty() {
            if !self.quiet(Some(task)) {
                self.eprint(
                    task,
                    prefix,
                    &format!("no files in shard {shard} of {total} files, skipping"),
                );
            }
            return Ok(None);
        }
        if !self.quiet(Some(task)) {
            self.eprint(
                task,
                prefix,
                &format!("shard {shard}: {} of {total} files", slice.len()),
            );
        }
        Ok(Some(Some(Arc::new((shard, slice)))))
    }

    fn eprint(&self, task: &Task, prefix: &str, line: &str) {
        self.output_handler.eprint(task, prefix, line);
    }

    /// Writes the run's log. A failed task whose style hid its output names the log, so
    /// the rest can be read without running the task again; styles that printed every
    /// line add nothing.
    fn finish_run_log(
        &self,
        config: &Config,
        task: &Task,
        prefix: &str,
        run_log: &TaskRunLog,
        failed: bool,
    ) {
        // Off, mise neither writes a log nor removes one an earlier run left.
        if !Settings::get().task.logs {
            return;
        }
        let Some(path) = run_log.finish(task, config) else {
            return;
        };
        // `summary` prints a failed task's output in full unless it held only the end.
        let hid_output = match self.output(Some(task)) {
            TaskOutput::Replacing | TaskOutput::Timed => true,
            TaskOutput::Summary => self.output_handler.summary_truncated(task),
            _ => false,
        };
        if failed && hid_output && !self.quiet(Some(task)) {
            self.eprint(task, prefix, &format!("full output: {}", path.display()));
        }
    }

    fn output(&self, task: Option<&Task>) -> crate::task::task_output::TaskOutput {
        self.output_handler.output(task)
    }

    fn quiet(&self, task: Option<&Task>) -> bool {
        self.output_handler.quiet(task)
    }

    fn raw(&self, task: Option<&Task>) -> bool {
        self.output_handler.raw(task)
    }

    /// Build a SandboxConfig for a task by merging task-level config with CLI overrides.
    ///
    /// Task-level relative `allow_read`/`allow_write` paths are resolved against the task's
    /// effective working directory (`task.dir(config)`, which itself falls back to `config_root`)
    /// so that `allow_read = ["."]` means "the directory the task runs in", matching how `dir`
    /// resolves. CLI-supplied paths are left as-is and resolved against cwd by `resolve_paths()`.
    async fn build_sandbox_for_task(
        &self,
        task: &Task,
        config: &Arc<Config>,
        sandbox_use: SandboxUse,
    ) -> Result<SandboxConfig> {
        // Boxed, like the other calls of it and of `task_cache_sandbox::key`:
        // every caller would otherwise hold this future in its own frame, and
        // a `run` entry that names tasks loads them from inside those frames,
        // which in a debug build is close to the size of a worker's stack.
        Ok(
            Box::pin(self.build_sandbox_and_output_dirs(task, config, sandbox_use))
                .await?
                .0,
        )
    }

    /// The task's sandbox, and the output directories `cache.sandbox` makes
    /// writable, which the caller creates before it starts the task.
    async fn build_sandbox_and_output_dirs(
        &self,
        task: &Task,
        config: &Arc<Config>,
        sandbox_use: SandboxUse,
    ) -> Result<(SandboxConfig, Vec<PathBuf>)> {
        let task_base = task.dir(config).await?;
        let resolve_task_path =
            |p: &PathBuf| -> PathBuf { resolve_task_sandbox_path(p, task_base.as_deref()) };
        // `cache.sandbox` denies everything the task's cache key does not
        // cover; the paths it allows are added below.
        let derived = task_cache_sandbox::enforced(task);
        if task_cache_sandbox::requested(task) && !derived {
            warn_once!(
                "cache.sandbox is only enforced on Linux; cached tasks run outside the sandbox here"
            );
        }
        let mut sandbox = SandboxConfig {
            deny_read: derived || task.deny_all || task.deny_read || self.sandbox.deny_read,
            deny_write: derived || task.deny_all || task.deny_write || self.sandbox.deny_write,
            deny_net: derived || task.deny_all || task.deny_net || self.sandbox.deny_net,
            deny_env: derived || task.deny_all || task.deny_env || self.sandbox.deny_env,
            deny_unix: task.deny_unix || self.sandbox.deny_unix,
            deny_process: false,
            // The task gets a temp directory of its own instead; see `exec_program`.
            deny_temp_write: derived,
            deny_temp_read: derived,
            allow_read: task
                .allow_read
                .iter()
                .map(&resolve_task_path)
                .chain(self.sandbox.allow_read.iter().cloned())
                .collect(),
            allow_write: task
                .allow_write
                .iter()
                .map(&resolve_task_path)
                .chain(self.sandbox.allow_write.iter().cloned())
                .collect(),
            allow_list_dirs: vec![],
            allow_net: task
                .allow_net
                .iter()
                .chain(self.sandbox.allow_net.iter())
                .cloned()
                .collect(),
            allow_connect_port: vec![],
            allow_unix: task
                .allow_unix
                .iter()
                .map(&resolve_task_path)
                .chain(self.sandbox.allow_unix.iter().cloned())
                .collect(),
            allow_env: task
                .allow_env
                .iter()
                .chain(self.sandbox.allow_env.iter())
                .cloned()
                .collect(),
            pass_through_env: task
                .pass_through_env
                .iter()
                .chain(self.sandbox.pass_through_env.iter())
                .cloned()
                .collect(),
            cache_env: task
                .cache
                .iter()
                .filter(|cache| cache.enabled)
                .flat_map(|cache| &cache.env)
                .chain(self.sandbox.cache_env.iter())
                .cloned()
                .chain(task_cache_sandbox::declared_env_keys(task))
                .collect(),
            // Filled in by `resolve_paths` below.
            symlinked_allow_paths: vec![],
        };
        // The task's directory, its config root and the project root hold what
        // the task may have written, so a symlink there must not lead an
        // allowed path out of them.
        let project_roots: Vec<&Path> = [
            task_base.as_deref(),
            task.config_root.as_deref(),
            config.project_root.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect();
        // Resolve what the task and the command line allow before deriving the
        // rest: `derive` has to compare an output directory with the path a
        // rule is bound to, however that path was written.
        sandbox.resolve_paths(&project_roots)?;
        let mut output_dirs = Vec::new();
        if derived && sandbox_use != SandboxUse::EnvOnly {
            let paths =
                task_cache_sandbox::derive(task, config, &sandbox.allow_write, sandbox_use).await?;
            sandbox.allow_read.extend(paths.read);
            sandbox.allow_write.extend(paths.write.iter().cloned());
            sandbox.allow_list_dirs = paths.list;
            output_dirs = paths.write;
            // Resolving the derived paths records their replaced spellings
            // afresh, so keep the ones from the first pass.
            let mut symlinked = std::mem::take(&mut sandbox.symlinked_allow_paths);
            sandbox.resolve_paths(&project_roots)?;
            symlinked.append(&mut sandbox.symlinked_allow_paths);
            sandbox.symlinked_allow_paths = symlinked;
        }
        Ok((sandbox, output_dirs))
    }

    pub(crate) fn task_timings(&self, task: Option<&Task>) -> bool {
        // `--no-timings` wins over `--timings` and `task.timings`.
        if self.no_timings {
            return false;
        }
        // Resolve the style/verbosity for *this* task so a per-task `output`
        // override is honored (e.g. a task with `output = "interleave"` must not
        // get a timing line just because the global default is `prefix`).
        let output_mode = self.output_handler.output(task);
        // Quiet/silent suppresses mise's own output, so the per-task "Finished in …"
        // timing line must not leak. This matters now that quiet keeps its style
        // (e.g. `--quiet` with parallel tasks still resolves to `Prefix`).
        let default = !self.output_handler.quiet(task)
            && (output_mode == TaskOutput::Prefix
                || output_mode == TaskOutput::Timed
                || output_mode == TaskOutput::KeepOrder);
        self.timings || Settings::get().task.timings.unwrap_or(default)
    }

    /// Run a task, returning whether it did work and any stable artifact identity
    /// it produced or reused.
    pub async fn run_task_sched(&self, ctx: TaskRunContext<'_>) -> Result<TaskRunOutcome> {
        let TaskRunContext {
            task,
            config,
            sched_tx,
            completion_state,
            dependency_state,
            semaphore,
            permit,
            allow_during_interruption,
            otel_span_cx,
            usage,
            injected,
            covered,
            env_resolved,
            report_id,
        } = ctx;
        // Every task reaches this point before it runs, whether it was named, a dependency, or
        // the rendered name of a `run` entry, so this is where a run that must not execute
        // untrusted tasks checks the task it actually resolved.
        if crate::config::runs_only_trusted_tasks() && !crate::config::task_is_trusted(config, task)
        {
            return Err(crate::errors::Error::UntrustedConfig(
                task.config_source.clone(),
                crate::errors::Untrusted::NotTrusted,
            )
            .into());
        }
        // Checked here, where every task runs and before it can be skipped or restored from
        // the cache, so a task a `run` entry starts needs `experimental` for its `retry` and
        // `shard` as one named on the command line does.
        if self.retry.is_some() || task.retry.is_some_and(|retry| retry > 0) {
            Settings::get().ensure_experimental(mise_config::experimental::TASK_RETRY.what)?;
        }
        if self.shard.is_some() || !task.shard.is_empty() {
            Settings::get().ensure_experimental(mise_config::experimental::TASK_SHARD.what)?;
        }
        let prefix = task.estyled_prefix();
        let total_start = std::time::Instant::now();
        Self::check_interruption(allow_during_interruption)?;
        if task.skipped_by_setting() {
            if !self.quiet(Some(task)) {
                self.eprint(task, &prefix, "skipping task");
            }
            return Ok(TaskRunOutcome::default());
        }
        // The task's own grant plus what the command line gave it. Every decision below uses
        // this one grant, so a task that only the command line granted behaves like one that
        // listed the keys itself.
        let (grant, grant_problems) =
            crate::secrets::effective_grant(task, self.cli_secrets.as_ref(), injected);
        // An unusable list leaves the grant empty, so this is the only place a subtask
        // injected by `run = [{ task }]` hears about it. No fnox is started.
        if !grant_problems.is_empty() {
            return Err(crate::secrets::aggregate_error(&grant_problems));
        }
        // A task that receives secrets is never cached as an artifact, so the plain
        // fresh-sources skip below still applies, and no value is resolved for a skipped task.
        // A `{ parallel = [...] }` script is part of its task's run: the task's own sources
        // check and cache entry cover it, so it has none of its own.
        let parallel_script = task.run_phase == TaskRunPhase::Script;
        // `mise run --shard`: a task that lists `shard` files runs with its slice of them. The
        // slice is part of the run, not of the task's state: a sliced run neither skips for
        // fresh sources, nor records them as caught up, nor uses the artifact cache, as the
        // next shard run on this machine has other files to run.
        // Boxed, as the run path's other calls are: inline it overflows nested task runs.
        let Some(shard_slice) =
            Box::pin(self.choose_shard_slice(config, task, &prefix, parallel_script)).await?
        else {
            return Ok(TaskRunOutcome::default());
        };
        let sliced = shard_slice.is_some();
        // The dependency state this run builds on, taken before anything runs so a dependency
        // that finishes in another invocation meanwhile is not recorded as consumed.
        // Only a task with `sources` is judged by freshness or the artifact cache, so only it
        // reads its dependencies' state.
        //
        // A dependency whose outputs are all among this task's sources is judged through them:
        // the task's own source hash changes exactly when those outputs do, so that dependency
        // running does not make the task stale, and the snapshot records its outputs rather than
        // the state it recorded.
        let read_dependencies = if task.sources.is_empty() {
            HashMap::new()
        } else {
            dependencies_covered_by_sources(task, config, &dependency_state.source_dependencies)
                .await
        };
        let dependency_snapshot = if task.sources.is_empty() {
            None
        } else {
            dependency_snapshot(
                &dependency_state.source_dependencies,
                &read_dependencies,
                config,
            )
            .await?
        };
        // If a dependency executed or restored, skip the source freshness check so that
        // downstream tasks are invalidated by upstream changes.
        let dependency_did_work = dependency_state
            .worked_dependencies
            .iter()
            .any(|dep| !read_dependencies.contains_key(dep));
        let artifact_cache_enabled = self.task_cache.enabled()
            && task.cache.as_ref().is_some_and(|cache| cache.enabled)
            && grant.is_empty()
            && !parallel_script;
        if !artifact_cache_enabled
            && !parallel_script
            && !self.force
            && !sliced
            && !dependency_did_work
            && sources_are_fresh(task, config, dependency_snapshot.as_deref()).await?
        {
            if !self.quiet(Some(task)) {
                self.eprint(task, &prefix, "sources up-to-date, skipping");
            }
            return Ok(TaskRunOutcome::default());
        }

        let PreparedTaskContext {
            toolset: ts,
            mut env,
            mut env_remove,
            task_env,
            template_extras,
            mise_set_inherited,
            mise_env_keys,
            rendered_defaults,
        } = self
            .prepare_task_context(config, task, otel_span_cx.as_ref())
            .await?;
        set_shard_env(&mut env, &mut env_remove, shard_slice.as_deref());
        // A granted secret registers its redaction only once fnox returns it, below, so a
        // task with a grant that skips or stops before then keeps its args out of history.
        if grant.is_empty()
            && let Some(flag) = &env_resolved
        {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let task_file = self
            .parse_task_usage(config, task, &mut env, template_extras.clone())
            .await?;

        // Checked before confirmation so nobody is asked about a task that then does nothing,
        // and before the artifact cache so a skipped task neither restores nor records outputs.
        // `--force` runs the task without asking, as it does for fresh sources.
        if let Some(skip_if) = &task.skip_if
            && !self.force
        {
            if self.dry_run {
                if !self.quiet(Some(task)) {
                    self.eprint(
                        task,
                        &prefix,
                        &format!("skip_if: {} (not checked: dry run)", config.redact(skip_if)),
                    );
                }
            } else {
                let met = self
                    .skip_if_met(config, task, &env, allow_during_interruption)
                    .await;
                // A Ctrl-C can end the check with an ordinary exit status (a shell reports
                // 130, Windows reports STATUS_CONTROL_C_EXIT), which would read as "run the
                // task". Stop here instead, before confirmation or a cache restore.
                Self::check_interruption(allow_during_interruption)?;
                if met? {
                    if !self.quiet(Some(task)) {
                        self.eprint(task, &prefix, "skip_if condition met, skipping");
                    }
                    return Ok(TaskRunOutcome::default());
                }
            }
        }

        // Confirmation must happen before a cache restore because restoring
        // outputs mutates the working tree just like executing the task.
        // A task without `interactive` holds the terminal shared with other tasks, so an
        // interactive task it covers could only take it by waiting on its own parent.
        if task.interactive && covered == Cover::Shared {
            eyre::bail!(
                "task {}: an interactive task cannot run from a `run` entry of a locked task \
                 that is not interactive; set `interactive = true` on the task that holds the lock",
                task.name
            );
        }
        let mut confirm_guard = if task.interactive && !covered.is_covered() {
            Some(acquire_runtime_lock(task.interactive).await)
        } else {
            None
        };
        self.check_confirmation(config, task, &env).await?;

        // Set for a raw or interactive task that runs with a cache key, so the key can be
        // marked current once the run succeeds.
        let mut raw_cache_state = None;
        // A dry run builds no key unless it was asked to explain one, so it hashes nothing.
        let unkeyed_inputs = if artifact_cache_enabled
            && (!self.dry_run || self.task_cache_explain || self.task_cache_explain_json)
        {
            unkeyed_dependency_inputs(
                config,
                &dependency_state.unkeyed_source_dependencies,
                !self.dry_run,
            )
            .await
        } else {
            Some(Vec::new())
        };
        let artifact_cache = if artifact_cache_enabled && (sliced || unkeyed_inputs.is_none()) {
            // No key can describe this run, or it runs only one shard's slice, so nothing is
            // looked up, stored or published.
            // An earlier key must not keep approving the outputs this run may leave partial.
            if !self.dry_run
                && let Err(err) = TaskArtifactCache::forget_current(task, config).await
            {
                return Err(err.wrap_err(format!(
                    "task {} artifact cache state update failed",
                    task.name
                )));
            }
            None
        } else if !grant.is_empty()
            && self.task_cache.enabled()
            && task.cache.as_ref().is_some_and(|cache| cache.enabled)
            && !parallel_script
        {
            warn!(
                "task {}: artifact caching disabled because the task receives secrets",
                task.name
            );
            None
        } else if self.task_cache.enabled()
            && task.cache.as_ref().is_some_and(|cache| cache.enabled)
            && !parallel_script
        {
            match TaskArtifactCache::prepare(task, config, self.dry_run).await? {
                Some(_)
                    if self.dry_run
                        && !self.task_cache_explain
                        && !self.task_cache_explain_json =>
                {
                    None
                }
                Some(prepared) => {
                    let command_inputs = self
                        .resolve_cache_command_inputs(task, config, &env, allow_during_interruption)
                        .await?;
                    let sandbox =
                        Box::pin(task_cache_sandbox::key(task, config, &self.sandbox)).await?;
                    // A dependency that publishes no key can only reach this task's key through
                    // its recorded source state.
                    let mut dependency_keys = dependency_state.cache_keys.clone();
                    dependency_keys.extend(unkeyed_inputs.iter().flatten().cloned());
                    let cache = prepared
                        .finish(TaskCacheContext {
                            task,
                            config,
                            toolset: &ts,
                            resolved_env: &env,
                            declared_env: &task_env,
                            dependency_keys: &dependency_keys,
                            command_inputs,
                            sandbox,
                            explain: self.task_cache_explain || self.task_cache_explain_json,
                            mode: self.task_cache,
                        })
                        .await?;
                    if let Some(explanation) = cache.explanation() {
                        if self.task_cache_explain_json {
                            miseprintln!("{}", explanation.to_json(&task.name, cache.key())?);
                        } else if !self.quiet(Some(task)) {
                            for line in explanation.lines() {
                                self.eprint(task, &prefix, &line);
                            }
                        }
                    }
                    let raw = self.raw(Some(task));
                    if raw && !self.dry_run {
                        // Raw and interactive tasks inherit stdio, so there is no output to
                        // capture or replay and no artifact is stored or restored. They are
                        // still skipped, but only when their sources are fresh (or they
                        // declare no outputs) and the outputs in the working tree were
                        // produced under this same key, so a change to `cache.env`, a command
                        // input, a tool or a dependency key runs them again. The key is
                        // passed on to dependents so their own keys follow it.
                        if self.task_cache.reads()
                            && !self.force
                            && !dependency_state.any_unkeyed_did_work
                            && cache.is_current()
                            && (task.outputs.is_no_files()
                                || sources_are_fresh(task, config, dependency_snapshot.as_deref())
                                    .await?)
                        {
                            if !self.quiet(Some(task)) {
                                self.eprint(task, &prefix, "sources up-to-date, skipping");
                            }
                            return Ok(TaskRunOutcome {
                                did_work: false,
                                cache_key: Some(cache.key().to_string()),
                                restored: false,
                                attempts: 0,
                            });
                        }
                        // The run may change the outputs and fail before it marks its key, so
                        // it must not start while an earlier key could still approve them.
                        cache.clear_current().wrap_err_with(|| {
                            format!("task {} artifact cache state update failed", task.name)
                        })?;
                    }
                    if raw {
                        warn!(
                            "task {} artifact caching disabled for raw or interactive execution",
                            task.name
                        );
                    }
                    let bypass_cache = self.dry_run || raw;
                    let current_output = if !bypass_cache
                        && self.task_cache.reads()
                        && !self.force
                        && !dependency_state.any_unkeyed_did_work
                        && (task.outputs.is_no_files()
                            || sources_are_fresh(task, config, dependency_snapshot.as_deref())
                                .await?)
                    {
                        cache.current_output().await
                    } else {
                        None
                    };
                    if let Some(output) = current_output {
                        if !self.quiet(Some(task)) {
                            self.eprint(task, &prefix, "sources up-to-date, skipping");
                        }
                        if self.output(Some(task)) == TaskOutput::Summary {
                            self.output_handler.summary_up_to_date(task);
                        }
                        self.output_handler
                            .replay_cached_output(task, &prefix, &output);
                        return Ok(TaskRunOutcome {
                            did_work: false,
                            cache_key: Some(cache.key().to_string()),
                            restored: false,
                            attempts: 0,
                        });
                    }
                    if bypass_cache {
                        if raw && !self.dry_run {
                            raw_cache_state = Some(cache);
                        }
                        None
                    } else {
                        let miss_reason = if !self.task_cache.reads() {
                            TaskCacheMissReason::ReadDisabled
                        } else if self.force {
                            TaskCacheMissReason::Forced
                        } else if dependency_state.any_unkeyed_did_work {
                            TaskCacheMissReason::DependencyWithoutKey
                        } else {
                            Self::check_interruption(allow_during_interruption)?;
                            match cache.restore(task).await? {
                                TaskCacheRestore::Hit(hit) => {
                                    self.cache_stats
                                        .lock()
                                        .unwrap()
                                        .record_hit(hit.restored_bytes, hit.saved_duration);
                                    if !self.quiet(Some(task)) {
                                        let kind = if task.outputs.is_no_files() {
                                            "result"
                                        } else {
                                            "outputs"
                                        };
                                        self.eprint(
                                            task,
                                            &prefix,
                                            &format!("restored {kind} from cache {}", cache.key()),
                                        );
                                    }
                                    self.output_handler.replay_cached_output(
                                        task,
                                        &prefix,
                                        &hit.output,
                                    );
                                    if let Err(err) =
                                        save_checksum(task, config, dependency_snapshot.as_deref())
                                            .await
                                    {
                                        warn!(
                                            "task {} artifact cache checksum update failed: {err}",
                                            task.name
                                        );
                                    }
                                    if self.task_cache.writes()
                                        && let Err(err) = cache.mark_current()
                                    {
                                        warn!(
                                            "task {} artifact cache state update failed: {err}",
                                            task.name
                                        );
                                    }
                                    return Ok(TaskRunOutcome {
                                        did_work: true,
                                        cache_key: Some(cache.key().to_string()),
                                        restored: true,
                                        attempts: 0,
                                    });
                                }
                                TaskCacheRestore::Miss(reason) => reason,
                            }
                        };
                        self.cache_stats.lock().unwrap().record_miss();
                        if !self.quiet(Some(task)) {
                            self.eprint(task, &prefix, &format!("cache miss: {miss_reason}"));
                        }
                        Some(cache)
                    }
                }
                None => None,
            }
        } else {
            None
        };
        // A `{ parallel = [...] }` script collects its output for its task's entry.
        let output_capture = if parallel_script {
            task.parallel_parent
                .output_sink
                .as_ref()
                .map(|_| Arc::new(StdMutex::new(Vec::new())))
        } else {
            artifact_cache
                .as_ref()
                .filter(|_| self.task_cache.writes())
                .map(|_| Arc::new(StdMutex::new(Vec::new())))
        };
        let run_log = Arc::new(TaskRunLog::default());
        // Resolved here, after the skip, confirmation and cache checks: a task that does not
        // run never asks fnox. Held until every run entry ends, then dropped, which deletes
        // any secret files.
        let spawn_secrets = if grant.is_empty() {
            None
        } else if self.dry_run {
            let mut names = grant.keys.keys().map(|k| k.as_str()).collect::<Vec<_>>();
            if grant.all.is_some() {
                names.push("all injectable secrets");
            }
            let names = names.join(", ");
            self.eprint(
                task,
                &prefix,
                &format!("secrets: {names} (not resolved: dry run)"),
            );
            None
        } else if task.run().is_empty() && task_file.is_none() {
            None
        } else {
            let task_env_keys: BTreeSet<String> = task_env.iter().map(|(k, _)| k.clone()).collect();
            let sandbox = self
                .build_sandbox_for_task(task, config, SandboxUse::EnvOnly)
                .await?;
            let terminal = TaskTerminal {
                executor: self,
                task,
                prefix: &prefix,
                // A locked parent that holds the terminal for itself holds it for this task.
                holds_write: task.interactive || covered == Cover::Exclusive,
            };
            self.secrets
                .prepare_spawn(
                    config,
                    crate::secrets::SpawnRequest {
                        grantee: crate::secrets::Grantee::Task(task),
                        grant: &grant,
                        base_env: &env,
                        task_env_keys: &task_env_keys,
                        mise_set_inherited: &mise_set_inherited,
                        mise_env_keys: &mise_env_keys,
                        rendered_defaults: &rendered_defaults,
                        sandbox: &sandbox,
                        file_dir: Some(&self.secrets_file_dir),
                        terminal: &terminal,
                        ctx_builder: &self.context_builder,
                        denied: self.secrets_denied,
                        // Under a parent that shares the terminal, nothing may prompt.
                        interactive: crate::secrets::is_interactive() && covered != Cover::Shared,
                    },
                )
                .await
                .map_err(|err| {
                    // after Ctrl-C fnox died with the rest of the group; say nothing about it
                    if let Err(interrupted) = Self::check_interruption(allow_during_interruption) {
                        return interrupted;
                    }
                    if crate::secrets::is_resolve_failure(&err) {
                        self.eprint(
                            task,
                            &prefix,
                            &format!("{} {err}", crate::ui::style::ered("ERROR")),
                        );
                    }
                    err
                })?
        };
        if spawn_secrets.is_some()
            && let Some(flag) = &env_resolved
        {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        // Taken once the task has decided to run and has its secrets, just before its first
        // command, so a skipped or restored task never waits, and held until every run entry
        // ends.
        let mut task_env = task_env;
        let lock_keys = task_lock::requested(task)?;
        let task_locks = if lock_keys.is_empty() || (task.run().is_empty() && task_file.is_none()) {
            None
        } else if self.dry_run {
            if let Some(locks) = task_lock::describe(task) {
                self.eprint(
                    task,
                    &prefix,
                    &format!("lock: {locks} (not taken: dry run)"),
                );
            }
            None
        } else {
            let inherited = task_lock::inherited(&env);
            let to_take = task_lock::still_needed(&lock_keys, &inherited);
            task_lock::check_nested_order(task, &inherited, &to_take)?;
            // A task that takes locks takes its `--jobs` permit and its hold on the terminal
            // (write for an interactive task, read otherwise) with them, all or nothing, and
            // keeps all of them until it ends; tasks its run entries start run under them. It
            // never waits for one while holding another: waiting for a lock it gives back the
            // permit and the terminal, and waiting for those it gives back its locks. Otherwise
            // a task holding the permit or the terminal could start a nested `mise run` that
            // waits for one of these locks while this task waits for what that task holds.
            // A covered task already runs under its locked parent's permit and terminal.
            let needs_permit = !covered.is_covered();
            let needs_terminal = !covered.is_covered();
            if needs_permit && permit.is_none() {
                // A task with only `{ task = ... }` entries took no permit, but the tasks it
                // starts will run under its permit, so it needs one.
                confirm_guard = None;
                *permit = Some(semaphore.clone().acquire_owned().await?);
            }
            if needs_terminal && confirm_guard.is_none() {
                confirm_guard = Some(acquire_runtime_lock(task.interactive).await);
            }
            // Time spent waiting for another run's locks, across retries.
            let mut lock_waited = Duration::ZERO;
            let held = loop {
                let mut acquisition = task_lock::LockAcquisition::new(task, to_take.clone())?;
                if acquisition.try_take()? {
                    break acquisition.into_held();
                }
                *permit = None;
                confirm_guard = None;
                let report = self.run_report.as_ref().zip(report_id);
                if let Some((report, id)) = report {
                    report.start_lock_wait(id);
                }
                let held = acquisition
                    .wait(
                        self.lock_timeout,
                        &mut lock_waited,
                        |line| self.eprint(task, &prefix, line),
                        || Self::check_interruption(allow_during_interruption),
                    )
                    .await;
                // Before the error leaves: what a failed task does next is not lock wait.
                if let Some((report, id)) = report {
                    report.end_lock_wait(id);
                }
                let held = held?;
                let permit_now = if needs_permit {
                    match semaphore.clone().try_acquire_owned() {
                        Ok(p) => Some(p),
                        Err(TryAcquireError::NoPermits) => None,
                        Err(err) => return Err(err.into()),
                    }
                } else {
                    None
                };
                let terminal_now = if !needs_terminal {
                    None
                } else if task.interactive {
                    TASK_RUNTIME_LOCK
                        .try_write()
                        .ok()
                        .map(RuntimeLockGuard::Write)
                } else {
                    TASK_RUNTIME_LOCK
                        .try_read()
                        .ok()
                        .map(RuntimeLockGuard::Read)
                };
                if permit_now.is_some() == needs_permit && terminal_now.is_some() == needs_terminal
                {
                    *permit = permit_now;
                    confirm_guard = terminal_now;
                    break held;
                }
                // Busy: release the locks, wait for the permit and the terminal holding no
                // lock, then try the locks again.
                drop(held);
                drop(terminal_now);
                *permit = match permit_now {
                    Some(p) => Some(p),
                    None if needs_permit => Some(semaphore.clone().acquire_owned().await?),
                    None => None,
                };
                if needs_terminal {
                    confirm_guard = Some(acquire_runtime_lock(task.interactive).await);
                }
            };
            let locks = task_lock::exported(&inherited, &held);
            env.insert(task_lock::LOCKS_ENV.to_string(), locks.clone());
            // Tasks a run entry injects inherit `task_env`, so they see the locks this task holds.
            task_env.push((task_lock::LOCKS_ENV.to_string(), locks));
            Some(held)
        };
        // Under `cache.sandbox` the shared temp directory is closed, so the task
        // gets one of its own. It lasts for the whole task, so that a later run
        // entry finds what an earlier one left there, and is removed after it.
        // A `{ parallel = [...] }` script uses its task's, and holds on to it and the
        // task's output directories while it runs, in case the task stops waiting for it.
        let sandbox_tmp = if !task_cache_sandbox::enforced(task) {
            None
        } else if parallel_script {
            match task.parallel_parent.sandbox_tmp.as_ref().map(Weak::upgrade) {
                Some(Some(dir)) => Some(dir),
                // The task has already stopped waiting for its scripts.
                _ => return Err(crate::errors::Error::TaskSequenceAborted.into()),
            }
        } else {
            Some(Arc::new(tempfile::tempdir()?))
        };
        let _parallel_output_dirs = match &task.parallel_parent.created_output_dirs {
            Some(dirs) => Some(
                dirs.upgrade()
                    .ok_or(crate::errors::Error::TaskSequenceAborted)?,
            ),
            None => None,
        };
        let exec_ctx = TaskExecContext {
            task,
            env: &env,
            env_remove: &env_remove,
            prefix: &prefix,
            output_capture: output_capture.as_ref(),
            run_log: &run_log,
            allow_during_interruption,
            otel_span_cx: otel_span_cx.as_ref(),
            usage: usage.as_ref(),
            secrets: spawn_secrets.as_ref(),
            covered,
            sandbox_tmp: sandbox_tmp.as_ref(),
            on_host: false,
            on_spawn: None,
            retry: false,
        };

        // The slice's outputs must not make a later full run look up to date, so the sources
        // are marked stale until one completes. Only now, once the task is about to run: a dry
        // run, a met `skip_if` or a declined confirmation changes no output.
        if sliced && !parallel_script && !self.dry_run {
            Box::pin(crate::task::task_source_checker::mark_sources_stale(
                task, config,
            ))
            .await?;
        }

        let timer = std::time::Instant::now();
        let retries = self.retries(task, task_file.is_some());
        let mut attempt: u32 = 1;
        // Whether a command of this task started, in any attempt. A task with only
        // dependencies runs none, so it makes no attempt.
        let started = AtomicBool::new(false);

        // Every run entry's output goes to the task's log, which is written whether the
        // entries pass or fail, so the body runs in a block that the error leaves. The log
        // keeps every attempt's output.
        // With `--on`, a task that has commands runs them on the host. A dry run starts
        // nothing, so it shows the commands as it does without `--on`.
        let host = self.remote.as_ref().filter(|_| {
            !self.dry_run && !parallel_script && (task_file.is_some() || !task.run().is_empty())
        });
        let exec_result: Result<()> = loop {
            // Recorded as the attempt's first command starts, so a run that ends while it
            // runs (`--timeout`) still reports the attempts that began, and one that ends
            // while the task waits for the terminal reports none.
            let this_attempt = attempt;
            let run_report = &self.run_report;
            let started = &started;
            let on_spawn = move || {
                started.store(true, Ordering::Relaxed);
                if let (Some(report), Some(id)) = (run_report, report_id) {
                    report.record_attempts(id, this_attempt);
                }
            };
            let exec_ctx = TaskExecContext {
                on_spawn: Some(&on_spawn),
                retry: attempt > 1,
                ..exec_ctx
            };
            let attempt_result: Result<()> = async {
                if let Some(host) = host {
                    Self::check_interruption(allow_during_interruption)?;
                    // Boxed: this future is already as large as a nested task run's stack
                    // allows, and a run without `--on` must not pay for this path.
                    Box::pin(self.exec_on_host(
                        config,
                        host,
                        &dependency_state.source_dependencies,
                        &mut confirm_guard,
                        exec_ctx,
                    ))
                    .await?;
                } else if let Some(file) = &task_file {
                    let exec_start = std::time::Instant::now();
                    Self::check_interruption(allow_during_interruption)?;
                    if !parallel_script {
                        remove_auto_output(task, config).await?;
                    }
                    self.exec_file(config, file, &mut confirm_guard, exec_ctx)
                        .await?;
                    trace!(
                        "task {} exec_file took {}ms (total {}ms)",
                        task.name,
                        exec_start.elapsed().as_millis(),
                        total_start.elapsed().as_millis()
                    );
                } else {
                    let rendered_run_scripts = task
                        .render_run_scripts_with_args(
                            config,
                            self.cd.clone(),
                            &task.args,
                            &env,
                            template_extras.clone(),
                            self.shell.clone(),
                        )
                        .await?;

                    let exec_start = std::time::Instant::now();
                    Self::check_interruption(allow_during_interruption)?;
                    if !parallel_script {
                        remove_auto_output(task, config).await?;
                    }
                    self.exec_task_run_entries(
                        rendered_run_scripts,
                        TaskRunEntriesContext {
                            config,
                            exec: exec_ctx,
                            task_env: &task_env,
                            sched_tx: sched_tx.clone(),
                            guard: &mut confirm_guard,
                            completion_state: &completion_state,
                            semaphore: semaphore.clone(),
                            permit: &mut *permit,
                            holds_locks: task_locks.as_ref().is_some_and(|held| !held.is_empty()),
                            template_extras: &template_extras,
                            cli_grant: self
                                .cli_secrets
                                .as_ref()
                                .and_then(|cli| cli.for_task(task, injected)),
                        },
                    )
                    .await?;
                    trace!(
                        "task {} exec_task_run_entries took {}ms (total {}ms)",
                        task.name,
                        exec_start.elapsed().as_millis(),
                        total_start.elapsed().as_millis()
                    );
                }
                Ok(())
            }
            .await;
            match attempt_result {
                Err(err)
                    if attempt <= retries && self.may_retry(&err, allow_during_interruption) =>
                {
                    let status = match crate::errors::Error::get_exit_status(&err) {
                        Some(code) => format!("exited with status {code}"),
                        None => err.to_string(),
                    };
                    if !self.quiet(Some(task)) {
                        self.eprint(
                            task,
                            &prefix,
                            &format!(
                                "{} attempt {attempt} of {} {status}, retrying",
                                style::eyellow("WARN"),
                                u64::from(retries) + 1
                            ),
                        );
                    }
                    // Only the passing attempt's output is stored in the artifact cache.
                    if let Some(output) = &output_capture {
                        output.lock().unwrap().clear();
                    }
                    attempt = attempt.saturating_add(1);
                }
                result => break result,
            }
        };
        // Kept across attempts, and released as soon as the last one ends.
        drop(confirm_guard);
        if !self.dry_run {
            self.finish_run_log(config, task, &prefix, &run_log, exec_result.is_err());
        }
        exec_result?;
        if attempt > 1 {
            self.flaky_tasks
                .lock()
                .unwrap()
                .push((task.clone(), attempt));
        }
        if let (Some(sink), Some(output)) = (&task.parallel_parent.output_sink, &output_capture) {
            (sink.0)(std::mem::take(&mut *output.lock().unwrap()));
        }

        let execution_duration = timer.elapsed();
        // A task that only has dependencies ran nothing, and gets no line; a
        // dry run ran nothing either, and shows the commands it would run.
        if self.output(Some(task)) == TaskOutput::Summary
            && !self.dry_run
            && (task.file.as_ref().is_some() || !task.run_script_strings().is_empty())
        {
            // As for the `Finished in` line: `--no-timings` wins, then
            // `--timings`, then the setting.
            let timings =
                !self.no_timings && (self.timings || Settings::get().task.timings != Some(false));
            self.output_handler
                .summary_duration(task, timings.then_some(execution_duration));
        }
        if self.task_timings(Some(task))
            && (task.file.as_ref().is_some() || !task.run_script_strings().is_empty())
        {
            self.eprint(
                task,
                &prefix,
                &format!("Finished in {}", time::format_duration(execution_duration)),
            );
        }

        // A dry run ran nothing, so it must not record that the task caught up with its
        // dependencies.
        if !parallel_script && !self.dry_run && !sliced {
            save_checksum(task, config, dependency_snapshot.as_deref()).await?;
        }
        // A raw or interactive run stores no artifact, but its key still identifies the
        // outputs it produced, so dependents include it in their own keys.
        let raw_cache_key = match raw_cache_state {
            Some(cache) => {
                if let Some(source) = cache.source_changed_since_key(task, config).await {
                    // Dependents would build on a result of unknown inputs.
                    warn!(
                        "task {}: {} changed while the task ran; not caching",
                        task.name,
                        display_path(&source)
                    );
                    None
                } else {
                    if self.task_cache.writes()
                        && let Err(err) = cache.mark_current()
                    {
                        warn!(
                            "task {} artifact cache state update failed: {err}",
                            task.name
                        );
                    }
                    Some(cache.key().to_string())
                }
            }
            None => None,
        };
        let cache_key = if let Some(cache) = artifact_cache {
            if let Some(source) = cache.source_changed_since_key(task, config).await {
                warn!(
                    "task {}: {} changed while the task ran; not caching",
                    task.name,
                    display_path(&source)
                );
                None
            } else if host.is_some() {
                // The key holds what this machine resolved (its platform, the values its
                // config renders to), and the outputs are what the host made of its own:
                // nothing is stored under it, and it no longer describes the working tree.
                if let Err(err) = cache.clear_current() {
                    warn!(
                        "task {} artifact cache state update failed: {err}",
                        task.name
                    );
                }
                None
            } else if !self.task_cache.writes() {
                // A read-only run stores nothing, but like a raw run its key still
                // identifies the outputs it produced, so dependents can still hit.
                Some(cache.key().to_string())
            } else {
                let output = output_capture
                    .as_ref()
                    .map(|output| output.lock().unwrap().clone())
                    .unwrap_or_default();
                match cache.store(task, &output, execution_duration).await {
                    Ok(()) => {
                        if let Err(err) = cache.mark_current() {
                            warn!(
                                "task {} artifact cache state update failed: {err}",
                                task.name
                            );
                        }
                        Some(cache.key().to_string())
                    }
                    Err(err) => {
                        warn!("task {} artifact cache write failed: {err}", task.name);
                        None
                    }
                }
            }
        } else {
            raw_cache_key
        };
        Ok(TaskRunOutcome {
            did_work: true,
            cache_key,
            restored: false,
            attempts: if started.load(Ordering::Relaxed) {
                attempt
            } else {
                0
            },
        })
    }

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

    async fn exec_task_run_entries(
        &self,
        rendered_scripts: Vec<(String, Vec<String>)>,
        ctx: TaskRunEntriesContext<'_>,
    ) -> Result<()> {
        let TaskRunEntriesContext {
            config,
            exec,
            task_env,
            sched_tx,
            guard,
            completion_state,
            semaphore,
            permit,
            holds_locks,
            template_extras,
            cli_grant,
        } = ctx;
        let task = exec.task;
        // A task that holds locks, or runs under a parent that does, keeps its permit and
        // terminal across the tasks its run entries start, and those run under them.
        let covers_children = if exec.covered.is_covered() {
            exec.covered
        } else if holds_locks && task.interactive {
            Cover::Exclusive
        } else if holds_locks {
            Cover::Shared
        } else {
            Cover::Own
        };
        use crate::task::RunEntry;
        let mut script_iter = rendered_scripts.into_iter();
        let mut completion_state = completion_state.clone();

        let needs_tera = task.run().iter().any(RunEntry::has_tera_template);
        let mut tera_state = if needs_tera {
            // The same extras as the scripts, so a usage default that reads `tools` gives
            // the entries the value the scripts got.
            let usage_values = crate::task::parse_usage_values_for_run_entries(
                config,
                task,
                template_extras.clone(),
            )
            .await?;
            let config_root = task.config_root.clone().unwrap_or_default();
            let tera = crate::tera::get_tera(Some(&config_root));
            let mut tera_ctx = task.tera_ctx_for_usage(config).await?;
            if let Some(tools) = &template_extras.tools {
                tera_ctx.insert("tools", tools);
            }
            if !usage_values.is_empty() {
                tera_ctx.insert("usage", &usage_values);
            }
            tera_ctx.insert("env", exec.env);
            Some((tera, tera_ctx))
        } else {
            None
        };

        // Use an existing guard (e.g. from confirmation) or acquire a new one.
        // The lock is held across consecutive script entries for exclusivity
        // and temporarily dropped around inject_and_wait to avoid deadlocking.
        if guard.is_none() && !exec.covered.is_covered() {
            *guard = Some(acquire_runtime_lock(task.interactive).await);
        }
        // numbers the scripts of `parallel` entries across the whole `run` list
        let mut parallel_scripts = 0;
        for raw_entry in task.run() {
            let rendered;
            let entry = if let Some((ref mut tera, ref tera_ctx)) = tera_state
                && raw_entry.has_tera_template()
            {
                rendered = raw_entry.render(tera, tera_ctx)?;
                &rendered
            } else {
                raw_entry
            };
            match entry {
                RunEntry::Script(_) => {
                    if let Some((script, args)) = script_iter.next() {
                        if guard.is_none() && !exec.covered.is_covered() {
                            *guard = Some(acquire_runtime_lock(task.interactive).await);
                        }
                        self.exec_script(&script, &args, exec).await?;
                    }
                }
                RunEntry::SingleTask {
                    task: spec,
                    args: entry_args,
                    env: entry_env,
                } => {
                    let resolved_spec = crate::task::resolve_task_pattern(spec, Some(task));
                    let override_args = if entry_args.is_empty() {
                        None
                    } else {
                        Some(entry_args.clone())
                    };
                    let override_env: Vec<(String, String)> = entry_env
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    let override_env_ref = if override_env.is_empty() {
                        None
                    } else {
                        Some(override_env.as_slice())
                    };
                    // Release the terminal and the semaphore permit before waiting on
                    // sub-tasks to avoid deadlock when MISE_JOBS=1 (the sub-task needs a
                    // permit but we're holding the only one), unless the sub-tasks run
                    // under them.
                    let had_permit = !covers_children.is_covered() && permit.take().is_some();
                    if !covers_children.is_covered() {
                        *guard = None;
                    }
                    let completed = self
                        .inject_and_wait(
                            &[resolved_spec],
                            override_args.as_deref(),
                            override_env_ref,
                            TaskInjectionContext {
                                config,
                                parent: task,
                                task_env,
                                sched_tx: &sched_tx,
                                completion_state: &completion_state,
                                allow_during_interruption: exec.allow_during_interruption,
                                covered: covers_children,
                            },
                        )
                        .await?;
                    completion_state.merge(completed);
                    if had_permit {
                        *permit = Some(semaphore.clone().acquire_owned().await?);
                    }
                }
                RunEntry::Parallel { parallel } => {
                    // The scripts have no dependencies, so their sandbox gets the outputs
                    // of the task's cached dependencies from the task.
                    let dependency_outputs = if task_cache_sandbox::requested(task) {
                        task_cache_sandbox::dependency_outputs(task, config).await?
                    } else {
                        vec![]
                    };
                    // The scripts' sandboxes allow the task's output directories, which have
                    // to exist first. The task creates them, and the ones left empty are removed
                    // once every script has finished, so one script's cleanup does not remove
                    // a directory another is still writing to.
                    let created_output_dirs = if task_cache_sandbox::enforced(task) {
                        let (_, output_dirs) = Box::pin(self.build_sandbox_and_output_dirs(
                            task,
                            config,
                            SandboxUse::Run,
                        ))
                        .await?;
                        Some(Arc::new(task_cache_sandbox::CreatedDirs::create(
                            &output_dirs,
                        )?))
                    } else {
                        None
                    };
                    // Without a baseline `only_changed` reports every source, the safe
                    // direction, as it does for the task itself.
                    let source_baseline = if task.sources.is_empty() {
                        None
                    } else {
                        crate::task::task_source_checker::source_baseline_path(task, config)
                            .await
                            .ok()
                    };
                    let parallel_parent = crate::task::ParallelParent {
                        dependency_outputs,
                        sandbox_tmp: exec.sandbox_tmp.map(Arc::downgrade),
                        created_output_dirs: created_output_dirs.as_ref().map(Arc::downgrade),
                        cli_grant: cli_grant.clone(),
                        output_sink: exec.output_capture.map(|capture| {
                            let capture = Arc::downgrade(capture);
                            crate::task::ParallelOutputSink(Arc::new(move |output| {
                                if let Some(capture) = capture.upgrade() {
                                    capture.lock().unwrap().extend(output);
                                }
                            }))
                        }),
                        source_baseline,
                        shard_slice: shard_slice_from_env(exec.env),
                    };
                    let scripts: Vec<Task> = parallel
                        .iter()
                        .map(|script| {
                            parallel_scripts += 1;
                            let mut t = parallel_script_task(task, script, parallel_scripts);
                            t.parallel_parent = Box::new(parallel_parent.clone());
                            t
                        })
                        .collect();
                    let had_permit = !covers_children.is_covered() && permit.take().is_some();
                    if !covers_children.is_covered() {
                        *guard = None; // drop lock before waiting on the scripts
                    }
                    trace!("inject start: {} parallel scripts", scripts.len());
                    let script_keys: HashSet<_> =
                        scripts.iter().map(crate::task::deps::task_key).collect();
                    // Each script resolves the task's env directives itself, so it does not
                    // inherit the values the task resolved from them: those would be applied
                    // twice. It inherits only the locks the task holds.
                    let locks_env: Vec<(String, String)> = task_env
                        .iter()
                        .filter(|(k, _)| k == task_lock::LOCKS_ENV)
                        .cloned()
                        .collect();
                    let completed = self
                        .inject_tasks_and_wait(
                            scripts,
                            None,
                            TaskInjectionContext {
                                config,
                                parent: task,
                                task_env: &locks_env,
                                sched_tx: &sched_tx,
                                completion_state: &completion_state,
                                allow_during_interruption: exec.allow_during_interruption,
                                covered: covers_children,
                            },
                        )
                        .await?;
                    // The scripts are part of the task, so one that failed fails it even
                    // under `--continue-on-error`, which lets the rest of the run go on but
                    // must not let the task run its later entries or be cached.
                    if self
                        .failed_tasks
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|(t, _)| script_keys.contains(&crate::task::deps::task_key(t)))
                    {
                        return Err(crate::errors::Error::TaskSequenceAborted.into());
                    }
                    completion_state.merge(completed);
                    if had_permit {
                        *permit = Some(semaphore.clone().acquire_owned().await?);
                    }
                }
                RunEntry::TaskGroup { tasks } => {
                    let resolved_tasks: Vec<String> = tasks
                        .iter()
                        .map(|t| crate::task::resolve_task_pattern(t, Some(task)))
                        .collect();
                    let had_permit = !covers_children.is_covered() && permit.take().is_some();
                    if !covers_children.is_covered() {
                        *guard = None; // drop lock before waiting on sub-tasks
                    }
                    let completed = self
                        .inject_and_wait(
                            &resolved_tasks,
                            None,
                            None,
                            TaskInjectionContext {
                                config,
                                parent: task,
                                task_env,
                                sched_tx: &sched_tx,
                                completion_state: &completion_state,
                                allow_during_interruption: exec.allow_during_interruption,
                                covered: covers_children,
                            },
                        )
                        .await?;
                    completion_state.merge(completed);
                    if had_permit {
                        *permit = Some(semaphore.clone().acquire_owned().await?);
                    }
                }
            }
        }
        Ok(())
    }

    async fn inject_and_wait(
        &self,
        specs: &[String],
        override_args: Option<&[String]>,
        override_env: Option<&[(String, String)]>,
        ctx: TaskInjectionContext<'_>,
    ) -> Result<TaskCompletionState> {
        trace!("inject start: {}", specs.join(", "));
        let tasks =
            resolve_injected_tasks(ctx.config, specs, override_args, self.skip_deps).await?;
        self.inject_tasks_and_wait(tasks, override_env, ctx).await
    }

    /// Schedule `tasks` as children of `ctx.parent` and wait for them, and for what they
    /// depend on, to finish.
    async fn inject_tasks_and_wait(
        &self,
        tasks: Vec<Task>,
        override_env: Option<&[(String, String)]>,
        ctx: TaskInjectionContext<'_>,
    ) -> Result<TaskCompletionState> {
        let TaskInjectionContext {
            config,
            parent,
            task_env,
            sched_tx,
            completion_state,
            allow_during_interruption,
            covered,
        } = ctx;
        let to_run = apply_run_entry_env(tasks, override_env)?;
        let sub_deps = Deps::new_pruned(config, to_run, completion_state).await?;
        // Scheduling an injected task installs its tools before `run_task_sched` looks at it,
        // so a run that must not execute untrusted tasks refuses the whole sub-graph here,
        // before any of it is scheduled.
        if crate::config::runs_only_trusted_tasks()
            && let Some(task) = sub_deps
                .all()
                .find(|t| !crate::config::task_is_trusted(config, t))
        {
            return Err(crate::errors::Error::UntrustedConfig(
                task.config_source.clone(),
                crate::errors::Untrusted::NotTrusted,
            )
            .into());
        }
        // Listed now, like the run's own graph, so a task the run then never starts is
        // reported as not run instead of missing.
        if let Some(report) = &self.run_report {
            for task in sub_deps.all_in_creation_order() {
                report.schedule(task);
            }
        }
        // Give these tasks their keep-order slots now, while the order they were
        // written in is still known and before any of them can produce a line.
        // Reaching this from `&self` is fine: the state is behind the shared
        // `Arc<Mutex<..>>`, and the guard is a temporary in a statement with no
        // await in it, so it never crosses a suspension point.
        {
            // The whole sub-graph, not just the names in the run entry. A
            // `depends` of one of those names is scheduled here too, and without
            // a slot its block landed wherever its first line happened to arrive
            // — so the same tasks came out in a different order from one run to
            // the next. Creation order is what the identical `mise run a ::: b`
            // would have given them, since that builds its graph the same way
            // from the same list.
            //
            // A task the sub-graph pruned as already complete is absent from
            // that order by construction: it never runs, so nothing would ever
            // call `on_task_finished` and its empty slot would sit at the front
            // for the rest of the run.
            let children: Vec<Task> = sub_deps
                .all_in_creation_order()
                .into_iter()
                .filter(|t| {
                    // Same reason as the pruned tasks, for one whose own
                    // `output` opts out of keep-order: `on_task_finished` is
                    // called for keep-order tasks only (see cli/run.rs), so its
                    // slot would never be retired. And the rule the up-front
                    // registration applies, so a task that only aggregates
                    // `depends` does not take a slot ahead of what it waits on.
                    self.output(Some(*t)) == TaskOutput::KeepOrder && task_gets_keep_order_slot(t)
                })
                .cloned()
                .collect();
            if !children.is_empty() {
                self.output_handler
                    .keep_order_state
                    .lock()
                    .unwrap()
                    .insert_injected_tasks(parent, &children);
            }
        }
        let sub_deps = Arc::new(Mutex::new(sub_deps));

        // Pump subgraph into scheduler and signal completion via oneshot when done
        let (done_tx, mut done_rx) = oneshot::channel::<()>();
        // The parent's env is resolved: its values are final text, whatever they look like.
        let task_env_directives: Vec<EnvDirective> = task_env
            .iter()
            .map(|(k, v)| EnvDirective::rendered(k.clone(), v.clone(), Rendered::Final))
            .collect();
        {
            let sub_deps_clone = sub_deps.clone();
            let sched_tx = sched_tx.clone();
            // forward initial leaves synchronously
            {
                let mut rx = sub_deps_clone.lock().await.subscribe();
                let mut any = false;
                loop {
                    match rx.try_recv() {
                        Ok(Some(task)) => {
                            any = true;
                            let task = task.derive_env(&task_env_directives);
                            trace!("inject initial leaf: {} {}", task.name, task.args.join(" "));
                            let _ = sched_tx.send(SchedMsg::injected(
                                task,
                                sub_deps_clone.clone(),
                                allow_during_interruption,
                                covered,
                            ));
                        }
                        Ok(None) => {
                            trace!("inject initial done");
                            break;
                        }
                        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                            break;
                        }
                        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                            break;
                        }
                    }
                }
                if !any {
                    trace!("inject had no initial leaves");
                }
            }
            // then forward remaining leaves asynchronously
            tokio::spawn(async move {
                let mut rx = sub_deps_clone.lock().await.subscribe();
                while let Some(msg) = rx.recv().await {
                    match msg {
                        Some(task) => {
                            trace!(
                                "inject leaf scheduled: {} {}",
                                task.name,
                                task.args.join(" ")
                            );
                            let task = task.derive_env(&task_env_directives);
                            let _ = sched_tx.send(SchedMsg::injected(
                                task,
                                sub_deps_clone.clone(),
                                allow_during_interruption,
                                covered,
                            ));
                        }
                        None => {
                            let _ = done_tx.send(());
                            trace!("inject complete");
                            break;
                        }
                    }
                }
            });
        }

        // Wait for completion with a check for early stopping
        let mut stop_cleanup_done = false;
        loop {
            // Check if we should stop early due to failure
            if self.is_stopping() && !self.continue_on_error && !allow_during_interruption {
                let mut deps = sub_deps.lock().await;
                if !stop_cleanup_done {
                    stop_cleanup_done = true;
                    trace!("inject_and_wait: stopping early due to failure");
                    // Drop what never started, except the cleanup this sub-graph
                    // still owes: the `depends_post` chains of its tasks that
                    // started, as the run's own graph keeps them when it stops.
                    // A task already running removes itself when it ends.
                    //
                    // The dropped tasks never reach the scheduler, so nothing else
                    // retires the keep-order slots they were given -- and a slot
                    // left behind is an anchor holding the front of the buffer map.
                    let never_started: Vec<Task> = deps
                        .all()
                        .filter(|t| !deps.has_executed(t) && !deps.is_owed_as_cleanup(t))
                        .cloned()
                        .collect();
                    deps.remove_batch(&never_started);
                    for task in &never_started {
                        self.output_handler
                            .keep_order_state
                            .lock()
                            .unwrap()
                            .retire_unused_slot(task);
                    }
                }
                if deps.is_empty() {
                    drop(deps);
                    // Give a short time for the spawned task to finish cleanly
                    let _ = tokio::time::timeout(Duration::from_millis(100), done_rx).await;
                    return Err(crate::errors::Error::TaskSequenceAborted.into());
                }
                // Owed cleanup is still pending or running: wait for it below.
            }

            // Try to receive the done signal with a short timeout
            match tokio::time::timeout(Duration::from_millis(100), &mut done_rx).await {
                Ok(Ok(())) => {
                    trace!("inject_and_wait: received done signal");
                    break;
                }
                Ok(Err(e)) => {
                    return Err(eyre!(e));
                }
                Err(_) => {
                    // Timeout, check again if we should stop
                    continue;
                }
            }
        }

        // Final check if we failed during the execution
        if self.is_stopping() && !self.continue_on_error && !allow_during_interruption {
            return Err(crate::errors::Error::TaskSequenceAborted.into());
        }

        let completion_state = sub_deps.lock().await.completion_state();
        Ok(completion_state)
    }

    async fn exec_script(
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
            self.exec_with_text_file_busy_retry(&file, args, ctx).await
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

    /// Build the script text represented by the task command header.
    ///
    /// Inline task arguments follow the same shell-specific strategy used for
    /// execution before the first command is selected for display. Shebang tasks
    /// receive arguments as script argv instead, so attaching them to a command in
    /// the script would be misleading.
    fn display_script_with_args(
        &self,
        script: &str,
        args: &[String],
        task: &Task,
        config: &Config,
    ) -> Result<String> {
        if script.starts_with("#!") || args.is_empty() {
            return Ok(script.to_string());
        }
        let shell = task.shell()?.unwrap_or(self.clone_default_inline_shell()?);
        let (program, shell_args) = task_shell_parts(&shell, "inline shell")?;
        let style = inline_args_style(program, shell_args);
        // Whether the arguments can go in at all is decided on what the task receives.
        append_inline_args(script, args, style)
            .ok_or_else(|| unknown_inline_shell_error(task, &shell))?;
        if style == InlineArgsStyle::CmdCommandText {
            check_cmd_pipe_args(task, script, args)?;
        }
        // Each argument is redacted before it is quoted for the shell: quoting can change a
        // secret's text (cmd escapes `%` as `^%`), and the redactor matches the text as given.
        // A redacted argument may itself need quoting the style refuses; it is only shown.
        let redacted = args.iter().map(|arg| config.redact(arg)).collect_vec();
        Ok(append_inline_args(script, &redacted, style)
            .unwrap_or_else(|| format!("{script} {}", redacted.join(" "))))
    }

    /// Assemble `(program, args)` for running `file` under an already-resolved `shell`.
    ///
    /// The shell arrives resolved rather than being worked out here, because `file` may be a
    /// [`ps1_shim`] copy: resolving from the copy would let [`shell_from_extension`] answer
    /// `pwsh -File` where the original had taken its shell from somewhere else.
    fn get_file_program_and_args(
        &self,
        file: &Path,
        shell: &[String],
        args: &[String],
    ) -> Result<(String, Vec<String>)> {
        let mut shell = shell.to_vec();
        Settings::get().maybe_no_profile(&mut shell);
        let (program, _) = task_shell_parts(&shell, "file shell")?;
        let program = program.to_string();
        trace!("using shell: {}", shell.join(" "));
        let mut full_args = shell;
        // The built-in shell reads a task file given on its own, without the `-c` that its
        // inline form takes.
        super::builtin_shell::file_args(&mut full_args);
        // What follows a `-c` is a command string, so the script path alone would *be* the
        // command and the task's arguments would land on `$0` onward. The payload restores the
        // shape the rest of this function assumes: a program, then its arguments. Only an exact
        // `-c` is recognised — a combined `-ec` keeps the old behaviour rather than guessing.
        if let Some(payload) = crate::path::command_mode_script_payload(Path::new(&program))
            && let Some(i) = full_args.iter().position(|arg| arg == "-c")
        {
            full_args.insert(i + 1, payload.to_string());
        }
        full_args.push(file.display().to_string());
        if !args.is_empty() {
            full_args.extend(args.iter().cloned());
        }
        Ok((program, full_args[1..].to_vec()))
    }

    /// Build the `(program, args, cmd_verbatim)` for an inline script. When
    /// `cmd_verbatim` is true (Windows + a `cmd.exe` inline shell), `args` are
    /// already wrapped for cmd and must be appended to the command line
    /// verbatim (via `CmdLineRunner::raw_arg`) rather than through std's
    /// MSVCRT-style quoting — see the windows branch below and discussion #9355.
    fn get_cmd_program_and_args(
        &self,
        script: &str,
        task: &Task,
        args: &[String],
    ) -> Result<(String, Vec<String>, bool)> {
        let shell = task.shell()?.unwrap_or(self.clone_default_inline_shell()?);
        let (program, shell_args) = task_shell_parts(&shell, "inline shell")?;
        trace!("using shell: {}", shell.join(" "));
        let mut full_args = shell.clone();
        let style = inline_args_style(program, shell_args);

        #[cfg(windows)]
        {
            // When the inline shell is cmd.exe, hand the script to cmd verbatim
            // instead of letting std::process::Command apply MSVCRT-style
            // quoting. std would wrap the script in quotes and escape any inner
            // `"` as `\"`, but cmd.exe does not understand that escaping, so
            // commands like `python -c "import x"` get mangled (the child sees
            // `\"import`). We assemble the whole command into one body, wrap it
            // in a single outer quote pair, and use `/s` so cmd strips exactly
            // that pair and runs the rest — inner quotes included — verbatim.
            // See discussion #9355.
            match style {
                InlineArgsStyle::CmdCommandText => {
                    check_cmd_pipe_args(task, script, args)?;
                    let cmd_args = crate::path::cmd_verbatim_args(shell_args, script, args);
                    return Ok((program.to_string(), cmd_args, true));
                }
                InlineArgsStyle::SeparateArgv => {
                    // Non-POSIX, non-cmd shells (e.g. `pwsh -Command`) use a
                    // different quoting convention than `shell_words` (which is
                    // POSIX), so keep passing forwarded args as separate argv.
                    full_args.push(script.to_string());
                    full_args.extend(args.iter().cloned());
                    return Ok((program.to_string(), full_args[1..].to_vec(), false));
                }
                InlineArgsStyle::PosixCommandText
                | InlineArgsStyle::FishCommandText
                | InlineArgsStyle::BuiltinShellText
                | InlineArgsStyle::Unknown => {}
            }
        }

        // Shared (Unix, and Windows POSIX shells like `bash -c`): append the
        // forwarded args to the command string so they reach an inline `-c` shell
        // as part of the command — the documented behavior for inline TOML
        // scripts — rather than as positional parameters. Passing them as separate
        // argv to `bash -c` on Windows shifted the user's first arg into `$0`.
        // See #9355. The args are quoted for the shell that reads them, by the same
        // code that builds the command mise shows.
        let script = append_inline_args(script, args, style)
            .ok_or_else(|| unknown_inline_shell_error(task, &shell))?;
        full_args.push(script);
        Ok((program.to_string(), full_args[1..].to_vec(), false))
    }

    fn implicit_inline_shell(&self, task: &Task) -> bool {
        task.shell.is_none() && self.shell.is_none() && Settings::get().implicit_inline_shell()
    }

    fn clone_default_inline_shell(&self) -> Result<Vec<String>> {
        inline_shell(self.shell.as_deref())
    }

    async fn resolve_cache_command_inputs(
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
                eyre::bail!(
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
                eyre::bail!("{}", unc_working_dir_error(&root));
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
    async fn exec_on_host(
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

    async fn exec_file(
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

    async fn exec_with_text_file_busy_retry(
        &self,
        file: &Path,
        args: &[String],
        ctx: TaskExecContext<'_>,
    ) -> Result<()> {
        const ETXTBUSY_RETRIES: usize = 3;
        const ETXTBUSY_SLEEP_MS: u64 = 50;

        let mut attempt = 0;
        loop {
            match self.exec(file, args, ctx).await {
                Ok(()) => break Ok(()),
                Err(err) if Self::is_text_file_busy(&err) && attempt < ETXTBUSY_RETRIES => {
                    attempt += 1;
                    trace!(
                        "retrying execution of {} after ETXTBUSY (attempt {}/{})",
                        display_path(file),
                        attempt,
                        ETXTBUSY_RETRIES
                    );
                    // Exponential backoff: 50ms, 100ms, 200ms
                    let sleep_ms = ETXTBUSY_SLEEP_MS * (1 << (attempt - 1));
                    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                }
                Err(err) => break Err(err),
            }
        }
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
        let (env, env_remove) = if secrets.is_some() || self.secrets_denied.is_some() {
            let mut e = env.clone();
            let mut r = env_remove.clone();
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
        // A retry decided before another task failed starts no command once the run is
        // stopping for that failure. It fails like the attempt before it, not as an
        // interruption: the task ran, and its cleanup and history still apply. A failure
        // between this check and the spawn is caught once the command is registered, and
        // the command is stopped as the failure's sweep stops the others.
        let failed_tasks = self.failed_tasks.clone();
        let stops_retry = retry && !allow_during_interruption && !self.continue_on_error;
        let retry_stopped = move || stops_retry && !failed_tasks.lock().unwrap().is_empty();
        if retry_stopped() {
            bail!("not retried: the run is stopping because another task failed");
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
            eyre::bail!("{}", unc_working_dir_error(&dir));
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
        let result = cmd
            // Cleanup the run owes keeps running when another task fails.
            .spare_from_failure_kill(allow_during_interruption)
            .stop_once_registered_if(retry_stopped)
            .with_on_spawn(move || spawned_log.mark_spawned(logs_output))
            .execute_async_with_cancel_check(|| {
                !allow_during_interruption && crate::ui::ctrlc::is_cancelled()
            })
            .await;
        if let Some(audit) = audit {
            audit.report(task).await;
        }
        result?;
        trace!("{prefix} exited successfully");
        Ok(())
    }

    #[cfg(unix)]
    fn is_text_file_busy(err: &Report) -> bool {
        err.chain().any(|cause| {
            if let Some(io_err) = cause.downcast_ref::<std::io::Error>()
                && let Some(code) = io_err.raw_os_error()
            {
                // ETXTBUSY (Text file busy) on Unix
                return code == Errno::ETXTBSY as i32;
            }
            false
        })
    }

    #[cfg(not(unix))]
    #[allow(unused_variables)]
    fn is_text_file_busy(err: &Report) -> bool {
        false
    }

    fn parse_confirm_default(default: &str) -> Result<bool> {
        match default.trim().to_ascii_lowercase().as_str() {
            "yes" | "y" | "true" => Ok(true),
            "no" | "n" | "false" => Ok(false),
            _ => Err(eyre!(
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
    async fn skip_if_met(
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
            eyre::bail!("task {} skip_if must not be empty", task.name);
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
            eyre::bail!("{}", unc_working_dir_error(&root));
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

    async fn check_confirmation(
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
                Ok(Confirmation::No) => return Err(eyre!("aborted by user")),
                Ok(Confirmation::Unanswered) => {
                    return Err(eyre!(
                        "task requires confirmation but stdin ended before an answer; pass --yes to accept"
                    ));
                }
                Ok(Confirmation::Unavailable) => {
                    return Err(eyre!(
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

    async fn prepare_task_context(
        &self,
        config: &Arc<Config>,
        task: &Task,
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
        let mut toolset = self
            .context_builder
            .build_toolset_for_task(config, task, task_cf, &tools)
            .await?;
        if task.enable_tools.is_some() {
            let task_aliases = Box::pin(
                self.context_builder
                    .toolset_backend_aliases(config, task, task_cf),
            )
            .await?;
            task_tool_scope::apply(config, task, &task_aliases, &tools, &mut toolset);
        }
        trace!(
            "task {} ToolsetBuilder::build took {}ms",
            task.name,
            ts_build_start.elapsed().as_millis()
        );

        crate::shims::ensure_command_wrapper_shims(config, &toolset)?;

        let env_render_start = std::time::Instant::now();
        // extra_vars contains resolved vars from the task's config hierarchy.
        let (mut env, task_env, extra_vars, mut env_remove, env_keys) =
            if let Some(task_cf) = task_cf {
                self.context_builder
                    .resolve_task_env_with_config(config, task, task_cf, &toolset)
                    .await?
            } else {
                let (env, task_env, env_remove, keys) = task.render_env(config, &toolset).await?;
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
        for (key, value) in crate::env::mise_env_for_child() {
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
        let env_for_diff = self.env_for_nested_mise_diff(&env, &nested_mise_diff_exclude_keys);
        if let Ok(serialized) =
            EnvDiff::from_final_env(&crate::env::PRISTINE_ENV, &env_for_diff).serialize()
        {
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
        })
    }

    async fn parse_task_usage(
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

    fn parse_usage_spec_and_init_env_from_spec(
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

/// Determine the shell from a file's extension.
/// e.g. `.ps1` → `["pwsh", "-File"]`
///
/// This covers exactly the extensions [`crate::file::can_execute_directly`] rejects as
/// interpreter-only, so every file the spawn predicate turns down has an explicit
/// interpreter here rather than falling through to `windows_default_file_shell_args`.
///
/// `.vbs` names `cscript`, the *console* script host, instead of letting `cmd /c` resolve
/// the file association: the registered handler is whichever host the machine has, and
/// `wscript` — the Windows-based host — writes its output to message boxes rather than the
/// pipes mise reads. Naming the console host keeps task output capturable, the same reason
/// `.ps1` names `pwsh -File`. `//nologo` keeps the banner out of the task's output.
///
/// That arm is `cfg(windows)`-only because `cscript` does not exist elsewhere, and this
/// function is not gated — selecting it on unix would replace the configured default file
/// shell with a program that cannot be found. `.ps1` needs no gate: `pwsh` is
/// cross-platform, which is why that arm predates this and was never gated.
///
/// Matched case-insensitively because `can_execute_directly` is, so `TASK.PS1` cannot be
/// rejected there and then miss its interpreter here.
fn shell_from_extension(path: &Path) -> Option<Vec<String>> {
    match path.extension()?.to_str()?.to_lowercase().as_str() {
        "ps1" => Some(vec!["pwsh".to_string(), "-File".to_string()]),
        #[cfg(windows)]
        "vbs" => Some(vec!["cscript".to_string(), "//nologo".to_string()]),
        _ => None,
    }
}

/// The shell an inline script runs under when its task sets no `shell`: `mise run --shell`,
/// else the default inline shell setting.
pub(super) fn inline_shell(run_shell: Option<&str>) -> Result<Vec<String>> {
    match run_shell {
        Some(shell) => {
            let mut shell = crate::path::split_shell_command(shell)?;
            Settings::get().maybe_no_profile(&mut shell);
            super::builtin_shell::expand(shell)
        }
        None => Settings::get().default_inline_shell(),
    }
}

/// True when mise hands the file straight to the OS rather than starting a shell for it,
/// in which case no shell resolution happens and nothing below applies.
fn runs_without_a_shell(file: &Path) -> bool {
    !Settings::get().use_file_shell_for_executable_tasks && can_execute_directly(file)
}

/// The shell a file task runs under, in precedence order: the task's explicit `shell`,
/// then the shebang, then the extension, then the default file shell.
///
/// Called once per run, before the command line is assembled, and the answer is then used
/// for both [`ps1_shim`] and [`TaskExecutor::get_file_program_and_args`] — asking a second
/// time from a shim copy would not give the same answer.
fn file_task_shell(file: &Path, task: &Task) -> Result<Vec<String>> {
    Ok(task
        .shell()?
        .or_else(|| shell_from_shebang(file))
        .or_else(|| shell_from_extension(file))
        .unwrap_or(Settings::get().default_file_shell()?))
}

/// A `.ps1`-named copy of `file`, for the one case where PowerShell will not run the
/// original: on **Windows**, `pwsh` rejects a script whose name does not end in `.ps1`.
///
/// The Linux and macOS builds have no such rule — measured on the same pwsh 7.6.5, an
/// extensionless script runs there and is refused here — so `#!/usr/bin/env pwsh`, the
/// shape the file-task docs show, worked everywhere except Windows. Windows has no kernel
/// shebang either, so mise is the one starting the interpreter and the one that has to
/// hand it a name it will accept.
///
/// The copy lives exactly as long as the returned [`tempfile::TempPath`], which deletes it
/// on drop — the caller has to hold it across the spawn. `None` means the original is
/// runnable as it stands, which is every case off Windows.
///
/// The script sees the copy's path in `$PSCommandPath`/`$PSScriptRoot`. `$args` and the
/// working directory are unaffected.
fn ps1_shim(file: &Path, shell: &[String]) -> Result<Option<tempfile::TempPath>> {
    #[cfg(windows)]
    {
        if needs_ps1_shim(file, shell) {
            let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("task");
            let path = tempfile::Builder::new()
                .prefix(&format!("mise-task-{stem}-"))
                .suffix(".ps1")
                .tempfile()?
                .into_temp_path();
            // Overwrites the empty file `tempfile()` just created under a name nothing
            // else can have claimed, rather than picking a name and hoping.
            std::fs::copy(file, &path)
                .wrap_err_with(|| format!("failed to stage {} for pwsh", display_path(file)))?;
            return Ok(Some(path));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (file, shell);
    }
    Ok(None)
}

/// Whether [`ps1_shim`] applies: PowerShell is going to resolve this path as a script, and
/// the name would make it refuse.
///
/// The shell's mode does not enter into it. `-File` opens the path; `-Command` resolves it
/// as a command — and PowerShell's *command* resolution asks for `.ps1` just as its `-File`
/// handling does, so an extensionless task under `shell = "pwsh -c"` exits 0 having quietly
/// done nothing. Both readings are fixed by giving it a name pwsh will take.
///
/// A name the OS itself can start is left alone. PowerShell resolves `foo.cmd` and `foo.exe`
/// as commands and runs them correctly, and renaming one to `.ps1` would instead feed a batch
/// file to the PowerShell parser — which fails *and* still exits 0. That case is reachable
/// through `use_file_shell_for_executable_tasks` with a PowerShell default file shell.
#[cfg(windows)]
fn needs_ps1_shim(file: &Path, shell: &[String]) -> bool {
    let already_runnable = file
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("ps1") || crate::file::os_can_launch_extension(ext)
        });
    !already_runnable
        && shell
            .first()
            .is_some_and(|program| crate::path::is_powershell_program(Path::new(program)))
}

fn task_shell_parts<'a>(shell: &'a [String], shell_kind: &str) -> Result<(&'a str, &'a [String])> {
    shell
        .split_first()
        .map(|(program, args)| (program.as_str(), args))
        .ok_or_else(|| {
            eyre!("{shell_kind} is empty; check task shell, --shell, or default shell settings")
        })
}

/// Read the shebang from a file and parse it into a shell command.
/// e.g. `#!/usr/bin/env bash` → `["bash"]`
/// e.g. `#!/bin/bash` → `["/bin/bash"]`
///
/// A byte-order mark in front of the `#!` is skipped, the same way `crate::file::has_shebang`
/// skips one when deciding the file is a task at all. Without that, a marked script fell through
/// to `default_file_shell` -- `cmd /c` on Windows -- not the interpreter its author named.
fn shell_from_shebang(path: &Path) -> Option<Vec<String>> {
    use std::io::{BufRead, BufReader};
    let f = std::fs::File::open(path).ok()?;
    let mut reader = BufReader::new(f);
    let mut first_line = String::new();
    reader.read_line(&mut first_line).ok()?;
    let shebang = strip_utf8_bom(&first_line).strip_prefix("#!")?;
    let shebang = shebang.strip_prefix("/usr/bin/env -S").unwrap_or(shebang);
    let shebang = shebang.strip_prefix("/usr/bin/env").unwrap_or(shebang);
    let mut parts = shebang.split_whitespace();
    let shell = parts.next()?;
    // On Windows, convert unix paths like /bin/bash to just the binary name
    let shell = if cfg!(windows) {
        shell.rsplit('/').next().unwrap_or(shell)
    } else {
        shell
    };
    let args: Vec<String> = parts.map(|s| s.to_string()).collect();
    Some(once(shell.to_string()).chain(args).collect())
}

/// The task that runs `script`, the `n`th script of `parent`'s `parallel` run entries.
///
/// It is `parent` reduced to that one script: the same directory, env, tools, shell, usage,
/// arguments and secrets, so the script runs as a script entry of `parent` would, but without
/// anything `parent` has already done before its run entries start (dependencies,
/// confirmation, skip check, locks, daemons). It keeps `parent`'s `cache`, `sources` and
/// `outputs` so that a cache sandbox restricts it as it restricts `parent`; its
/// [`TaskRunPhase::Script`] phase keeps it out of the cache and the sources check, and keeps
/// it apart from a configured task with the same name, and from the arguments a task without
/// a `usage` spec appends to its last script.
/// Gives a sandbox-filtered environment the task's own `--shard` slice: without it a test
/// runner would run every file. `filter_env` can read an allowed name back from mise's own
/// environment, so a task with no slice drops what it found there, under any spelling where
/// names ignore case.
fn keep_own_shard_env(env: &BTreeMap<String, String>, filtered: &mut BTreeMap<String, String>) {
    for key in [
        crate::task::task_shard::SHARD_ENV,
        crate::task::task_shard::SHARD_FILES_ENV,
    ] {
        filtered.retain(|name, _| {
            if cfg!(windows) {
                !name.eq_ignore_ascii_case(key)
            } else {
                name != key
            }
        });
        if let Some(value) = env.get(key) {
            filtered.insert(key.to_string(), value.clone());
        }
    }
}

/// The slice a task runs, read back from the shard variables mise set for it.
fn shard_slice_from_env(
    env: &BTreeMap<String, String>,
) -> Option<Arc<(crate::task::task_shard::Shard, Vec<String>)>> {
    let shard = env.get(crate::task::task_shard::SHARD_ENV)?.parse().ok()?;
    let files = env.get(crate::task::task_shard::SHARD_FILES_ENV)?;
    Some(Arc::new((
        shard,
        files.lines().map(str::to_string).collect(),
    )))
}

/// A task that runs no slice gets no shard variables, not those of a sharded task whose
/// script started this `mise run`; one that runs a slice gets its own.
fn set_shard_env(
    env: &mut BTreeMap<String, String>,
    env_remove: &mut BTreeSet<String>,
    shard_slice: Option<&(crate::task::task_shard::Shard, Vec<String>)>,
) {
    for key in [
        crate::task::task_shard::SHARD_ENV,
        crate::task::task_shard::SHARD_FILES_ENV,
    ] {
        env.remove(key);
        env_remove.insert(key.to_string());
    }
    if let Some((shard, files)) = shard_slice {
        for key in [
            crate::task::task_shard::SHARD_ENV,
            crate::task::task_shard::SHARD_FILES_ENV,
        ] {
            env_remove.remove(key);
        }
        env.insert(
            crate::task::task_shard::SHARD_ENV.to_string(),
            shard.to_string(),
        );
        env.insert(
            crate::task::task_shard::SHARD_FILES_ENV.to_string(),
            files.join("\n"),
        );
    }
}

fn parallel_script_task(parent: &Task, script: &str, n: usize) -> Task {
    let mut t = parent.clone();
    t.name = format!("{}#{n}", parent.name);
    t.display_name = format!("{}#{n}", parent.display_name);
    t.run_phase = TaskRunPhase::Script;
    t.aliases.clear();
    t.hide = true;
    t.run = vec![crate::task::RunEntry::Script(script.to_string())];
    t.run_windows.clear();
    t.run_windows_declared = false;
    t.file = None;
    t.depends.clear();
    t.depends_post.clear();
    t.wait_for.clear();
    t.depends_raw = None;
    t.depends_post_raw = None;
    t.wait_for_raw = None;
    t.confirm = None;
    t.skip_if = None;
    t.daemons = None;
    t.lock = None;
    t.watch = None;
    t
}

/// The tasks a `run` entry's `specs` start, as the executor injects them: looked up among the
/// tasks loaded for those names, by name or alias with `get_matching`'s preference for an exact
/// name, each given `override_args` (the entry's `args`) or else the arguments written after its
/// name. With `skip_deps` (`--skip-deps`, `task.skip_depends`) they start without their
/// dependencies. A name that matches nothing is an error.
pub(crate) async fn resolve_injected_tasks(
    config: &Arc<Config>,
    specs: &[String],
    override_args: Option<&[String]>,
    skip_deps: bool,
) -> Result<Vec<Task>> {
    use crate::task::TaskLoadContext;
    // Create a TaskLoadContext from the specs to ensure project tasks are loaded
    let ctx = TaskLoadContext::from_patterns(specs.iter().map(|s| {
        let (name, _) = split_task_spec(s);
        name
    }));
    let tasks = config.tasks_with_context(Some(&ctx)).await?;
    let tasks_map: BTreeMap<String, Task> = tasks
        .values()
        .flat_map(|t| {
            t.aliases
                .iter()
                .map(|a| (a.to_string(), t.clone()))
                .chain(once((t.name.clone(), t.clone())))
                .collect::<Vec<_>>()
        })
        .collect();
    let mut resolved = vec![];
    for spec in specs {
        let (name, args) = split_task_spec(spec);
        let matches = tasks_map.get_matching(name)?;
        ensure!(!matches.is_empty(), "task not found: {}", name);
        for t in matches {
            let mut t = (*t).clone();
            t.args = override_args
                .map(|a| a.to_vec())
                .unwrap_or_else(|| args.clone());
            if skip_deps {
                t.depends.clear();
                t.depends_post.clear();
                t.wait_for.clear();
            }
            // A task with a `matrix` runs as each of its cells.
            resolved.extend(crate::task::task_matrix::expand_all(vec![t])?);
        }
    }
    Ok(resolved)
}

/// Give the tasks a `run` entry starts the entry's `env`.
///
/// It is applied like the env of a `depends` entry (high priority, and part of the task's
/// identity), so it overrides the sub-task's own declared env. The parent rendered the entry's
/// templates, so the sub-task does not render the result again.
pub(crate) fn apply_run_entry_env(
    tasks: Vec<Task>,
    env: Option<&[(String, String)]>,
) -> Result<Vec<Task>> {
    let Some(env) = env else {
        return Ok(tasks);
    };
    let env_directives: Vec<EnvDirective> = env
        .iter()
        .map(|(k, v)| EnvDirective::rendered(k.clone(), v.clone(), Rendered::Templates))
        .collect();
    let env_map: IndexMap<String, String> = env.iter().cloned().collect();
    let mut to_run = vec![];
    for t in tasks {
        let mut t = t.with_dependency_env(&env_directives);
        if let Some(config_root) = t.config_root.clone() {
            t.outputs.re_render_with_env(
                &mut t.raw_outputs,
                &mut t.raw_path_env,
                &env_map,
                &config_root,
            )?;
        } else {
            trace!(
                "re_render_with_env skipped: task {} has no config_root",
                t.name
            );
        }
        to_run.push(t);
    }
    Ok(to_run)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn secrets_denied_marker_wins_over_the_launcher() {
        assert_eq!(
            SecretsDenied::from_marker("watch_files"),
            Some(SecretsDenied::WatchFiles)
        );
        assert_eq!(
            TaskExecutor::secrets_denied_from(Some(SecretsDenied::Bootstrap)),
            Some(SecretsDenied::Bootstrap)
        );
    }

    #[test]
    fn task_env_path_preserves_host_path_spelling() {
        #[cfg(windows)]
        {
            assert_eq!(
                task_env_path(Path::new(r"C:\Users\me\.config/mise/config.toml")),
                r"C:\Users\me\.config\mise\config.toml"
            );
            assert_eq!(
                task_env_path(Path::new(r"\\server\share/tasks/build.ps1")),
                r"\\server\share\tasks\build.ps1"
            );
            // Within an extended-length path `/` is data, not a separator.
            assert_eq!(
                task_env_path(Path::new(r"\\?\C:\tasks/a/b")),
                r"\\?\C:\tasks/a/b"
            );
        }
        #[cfg(not(windows))]
        assert_eq!(
            task_env_path(Path::new(r"/tmp/tasks\build")),
            r"/tmp/tasks\build"
        );
    }

    #[test]
    fn record_failed_task_reports_only_the_first_failure_as_the_cause() {
        let failed = FailedTasks::default();
        assert!(!record_failed_task(&failed, Task::default(), Some(2)));
        assert!(record_failed_task(&failed, Task::default(), None));
        let failed = failed.lock().unwrap();
        // A failure without an exit status is still recorded as a failure.
        assert_eq!(
            failed.iter().map(|(_, s)| *s).collect::<Vec<_>>(),
            [Some(2), Some(1)]
        );
    }

    #[test]
    fn task_cache_stats_saturate_and_accumulate() {
        let mut stats = TaskCacheStats::default();
        stats.record_miss();
        stats.record_hit(512, Duration::from_millis(25));
        stats.record_hit(256, Duration::from_millis(15));

        assert_eq!(stats.hits, 2);
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.restored_bytes, 768);
        assert_eq!(stats.time_saved, Duration::from_millis(40));
    }

    /// Not gated on Windows: the mark reaches a shared repository from any platform, and the
    /// fallback it caused -- `default_file_shell` instead of the named interpreter -- is wrong
    /// everywhere, just most visible where that default is `cmd /c`.
    #[test]
    fn shell_from_shebang_looks_past_a_utf8_bom() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let path = tmp.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        const SCRIPT: &[u8] = b"#!/usr/bin/env bash\necho hi\n";
        let mut marked = b"\xef\xbb\xbf".to_vec();
        marked.extend_from_slice(SCRIPT);

        let expected = Some(vec!["bash".to_string()]);
        assert_eq!(shell_from_shebang(&write("bom", &marked)), expected);
        // Control: the unmarked twin resolves the same way, so the mark was the only difference.
        assert_eq!(shell_from_shebang(&write("plain", SCRIPT)), expected);
        // A file with no shebang still yields nothing, so callers keep falling back as before.
        assert_eq!(shell_from_shebang(&write("none", b"echo hi\n")), None);
    }

    #[test]
    #[cfg(windows)]
    fn test_shell_from_extension_has_a_mapping_for_every_interpreter_only_extension() {
        // The invariant, enforced rather than merely documented: an extension that
        // `file::can_execute_directly` rejects as interpreter-only must be named in
        // `shell_from_extension`, or the task silently falls through to
        // `windows_default_file_shell_args` — and for .vbs that means whichever script host
        // the machine's file association points at, where `wscript` writes to message boxes
        // instead of the pipes mise reads.
        //
        // Derived from the setting rather than from a hand-kept list of interpreter-only
        // extensions, so that adding one to the shipped default without a mapping here is caught
        // too. `shell_from_extension` cannot do the check itself: it is not cfg(windows)-gated
        // while `os_can_launch_extension` is.
        let needs_interpreter: Vec<String> = Settings::get()
            .windows_executable_extensions
            .iter()
            .filter(|ext| !crate::file::os_can_launch_extension(ext))
            .cloned()
            .collect();
        // Guards the loop below against passing vacuously if the two lists ever stop overlapping.
        assert!(
            !needs_interpreter.is_empty(),
            "expected the default windows_executable_extensions to include extensions the OS \
             cannot launch (ps1, vbs)"
        );
        for ext in needs_interpreter {
            let path = PathBuf::from(format!("task.{ext}"));
            assert!(
                shell_from_extension(&path).is_some(),
                "{ext} is executable per settings but the OS cannot launch it, and it has no \
                 interpreter mapping"
            );
        }
        // The console host specifically, and case-insensitively.
        for name in ["task.vbs", "task.VBS"] {
            assert_eq!(
                shell_from_extension(Path::new(name)),
                Some(vec!["cscript".to_string(), "//nologo".to_string()])
            );
        }
    }

    #[test]
    #[cfg(not(windows))]
    fn test_shell_from_extension_leaves_vbs_to_the_default_shell_off_windows() {
        // `cscript` is Windows-only, so selecting it here would swap the configured default
        // file shell for a program that does not exist. `shell_from_extension` is not
        // cfg-gated, so the arm has to be.
        assert_eq!(shell_from_extension(Path::new("task.vbs")), None);
        assert_eq!(shell_from_extension(Path::new("task.VBS")), None);
    }

    #[test]
    fn test_shell_from_extension_maps_ps1_on_every_platform() {
        // `pwsh` is cross-platform, so this arm is deliberately ungated. Case-insensitive
        // because the predicate that rejects `.ps1` for direct execution is.
        assert_eq!(
            shell_from_extension(Path::new("task.ps1")),
            Some(vec!["pwsh".to_string(), "-File".to_string()])
        );
        assert_eq!(
            shell_from_extension(Path::new("task.PS1")),
            Some(vec!["pwsh".to_string(), "-File".to_string()])
        );
        // Anything else keeps using the configured default file shell.
        assert_eq!(shell_from_extension(Path::new("task.sh")), None);
        assert_eq!(shell_from_extension(Path::new("task")), None);
    }

    #[test]
    fn test_task_shell_parts_errors_on_empty_shell() {
        let shell = Vec::new();
        let err = task_shell_parts(&shell, "inline shell").unwrap_err();
        assert!(err.to_string().contains("inline shell is empty"));
    }

    #[test]
    fn test_task_shell_parts_splits_program_and_args() {
        let shell = vec!["cmd".to_string(), "/c".to_string()];
        let (program, args) = task_shell_parts(&shell, "inline shell").unwrap();
        assert_eq!(program, "cmd");
        assert_eq!(args, &["/c"]);
    }

    #[test]
    fn test_resolve_task_sandbox_path_expands_home_before_task_base() {
        let resolved =
            resolve_task_sandbox_path(Path::new("~/sandbox-path"), Some(Path::new("/task/base")));

        assert_eq!(resolved, crate::dirs::HOME.join("sandbox-path"));
    }

    #[test]
    fn test_resolve_task_sandbox_path_uses_task_base_for_relative_paths() {
        let resolved =
            resolve_task_sandbox_path(Path::new("sandbox-path"), Some(Path::new("/task/base")));

        assert_eq!(resolved, PathBuf::from("/task/base/sandbox-path"));
    }

    #[test]
    fn test_resolve_task_sandbox_path_preserves_empty_paths_for_filtering() {
        let resolved = resolve_task_sandbox_path(Path::new(""), Some(Path::new("/task/base")));

        assert_eq!(resolved, PathBuf::new());
    }

    #[test]
    fn test_display_first_command_plain() {
        assert_eq!(display_first_command("echo hi"), "echo hi");
    }

    #[test]
    fn test_display_first_command_skips_boilerplate() {
        let script = "#!/usr/bin/env bash\nset -Eeuo pipefail\necho hi";
        assert_eq!(display_first_command(script), "echo hi");
    }

    #[test]
    fn test_display_first_command_joins_continuations() {
        let script = "echo long_command \\\n  --option1 value1 \\\n  --option2";
        assert_eq!(
            display_first_command(script),
            "echo long_command --option1 value1 --option2"
        );
    }

    #[test]
    fn test_display_first_command_joins_continuations_after_boilerplate() {
        let script = "#!/usr/bin/env bash\nset -e\necho foo \\\n  --bar";
        assert_eq!(display_first_command(script), "echo foo --bar");
    }

    #[test]
    fn test_display_first_command_keeps_literal_trailing_backslash() {
        // A trailing backslash with no following line is treated as literal data
        // (it cannot be a continuation), so it is preserved rather than dropped or
        // joined. Only genuine multi-line continuations are merged.
        assert_eq!(display_first_command("echo foo \\"), "echo foo \\");
    }

    #[test]
    fn test_display_first_command_keeps_windows_path_trailing_backslash() {
        // A Windows path ending in a backslash is data, not a line continuation,
        // and must be shown verbatim in the header.
        assert_eq!(display_first_command("echo C:\\tmp\\"), "echo C:\\tmp\\");
    }

    #[test]
    fn test_display_first_command_all_boilerplate_returns_script() {
        let script = "#!/usr/bin/env bash\nset -e";
        assert_eq!(display_first_command(script), script);
    }

    #[test]
    fn test_display_first_command_header_has_no_dangling_backslash_with_args() {
        // Reproduces #10083: the joined command plus extra args must not contain
        // the `\ ` sequence that confused the original output.
        let args = ["--extra".to_string(), "args".to_string()];
        let display_script = append_inline_args(
            "echo long_command \\\n  --option1 value1",
            &args,
            InlineArgsStyle::PosixCommandText,
        )
        .unwrap();
        let header = format!("$ {}", display_first_command(&display_script));
        assert_eq!(header, "$ echo long_command --option1 value1 --extra args");
        assert!(!header.contains("\\ "));
    }

    #[test]
    fn test_append_inline_args_uses_posix_quoting() {
        let args = ["a with space".to_string(), "second".to_string()];
        assert_eq!(
            append_inline_args(
                "echo first\necho last",
                &args,
                InlineArgsStyle::PosixCommandText
            )
            .unwrap(),
            "echo first\necho last 'a with space' second"
        );
    }

    #[test]
    fn test_append_inline_args_uses_fish_quoting() {
        // POSIX quoting would write the first of these as `'\'\''; touch injected #'`, which
        // fish reads as the string `''` followed by the command `touch injected`.
        let args = [
            r"\'; touch injected #".to_string(),
            "it's".to_string(),
            r"C:\dir\".to_string(),
            "plain".to_string(),
        ];
        assert_eq!(
            append_inline_args("echo", &args, InlineArgsStyle::FishCommandText).unwrap(),
            r"echo '\\\'; touch injected #' 'it\'s' 'C:\dir\\' plain"
        );
    }

    /// When mise cannot tell which program `env` starts, an argument goes in only if no shell
    /// quotes it, on every OS.
    #[test]
    fn test_append_inline_args_refuses_quoting_for_an_unknown_env_shell() {
        let shell = [
            "--frobnicate".to_string(),
            "fish".to_string(),
            "-c".to_string(),
        ];
        for windows in [false, true] {
            let style = inline_args_style_on("env", &shell, windows);
            assert_eq!(style, InlineArgsStyle::Unknown, "windows: {windows}");
            let payload = [r"\'; touch injected #".to_string()];
            assert_eq!(append_inline_args("echo", &payload, style), None);
            let plain = ["ok".to_string()];
            assert_eq!(
                append_inline_args("echo", &plain, style).as_deref(),
                Some("echo ok")
            );
        }
    }

    #[test]
    fn test_inline_args_style_uses_cmd_rules_only_when_mise_starts_cmd() {
        let flags = ["/d".to_string(), "/s".to_string(), "/c".to_string()];
        assert_eq!(
            inline_args_style_on("cmd.exe", &flags, true),
            InlineArgsStyle::CmdCommandText
        );
        // mise starts `env` here, so a command line shaped for cmd would reach `env`.
        let env_cmd = once("cmd.exe".to_string()).chain(flags).collect_vec();
        assert_eq!(
            inline_args_style_on("env", &env_cmd, true),
            InlineArgsStyle::Unknown
        );
        // `env` passes separate arguments through to the program it starts.
        let env_pwsh = ["pwsh".to_string(), "-Command".to_string()];
        assert_eq!(
            inline_args_style_on("env.exe", &env_pwsh, true),
            InlineArgsStyle::SeparateArgv
        );
        let env_bash = ["bash".to_string(), "-c".to_string()];
        assert_eq!(
            inline_args_style_on("env.exe", &env_bash, true),
            InlineArgsStyle::PosixCommandText
        );
    }

    #[test]
    fn test_inline_args_style_knows_fish_from_the_posix_shells() {
        let flags = ["-c".to_string()];
        for fish in ["fish", "/usr/bin/fish", "/opt/homebrew/bin/fish"] {
            assert_eq!(
                inline_args_style(fish, &flags),
                InlineArgsStyle::FishCommandText
            );
        }
        for posix in ["sh", "bash", "/bin/zsh"] {
            assert_eq!(
                inline_args_style(posix, &flags),
                InlineArgsStyle::PosixCommandText
            );
        }
        // `env` starts the shell that reads the arguments.
        let env_fish = ["-S-i".to_string(), "fish".to_string(), "-c".to_string()];
        assert_eq!(
            inline_args_style("/usr/bin/env", &env_fish),
            InlineArgsStyle::FishCommandText
        );
        // mise hands `env` each word as an argument, so only an `-S` string is read for quotes,
        // `$` and `#`: a setting that contains them is a literal value.
        let env_bash = [
            "COLOR=#fff".to_string(),
            "bash".to_string(),
            "-c".to_string(),
        ];
        assert_eq!(
            inline_args_style("/usr/bin/env", &env_bash),
            InlineArgsStyle::PosixCommandText
        );
        let args = ["a file".to_string()];
        assert_eq!(
            append_inline_args("ls", &args, inline_args_style("env", &env_bash)).unwrap(),
            "ls 'a file'"
        );
        let env_split = ["-S".to_string(), "#fff bash".to_string(), "-c".to_string()];
        assert_eq!(
            inline_args_style("/usr/bin/env", &env_split),
            InlineArgsStyle::Unknown
        );
    }

    #[test]
    fn test_append_inline_args_uses_cmd_quoting() {
        let args = ["a with space".to_string(), "a&b".to_string()];
        assert_eq!(
            append_inline_args("echo", &args, InlineArgsStyle::CmdCommandText).unwrap(),
            r#"echo "a with space" "a&b""#
        );
        // An inner quote must not end cmd's quoting and expose the `&` after it.
        let args = [r#"x" & echo INJECTED"#.to_string(), "%PATH%".to_string()];
        assert_eq!(
            append_inline_args("echo said", &args, InlineArgsStyle::CmdCommandText).unwrap(),
            r#"echo said ^"x\^" ^& echo INJECTED^" ^%PATH^%"#
        );
    }

    #[test]
    fn test_append_inline_args_keeps_separate_argv_off_command_text() {
        let args = ["a with space".to_string()];
        assert_eq!(
            append_inline_args("Write-Output $args", &args, InlineArgsStyle::SeparateArgv).unwrap(),
            "Write-Output $args"
        );
    }

    #[test]
    #[cfg(windows)]
    fn cmd_will_not_take_a_unc_working_directory() {
        // Measured on 2026.8.6 against \\wsl.localhost\<distro>\...: `cmd /c cd` printed
        // C:\Windows and the task still reported success, so the spawn has to be refused.
        assert!(cmd_shell_cannot_use_dir(
            "cmd.exe",
            Path::new(r"\\server\share\proj")
        ));
        // The verbatim form std hands back from canonicalize names the same directory.
        assert!(cmd_shell_cannot_use_dir(
            "cmd.exe",
            Path::new(r"\\?\UNC\server\share\proj")
        ));
    }

    #[test]
    #[cfg(windows)]
    fn another_shell_on_the_same_unc_directory_is_left_alone() {
        // Control: pwsh runs in that directory correctly, so the shell is half of the decision.
        assert!(!cmd_shell_cannot_use_dir(
            "pwsh",
            Path::new(r"\\server\share\proj")
        ));
    }

    #[test]
    #[cfg(windows)]
    fn cmd_on_an_ordinary_directory_is_left_alone() {
        // Control: the UNC shape is the other half. cmd is fine everywhere else.
        assert!(!cmd_shell_cannot_use_dir("cmd.exe", Path::new(r"C:\proj")));
    }

    #[test]
    #[cfg(windows)]
    fn the_error_names_the_directory_and_a_way_out() {
        let msg = unc_working_dir_error(Path::new(r"\\server\share\proj"));
        assert!(msg.contains(r"\\server\share\proj"), "{msg}");
        assert!(msg.contains("pwsh -c"), "{msg}");
        assert!(msg.contains("windows_default_inline_shell_args"), "{msg}");
    }
}
