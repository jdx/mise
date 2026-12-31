use crate::args::ToolArg;
use crate::cmd::CmdLineRunner;
use crate::config::{Config, Settings};
use crate::file::display_path;
use crate::task::TaskArtifactCache;
use crate::task::TaskRunPhase;
use crate::task::task_cache::{TaskCacheContext, TaskCacheMissReason, TaskCacheRestore};
use crate::task::task_cache_sandbox::{self, SandboxUse};
use crate::task::task_context_builder::TaskContextBuilder;
use crate::task::task_lock;
use crate::task::task_output::TaskOutput;
use crate::task::task_output_handler::OutputHandler;
use crate::task::task_run_log::TaskRunLog;
use crate::task::task_scheduler::{Cover, SchedMsg};
use crate::task::task_source_checker::{
    dependencies_covered_by_sources, dependency_snapshot, remove_auto_output, save_checksum,
    sources_are_fresh, unkeyed_dependency_inputs,
};
use crate::task::workspace::git::WorkspaceGitRevisions;
use crate::task::{FailedTasks, Task, TaskCacheMode, TaskCacheOutput};
use crate::task::{TaskCompletionState, TaskDependencyState, TaskTemplateExtras};
use crate::toolset::Toolset;
use crate::ui::{style, time};
use jdx_err::{Context, Report, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, Weak};
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError, mpsc};

use crate::secrets::{SecretBroker, SecretsDenied, SpawnSecrets};
use crate::toolset::certificates::Fallback;

mod exec;
mod preflight;
mod prepare;
mod run_entries;
mod sandbox;
mod shard;
mod shell;

pub(crate) use run_entries::{apply_run_entry_env, resolve_injected_tasks};
use shard::set_shard_env;
pub(super) use shell::inline_shell;

/// Global lock for interactive task exclusivity.
/// Interactive tasks acquire a write lock (exclusive), non-interactive tasks acquire a read lock (shared).
static TASK_RUNTIME_LOCK: LazyLock<RwLock<()>> = LazyLock::new(|| RwLock::new(()));
type TaskOutputCapture = Arc<StdMutex<Vec<TaskCacheOutput>>>;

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
    /// Decided for `env`, and again for what `exec_program` makes of it.
    certificates: Fallback,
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
    /// What mise decided about the certificates in `env`.
    certificates: Fallback,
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

    /// Whether the run is stopping for another task's failure, as a command of a task sees it:
    /// cleanup spared from that failure's kill goes on, and so does `--continue-on-error`.
    fn run_failing(
        &self,
        allow_during_interruption: bool,
    ) -> impl Fn() -> bool + Send + Sync + use<> {
        let failed_tasks = self.failed_tasks.clone();
        let stops = !allow_during_interruption && !self.continue_on_error;
        move || stops && !failed_tasks.lock().unwrap().is_empty()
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
        // A remote task resolves its packages on the host that runs it.
        let package_environment = if self.dry_run || self.remote.is_some() {
            Ok(None)
        } else {
            Box::pin(task_package_environment(config, task)).await
        };
        // Give skip_if the installed libraries when available. A missing or stale
        // group only prevents execution if the condition decides to run the task.
        let (package_environment, package_error) = match package_environment {
            Ok(environment) => (environment, None),
            Err(err) if task.skip_if.is_some() && !self.force => (None, Some(err)),
            Err(err) => return Err(err),
        };
        // Neither source freshness nor artifact keys account for a native
        // group or the local prefix a build can embed in its outputs.
        let remote_packages = self.remote.is_some()
            && (!task.packages.is_empty()
                || config
                    .config_files
                    .values()
                    .any(|cf| !cf.packages().is_empty())
                || (config.monorepo_root().is_some()
                    && Settings::get().experimental_enabled(&mise_config::experimental::PACKAGES)));
        let unkeyed_run = shard_slice.is_some()
            || package_environment.is_some()
            || package_error.is_some()
            || remote_packages;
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
        // Source freshness knows nothing of tools. An explicit flake shell
        // can change every tool a task runs, so with one the task runs; the
        // artifact cache keys the shell instead.
        if !artifact_cache_enabled
            && !parallel_script
            && !self.force
            && !unkeyed_run
            && !dependency_did_work
            && self.context_builder.flake.is_none()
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
            certificates,
        } = self
            .prepare_task_context(
                config,
                task,
                package_environment.as_ref(),
                otel_span_cx.as_ref(),
            )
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
                self.context_builder.note_env_change();
                if met? {
                    if !self.quiet(Some(task)) {
                        self.eprint(task, &prefix, "skip_if condition met, skipping");
                    }
                    return Ok(TaskRunOutcome::default());
                }
            }
        }

        if let Some(err) = package_error {
            return Err(err);
        }

        // Confirmation must happen before a cache restore because restoring
        // outputs mutates the working tree just like executing the task.
        // A task without `interactive` holds the terminal shared with other tasks, so an
        // interactive task it covers could only take it by waiting on its own parent.
        if task.interactive && covered == Cover::Shared {
            jdx_err::bail!(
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
        let artifact_cache = if artifact_cache_enabled && (unkeyed_run || unkeyed_inputs.is_none())
        {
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
                    let host_flake =
                        Box::pin(self.context_builder.has_host_shell(config, task)).await?;
                    let cache = prepared
                        .finish(TaskCacheContext {
                            task,
                            config,
                            toolset: &ts,
                            host_flake,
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
                            .replay_cached_output(task, &prefix, &output)
                            .wrap_err("can't print the cached output")?;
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
                            Box::pin(
                                crate::task::task_source_checker::remove_superseded_baseline(
                                    task, config,
                                ),
                            )
                            .await?;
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
                                    self.output_handler
                                        .replay_cached_output(task, &prefix, &hit.output)
                                        .wrap_err("can't print the cached output")?;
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
                        base_env: &certificates.without(&env),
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
            certificates,
            covered,
            sandbox_tmp: sandbox_tmp.as_ref(),
            on_host: false,
            on_spawn: None,
            retry: false,
        };

        // Unkeyed outputs must not make a later full run look up to date, so the sources
        // are marked stale until one completes. Only now, once the task is about to run: a dry
        // run, a met `skip_if` or a declined confirmation changes no output.
        if unkeyed_run && !parallel_script && !self.dry_run {
            Box::pin(crate::task::task_source_checker::mark_sources_stale(
                task, config,
            ))
            .await?;
        }

        if !parallel_script && !self.dry_run {
            Box::pin(crate::task::task_source_checker::remove_superseded_baseline(task, config))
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
                    // Keep the nested task execution future off the worker stack.
                    Box::pin(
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
                                holds_locks: task_locks
                                    .as_ref()
                                    .is_some_and(|held| !held.is_empty()),
                                template_extras: &template_extras,
                                cli_grant: self
                                    .cli_secrets
                                    .as_ref()
                                    .and_then(|cli| cli.for_task(task, injected)),
                            },
                        ),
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
        if !parallel_script && !self.dry_run && !unkeyed_run {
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
}

async fn task_package_environment(
    config: &Config,
    task: &Task,
) -> Result<Option<jdix_core::PackageEnvironment>> {
    let view = crate::packages::task_config(config, task).await?;
    let owner_config = view.as_deref().unwrap_or(config);
    // parallel_script_task gives each script a scheduler identity. Its package
    // declaration and lock still belong to the task that contains the script.
    if task.run_phase == TaskRunPhase::Script
        && !task.packages.is_empty()
        && let Some((name, _)) = task.name.rsplit_once('#')
    {
        let mut owner = task.clone();
        owner.name.truncate(name.len());
        return crate::packages::environment(owner_config, Some((&owner, config)));
    }
    crate::packages::environment(owner_config, Some((task, config)))
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
