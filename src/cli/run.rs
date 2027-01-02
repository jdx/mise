use crate::errors::Error;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::iter::once;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Set when `--timeout` stops the run: the tasks it kills were cut short, not
/// stopped because another failed, so `summary` shows what they printed.
static RUN_TIMED_OUT: AtomicBool = AtomicBool::new(false);
use std::time::Duration;

use super::args::ToolArg;
use crate::cli::{render_subcommand_help, unescape_task_args};
use crate::config::{Config, Settings, SettingsExt, config_file};
use crate::deps::{DepsEngine, DepsOptions, DepsStepResult};
use crate::duration;
use crate::env;
use crate::file::display_path;
use crate::otel;
use crate::task::has_any_usage_spec;
use crate::task::run_report::{RunReport, RunReportWriter, TaskReportStatus};
use crate::task::task_executor::TaskRunContext;
use crate::task::task_helpers::task_needs_permit;
use crate::task::task_list::{GlobalTasks, Picker, get_task_lists, resolve_depends};
use crate::task::task_output::TaskOutput;
use crate::task::task_output_handler::{OutputHandler, SummaryOutcome};
use crate::task::task_scheduler::{RunLoopHooks, SchedMsg};
use crate::task::{Deps, Task, TaskCacheMode, usage_command_for_args};
use crate::toolset::{
    InstallOptions, PROJECT_TOOLS_ONLY_ENV, ProjectToolsOnly, ResolveOptions, ToolVersion,
    ToolsetBuilder,
};
use crate::ui::{ctrlc, info, style};
use bytesize::ByteSize;
use futures_util::FutureExt;
use itertools::Itertools;
use jdx_err::{Context, Result, bail, err};
use serde::Serialize;
use std::panic::AssertUnwindSafe;
use tokio::sync::Mutex;

/// Run tasks and their dependencies
///
/// Run `mise run test` to run the project's `test` task and its prerequisites.
/// Use `mise tasks deps test` to see its declared dependencies first.
/// To run several tasks, separate them with `:::` as in `mise run lint ::: test`.
///
/// Put mise flags before the task name. Everything after the name goes to the
/// task. With no task, mise runs the `default` task if there is one, or opens
/// a task picker in an interactive terminal.
///
/// Tasks come from `[tasks]` in `mise.toml` and from task directories such as
/// `mise-tasks/`. A task with `sources` and `outputs` is skipped while its
/// outputs are up to date; `--force` runs it anyway. For example:
///
/// ```toml
/// [tasks.build]
/// run = "npm run build"
/// sources = ["src/**/*.ts", "package.json", "package-lock.json"]
/// outputs = ["dist/**/*.js"]
/// ```
///
/// The experimental artifact cache (a task's `cache` field) has separate
/// `--task-cache` controls.
///
/// To create a script task, run `mise tasks add --file hello -- echo hello`,
/// then `mise run hello`. See https://mise.jdx.dev/tasks/running-tasks.html
#[derive(usage_rs::Args)]
#[usage(
    visible_alias = "r",
    disable_help_flag = true,
    example(
        r###"mise run lint"###,
        help = r###"Run the "lint" task, defined in mise.toml or as a script"###
    ),
    example(
        r###"mise run --force build"###,
        help = r###"Run "build" even if its outputs are up to date"###
    ),
    example(
        r###"mise run --raw test"###,
        help = r###"Run "test" connected directly to the terminal, one task at a time"###
    ),
    example(
        r###"mise run lint ::: test ::: check"###,
        help = r###"Run the "lint", "test", and "check" tasks in parallel"###
    ),
    example(
        r###"mise run cmd1 arg1 arg2 ::: cmd2 arg1 arg2"###,
        help = r###"Run several tasks, each with its own arguments"###
    ),
    example(
        r###"mise run -j 1 lint ::: test"###,
        help = r###"Run tasks one at a time"###
    ),
    example(
        r###"mise run 'test:*'"###,
        help = r###"Run every task that matches a pattern"###
    ),
    example(
        r###"mise run --tag lint"###,
        help = r###"Run every task tagged "lint""###
    ),
    example(
        r###"mise run //services/api:build"###,
        help = r###"Run a task in a monorepo project"###
    ),
    example(
        r###"mise run --at main test"###,
        help = r###"Run "test" as it is on main, in a temporary git worktree"###
    ),
    example(
        r###"mise run --secrets DEPLOY_KEY deploy"###,
        help = r###"Give "deploy" the DEPLOY_KEY secret (experimental); its dependencies do not get it"###
    ),
    unknown_flags = "value"
)]
pub(crate) struct Run {
    /// Task to run (default: `default`); separate several tasks with `:::`
    #[usage(double_dash = "automatic")]
    pub task: Option<String>,

    /// Arguments for the task; `:::` starts the next task
    #[usage()]
    pub args: Vec<String>,

    /// Arguments for the task; `:::` starts the next task
    #[usage(hide = true, double_dash = "required")]
    pub args_last: Vec<String>,

    /// Run matching tasks only where Git changes affect them
    ///
    /// Counts committed changes between the base and head revisions, plus staged,
    /// unstaged, and untracked changes in the working tree when the head revision
    /// is the checked-out commit. Under a monorepo root (`monorepo_root = true`),
    /// runs the tasks in the affected projects, and tasks whose `depends` or
    /// `sources` reach a change. Otherwise runs the tasks whose
    /// `sources` or defining config file include a changed file, and the tasks
    /// that declare no `sources`.
    #[usage(long)]
    pub affected: bool,

    /// Git base revision for `--affected`
    ///
    /// Defaults to `MISE_AFFECTED_BASE`, CI metadata, or `HEAD~1`.
    #[usage(long, requires = "affected", value_name = "REV")]
    pub affected_base: Option<String>,

    /// Count committed changes between the base and head revisions
    ///
    /// Alone, ignores the working tree. Combines with `--affected-uncommitted`
    /// and `--affected-untracked`. With none of the three, every source counts (the working-tree sources only
    /// when the head revision is the checked-out commit).
    /// Also set by `MISE_AFFECTED_COMMITTED`.
    #[usage(long, requires = "affected")]
    pub affected_committed: bool,

    /// Explain why `--affected` selected each project or task
    #[usage(long, requires = "affected", conflicts = "affected_json")]
    pub affected_explain: bool,

    /// Git head revision for `--affected`
    ///
    /// Defaults to `MISE_AFFECTED_HEAD`, CI metadata, or `HEAD`.
    #[usage(long, requires = "affected", value_name = "REV")]
    pub affected_head: Option<String>,

    /// Print the affected projects and tasks as JSON without running tasks
    ///
    /// Each task lists its `dependencies`: the tasks it also runs through
    /// `depends` and `depends_post`, transitively, with their projects.
    #[usage(long, requires = "affected", conflicts = "affected_explain")]
    pub affected_json: bool,

    /// Count staged and unstaged changes to tracked files
    ///
    /// Combines with the other source flags. Alone, ignores committed changes.
    /// Needs the head revision to be the current checkout. Also set by
    /// `MISE_AFFECTED_UNCOMMITTED`.
    #[usage(long, requires = "affected")]
    pub affected_uncommitted: bool,

    /// Count untracked files that Git does not ignore
    ///
    /// Combines with the other source flags. Alone, ignores committed changes.
    /// Needs the head revision to be the current checkout. Also set by
    /// `MISE_AFFECTED_UNTRACKED`.
    #[usage(long, requires = "affected")]
    pub affected_untracked: bool,

    /// Run the tasks at another git revision, in a temporary worktree
    ///
    /// Checks REV out into a detached `git worktree` under mise's state
    /// directory and runs the tasks there with that revision's own config and
    /// tasks. The worktree is removed afterwards, also when a task fails or is
    /// interrupted. Ignored files such as build caches are not there; use
    /// `--at-setup` to prepare them.
    ///
    /// REV's submodules are initialized only when the directory mise runs
    /// from, or one above it in the repository, is trusted in the main
    /// checkout, or a config REV has there is, such as a `conf.d` folder,
    /// since their URLs are REV's to choose. In paranoid mode they are not
    /// initialized, not even for config trusted by `trusted_config_paths`.
    ///
    /// The config at REV is trusted only if the repository's main checkout
    /// is; it is never trusted on its own, by a prompt, or by `--yes`.
    #[usage(long, value_name = "REV")]
    pub at: Option<String>,

    /// Run this shell command in the `--at` worktree before the tasks
    ///
    /// It runs in the worktree's copy of the directory mise was started from
    /// (not a task's `dir`), outside mise's environment, with
    /// `MISE_RUN_AT_SOURCE` set to the repository the worktree came from.
    /// `--timeout` does not limit it, only the tasks after it.
    #[usage(long, requires = "at", value_name = "CMD")]
    pub at_setup: Option<String>,

    /// Open the task picker with tasks from every project in the monorepo
    #[usage(long, conflicts = ["task", "affected"])]
    pub all: bool,

    /// Use only the global tasks
    ///
    /// A task you name is looked up among the global tasks, so it runs even when the
    /// project has a task of the same name. With no task name, opens the task picker.
    ///
    /// Global tasks come from the global config, such as `~/.config/mise/config.toml`,
    /// and the global task directory, `~/.config/mise/tasks`.
    #[usage(long, short = 'g', conflicts = ["affected", "tag", "no_global"])]
    pub global: bool,

    /// Leave out the global tasks
    ///
    /// A task you name is looked up without the global tasks. With no task name, opens
    /// the task picker.
    ///
    /// Global tasks come from the global config, such as `~/.config/mise/config.toml`,
    /// and the global task directory, `~/.config/mise/tasks`.
    /// Combine with `--all` or `--multi` to filter those pickers too.
    #[usage(long, conflicts = ["affected", "tag", "global"])]
    pub no_global: bool,

    /// Open the task picker as a checklist and run every task you check
    ///
    /// Space checks a task, `/` filters, and Enter runs the checked tasks as
    /// if they were named with `:::`. Needs an interactive terminal. Combine
    /// with `--all` to list the tasks from every project in the monorepo.
    #[usage(long, conflicts = ["task", "affected", "tag"])]
    pub multi: bool,

    /// Continue running tasks even if one fails
    #[usage(long, short = 'c')]
    pub continue_on_error: bool,

    /// Change to this directory before running the tasks
    #[usage(short = 'C', long, value_name = "DIR", value_hint = ValueHint::DirPath)]
    pub cd: Option<PathBuf>,

    /// Run the tasks even if their outputs are up to date
    #[usage(long, short)]
    pub force: bool,

    /// Number of tasks to run in parallel (default: the `jobs` setting)
    ///
    /// Values below 1 are treated as 1.
    #[usage(long, short, env = "MISE_JOBS")]
    pub jobs: Option<usize>,

    /// Print the tasks in the order they would run, without running them; deps `skip_if` checks still run
    #[usage(long, short = 'n')]
    pub dry_run: bool,

    /// [experimental] Run the tasks' commands on another machine over SSH
    ///
    /// HOST is a host of the `[bootstrap.remote.hosts]` inventory, or else an
    /// SSH destination such as `user@devbox`. This machine still schedules the
    /// run and checks which tasks are up to date. For each task that has to
    /// run, mise sends the files its `sources` select and the project's config
    /// to a temporary directory on the host, runs the task there with the
    /// project's tools, prints its output here, and brings back its declared
    /// `outputs`. Every task of the run needs `sources`.
    ///
    /// See https://mise.jdx.dev/tasks/remote-execution.html
    #[usage(long, value_name = "HOST")]
    pub on: Option<String>,

    /// Write the task's declared outputs to this archive once it succeeds
    ///
    /// `--on` passes this to the mise it starts on the host.
    #[usage(long, hide = true, value_name = "FILE")]
    pub outputs_archive: Option<PathBuf>,

    /// Run as the host's half of `mise run --on`
    ///
    /// The mise that started the run prints the closing `task failed` line, so
    /// this one only exits with the task's status.
    #[usage(long, hide = true)]
    pub remote_worker: bool,

    /// How task output is displayed
    ///
    /// - `prefix` - Print stdout/stderr by line, prefixed with the task's label
    /// - `interleave` - Print directly to stdout/stderr instead of by line
    /// - `replacing` - Stdout is replaced each time, stderr is printed as is
    /// - `timed` - Only show stdout lines if they are displayed for more than 1 second
    /// - `keep-order` - Print stdout/stderr by line, prefixed with the task's label, but keep the order of the output
    /// - `summary` - Print one line for each task that passed, and all of a failed task's output once it ends
    /// - `quiet` - Deprecated; use `--output interleave --quiet`
    /// - `silent` - Do not show any output, including the task's stdout and stderr, except errors
    #[usage(short, long, verbatim_doc_comment, env = "MISE_TASK_OUTPUT")]
    pub output: Option<TaskOutput>,

    /// Do not show extra output
    #[usage(long, short, env = "MISE_QUIET")]
    pub quiet: bool,

    /// Connect the tasks directly to stdin, stdout, and stderr instead of
    /// reading their output by line
    ///
    /// Redactions are not applied, and tasks run one at a time. Set the `raw`
    /// setting to make this the default.
    #[usage(long, short)]
    pub raw: bool,

    /// Write a JSON report of every task the run scheduled to this file when
    /// the run ends
    ///
    /// Written on success, failure, Ctrl-C and `--timeout`. Each task gets a
    /// status (`passed`, `flaky`, `failed`, `cancelled`, `skipped`, `cached`
    /// or `not_run`), its exit code, duration and timestamps. Tasks the run starts
    /// do not inherit `MISE_TASK_REPORT_FILE`.
    #[usage(
        long,
        value_name = "PATH",
        env = "MISE_TASK_REPORT_FILE",
        conflicts = "dry_run",
        value_hint = ValueHint::FilePath
    )]
    pub report_file: Option<PathBuf>,

    /// [experimental] Give the named tasks these secrets (comma-separated); their
    /// dependencies and subtasks do not get them
    ///
    /// Put this flag before the task name. Not allowed in safe mode.
    #[usage(long, value_name = "SECRET", delimiter = ',', conflicts = ["affected"])]
    pub secrets: Vec<String>,

    /// [experimental] Give the named tasks every secret the project can inject;
    /// their dependencies and subtasks do not get them
    ///
    /// Covers the fnox secrets with `env = true` or `env = "exec"`, never those
    /// with `env = false`. Put this flag before the task name. Not allowed in
    /// safe mode.
    #[usage(long, conflicts = ["secrets", "affected"])]
    pub secrets_all: bool,

    /// Shell used to run TOML tasks that do not set their own `shell`
    ///
    /// Defaults to `sh -o errexit -c` on Unix and `cmd /c` on Windows, from the
    /// `unix_default_inline_shell_args` or `windows_default_inline_shell_args`
    /// setting. A task's `shell` property takes precedence over this flag.
    #[usage(long, short)]
    pub shell: Option<String>,

    /// Do not show any output except for errors
    #[usage(long, short = 'S', env = "MISE_SILENT")]
    pub silent: bool,

    /// Extra tools to use with the tasks, e.g. node@24 python@3.13
    #[usage(short, long, value_name = "TOOL@VERSION")]
    pub tool: Vec<ToolArg>,

    /// [experimental] Run the named tasks once per version of a tool, e.g. `node=20,22`
    ///
    /// Repeat the flag for more tools: the tasks run once per combination. These versions
    /// replace those the task's `matrix` lists for the same tool, so one version per tool
    /// runs a single cell. Put this flag before the task name.
    #[usage(long, value_name = "TOOL=VERSIONS")]
    pub matrix: Vec<String>,

    /// [experimental] Print the matrix cells of the named task as JSON without running it
    ///
    /// The JSON is what GitHub Actions' `strategy.matrix` takes:
    /// `{"include":[{"node":"20"},{"node":"22"}]}`.
    #[usage(long, conflicts = ["dry_run", "affected_json"])]
    pub matrix_json: bool,

    #[usage(skip)]
    pub is_linear: bool,

    /// Allow a specific env var through (implies `--deny-env` for everything
    /// else)
    ///
    /// Supports wildcards, such as `--allow-env='MYAPP_*'`.
    #[usage(long, value_name = "VAR")]
    pub allow_env: Vec<String>,

    /// Allow network access only to HOST (not supported on any platform)
    ///
    /// Per-host filtering does not work: Linux and macOS exit with an error,
    /// and Windows runs the task without network restrictions. See
    /// https://mise.jdx.dev/sandboxing.html#access-to-particular-hosts
    #[usage(long, value_name = "HOST")]
    pub allow_net: Vec<String>,

    /// Allow reads from a specific path (implies `--deny-read` for everything
    /// else)
    #[usage(long, value_name = "PATH")]
    pub allow_read: Vec<std::path::PathBuf>,

    /// Allow writes to a specific path (implies `--deny-write` for everything
    /// else)
    #[usage(long, value_name = "PATH")]
    pub allow_write: Vec<std::path::PathBuf>,

    /// Allow connections to the Unix socket at a specific path, or to every socket under it if PATH is a directory (implies
    /// `--deny-unix` for every other socket). Abstract sockets created inside the sandbox stay reachable. Linux 7.1 or later only.
    #[usage(long, value_name = "PATH")]
    pub allow_unix: Vec<std::path::PathBuf>,

    /// Block reads, writes, network, and env vars
    #[usage(long)]
    pub deny_all: bool,

    /// Block env var inheritance except PATH, HOME, USER, SHELL, TERM, COLORTERM,
    /// and LANG
    ///
    /// On Windows it also keeps the variables programs need to start, such as
    /// `SystemRoot` and `TEMP`.
    #[usage(long)]
    pub deny_env: bool,

    /// Block all network access
    #[usage(long)]
    pub deny_net: bool,

    /// Block filesystem reads (system libraries and tool directories stay
    /// readable)
    #[usage(long)]
    pub deny_read: bool,

    /// Block filesystem writes except temporary and device paths (/tmp, /dev)
    #[usage(long)]
    pub deny_write: bool,

    /// Block connections to Unix sockets outside the sandbox (Linux 7.1 or
    /// later only)
    #[usage(long)]
    pub deny_unix: bool,

    /// Bypass the environment cache and recompute the environment
    #[usage(long)]
    pub fresh_env: bool,

    /// Do not use the cache for remote tasks
    #[usage(
        long,
        env = "MISE_TASK_REMOTE_NO_CACHE",
        setting = "task.remote_no_cache"
    )]
    pub no_cache: bool,

    /// Do not run `[deps]` providers that have `auto = true` before the tasks
    #[usage(long)]
    pub no_deps: bool,

    /// Hide the elapsed time printed after each task completes
    ///
    /// Set `task.timings = false` to hide it by default.
    #[usage(long, alias = "no-timing")]
    pub no_timings: bool,

    /// Run only the named tasks, not the tasks they depend on
    #[usage(long, env = "MISE_TASK_SKIP_DEPENDS")]
    pub skip_deps: bool,

    /// Do not install missing tools before running the tasks
    ///
    /// Set `task.run_auto_install = false` to make this the default.
    #[usage(long)]
    pub skip_tools: bool,

    /// [experimental] Set artifact cache access for this run
    ///
    /// - `read-write` - Read cached results and write new results
    /// - `read-only` - Read cached results without writing new results
    /// - `write-only` - Write new results without reading cached results
    /// - `off` - Disable the artifact cache
    /// - `local-only` - Read and write only the local cache, skipping any remote cache
    #[usage(
        long,
        value_enum,
        default = "read-write",
        env = "MISE_TASK_CACHE",
        verbatim_doc_comment
    )]
    pub task_cache: TaskCacheMode,

    /// [experimental] Explain the inputs that produced each task's artifact
    /// cache key
    #[usage(long)]
    pub task_cache_explain: bool,

    /// [experimental] Print cache-key input details as JSON Lines without running
    /// tasks (requires `--dry-run`)
    #[usage(long, requires = "dry_run", conflicts = "task_cache_explain")]
    pub task_cache_explain_json: bool,

    /// [experimental] Report artifact cache hits, restored bytes, and time
    /// saved
    #[usage(long, conflicts = "dry_run")]
    pub task_cache_stats: bool,

    /// Run only the matching tasks that have this tag; repeat to accept any of several
    ///
    /// With no task name, selects every task with the tag, as if the task were
    /// `**`. The tags come from each task's `tags` property. Dependencies run
    /// whatever their tags.
    #[usage(long, value_name = "TAG", conflicts = "all")]
    pub tag: Vec<String>,

    /// Stop the run if it takes longer than this, e.g. 30s or 5m
    ///
    /// Overrides the `task.timeout` setting.
    #[usage(long)]
    pub timeout: Option<String>,

    /// Run one slice of each task's `shard` files, such as 3/8 for the third of 8
    ///
    /// A task that lists files in `shard` gets this shard's share of them in
    /// `MISE_SHARD_FILES`, one per line; other tasks run in full. The files are
    /// split by path, so every machine computes the same slices. Experimental.
    #[usage(long, value_name = "K/N")]
    pub shard: Option<String>,
    /// Run a failed task's commands again, up to N more times
    ///
    /// Replaces every task's own `retry`; `--retry 0` turns retries off. A task
    /// that fails and then passes is reported as flaky. Experimental.
    #[usage(long, value_name = "N")]
    pub retry: Option<u32>,

    /// Fail a task that waits longer than this for a lock, e.g. 30s or 5m
    ///
    /// Overrides the `task.lock_timeout` setting.
    #[usage(long)]
    pub lock_timeout: Option<String>,

    /// Show the elapsed time after each task completes
    ///
    /// Set `task.timings = true` to show it by default.
    #[usage(long, alias = "timing", hide = true)]
    pub timings: bool,

    #[usage(skip)]
    pub tmpdir: PathBuf,

    #[usage(skip)]
    pub output_handler: Option<OutputHandler>,

    #[usage(skip)]
    pub context_builder: crate::task::task_context_builder::TaskContextBuilder,

    #[usage(flatten)]
    pub flake: crate::cli::flake_args::FlakeArgs,

    #[usage(skip)]
    pub executor: Option<crate::task::task_executor::TaskExecutor>,

    #[usage(skip)]
    pub telemetry: Option<otel::TaskRunTelemetry>,

    /// What `--report-file` writes, shared with the task jobs.
    #[usage(skip)]
    pub run_report: Option<Arc<RunReport>>,

    /// Where this run records its tasks for `mise tasks history`; `None` when recording is off.
    #[usage(skip)]
    pub task_history: Option<Arc<crate::task::task_history::TaskHistory>>,

    /// Daemons to stop once the run ends
    #[usage(skip)]
    pub stop_after: Arc<crate::daemons::tasks::StopAfter>,

    /// Set by launchers that start tasks without a person asking for them.
    #[usage(skip)]
    pub secrets_denied: Option<crate::secrets::SecretsDenied>,

    /// What `--secrets` and `--secrets-all` grant, once the named tasks are known.
    #[usage(skip)]
    pub cli_secrets: Option<crate::secrets::CliSecretGrant>,
}

/// The host of `mise run --on`, and where the run leaves what it opened there.
struct OnHost {
    host: crate::system::remote::RemoteHost,
    exec: Arc<std::sync::OnceLock<Arc<crate::task::task_remote_exec::RemoteExec>>>,
}

/// C3: `mise run deploy --secrets X` hands `--secrets` to the task, which is almost never
/// what was meant. Only the task's own arguments are checked, never what follows `--`.
fn warn_secrets_flag_in_task_args(tasks: &[Task]) {
    for task in tasks {
        let given = task
            .args
            .iter()
            .any(|a| a == "--secrets" || a == "--secrets-all" || a.starts_with("--secrets="));
        if given && !task.usage.contains("secrets") {
            warn!(
                "--secrets after the task name is passed to {} as an argument. Put mise flags first: mise run --secrets DEPLOY_KEY {}",
                task.name, task.name
            );
        }
    }
}

fn affected_task_args(args: &[String]) -> Vec<String> {
    let mut task = true;
    args.iter()
        .map(|arg| {
            if arg == ":::" {
                task = true;
                return arg.clone();
            }
            if !task {
                return arg.clone();
            }
            task = false;
            if arg.starts_with("//")
                || arg.starts_with(':')
                || crate::task::is_workspace_project_task(arg)
            {
                arg.clone()
            } else {
                format!("//...:{arg}")
            }
        })
        .collect()
}

/// What `--tag` asks for: the tags, and whether reading a remote task file may use the cache.
#[derive(Clone, Copy)]
struct TagSelection<'a> {
    tags: &'a [String],
    no_cache: bool,
}

/// Keep the tasks `--tag` selects: those with at least one of `tags`. No tags keeps every task.
///
/// A remote task file can declare tags in its `#MISE` header, so a remote task that lacks the
/// tags in its TOML is read first. That read is an inspection: as for `mise tasks ls`, safe mode
/// and a `git::` file without experimental leave the task unread, and the fetch before the run
/// still refuses to run such a task.
async fn keep_tagged(
    config: &Arc<Config>,
    tasks: &mut Vec<Task>,
    tags: &[String],
    no_cache: bool,
) -> Result<()> {
    if tags.is_empty() {
        return Ok(());
    }
    // A file that cannot be read leaves its task untagged here, so it does not block the rest;
    // a task that is selected anyway fails when the run fetches it.
    let fetcher =
        crate::task::task_fetcher::TaskFetcher::for_inspection(no_cache).skipping_failures();
    for task in tasks.iter_mut() {
        if !task.has_any_tag(tags)
            && crate::task::task_fetcher::TaskFetcher::is_unfetched_remote_task(task)
        {
            let mut read = vec![task.clone()];
            fetcher.fetch_tasks(config, &mut read).await?;
            if let Some(read) = read.pop() {
                *task = read;
            }
        }
    }
    tasks.retain(|task| task.has_any_tag(tags));
    Ok(())
}

/// [`keep_tagged`] for a plain run, where `--tag` selecting nothing is an error. `args` are the
/// words the tasks were matched from; the first names a task.
async fn retain_tagged(
    config: &Arc<Config>,
    tasks: &mut Vec<Task>,
    tags: &[String],
    args: &[String],
    no_cache: bool,
) -> Result<()> {
    if tags.is_empty() {
        return Ok(());
    }
    keep_tagged(config, tasks, tags, no_cache).await?;
    if tasks.is_empty() {
        let tags = style::ered(tags.join(" or "));
        match args.first().map(String::as_str) {
            None | Some("**") => bail!("no task has the tag {tags}"),
            Some(pattern) => bail!(
                "no task matching {} has the tag {tags}",
                style::ered(pattern)
            ),
        }
    }
    Ok(())
}

/// Maps each changed file that a config `include`s to the projects that own the including
/// config files. A file included only by configs outside every project maps to nothing.
async fn included_config_projects(
    config: &Arc<Config>,
    workspace_root: &std::path::Path,
    graph: &crate::task::workspace::WorkspaceProjectGraph,
    changed: &BTreeSet<PathBuf>,
) -> Result<BTreeMap<PathBuf, BTreeSet<crate::task::workspace::ProjectId>>> {
    let (includes, complete) = config.monorepo_config_includes().await?;
    if includes.is_empty() {
        return Ok(BTreeMap::new());
    }
    let canonical_root = crate::file::desymlink_path(workspace_root);
    // Includers spell the same file differently (`../../toolsets/go.toml`), so
    // merge them under its resolved path.
    let mut includers_by_file = BTreeMap::<PathBuf, BTreeSet<PathBuf>>::new();
    for (included, includers) in includes {
        includers_by_file
            .entry(crate::file::desymlink_path(&included))
            .or_default()
            .extend(includers);
    }
    let mut projects = BTreeMap::new();
    for path in changed {
        let Some(includers) =
            includers_by_file.get(&crate::file::desymlink_path(&workspace_root.join(path)))
        else {
            continue;
        };
        // A config applies where it was reached (a symlinked config belongs to every project
        // that links it) and where it resolves. A config outside every project, such as the
        // workspace root's, is inherited by projects it does not name, so a file it includes
        // keeps selecting every project.
        let mut owners = BTreeSet::new();
        let mut inherited = false;
        for includer in includers {
            let mut owned = false;
            for (candidate, root) in [
                (includer.clone(), workspace_root),
                (
                    crate::file::desymlink_path(includer),
                    canonical_root.as_path(),
                ),
            ] {
                let Ok(relative) = candidate.strip_prefix(root) else {
                    continue;
                };
                let mapped = graph.map_paths_to_projects([relative])?;
                for ids in mapped.projects_by_path.into_values() {
                    owned = true;
                    owners.extend(ids);
                }
                // Projects nested below the config's directory inherit it too.
                let dir = config_scope_dir(root, relative);
                // A config at the workspace root (an empty directory) applies to every project.
                owners.extend(
                    graph
                        .projects()
                        .filter(|project| project.root.starts_with(&dir))
                        .map(|project| project.id.clone()),
                );
            }
            inherited |= !owned;
        }
        // An unowned file stays unowned, so it keeps selecting every project. A file
        // inside a project already selects that project, and still selects the others
        // that include it.
        // The same holds when some includers could not be scanned.
        if (inherited || !complete)
            && !graph
                .map_paths_to_projects([path])?
                .projects_by_path
                .contains_key(path)
        {
            continue;
        }
        // A config that no project owns is inherited by every project, so a file it includes
        // selects every project even when the file lies inside one.
        if inherited {
            owners.extend(graph.projects().map(|project| project.id.clone()));
        }
        if !owners.is_empty() {
            projects.insert(path.clone(), owners);
        }
    }
    Ok(projects)
}

/// The project directory a config at `relative` belongs to, by mise's own config-root rules.
fn config_scope_dir(root: &std::path::Path, relative: &std::path::Path) -> PathBuf {
    let project = crate::config::config_file::config_root::spelled_project(&root.join(relative));
    project
        .strip_prefix(root)
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default()
}

/// What `--affected` prints about its selection.
#[derive(Clone, Copy)]
struct AffectedReport<'a> {
    /// `--affected-explain`
    explain: bool,
    /// `--affected-json`
    json: bool,
    /// The arguments after `--`, which the run attaches to each selected task.
    args_last: &'a [String],
}

async fn get_affected_task_list(
    config: &Arc<Config>,
    args: &[String],
    only: bool,
    revisions: crate::task::workspace::git::WorkspaceGitRevisions,
    report: AffectedReport<'_>,
    tags: TagSelection<'_>,
) -> Result<Vec<Task>> {
    let AffectedReport {
        explain,
        json,
        args_last,
    } = report;
    let json = json.then_some(args_last);
    let Some(workspace_root) = config.monorepo_root() else {
        return get_source_affected_task_list(config, args, only, revisions, explain, json, tags)
            .await;
    };
    let graph = config.workspace_project_graph()?;
    let changes = revisions.changed_paths(&workspace_root)?;
    let global_inputs = config.monorepo_global_task_inputs().await?;
    let ignore = crate::task::workspace::AffectedIgnore::new(
        &workspace_root,
        &config.monorepo_affected_ignore(),
        &global_inputs,
    );
    let git = crate::git::Git::new(&workspace_root);
    let cargo = crate::task::workspace::cargo::CargoWorkspaceProvider;
    let go = crate::task::workspace::go::GoWorkspaceProvider;
    let gradle = crate::task::workspace::gradle::GradleWorkspaceProvider;
    let node = crate::task::workspace::node::NodeWorkspaceProvider::default();
    let uv = crate::task::workspace::uv::UvWorkspaceProvider;
    let providers: [&dyn crate::task::workspace::WorkspaceProvider; 5] =
        [&cargo, &go, &gradle, &node, &uv];
    let mut regular_paths = BTreeSet::new();
    let mut lockfile_projects = BTreeMap::<PathBuf, BTreeSet<_>>::new();
    let mut manifest_projects = BTreeMap::<PathBuf, BTreeSet<_>>::new();

    for path in changes.paths.iter().cloned() {
        if ignore.ignores(&path) {
            continue;
        }
        if let Some(projects) = graph.affected_projects_for_root_manifest(&providers, &path) {
            manifest_projects.insert(path.clone(), projects);
            regular_paths.insert(path);
            continue;
        }
        if let Some(projects) =
            crate::task::workspace::node::shared_lockfile_projects(&path, &graph)
        {
            lockfile_projects
                .entry(path.clone())
                .or_default()
                .extend(projects);
            regular_paths.insert(path);
            continue;
        }
        let Some(lockfile_candidates) =
            graph.affected_projects_for_lockfile(&providers, &path, None, None)?
        else {
            regular_paths.insert(path);
            continue;
        };
        if lockfile_candidates.is_empty() {
            regular_paths.insert(path);
            continue;
        }
        // An explicit global input still selects every project.
        if graph.is_global_input(&workspace_root, &path, &global_inputs) {
            regular_paths.insert(path.clone());
        }
        for (before, after) in changes.file_versions(&git, &path)? {
            if let Some(projects) = graph.affected_projects_for_lockfile(
                &providers,
                &path,
                before.as_deref(),
                after.as_deref(),
            )? {
                lockfile_projects
                    .entry(path.clone())
                    .or_default()
                    .extend(projects);
            }
        }
    }

    // Ignored files select nothing, including through the configs that include them.
    let included_changes = changes
        .paths
        .iter()
        .filter(|path| !ignore.ignores(path))
        .cloned()
        .collect::<BTreeSet<_>>();
    let included_config_projects =
        included_config_projects(config, &workspace_root, &graph, &included_changes).await?;
    let mut source_paths = regular_paths
        .iter()
        .filter(|path| {
            !manifest_projects.contains_key(*path) && !lockfile_projects.contains_key(*path)
        })
        .cloned()
        .collect::<BTreeSet<_>>();
    // Projects own a submodule as one path, but `sources` name the files in it.
    source_paths.extend(
        crate::task::task_affected::submodule_file_changes(&workspace_root, &changes)
            .into_iter()
            .filter(|path| !ignore.ignores(path)),
    );
    let affected = graph.affected_projects_for_changes(
        &workspace_root,
        regular_paths,
        &global_inputs,
        &lockfile_projects,
        &manifest_projects,
        &included_config_projects,
    )?;
    let selection = crate::task::task_affected::MonorepoAffected::new(
        &workspace_root,
        &graph,
        &affected,
        included_changes,
        source_paths,
    );

    let args = affected_task_args(args);
    // `--skip-deps` drops dependencies from the run, not from what a task needs, so load
    // them for the selection and drop them afterwards.
    let mut candidates =
        get_task_lists(config, &args, true, false, None, GlobalTasks::Include).await?;
    candidates.retain(|task| !task.global);
    // Before the selection, so a task `--tag` leaves out has its dependencies left alone.
    // Unlike a plain run, finding no task here is not an error: nothing affected may have one.
    keep_tagged(config, &mut candidates, tags.tags, tags.no_cache).await?;
    // Restrict only the task-pattern matches. `Run::run` calls `resolve_depends`
    // after this returns, so prerequisites from unaffected projects remain intact.
    let mut tasks = Vec::new();
    // One entry per selected task: two may share a name and differ in arguments.
    let mut causes = Vec::new();
    for mut task in candidates {
        let Some(task_causes) = selection.select(&task, config, args_last).await else {
            continue;
        };
        if only {
            task.depends.clear();
            task.depends_post.clear();
            task.wait_for.clear();
        }
        tasks.push(task);
        causes.push(task_causes);
    }
    if let Some(args_last) = json {
        display_affected_json(
            config,
            &revisions,
            &workspace_root,
            &graph,
            &affected,
            SelectedTasks {
                tasks: &tasks,
                causes: &causes,
            },
            DependencyInspection {
                skip_deps: only,
                args_last,
            },
        )
        .await?;
    } else if explain {
        display_affected_explanation(
            &revisions,
            &workspace_root,
            &graph,
            &affected,
            &tasks,
            &causes,
        )?;
    }
    Ok(tasks)
}

/// `--affected` without a monorepo root: keeps the matching tasks whose `sources`, or whose
/// defining config file, include a changed file, plus those that declare no `sources`.
async fn get_source_affected_task_list(
    config: &Arc<Config>,
    args: &[String],
    only: bool,
    revisions: crate::task::workspace::git::WorkspaceGitRevisions,
    explain: bool,
    json: Option<&[String]>,
    tags: TagSelection<'_>,
) -> Result<Vec<Task>> {
    use crate::task::task_affected::affected_task_reasons;

    let mut repos = crate::task::task_affected::AffectedRepos::new(&revisions, config)?;
    let mut tasks = get_task_lists(config, args, true, only, None, GlobalTasks::Include).await?;
    // As in a monorepo, finding no tagged task is not an error.
    keep_tagged(config, &mut tasks, tags.tags, tags.no_cache).await?;
    // As in a monorepo, only the pattern matches are filtered: `Run::run` resolves their
    // dependencies afterwards, whether or not those are affected.
    let mut selected = Vec::new();
    let mut skipped = Vec::new();
    for task in tasks {
        if task.global {
            skipped.push(task);
            continue;
        }
        let reasons = affected_task_reasons(&task, config, &mut repos).await?;
        if reasons.is_empty() {
            skipped.push(task);
        } else {
            selected.push((task, reasons));
        }
    }
    if let Some(args_last) = json {
        let inspection = DependencyInspection {
            skip_deps: only,
            args_last,
        };
        let mut tasks = Vec::with_capacity(selected.len());
        for (task, reasons) in &selected {
            let dependencies = affected_task_dependencies(config, task, inspection)
                .await?
                .into_iter()
                .map(|task| AffectedDependencyOutput {
                    name: task.display_name,
                    projects: None,
                })
                .collect();
            tasks.push(AffectedSourceTaskOutput {
                name: &task.display_name,
                reasons,
                dependencies,
            });
        }
        tasks.sort_by(|left, right| left.name.cmp(right.name));
        let output = AffectedSourceSelectionOutput {
            base: &revisions.base,
            head: &revisions.head,
            tasks,
        };
        miseprintln!("{}", serde_json::to_string_pretty(&output)?);
    } else if explain {
        display_source_affected_explanation(&repos.compared(), &selected, &skipped)?;
    }
    Ok(selected.into_iter().map(|(task, _)| task).collect())
}

#[derive(Serialize)]
struct AffectedSourceSelectionOutput<'a> {
    base: &'a str,
    head: &'a str,
    tasks: Vec<AffectedSourceTaskOutput<'a>>,
}

#[derive(Serialize)]
struct AffectedSourceTaskOutput<'a> {
    name: &'a str,
    reasons: &'a BTreeSet<crate::task::task_affected::AffectedTaskReason>,
    dependencies: Vec<AffectedDependencyOutput<'a>>,
}

/// A task that running a selected task also runs, through `depends` or `depends_post`.
#[derive(Serialize)]
struct AffectedDependencyOutput<'a> {
    name: String,
    /// The projects that own the dependency, in a monorepo. Unlike the selected tasks, these
    /// may be unaffected projects.
    #[serde(skip_serializing_if = "Option::is_none")]
    projects: Option<Vec<&'a crate::task::workspace::ProjectId>>,
}

/// How `--affected-json` finds the dependencies of a selected task.
#[derive(Clone, Copy)]
struct DependencyInspection<'a> {
    /// `--skip-deps`: the tasks run alone.
    skip_deps: bool,
    /// The arguments after `--`, which the run attaches to each selected task.
    args_last: &'a [String],
}

/// Every task that `mise run` would also run for `task`, transitively, through `depends` and
/// `depends_post`, without `task` itself. One entry per task name, sorted by name. With
/// `--skip-deps`, nothing else runs, so there are none.
async fn affected_task_dependencies(
    config: &Arc<Config>,
    task: &Task,
    inspection: DependencyInspection<'_>,
) -> Result<Vec<Task>> {
    if inspection.skip_deps {
        return Ok(vec![]);
    }
    // The run hands the arguments after `--` to every selected task, and a dependency can be
    // named from them (`depends = ["build:{{usage.target}}"]`).
    let mut task = task.clone();
    if !inspection.args_last.is_empty() {
        task.args.extend(inspection.args_last.iter().cloned());
        task.trailing_args = inspection.args_last.to_vec();
    }
    let root_name = task.name.clone();
    let deps = Deps::new_for_inspection(config, vec![task]).await?;
    // The graph creates the root's node first; every other node is a dependency. A
    // `depends_post` task has a node per phase, so names repeat, the root's included. Files such
    // as `hello.sh` and `hello.js` share a display name, so identity is the full name.
    let dependencies = deps
        .all_in_creation_order()
        .into_iter()
        .skip(1)
        .filter(|dependency| dependency.name != root_name)
        .map(|task| ((task.display_name.clone(), task.name.clone()), task.clone()))
        .collect::<BTreeMap<_, _>>();
    Ok(dependencies.into_values().collect())
}

fn display_source_affected_explanation(
    compared: &str,
    selected: &[(
        Task,
        BTreeSet<crate::task::task_affected::AffectedTaskReason>,
    )],
    skipped: &[Task],
) -> Result<()> {
    use crate::task::task_affected::AffectedTaskReason;

    miseprintln!(
        "Affected tasks ({}):{}",
        display_affected_text(compared),
        if selected.is_empty() { " none" } else { "" }
    );
    for (task, reasons) in selected {
        miseprintln!("  {}", display_affected_text(&task.display_name));
        for reason in reasons {
            match reason {
                AffectedTaskReason::ChangedSource { path } => {
                    miseprintln!("    changed source: {}", display_affected_path(path));
                }
                AffectedTaskReason::TaskConfig { path } => {
                    miseprintln!("    changed task config: {}", display_affected_path(path));
                }
                AffectedTaskReason::TaskFile { path } => {
                    miseprintln!("    changed task file: {}", display_affected_path(path));
                }
                AffectedTaskReason::NoSources => {
                    miseprintln!("    no sources declared");
                }
                AffectedTaskReason::ArgumentSources => {
                    miseprintln!("    sources depend on task arguments");
                }
            }
        }
    }
    if !skipped.is_empty() {
        miseprintln!("Unaffected tasks:");
        for task in skipped {
            miseprintln!("  {}", display_affected_text(&task.display_name));
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct AffectedSelectionOutput<'a> {
    base: &'a str,
    head: &'a str,
    projects: Vec<AffectedProjectOutput<'a>>,
    tasks: Vec<AffectedTaskOutput<'a>>,
}

#[derive(Serialize)]
struct AffectedProjectOutput<'a> {
    id: &'a crate::task::workspace::ProjectId,
    root: &'a std::path::Path,
    reasons: &'a BTreeSet<crate::task::workspace::AffectedProjectReason>,
}

#[derive(Serialize)]
struct AffectedTaskOutput<'a> {
    name: &'a str,
    projects: Vec<&'a crate::task::workspace::ProjectId>,
    /// `null` when they cannot be resolved, which an empty list would not say.
    dependencies: Option<Vec<AffectedDependencyOutput<'a>>>,
    /// Why a task outside the affected projects was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasons: Option<&'a BTreeSet<crate::task::task_affected::AffectedTaskCause>>,
}

/// The tasks `--affected` selected in a monorepo.
#[derive(Clone, Copy)]
struct SelectedTasks<'a> {
    tasks: &'a [Task],
    /// Why each of `tasks` was selected, in their order; empty for one its affected
    /// project selected.
    causes: &'a [BTreeSet<crate::task::task_affected::AffectedTaskCause>],
}

/// Prints the cells `--matrix-json` asks for. The named tasks must share one matrix, which is
/// what one GitHub Actions job list can hold.
fn print_matrix_json(
    tasks: &[Task],
    overrides: &crate::task::task_matrix::MatrixAxes,
) -> Result<()> {
    let mut matrices: Vec<(Vec<String>, Vec<crate::task::task_matrix::MatrixCell>)> = vec![];
    for task in tasks {
        let cells = task.matrix_cells(overrides)?;
        if cells.is_empty() {
            continue;
        }
        match matrices.iter_mut().find(|(_, c)| *c == cells) {
            Some((names, _)) => names.push(task.name.clone()),
            None => matrices.push((vec![task.name.clone()], cells)),
        }
    }
    match matrices.as_slice() {
        [] => bail!("no task to run has a matrix; give it one with `matrix` or --matrix"),
        [(_, cells)] => {
            miseprintln!("{}", crate::task::task_matrix::github_matrix_json(cells)?);
            Ok(())
        }
        _ => bail!(
            "--matrix-json prints one matrix, but these tasks have different ones: {}",
            matrices.iter().flat_map(|(names, _)| names).join(", ")
        ),
    }
}

async fn display_affected_json(
    config: &Arc<Config>,
    revisions: &crate::task::workspace::git::WorkspaceGitRevisions,
    workspace_root: &std::path::Path,
    graph: &crate::task::workspace::WorkspaceProjectGraph,
    affected: &crate::task::workspace::AffectedProjects,
    selected: SelectedTasks<'_>,
    inspection: DependencyInspection<'_>,
) -> Result<()> {
    let SelectedTasks { tasks, causes } = selected;
    // A dependency can belong to any project, affected or not.
    let mut all_projects_by_root = BTreeMap::<PathBuf, Vec<_>>::new();
    for project in graph.projects() {
        all_projects_by_root
            .entry(crate::file::desymlink_path(
                &workspace_root.join(&project.root),
            ))
            .or_default()
            .push(&project.id);
    }
    let projects_of = |task: &Task| {
        task.config_root
            .as_deref()
            .map(crate::file::desymlink_path)
            .and_then(|root| all_projects_by_root.get(&root))
            .cloned()
            .unwrap_or_default()
    };
    let mut projects_by_root = BTreeMap::<PathBuf, Vec<_>>::new();
    let projects = affected
        .projects()
        .map(|(id, reasons)| {
            let project = graph.get(id).expect("affected project exists in graph");
            projects_by_root
                .entry(crate::file::desymlink_path(
                    &workspace_root.join(&project.root),
                ))
                .or_default()
                .push(id);
            AffectedProjectOutput {
                id,
                root: &project.root,
                reasons,
            }
        })
        .collect();
    let mut outputs = Vec::with_capacity(tasks.len());
    for (task, causes) in tasks.iter().zip(causes) {
        let dependencies = match affected_task_dependencies(config, task, inspection).await {
            Ok(dependencies) => Some(
                dependencies
                    .into_iter()
                    .map(|dependency| AffectedDependencyOutput {
                        projects: Some(projects_of(&dependency)),
                        name: dependency.display_name,
                    })
                    .collect(),
            ),
            // A task its own declarations selected must not cost the rest of the report.
            Err(err) if !causes.is_empty() => {
                warn!(
                    "--affected: cannot resolve the dependencies of {}: {err:#}",
                    task.display_name
                );
                None
            }
            Err(err) => return Err(err),
        };
        outputs.push(AffectedTaskOutput {
            name: &task.display_name,
            projects: task
                .config_root
                .as_deref()
                .map(crate::file::desymlink_path)
                .and_then(|root| projects_by_root.get(&root))
                .cloned()
                .unwrap_or_default(),
            dependencies,
            reasons: (!causes.is_empty()).then_some(causes),
        });
    }
    let mut tasks = outputs;
    tasks.sort_by(|left, right| left.name.cmp(right.name));
    let output = AffectedSelectionOutput {
        base: &revisions.base,
        head: &revisions.head,
        projects,
        tasks,
    };
    miseprintln!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

fn display_affected_explanation(
    revisions: &crate::task::workspace::git::WorkspaceGitRevisions,
    workspace_root: &std::path::Path,
    graph: &crate::task::workspace::WorkspaceProjectGraph,
    affected: &crate::task::workspace::AffectedProjects,
    tasks: &[Task],
    causes: &[BTreeSet<crate::task::task_affected::AffectedTaskCause>],
) -> Result<()> {
    use crate::task::task_affected::AffectedTaskCause;
    use crate::task::workspace::AffectedProjectReason;

    miseprintln!(
        "Affected projects ({}...{}):{}",
        revisions.base,
        revisions.head,
        if affected.is_empty() { " none" } else { "" }
    );
    let mut projects_by_root = BTreeMap::<PathBuf, Vec<_>>::new();
    for (id, reasons) in affected.projects() {
        let project = graph.get(id).expect("affected project exists in graph");
        miseprintln!("  {} ({})", id, display_affected_path(&project.root));
        for reason in reasons {
            match reason {
                AffectedProjectReason::ChangedPath { path } => {
                    miseprintln!("    changed path: {}", display_affected_path(path));
                }
                AffectedProjectReason::WorkspaceManifest { path } => {
                    miseprintln!("    workspace manifest: {}", display_affected_path(path));
                }
                AffectedProjectReason::GlobalPath { path } => {
                    miseprintln!("    workspace-global path: {}", display_affected_path(path));
                }
                AffectedProjectReason::Lockfile { path } => {
                    miseprintln!("    lockfile change: {}", display_affected_path(path));
                }
                AffectedProjectReason::IncludedConfig { path } => {
                    miseprintln!("    included config: {}", display_affected_path(path));
                }
                AffectedProjectReason::Dependent { dependency } => {
                    miseprintln!("    depends on affected project: {dependency}");
                }
            }
        }
        projects_by_root
            .entry(crate::file::desymlink_path(
                &workspace_root.join(&project.root),
            ))
            .or_default()
            .push(id);
    }

    miseprintln!(
        "Affected tasks:{}",
        if tasks.is_empty() { " none" } else { "" }
    );
    for (task, causes) in tasks.iter().zip(causes) {
        miseprintln!("  {}", display_affected_text(&task.display_name));
        if let Some(ids) = task
            .config_root
            .as_deref()
            .map(crate::file::desymlink_path)
            .and_then(|root| projects_by_root.get(&root))
        {
            for id in ids {
                miseprintln!("    affected project: {id}");
            }
        }
        for cause in causes {
            match cause {
                AffectedTaskCause::ChangedSource { path } => {
                    miseprintln!("    changed source: {}", display_affected_path(path));
                }
                AffectedTaskCause::AffectedDependency { task } => {
                    miseprintln!(
                        "    depends on affected task: {}",
                        display_affected_text(task)
                    );
                }
                AffectedTaskCause::ChangedPath { path } => {
                    miseprintln!("    changed path: {}", display_affected_path(path));
                }
                AffectedTaskCause::GlobalPath { path } => {
                    miseprintln!("    workspace-global path: {}", display_affected_path(path));
                }
            }
        }
    }
    Ok(())
}

fn display_affected_path(path: &std::path::Path) -> String {
    display_affected_text(&path.to_string_lossy())
}

fn display_affected_text(text: &str) -> String {
    text.escape_debug().to_string()
}

impl Run {
    /// The scope `--global` or `--no-global` asks for
    fn globals(&self) -> GlobalTasks {
        if self.global {
            GlobalTasks::Only
        } else if self.no_global {
            GlobalTasks::Exclude
        } else {
            GlobalTasks::Include
        }
    }

    /// How the task picker opens, when a flag asks for it instead of a named task
    fn picker(&self) -> Option<Picker> {
        let globals = self.globals();
        let scope_only = globals != GlobalTasks::Include && self.task.is_none();
        (self.all || self.multi || scope_only).then_some(Picker {
            all: self.all,
            multi: self.multi,
            globals,
        })
    }

    /// Whether any `--allow-*` or `--deny-*` flag is given.
    fn sandbox_flags(&self) -> bool {
        self.deny_all
            || self.deny_read
            || self.deny_write
            || self.deny_net
            || self.deny_unix
            || self.deny_env
            || !self.allow_read.is_empty()
            || !self.allow_write.is_empty()
            || !self.allow_net.is_empty()
            || !self.allow_unix.is_empty()
            || !self.allow_env.is_empty()
    }

    /// `--on` runs every task on the host or none: refuse what it cannot carry there.
    fn check_on_flags(&self, config: &Config) -> Result<()> {
        Settings::get().ensure_experimental("remote task execution")?;
        if cfg!(windows) {
            bail!("mise run --on is not supported from Windows yet");
        }
        let sandbox_flags = self.sandbox_flags();
        let unsupported = [
            (
                self.raw || Settings::get().raw,
                "--raw: a task on a host gets no terminal",
            ),
            (
                !self.secrets.is_empty() || self.secrets_all,
                "--secrets: secrets are not sent to a host",
            ),
            (
                sandbox_flags,
                "the --allow-* and --deny-* flags: set the sandbox on the task instead",
            ),
            (!self.tool.is_empty(), "--tool"),
            (self.shell.is_some(), "--shell"),
            (self.outputs_archive.is_some(), "--outputs-archive"),
            (self.remote_worker, "--remote-worker"),
            (
                self.flake.explicit(config),
                "--flake or MISE_FLAKE: a flake shell's inputs stay on this machine",
            ),
        ];
        if let Some((_, what)) = unsupported.iter().find(|(given, _)| *given) {
            bail!("--on cannot be combined with {what}");
        }
        Ok(())
    }

    /// The parser leaves `--help` to the task, so `mise run --help` arrives here as a task name.
    /// It prints this command's own help and runs nothing the project defines.
    pub(crate) fn only_prints_help(&self) -> bool {
        matches!(self.task.as_deref(), Some("-h" | "--help"))
    }

    /// Whether the task's arguments ask for its help, which runs nothing unless the task takes
    /// its arguments raw.
    pub(crate) fn asks_task_help(&self) -> bool {
        is_task_help(&self.args)
    }

    pub(crate) async fn run(mut self) -> Result<()> {
        let report_path = self
            .report_file
            .clone()
            .filter(|path| !path.as_os_str().is_empty() && !self.only_prints_help());
        let Some(report_path) = report_path else {
            return self.run_tasks(None).await;
        };
        // `mise run` rejects the flag or its env var with `--dry-run`, but a bare
        // `mise --dry-run <task>` builds this command without that check, so it is
        // repeated here: a dry run runs nothing to report.
        if self.dry_run {
            bail!(
                "--report-file ({}) cannot be used with --dry-run",
                crate::task::run_report::REPORT_FILE_ENV
            );
        }
        // Resolved now, against the directory the run was started from.
        let report_path = std::env::current_dir()?.join(report_path);
        let report = Arc::new(RunReport::new());
        self.run_report = Some(report.clone());
        // Writes on drop too, for a Ctrl-C that drops this future before it returns.
        let mut writer = RunReportWriter::new(report_path, report);
        let result = self.run_tasks(Some(&mut writer)).await;
        let path = writer.path().to_path_buf();
        let written = writer.finish(result.is_err(), ctrlc::is_cancelled());
        match (result, written) {
            (Ok(()), Err(err)) => {
                Err(err.wrap_err(format!("failed to write {}", display_path(&path))))
            }
            (result, Err(err)) => {
                warn!("failed to write {}: {err:#}", display_path(&path));
                result
            }
            (result, Ok(())) => result,
        }
    }

    async fn run_tasks(mut self, report_writer: Option<&mut RunReportWriter>) -> Result<()> {
        // Check help flags before doing any work
        if self.task.as_deref() == Some("-h") {
            miseprint!("{}", render_subcommand_help("run", false))?;
            return Ok(());
        }
        if self.task.as_deref() == Some("--help") {
            miseprint!("{}", render_subcommand_help("run", true))?;
            return Ok(());
        }

        // `--tag` with no task name picks from every task rather than the default one.
        let default_task = if self.tag.is_empty() { "default" } else { "**" };
        let task = self
            .task
            .clone()
            .unwrap_or_else(|| default_task.to_string());

        Settings::ensure_not_safe("running tasks")?;
        // Before any tool, dependency or daemon starts.
        if let Some(shard) = &self.shard {
            shard.parse::<crate::task::task_shard::Shard>()?;
        }

        if let Some(rev) = &self.at {
            let args = crate::cli::run_at_child_args(&env::ARGS.read().unwrap());
            return super::run_at::run(
                rev,
                self.at_setup.as_deref(),
                self.dry_run,
                args,
                report_writer,
            )
            .await;
        }

        // After `--at`, whose child sees the files of the revision it runs.
        self.flake.check_next_word()?;

        // After `--at`, whose child checks the setting of the revision it runs.
        if self.shard.is_some() {
            Settings::get().ensure_experimental(mise_config::experimental::TASK_SHARD.what)?;
        }

        // Unescape task args early so we can check for help flags
        self.args = unescape_task_args(&self.args);
        self.args_last = unescape_task_args(&self.args_last);

        // Temporarily unset cache key to force fresh env computation
        if self.fresh_env {
            env::reset_env_cache_key();
        }

        // Check if --help or -h is in the task args BEFORE toolset/deps
        // NOTE: Only check self.args, not self.args_last, because args_last contains
        // arguments after explicit -- which should always be passed through to the task
        let has_help_in_task_args = self.asks_task_help();

        let mut config = Config::get().await?;

        // Handle task help early to avoid unnecessary toolset/deps work
        if has_help_in_task_args {
            // Build args list to get the task (filter out --help/-h for task lookup)
            let args = once(task.clone())
                .chain(
                    self.args
                        .iter()
                        .filter(|a| *a != "--help" && *a != "-h")
                        .cloned(),
                )
                .collect_vec();

            let mut task_list =
                get_task_lists(&config, &args, false, false, None, self.globals()).await?;
            // Help is for the task `--tag` would run.
            retain_tagged(&config, &mut task_list, &self.tag, &args, self.no_cache).await?;

            // Help is for the first task. When its `raw_args`, true or false, is only a workspace
            // default, a remote script's own header decides, which is known once it is fetched.
            // One that cannot be fetched gets help from its TOML; only a run needs the script.
            let raw_args_needs_script = |task: &Task| {
                task.raw_args_is_workspace_default()
                    && crate::task::task_fetcher::TaskFetcher::is_unfetched_remote_task(task)
            };
            task_list.truncate(1);
            if task_list.first().is_some_and(raw_args_needs_script) {
                let fetcher = crate::task::task_fetcher::TaskFetcher::for_inspection(self.no_cache)
                    .skipping_failures();
                Box::pin(fetcher.fetch_tasks(&config, &mut task_list)).await?;
            }

            if let Some(task) = task_list.first() {
                // raw_args tasks act as proxies for tools that handle their
                // own --help — fall through to normal execution so the flag
                // reaches the underlying command instead of mise.
                if !task.raw_args || raw_args_needs_script(task) {
                    // Get usage spec to check if task has defined args/flags
                    // A script that is not fetched has no spec to read, but its TOML can.
                    let toml_only = crate::task::task_fetcher::TaskFetcher::toml_only(task);
                    let spec = toml_only
                        .as_ref()
                        .unwrap_or(task)
                        .parse_usage_spec_for_display(&config)
                        .await?;

                    // A spec that only turns help off still controls what `-h` means.
                    let opts_out_of_help =
                        spec.disable_help == Some(true) || spec.cmd.disable_help_flag;
                    if has_any_usage_spec(&spec) || opts_out_of_help {
                        // Whether `-h`/`--help` asks for help is the spec's to say: it may
                        // disable help, declare a flag of its own named `-h`, or take the word
                        // as a flag's value. Otherwise the task runs and gets it as an argument.
                        if asks_for_help(&spec, &task.name, &self.args) {
                            miseprintln!("{}", render_usage_help(&spec, &self.args));
                            return Ok(());
                        }
                    } else {
                        // Task has no usage defined, show basic task info
                        display_task_help(task)?;
                        return Ok(());
                    }
                }
            } else {
                // No task found, show run command help
                miseprint!("{}", render_subcommand_help("run", true))?;
                return Ok(());
            }
        }

        if !self.skip_deps {
            self.skip_deps = Settings::get().task.skip_depends;
        }
        // Set here, not where providers run, so `--on` passes it to the host. There
        // this machine's decision stands: it sends `--no-deps` or wants providers run,
        // and the host does not see a `MISE_DEPS_AUTO` that was set here.
        if !self.no_deps && !self.remote_worker {
            self.no_deps = !Settings::get().deps.auto;
        }

        // Before tools are installed or anything starts: `--on` either runs every task
        // of this run on the host or fails here.
        let on_host = match &self.on {
            Some(on) => {
                self.check_on_flags(&config)?;
                Some(crate::task::task_remote_exec::resolve_host(&config, on)?)
            }
            None => None,
        };

        time!("run init");
        let tmpdir = tempfile::tempdir()?;
        self.tmpdir = tmpdir.path().to_path_buf();

        // Build args list - don't include args_last yet, they'll be added after task resolution
        let args = if self.picker().is_some() {
            vec![]
        } else {
            once(task).chain(self.args.clone()).collect_vec()
        };

        let mut task_list = if self.affected {
            get_affected_task_list(
                &config,
                &args,
                self.skip_deps,
                self.affected_revisions(),
                AffectedReport {
                    explain: self.affected_explain,
                    json: self.affected_json,
                    args_last: &self.args_last,
                },
                TagSelection {
                    tags: &self.tag,
                    no_cache: self.no_cache,
                },
            )
            .await?
        } else {
            get_task_lists(
                &config,
                &args,
                true,
                self.skip_deps,
                self.picker(),
                self.globals(),
            )
            .await?
        };
        if !self.affected {
            retain_tagged(&config, &mut task_list, &self.tag, &args, self.no_cache).await?;
        }
        // The command line named tasks, so a shorthand's trust stands.
        crate::config::config_file::confirm_task_shorthand();
        // Nothing was affected, so there is nothing to install tools or dependencies for.
        if self.affected_json || (self.affected && task_list.is_empty()) {
            return Ok(());
        }
        let matrix_overrides = crate::task::task_matrix::parse_matrix_args(&self.matrix)?;
        warn_secrets_flag_in_task_args(&task_list);

        // Args after -- go directly to tasks (no prefix). They are also
        // recorded on `trailing_args` so the task renderer can detect
        // `-- --help` / `-- -h` and bypass the usage parser for them.
        if !self.args_last.is_empty() {
            for task in &mut task_list {
                task.args.extend(self.args_last.clone());
                task.trailing_args = self.args_last.clone();
            }
        }

        // Start OpenTelemetry as soon as the requested tasks are known, so the
        // root span covers the whole invocation, setup included, and is named
        // after what was invoked rather than the resolved dependency set. It
        // is a local until the tasks start so that a setup failure drops it,
        // which ends the root span as an error and flushes it.
        let requested_task_names: Vec<String> = task_list.iter().map(|t| t.name.clone()).collect();
        // A raw run hands every task the terminal, so it never reads task
        // output and must not take the stream over from an ancestor.
        let captures_output = !(self.raw || Settings::get().raw);
        let telemetry =
            otel::TaskRunTelemetry::init_if_enabled(&requested_task_names, captures_output)?;

        // Fetch remote task files before parsing usage specs, so that
        // file-based remote tasks have their files resolved to local cache.
        let fetcher = crate::task::task_fetcher::TaskFetcher::new(self.no_cache);
        // Only remote tasks need fetching, so skip the span when there are none.
        let fetch_telemetry = telemetry.as_ref().filter(|_| {
            task_list.iter().any(|t| {
                t.file.as_ref().is_some_and(|f| {
                    crate::task::task_fetcher::TaskFetcher::is_remote_source(&f.to_string_lossy())
                })
            })
        });
        otel::TaskRunTelemetry::phase(
            fetch_telemetry,
            "fetch tasks",
            fetcher.fetch_tasks(&config, &mut task_list),
        )
        .await?;
        // After the fetch: a remote file task's `matrix` can come from its `#MISE` header.
        if self.matrix_json {
            return print_matrix_json(&task_list, &matrix_overrides);
        }

        // Re-render sources, outputs, and dependencies with this invocation's
        // usage arg/flag values before resolving the execution graph. A task `task.skip`
        // names does not run, so its values come from the parser the graph uses for it
        // (see `Deps`), which skips a script the run would refuse: both find the same
        // dependencies, and those the daemons start for.
        for task in &mut task_list {
            if task.has_usage_runtime_templates() {
                let usage_values = if Settings::get().task.skip.contains(&task.name) {
                    crate::task::parse_usage_values_for_inspection(&config, task).await?
                } else {
                    crate::task::parse_usage_values_from_task(&config, task).await?
                };
                if !usage_values.is_empty() {
                    task.render_runtime_templates_with_usage(&config, &usage_values)
                        .await?;
                }
            }
        }
        // A task with a matrix, or one `--matrix` applies to, runs as each of its cells.
        let task_list = task_list
            .into_iter()
            .map(|task| task.expand_matrix(&matrix_overrides))
            .flatten_ok()
            .collect::<Result<Vec<_>>>()?;
        // A process that requires explicit trust (a task hook, an MCP request) has no typed
        // `mise run` behind it. Task files already need trust there, but the inline tasks of a
        // tasks-only `mise.toml` load without it, so check every task this run would reach. The
        // tasks carry the caller's arguments by now, so dependencies named from usage values
        // resolve as they will when the run starts. The executor checks each task again as it
        // schedules it.
        if config_file::requires_explicit_trust()
            && let Some(task) =
                crate::config::untrusted_task_reached(&config, task_list.clone(), self.skip_deps)
                    .await?
        {
            return Err(crate::errors::Error::UntrustedConfig(
                task.config_source.clone(),
                crate::errors::Untrusted::NotTrusted,
            )
            .into());
        }
        time!("run get_task_lists");

        // Resolve transitive dependencies once upfront so we can:
        // 1. Discover deps providers from monorepo subdirectory configs
        // 2. Include monorepo subdirectory tools in the toolset before installing
        // 3. Validate and install tools for the complete dependency set before execution
        let execution_tasks = task_list.clone();
        if !self.secrets.is_empty() || self.secrets_all {
            // Fails before tools are installed or anything starts.
            self.cli_secrets = Some(crate::secrets::CliSecretGrant::new(
                &self.secrets,
                self.secrets_all,
                &execution_tasks,
            )?);
        }
        let resolved_tasks = otel::TaskRunTelemetry::phase(
            telemetry.as_ref(),
            "resolve tasks",
            resolve_depends(&config, task_list),
        )
        .await?;

        // Collect subdirectory config files from all resolved tasks. In
        // monorepos these come from sub mise.toml files referenced via the
        // `//sub:taskname` syntax — they aren't in `config.config_files`.
        let subdir_configs: Vec<_> = resolved_tasks
            .iter()
            .filter_map(|task| task.cf.clone())
            .collect();

        // The toolset needs every config file of the selected subprojects,
        // whether or not `[deps]` providers run.
        let mut layered_subdir_configs = vec![];
        let mut deps_config_files = config.config_files.clone();
        if !subdir_configs.is_empty() {
            let selected_config_roots: HashSet<_> =
                subdir_configs.iter().map(|cf| cf.config_root()).collect();
            for config_root in subdir_configs.iter().map(|cf| cf.config_root()).unique() {
                let (config_paths, idiomatic_filenames) =
                    crate::config::load_config_hierarchy_from_dir(&config_root).await?;
                deps_config_files.extend(
                    crate::config::load_config_files_from_paths(
                        &config_paths,
                        &idiomatic_filenames,
                    )
                    .await?,
                );
            }
            deps_config_files.retain(|_, cf| {
                let config_root = cf.config_root();
                cf.project_root().is_some()
                    && selected_config_roots.contains(&config_root)
                    && config.project_root.as_ref() != Some(&config_root)
            });
            layered_subdir_configs.extend(deps_config_files.values().cloned());
        }

        // Validate deps configuration before toolset construction can install
        // anything, then retain the engine for execution below.
        let deps_engine = if self.no_deps {
            None
        } else if subdir_configs.is_empty() {
            Some(DepsEngine::new(&config)?)
        } else {
            Some(DepsEngine::new_task_monorepo(
                &config,
                deps_config_files.into_values(),
            )?)
        };

        // Build the toolset using root config files plus subdir configs from
        // resolved tasks, so tools declared in monorepo subdirs are installed
        // before deps (e.g. `[deps.bun] auto=true`) try to use them.
        let mut combined_configs = config.config_files.clone();
        // The hierarchy loader returns higher-precedence files first. Preserve
        // that order so local overlays still win when ToolsetBuilder reverses
        // the map for low-to-high merging.
        for cf in layered_subdir_configs {
            combined_configs
                .entry(cf.get_path().to_path_buf())
                .or_insert(cf);
        }
        for cf in &subdir_configs {
            combined_configs
                .entry(cf.get_path().to_path_buf())
                .or_insert_with(|| cf.clone());
        }

        // A task that lacks a lock entry would otherwise fail after others ran.
        if on_host.is_none()
            && (Settings::get().locked
                || combined_configs
                    .keys()
                    .any(|path| crate::config::tool_config_locked_in(&combined_configs, path)))
        {
            // Its own builder: the toolsets change once tools are installed.
            let builder = crate::task::task_context_builder::TaskContextBuilder::new();
            for task in resolved_tasks.iter().filter(|t| !t.skipped_by_setting()) {
                let mut tools = self.tool.clone();
                tools.extend(task.tool_args()?);
                Box::pin(builder.toolset_to_run_task(&config, task, &tools)).await?;
            }
        }

        // Build and install toolset only after tasks resolve. A naked run that
        // does not match any task should fail without installing project tools.
        // Task startup should not fetch remote version metadata just to build
        // the environment. If tools are missing and auto-install is enabled,
        // install_missing_versions re-resolves those specific requests online.
        let resolve_options = ResolveOptions {
            offline: true,
            ..Default::default()
        };
        let mut ts = ToolsetBuilder::new()
            .with_args(&self.tool)
            .with_default_to_latest(true)
            .with_config_files(combined_configs)
            // A run started by a restricted task sets up like any other run; each of its
            // tasks decides for itself which tools it gets.
            .with_project_tools_only(ProjectToolsOnly::Off)
            .with_resolve_options(resolve_options)
            .build(&config)
            .await?;

        let opts = InstallOptions {
            jobs: self.jobs,
            raw: self.raw,
            dry_run: self.dry_run,
            missing_args_only: !Settings::get().task.run_auto_install,
            skip_auto_install: !Settings::get().task.run_auto_install
                || !Settings::get().auto_install,
            ..Default::default()
        };
        let previewed_tools = if !self.skip_tools {
            let (installed, missing) = otel::TaskRunTelemetry::phase(
                telemetry.as_ref(),
                "install tools",
                ts.install_missing_versions(&mut config, &opts),
            )
            .await?;
            if !self.dry_run && !installed.is_empty() {
                self.context_builder.note_env_change();
            }
            // Lazy tools stay uninstalled until a task runs one of their commands, which
            // only works if their bootstrap shims exist. A hand-edited `lazy = true`
            // entry has none until the farm is rebuilt (discussion #12678).
            if !self.dry_run
                && let Err(err) = crate::shims::ensure_lazy_shims(&missing).await
            {
                warn!("failed to create shims for lazy tools: {err:#}");
            }
            if self.dry_run { installed } else { Vec::new() }
        } else {
            Vec::new()
        };
        if !self.dry_run {
            Box::pin(crate::shims::ensure_static_shims(&config)).await;
        }

        // Every task gets the flake shell as the top layer of its
        // environment. Its inputs stay in place until the run ends, and
        // every task inherits their lock in case mise exits first. A dry run
        // builds and captures nothing.
        jdx_err::ensure!(
            !self.flake.hook,
            "--hook is not supported by mise run yet: use mise x --flake --hook -- mise run"
        );
        // The sandbox does not grant the flake shell's inputs yet.
        jdx_err::ensure!(
            !(self.sandbox_flags() && self.flake.explicit(&config)),
            "--flake and MISE_FLAKE cannot be combined with sandbox restrictions yet"
        );
        let may_prepare = crate::flake::may_prepare(Settings::get().task.run_auto_install);
        // A host has its own tools, and none of this machine's store.
        let local = !self.dry_run && on_host.is_none();
        let _flake = if local && self.flake.explicit(&config) {
            Box::pin(self.flake.prepare(&config, may_prepare)).await?
        } else {
            // The project's shell is below its tools. A monorepo task has the
            // one of its own project, so tasks look theirs up.
            if local && !self.flake.no_flake {
                self.context_builder.project_shells =
                    crate::flake::ProjectShells::new(may_prepare).map(Arc::new);
            }
            if on_host.is_some() && !self.flake.no_flake && !crate::flake::turned_off() {
                self.context_builder.host_shells =
                    Some(Arc::new(crate::flake::ProjectShells::on_host()));
            }
            None
        };
        if let Some(layer) = &_flake {
            // Tasks inherit the inputs' lock too, so the inputs stay in
            // place for any task that outlives mise.
            layer.share_with_children()?;
            crate::cli::flake_args::apply(layer, &mut ts);
            self.context_builder.flake = Some(crate::flake::layer_env(layer));
        } else if let Some(shells) = &self.context_builder.project_shells
            && let Some(engine) = &deps_engine
            // Tasks prepare the shell they need: only a step that can run here
            // needs it now.
            && engine.list_providers().iter().any(|step| step.is_auto())
            && let Some(selection) = crate::flake::selection(&config)
        {
            ts.flake = Box::pin(shells.get(&config, selection)).await?;
        }

        // Run auto-enabled deps steps (unless --no-deps)
        if let Some(engine) = deps_engine {
            // Only an automatic step reads it, and resolving it can run commands.
            let (mut env, mut env_remove) =
                if engine.list_providers().iter().any(|step| step.is_auto()) {
                    ts.env_with_path_and_removals(&config).await?
                } else {
                    Default::default()
                };
            // Setup is not limited by the task that started this run, and neither is a
            // `mise x` or shim in a deps command.
            env.remove(PROJECT_TOOLS_ONLY_ENV);
            env_remove.insert(PROJECT_TOOLS_ONLY_ENV.to_string());
            let asked_skip_if = Arc::<AtomicBool>::default();
            let result = otel::TaskRunTelemetry::phase(
                telemetry.as_ref(),
                "deps",
                engine.run(DepsOptions {
                    auto_only: true, // Only run providers with auto=true
                    dry_run: self.dry_run,
                    env,
                    env_remove,
                    asked_skip_if: asked_skip_if.clone(),
                    ..Default::default()
                }),
            )
            .await;
            // Before the `?`: a check that fails still needs the warning.
            if self.dry_run && asked_skip_if.load(Ordering::Relaxed) {
                // Boxed: this future is close to the stack limit.
                Box::pin(engine.warn_if_skip_if_lacks_tools(&config, &ts)).await;
            }
            // A `skip_if` is a command too, whether or not it skipped its step.
            if asked_skip_if.load(Ordering::Relaxed) {
                self.context_builder.note_env_change();
            }
            for step in result?.steps {
                match step {
                    DepsStepResult::WouldRun(id, reason) => {
                        info!("[dry-run] Would install dependency: {id} ({reason})");
                    }
                    DepsStepResult::Ran(_) | DepsStepResult::Failed(_) => {
                        self.context_builder.note_env_change();
                    }
                    DepsStepResult::Fresh(_) | DepsStepResult::Skipped(_) => {}
                }
            }
        }

        // Hand telemetry to the run before the timeout wrapper so traces are
        // finalized even when the run is cancelled by --timeout:
        // TaskRunTelemetry finishes on drop.
        self.telemetry = telemetry;
        if !self.dry_run {
            self.task_history =
                crate::task::task_history::TaskHistory::recorder(&config).map(Arc::new);
        }

        // Apply global timeout for entire run if configured
        let timeout = if let Some(timeout_str) = &self.timeout {
            Some(duration::parse_duration(timeout_str)?)
        } else {
            Settings::get().task_timeout_duration()
        };

        // Spawned tasks keep their own handles on the telemetry, so a run that
        // times out or fails can't rely on drop to flush it in time. `finish`
        // is idempotent and marks the root span as an error unless the run
        // already succeeded.
        let telemetry = self.telemetry.clone();
        let run_report = self.run_report.clone();
        let task_history = self.task_history.clone();
        // What `--outputs-archive` archives once the task has succeeded.
        let outputs_archive = self
            .outputs_archive
            .clone()
            .map(|path| (path, config.clone(), execution_tasks.clone()));
        // The host's workspace is removed however the run ends, so the run leaves it
        // here instead of owning it.
        let on_host = on_host.map(|host| OnHost {
            host,
            exec: Arc::new(std::sync::OnceLock::new()),
        });
        let remote_exec = on_host.as_ref().map(|on_host| on_host.exec.clone());
        // Likewise for the daemons to stop.
        let stop_after = self.stop_after.clone();
        let result = if let Some(timeout) = timeout {
            let run = self.parallelize_tasks(config, execution_tasks, previewed_tools, on_host);
            tokio::pin!(run);
            match tokio::time::timeout(timeout, run.as_mut()).await {
                Ok(result) => result,
                Err(_) => {
                    // Dropping the run does not stop the task jobs it spawned,
                    // and their children would outlive mise. It is dropped only
                    // afterwards: that aborts the jobs, whose commands would
                    // leave the running list before they could be stopped.
                    // Marked first, so a task that ends on the termination is
                    // reported as cancelled rather than failed.
                    if let Some(report) = &run_report {
                        report.mark_timed_out();
                    }
                    // History is marked cancelled first too, in memory; the arguments are
                    // redacted with every secret registered so far.
                    let cancelled = task_history
                        .as_ref()
                        .map(|history| history.take_cancelled(history_arg));
                    RUN_TIMED_OUT.store(true, Ordering::SeqCst);
                    crate::cmd::CmdLineRunner::terminate_all().await;
                    if let (Some(history), Some(runs)) = (task_history, cancelled) {
                        let write = tokio::task::spawn_blocking(move || {
                            history.record_cancelled(runs, Duration::from_secs(2))
                        });
                        if let Err(err) = write.await {
                            debug!("task history: {err}");
                        }
                    }
                    Err(err!("mise run timed out after {:?}", timeout))
                }
            }
        } else {
            self.parallelize_tasks(config, execution_tasks, previewed_tools, on_host)
                .await
        };
        if let Some(remote) = remote_exec.as_ref().and_then(|exec| exec.get()) {
            remote.close().await;
        }
        stop_after.stop().await;
        if let Some(t) = telemetry {
            t.finish();
        }
        result?;
        if let Some((path, config, tasks)) = outputs_archive {
            let [task] = tasks.as_slice() else {
                bail!("--outputs-archive takes exactly one task");
            };
            let dir = crate::task::task_source_checker::task_cwd(task, &config).await?;
            crate::task::task_cache::pack_outputs(task, &dir, &path)
                .wrap_err_with(|| format!("failed to archive the outputs of task {}", task.name))?;
        }

        time!("run done");
        Ok(())
    }

    async fn parallelize_tasks(
        mut self,
        mut config: Arc<Config>,
        tasks: Vec<Task>,
        previewed_tools: Vec<ToolVersion>,
        on_host: Option<OnHost>,
    ) -> Result<()> {
        time!("parallelize_tasks start");

        // Step 1: Prepare tasks (resolve dependencies, fetch, validate)
        let tasks = self.prepare_tasks(&config, tasks).await?;
        // Every task of the graph has to be one mise can send, before a daemon starts or
        // a tool is installed for any of them. Nothing connects yet.
        let remote_exec = match on_host {
            Some(OnHost { host, exec }) => {
                let remote = crate::task::task_remote_exec::RemoteExec::new(
                    &config,
                    host,
                    tasks.all(),
                    self.skip_deps,
                    (
                        self.no_deps,
                        self.flake.no_flake || crate::flake::turned_off(),
                    ),
                    self.tmpdir.clone(),
                )
                .await?;
                Some(exec.get_or_init(|| Arc::new(remote)).clone())
            }
            None => None,
        };
        // Start the daemons these tasks require and wait for pitchfork to
        // report them ready, before any task body runs. Daemons are a
        // dependency of the task, so `--skip-deps` skips them too; that is also
        // what stops a task-backed daemon from starting itself. A dry run still
        // validates the names.
        //
        // The tasks come from the graph the run schedules, which renders each
        // task's `{{usage.*}}` dependencies at every depth, so a prerequisite
        // named that way gets its daemons too. The graph is built after tools
        // are installed and `[deps]` run, so usage that reads their output
        // still resolves. A subtask reached through a `run = [{ task = ... }]`
        // entry is resolved later, inside a spawned task, and its daemons are
        // not started; see the note in docs/daemons.md.
        if !self.skip_deps {
            let scheduled: Vec<Task> = tasks.all_in_creation_order().into_iter().cloned().collect();
            let started = otel::TaskRunTelemetry::phase(
                self.telemetry.as_ref(),
                "start daemons",
                crate::daemons::tasks::start(
                    &config,
                    &scheduled,
                    self.dry_run,
                    !self.skip_tools,
                    self.silent
                        || self.quiet
                        || self.output.is_some_and(|o| o.is_quiet() || o.is_silent()),
                    &self.stop_after,
                ),
            )
            .await?;
            if started {
                self.context_builder.note_env_change();
            }
        }
        if let Some(report) = &self.run_report {
            for task in tasks.all_in_creation_order() {
                report.schedule(task);
            }
        }
        let num_tasks = tasks.all().count();

        // Step 2: Setup output handler and validate tasks
        self.setup_output_and_validate(&tasks)?;
        self.output = Some(self.output(None));

        // Step 3: Install tools needed by tasks
        if !self.skip_tools {
            self.install_task_tools(&mut config, &tasks, &previewed_tools)
                .await?;
        }

        // A task can prepare its flake shell while others write to the terminal.
        #[cfg(nix_store)]
        if num_tasks > 1 {
            crate::backend::nix_flake::share_terminal();
        }

        // Step 4: Create TaskExecutor after tool installation
        self.setup_executor()?;
        if let (Some(t), Some(executor)) = (&self.telemetry, &mut self.executor) {
            executor.output_forwarder = t.output_forwarder();
        }
        if let Some(executor) = &mut self.executor {
            executor.run_report = self.run_report.clone();
            executor.remote = remote_exec;
        }

        // Validate every scheduled invocation before starting the scheduler so
        // an invalid parent or dependency cannot run any task commands first.
        let executor = self.executor.as_ref().expect("task executor initialized");
        for task in tasks.all() {
            executor
                .preflight_task_usage(&config, task)
                .await
                .wrap_err_with(|| format!("failed to validate task {}", task.name))?;
        }
        executor.preflight_secrets(&config, tasks.all()).await?;

        // An interrupt during installs is only recorded while daemons wait to be
        // stopped, and the reset below would forget it.
        if !self.stop_after.is_empty() && ctrlc::is_cancelled() {
            return Err(crate::request_exit(130));
        }

        // Disable exit-on-ctrl-c so tasks can handle SIGINT gracefully
        ctrlc::exit_on_ctrl_c(false);

        let timer = std::time::Instant::now();
        let this = Arc::new(self);
        let config = config.clone();

        // Step 5: Initialize scheduler and run tasks
        let mut scheduler = crate::task::task_scheduler::Scheduler::new(this.jobs());
        let main_deps = Arc::new(Mutex::new(tasks));

        // Pump deps leaves into scheduler
        let mut main_done_rx = scheduler.pump_deps(main_deps.clone()).await;
        let spawn_context = scheduler.spawn_context(config.clone());
        scheduler
            .run_loop(
                &mut main_done_rx,
                main_deps.clone(),
                RunLoopHooks {
                    should_stop: || this.is_stopping(),
                    // What overrides `continue_on_error` is the *user* interrupting
                    // mise, not any task being interrupted. A child that took SIGINT
                    // on its own stops that task; it is not a reason to drop work the
                    // user asked to keep going.
                    was_interrupted: ctrlc::is_cancelled,
                    on_task_dropped: |task: &Task| this.retire_keep_order_slot(task),
                    continue_on_error: this.continue_on_error,
                },
                |msg| Self::spawn_sched_job(this.clone(), msg, spawn_context.clone()),
            )
            .await?;

        let join_result = scheduler.join_all(this.continue_on_error).await;
        if let Some(t) = &this.telemetry {
            // Mark success only when everything actually succeeded.
            if !this.is_stopping() && join_result.is_ok() {
                t.set_succeeded();
            }
            // Finalize explicitly: `this` holds the only remaining handle, so
            // relying on drop alone would order this after results display.
            t.finish();
        }
        join_result?;

        // Step 6: Display results and handle failures
        let results_display = crate::task::task_results_display::TaskResultsDisplay::new(
            this.output_handler.clone().unwrap(),
            this.executor.as_ref().unwrap().failed_tasks.clone(),
            this.executor.as_ref().unwrap().flaky_tasks.clone(),
            this.continue_on_error,
            this.timings(),
            this.is_interrupted(),
        );
        // The mise that runs this one with `--on` prints the closing `task failed`.
        let failed_on_host = (this.remote_worker && !this.is_interrupted())
            .then(|| {
                let failed = this.executor.as_ref().unwrap().failed_tasks.lock().unwrap();
                failed.first().map(|(_, status)| status.unwrap_or(1))
            })
            .flatten();
        let result = match failed_on_host {
            Some(status) => Err(crate::request_exit(status)),
            None => results_display.display_results(num_tasks, timer),
        };
        // The live display prints this once it has stopped, below `Finished in`.
        #[cfg(unix)]
        if result.is_ok() && this.timings() && mise_ui::terminal_host::enabled() {
            this.explain_when_done();
        }
        if this.task_cache_stats {
            this.display_task_cache_stats();
        }
        result?;
        time!("parallelize_tasks done");

        Ok(())
    }

    async fn spawn_sched_job(
        this: Arc<Self>,
        msg: SchedMsg,
        ctx: crate::task::task_scheduler::SpawnContext,
    ) -> Result<()> {
        let SchedMsg {
            task,
            deps: deps_for_remove,
            allow_during_interruption: inherited_allow_during_interruption,
            injected,
            covered,
            activity_parent,
        } = msg;
        #[cfg(not(unix))]
        let _ = activity_parent;
        if Self::should_abort_while_stopping(
            &this,
            &task,
            &deps_for_remove,
            inherited_allow_during_interruption,
        )
        .await
        {
            trace!(
                "aborting spawn before start while stopping: {} {}",
                task.name,
                task.args.join(" ")
            );
            return Ok(());
        }
        // A covered task runs under the slot of the locked task that started it.
        let needs_task_permit = task_needs_permit(&task) && !covered.is_covered();
        let needs_install = injected && !this.skip_tools;
        let mut permit_opt = if needs_task_permit || (needs_install && !covered.is_covered()) {
            let wait_start = std::time::Instant::now();
            let p = Some(ctx.semaphore.clone().acquire_owned().await?);
            trace!(
                "semaphore acquired for {} after {}ms",
                task.name,
                wait_start.elapsed().as_millis()
            );
            // If a failure or interruption occurred while waiting for a permit,
            // skip this task unless failures may continue or it is a
            // post-dependency. Interruption always stops new normal tasks.
            if Self::should_abort_while_stopping(
                &this,
                &task,
                &deps_for_remove,
                inherited_allow_during_interruption,
            )
            .await
            {
                trace!(
                    "aborting spawn after wait while stopping: {} {}",
                    task.name,
                    task.args.join(" ")
                );
                return Ok(());
            }
            p
        } else {
            trace!("no semaphore needed for orchestrator task: {}", task.name);
            None
        };

        if needs_install {
            let mut install_config = ctx.config.clone();
            let install_result = crate::task::task_tool_installer::TaskToolInstaller::new(
                &this.context_builder,
                &this.tool,
            )
            .install_tasks(&mut install_config, vec![task.clone()], this.dry_run, &[])
            .await;
            if let Err(err) = install_result {
                if Self::should_abort_while_stopping(
                    &this,
                    &task,
                    &deps_for_remove,
                    inherited_allow_during_interruption,
                )
                .await
                {
                    return Ok(());
                }
                this.fail_sched_job_before_start(&ctx.config, task, deps_for_remove, err)
                    .await;
                return Ok(());
            }
            if Self::should_abort_while_stopping(
                &this,
                &task,
                &deps_for_remove,
                inherited_allow_during_interruption,
            )
            .await
            {
                return Ok(());
            }
            if !needs_task_permit {
                // Orchestrator tasks must release the preparation permit before
                // waiting for children, especially when --jobs is 1.
                permit_opt = None;
            }
        }

        ctx.in_flight
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let in_flight_c = ctx.in_flight.clone();
        trace!("running task: {task}");
        let allow_during_interruption = inherited_allow_during_interruption
            || deps_for_remove.lock().await.is_runnable_post_dep(&task);
        // Mark task as executed synchronously before spawning so that the
        // scheduler's failure-cleanup path (which checks is_runnable_post_dep)
        // always sees the parent in `executed` — avoiding a race where a
        // concurrent task fails between spawn and first poll.
        deps_for_remove.lock().await.mark_executed(&task);
        let semaphore = ctx.semaphore.clone();
        ctx.jset.lock().await.spawn(async move {
            let mut permit = permit_opt;
            let (completion_state, dependency_state) = {
                let deps = deps_for_remove.lock().await;
                (deps.completion_state(), deps.dependency_state(&task))
            };
            // The task's span stays live for as long as the task runs, so its
            // context is available for W3C propagation. Ended below.
            // Args go through the same redactions as terminal output.
            let otel_args: Vec<String> = match &this.telemetry {
                Some(_) => task.args.iter().map(|a| ctx.config.redact(a)).collect(),
                None => vec![],
            };
            let otel_span = this
                .telemetry
                .as_ref()
                .map(|t| t.start_task(&task, &otel_args, ctx.config.project_root.as_ref()));
            let otel_span_cx = otel_span.as_ref().map(|span| span.span_context().clone());
            let usage = otel_span.as_ref().map(|span| span.usage_recorder());
            let report_id = this.run_report.as_ref().map(|report| report.start(&task));
            let env_resolved = this
                .task_history
                .as_ref()
                .map(|_| Arc::new(std::sync::atomic::AtomicBool::new(false)));
            let history_run = this
                .task_history
                .as_ref()
                .zip(env_resolved.clone())
                .and_then(|(history, flag)| start_task_run(history, &task, flag));
            // One public activity per task, including cache restores, skips and
            // multiple run entries. The task-local parent isolates parallel jobs.
            #[cfg(unix)]
            let activity = this
                .output_handler
                .as_ref()
                .filter(|oh| {
                    has_task_body(&task)
                        && oh.show_progress(&task, oh.output(Some(&task)))
                        && !(mise_ui::terminal_host::enabled() && (task.raw || task.interactive))
                })
                .and_then(|_| {
                    mise_ui::activity::Activity::begin(&task.name, None, activity_parent.as_deref())
                });
            #[cfg(unix)]
            if let (Some(history), Some(id), Some(activity)) =
                (&this.task_history, history_run, &activity)
            {
                history.labelled(id, activity.label());
            }
            #[cfg(not(unix))]
            let activity = None;
            let work = this.run_task_sched(TaskRunContext {
                task: &task,
                config: &ctx.config,
                sched_tx: ctx.sched_tx.clone(),
                completion_state,
                dependency_state,
                semaphore,
                permit: &mut permit,
                allow_during_interruption,
                otel_span_cx,
                usage,
                injected,
                covered,
                env_resolved,
                report_id,
            });
            let (result, panicked) =
                match AssertUnwindSafe(mise_ui::activity::Activity::scope(activity.as_ref(), work))
                    .catch_unwind()
                    .await
                {
                    Ok(result) => (result, false),
                    Err(payload) => (
                        Err(err!("task panicked: {}", panic_payload_message(&payload))),
                        true,
                    ),
                };
            // Whatever it did, a task that starts now has to see it.
            this.context_builder.note_env_change();
            let abandoned = result.as_ref().is_err_and(never_started);
            if abandoned && let (Some(history), Some(id)) = (&this.task_history, history_run) {
                history.discard(id);
            }
            let otel_end = std::time::SystemTime::now();
            let interrupted = result.as_ref().is_err_and(|err| {
                if panicked {
                    return false;
                }
                // A child killed by SIGINT is the kernel reporting an
                // interruption, so it stands on its own: the terminal delivers
                // Ctrl-C to the foreground group, and a task that put itself in
                // another group means mise's own handler never runs. Requiring
                // `is_cancelled()` here made the same keypress a failure
                // depending on which process happened to receive the signal
                // (discussion #9482).
                //
                // A task mise abandoned before starting it still needs it:
                // that is only an interruption when mise itself was cancelled.
                Error::is_sigint(err) || (ctrlc::is_cancelled() && never_started(err))
            });
            // Whether this task's failure is collateral damage — a ctrl-c, or
            // an earlier task failing and SIGTERMing its siblings — rather
            // than a fault of its own. Only the task that actually failed
            // should be reported as an error, in the terminal and in the span.
            let mut cancelled = interrupted;
            if let Err(err) = &result {
                if interrupted {
                    this.mark_interrupted();
                }
                let status = if panicked {
                    Some(1)
                } else {
                    Error::get_exit_status(err)
                };
                // Record the failure before deciding whether to report it:
                // checking `is_stopping` first and recording afterwards let two
                // tasks failing together both report themselves as the cause.
                let was_stopping = if interrupted {
                    this.is_stopping()
                } else {
                    let was_stopping =
                        this.add_failed_task(task.clone(), status) || this.is_interrupted();
                    // A task that exited on its own, or panicked, failed even
                    // if another failure came first; only one mise killed or
                    // kept from starting, or a parent whose nested tasks mise
                    // stopped, is cancelled.
                    cancelled |= was_stopping
                        && !this.continue_on_error
                        && !panicked
                        && (Error::is_killed_by_signal(err)
                            || Error::is_stopped_before_start(err)
                            || Error::is_task_sequence_aborted(err));
                    was_stopping
                };
                // the executor already printed a secrets resolve failure itself
                if !interrupted
                    && !was_stopping
                    && (panicked || status.is_none())
                    && !crate::secrets::is_resolve_failure(err)
                {
                    let prefix = task.estyled_prefix();
                    if Settings::get().verbose {
                        this.eprint(&task, &prefix, &format!("{} {err:?}", style::ered("ERROR")));
                    } else {
                        this.eprint(&task, &prefix, &format!("{} {err}", style::ered("ERROR")));
                        let mut current_err = err.source();
                        while let Some(e) = current_err {
                            this.eprint(&task, &prefix, &format!("{} {e}", style::ered("ERROR")));
                            current_err = e.source();
                        }
                    };
                }
                // SIGTERM any still-running siblings so we exit promptly on
                // failure instead of waiting for them to finish naturally.
                // run_loop only sees `is_stopping` when it next iterates,
                // which doesn't happen while it's awaiting an idle select —
                // so the kill has to be triggered from here. After a Ctrl-C the
                // siblings are already shutting down on their SIGINT, and many
                // programs exit non-zero instead of dying by it; SIGTERM would
                // cut their cleanup short.
                if !interrupted && !ctrlc::is_cancelled() && !this.continue_on_error {
                    debug!("task {} failed, killing siblings", task.name);
                    #[cfg(unix)]
                    crate::cmd::CmdLineRunner::kill_unspared(nix::sys::signal::SIGTERM);
                    #[cfg(windows)]
                    crate::cmd::CmdLineRunner::kill_unspared();
                }
            }
            // After a Ctrl-C, a task that fails was stopped by it: many programs exit
            // non-zero on SIGINT, and a parent whose `run` entry child was interrupted
            // ends with "task sequence aborted". The run report and task history share
            // this one answer, so they never disagree about a run.
            let stopped = cancelled || (ctrlc::is_cancelled() && !panicked);
            #[cfg(unix)]
            if let Some(activity) = activity {
                use crate::task::task_history::RunStatus;
                use clx::execution::protocol::Completion;
                activity.complete(match history_status(&result, panicked, stopped).0 {
                    RunStatus::Ok => Completion::Success,
                    RunStatus::Failed => Completion::Failure,
                    RunStatus::Cached => Completion::Cached,
                    RunStatus::Skipped => Completion::Skipped,
                    RunStatus::Cancelled => Completion::Cancelled,
                });
            }
            // Provisional, for a `--timeout` that aborts this job before it records.
            // Nothing awaits between the task ending and this.
            if !abandoned && let (Some(history), Some(id)) = (&this.task_history, history_run) {
                let (status, exit_code) = history_status(&result, panicked, stopped);
                history.ended(id, status, exit_code);
            }
            // If the task executed or restored outputs and has sources defined,
            // mark it so dependents' source freshness checks are invalidated.
            // Tasks without sources always run and should not trigger invalidation.
            if let Ok(outcome) = &result {
                let mut deps = deps_for_remove.lock().await;
                deps.mark_succeeded(&task);
                if outcome.did_work && !task.sources.is_empty() {
                    deps.mark_did_work(&task);
                }
                if let Some(cache_key) = &outcome.cache_key {
                    deps.mark_cache_key(&task, cache_key.clone());
                }
            }
            if let (Some(history), Some(id)) = (&this.task_history, history_run) {
                finish_task_run(history, &task, id, &result, panicked, stopped).await;
                if this.quiet(Some(&task)) {
                    history.hide_slow(&task.name);
                }
            }
            if let (Some(report), Some(id)) = (&this.run_report, report_id) {
                let (status, exit_code) = report_status(&result, panicked, stopped);
                report.finish(id, status, exit_code);
            }
            // Close the task's span with real timing and status.
            if let (Some(t), Some(span)) = (&this.telemetry, otel_span) {
                t.end_task(span, &task, &otel_args, otel_end, &result, cancelled);
            }

            if let Some(oh) = &this.output_handler
                && oh.output(Some(&task)) == TaskOutput::KeepOrder
            {
                oh.keep_order_state.lock().unwrap().on_task_finished(&task);
            }
            if let Some(oh) = &this.output_handler
                && oh.output(Some(&task)) == TaskOutput::Summary
            {
                // An interrupted task's output may be all there is to go on;
                // one stopped because a sibling failed says nothing more.
                let outcome = match &result {
                    Ok(outcome) if outcome.attempts > 1 => SummaryOutcome::Flaky(outcome.attempts),
                    Ok(_) => SummaryOutcome::Passed,
                    Err(_) if interrupted || RUN_TIMED_OUT.load(Ordering::SeqCst) => {
                        SummaryOutcome::Failed
                    }
                    Err(_) if cancelled => SummaryOutcome::Cancelled,
                    Err(_) => SummaryOutcome::Failed,
                };
                oh.finish_summary(&task, outcome);
            }
            let mut deps = deps_for_remove.lock().await;
            if abandoned {
                deps.unmark_executed(&task);
            }
            deps.remove(&task);
            drop(deps);
            trace!("deps removed: {} {}", task.name, task.args.join(" "));
            in_flight_c.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            if interrupted {
                Ok(())
            } else {
                result.map(|_| ())
            }
        });

        Ok(())
    }

    /// Record a preparation failure through the same task-level result path as
    /// an execution failure, then release its dependency graph entry.
    async fn fail_sched_job_before_start(
        &self,
        config: &Config,
        task: Task,
        deps_for_remove: Arc<Mutex<Deps>>,
        err: jdx_err::Report,
    ) {
        let prefix = task.estyled_prefix();
        if Settings::get().verbose {
            self.eprint(&task, &prefix, &format!("{} {err:?}", style::ered("ERROR")));
        } else {
            self.eprint(&task, &prefix, &format!("{} {err}", style::ered("ERROR")));
        }
        self.add_failed_task(task.clone(), Error::get_exit_status(&err));
        if let Some(report) = &self.run_report {
            let id = report.start(&task);
            report.finish(id, TaskReportStatus::Failed, Error::get_exit_status(&err));
        }
        if !self.continue_on_error {
            #[cfg(unix)]
            crate::cmd::CmdLineRunner::kill_unspared(nix::sys::signal::SIGTERM);
            #[cfg(windows)]
            crate::cmd::CmdLineRunner::kill_unspared();
        }
        self.retire_keep_order_slot(&task);
        if let Some(oh) = &self.output_handler
            && oh.output(Some(&task)) == TaskOutput::Summary
        {
            oh.finish_summary(&task, SummaryOutcome::Failed);
        }
        // The task never started, but its failure is what stopped the run, so
        // it still gets a span; otherwise the trace's only error is the root.
        if let Some(t) = &self.telemetry {
            let args: Vec<String> = task.args.iter().map(|a| config.redact(a)).collect();
            let span = t.start_task(&task, &args, config.project_root.as_ref());
            let end_time = std::time::SystemTime::now();
            t.end_task(span, &task, &args, end_time, &Err(err), false);
        }
        let mut deps = deps_for_remove.lock().await;
        deps.mark_executed(&task);
        deps.remove(&task);
    }

    /// Retire a task's keep-order slot because it will never run.
    ///
    /// The completion path that normally does this lives inside the task's
    /// execution closure, so a task abandoned before that point would leave its
    /// slot in the buffer map. An abandoned parent's slot is an anchor, and
    /// since only the front entry may stream, everything behind it would stay
    /// buffered until the final flush.
    fn retire_keep_order_slot(&self, task: &Task) {
        if let Some(oh) = &self.output_handler
            && oh.output(Some(task)) == TaskOutput::KeepOrder
        {
            oh.keep_order_state.lock().unwrap().on_task_finished(task);
        }
    }

    async fn should_abort_while_stopping(
        this: &Self,
        task: &Task,
        deps_for_remove: &Arc<Mutex<Deps>>,
        inherited_allow_during_interruption: bool,
    ) -> bool {
        if !this.is_stopping()
            || (this.continue_on_error && !ctrlc::is_cancelled())
            || inherited_allow_during_interruption
        {
            return false;
        }
        let mut deps = deps_for_remove.lock().await;
        if deps.is_runnable_post_dep(task) {
            return false;
        }
        deps.remove(task);
        drop(deps);
        this.retire_keep_order_slot(task);
        true
    }

    // ============================================================================
    // High-level workflow methods
    // ============================================================================

    /// Prepare tasks: fetch remote tasks and create dependency graph
    /// Dependencies should already be resolved via resolve_depends() before calling this.
    async fn prepare_tasks(&mut self, config: &Arc<Config>, mut tasks: Vec<Task>) -> Result<Deps> {
        let fetcher = crate::task::task_fetcher::TaskFetcher::new(self.no_cache);
        fetcher.fetch_tasks(config, &mut tasks).await?;
        let mut tasks = Deps::new(config, tasks).await?;
        tasks.mark_ambiguous_prefixes();
        self.is_linear = tasks.is_linear();
        Ok(tasks)
    }

    /// Initialize output handler and validate tasks
    fn setup_output_and_validate(&mut self, tasks: &Deps) -> Result<()> {
        // Initialize OutputHandler AFTER is_linear is determined
        let output_config = crate::task::task_output_handler::OutputHandlerConfig {
            output: self.output,
            silent: self.silent,
            quiet: self.quiet,
            raw: self.raw,
            is_linear: self.is_linear,
            jobs: self.jobs,
        };
        self.output_handler = Some(OutputHandler::new(output_config));

        // Spawn the timed-output printer if any task resolves to the Timed style
        // (run-wide default OR a per-task `output = "timed"` override).
        let any_timed = tasks
            .all()
            .any(|task| self.output(Some(task)) == TaskOutput::Timed);
        if any_timed {
            let timed_outputs = self.output_handler.as_ref().unwrap().timed_outputs.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(100));
                loop {
                    {
                        let mut outputs = timed_outputs.lock().unwrap();
                        for (prefix, out) in outputs.clone() {
                            let (time, lines) = out;
                            if time.elapsed().unwrap().as_secs() >= 1 {
                                for line in lines {
                                    if console::colors_enabled() {
                                        prefix_println!(prefix, "{line}\x1b[0m");
                                    } else {
                                        prefix_println!(prefix, "{line}");
                                    }
                                }
                                outputs.shift_remove(&prefix);
                            }
                        }
                    }
                    interval.tick().await;
                }
            });
        }

        // Validate and initialize task output. In creation order: keep-order
        // hands out its output slots here, and the same order is used for the
        // tasks a run entry injects later, so the two agree by construction.
        for task in tasks.all_in_creation_order() {
            self.validate_task(task)?;
            self.output_handler.as_mut().unwrap().init_task(task);
        }
        // Each shard of a CI matrix would otherwise run everything. A task a `run` entry
        // starts is not in the graph yet, so this can only warn.
        if let Some(shard) = &self.shard
            && !tasks.all().any(|task| !task.shard.is_empty())
        {
            warn!(
                "--shard {shard}: no task of this run lists `shard` files, so every task runs in full"
            );
        }

        Ok(())
    }

    /// The Git revisions `--affected` compares.
    fn affected_revisions(&self) -> crate::task::workspace::git::WorkspaceGitRevisions {
        crate::task::workspace::git::WorkspaceGitRevisions::resolve(
            self.affected_base.as_deref(),
            self.affected_head.as_deref(),
            crate::task::workspace::git::AffectedSources {
                committed: self.affected_committed,
                uncommitted: self.affected_uncommitted,
                untracked: self.affected_untracked,
            },
        )
    }

    /// Create TaskExecutor after tool installation to ensure caches are populated
    fn setup_executor(&mut self) -> Result<()> {
        let executor_config = crate::task::task_executor::TaskExecutorConfig {
            force: self.force,
            cd: self.cd.clone(),
            shell: self.shell.clone(),
            tool: self.tool.clone(),
            timings: self.timings,
            no_timings: self.no_timings,
            continue_on_error: self.continue_on_error,
            dry_run: self.dry_run,
            skip_deps: self.skip_deps,
            task_cache: self.task_cache,
            task_cache_explain: self.task_cache_explain,
            task_cache_explain_json: self.task_cache_explain_json,
            lock_timeout: match &self.lock_timeout {
                Some(value) => Some(duration::parse_duration(value)?),
                None => Settings::get().task_lock_timeout_duration(),
            },
            secrets_file_dir: self.tmpdir.join("secrets"),
            secrets_denied: self.secrets_denied,
            cli_secrets: self.cli_secrets.take(),
            affected: self.affected.then(|| self.affected_revisions()),
            shard: self.shard.as_deref().map(str::parse).transpose()?,
            retry: self.retry,
            sandbox: crate::sandbox::SandboxConfig::from_settings_and_cli(
                &Settings::get().sandbox,
                self.deny_all,
                crate::sandbox::SandboxConfig {
                    deny_read: self.deny_read,
                    deny_write: self.deny_write,
                    deny_net: self.deny_net,
                    deny_unix: self.deny_unix,
                    deny_env: self.deny_env,
                    deny_process: false,
                    deny_temp_write: false,
                    deny_temp_read: false,
                    allow_read: self.allow_read.clone(),
                    allow_write: self.allow_write.clone(),
                    allow_list_dirs: vec![],
                    allow_net: self.allow_net.clone(),
                    allow_connect_port: vec![],
                    allow_unix: self.allow_unix.clone(),
                    allow_env: self.allow_env.clone(),
                    pass_through_env: vec![],
                    cache_env: vec![],
                    symlinked_allow_paths: vec![],
                },
            ),
        };
        self.executor = Some(crate::task::task_executor::TaskExecutor::new(
            self.context_builder.clone(),
            self.output_handler.clone().unwrap(),
            executor_config,
        ));

        Ok(())
    }

    /// Collect and install all tools needed by tasks
    async fn install_task_tools(
        &self,
        config: &mut Arc<Config>,
        tasks: &Deps,
        previewed_tools: &[ToolVersion],
    ) -> Result<()> {
        let installer = crate::task::task_tool_installer::TaskToolInstaller::new(
            &self.context_builder,
            &self.tool,
        );
        installer
            .install_tools(config, tasks, self.dry_run, previewed_tools)
            .await
    }

    // ============================================================================
    // Helper methods
    // ============================================================================

    fn eprint(&self, task: &Task, prefix: &str, line: &str) {
        self.output_handler
            .as_ref()
            .unwrap()
            .eprint(task, prefix, line);
    }

    fn output(&self, task: Option<&Task>) -> TaskOutput {
        self.output_handler.as_ref().unwrap().output(task)
    }

    fn jobs(&self) -> usize {
        self.output_handler.as_ref().unwrap().jobs()
    }

    fn is_stopping(&self) -> bool {
        ctrlc::is_cancelled()
            || self
                .executor
                .as_ref()
                .map(|e| e.is_stopping())
                .unwrap_or(false)
    }

    fn is_interrupted(&self) -> bool {
        ctrlc::is_cancelled()
            || self
                .executor
                .as_ref()
                .map(|e| e.is_interrupted())
                .unwrap_or(false)
    }

    fn mark_interrupted(&self) {
        if let Some(executor) = &self.executor {
            executor.mark_interrupted();
        }
    }

    async fn run_task_sched(
        &self,
        ctx: TaskRunContext<'_>,
    ) -> Result<crate::task::task_executor::TaskRunOutcome> {
        let executor = self
            .executor
            .as_ref()
            .expect("executor must be initialized before running tasks");
        // Boxed because a debug build holds several copies of an inline future on the stack.
        Box::pin(executor.run_task_sched(ctx)).await
    }

    /// Record a failed task, returning whether the run was already stopping
    /// because of an earlier failure. See [`TaskExecutor::add_failed_task`].
    fn add_failed_task(&self, task: Task, status: Option<i32>) -> bool {
        self.executor
            .as_ref()
            .is_some_and(|executor| executor.add_failed_task(task, status))
    }

    fn validate_task(&self, task: &Task) -> Result<()> {
        use crate::file;
        use crate::ui;
        if self.task_cache.enabled() && task.cache.as_ref().is_some_and(|cache| cache.enabled) {
            Settings::get().ensure_experimental(mise_config::experimental::TASK_CACHE.what)?;
        }
        if task.rust_cache.as_ref().is_some_and(|cache| cache.enabled) {
            deprecated_at!(
                "2026.8.14",
                "2027.8.14",
                "task.rust_cache",
                "`rust_cache` no longer enables Rust action caching in mise; remove it and run Cargo through mbx instead: https://mr-boxington.jdx.dev/getting-started"
            );
        }
        if !task.pass_through_env.is_empty() {
            Settings::get()
                .ensure_experimental(mise_config::experimental::TASK_PASS_THROUGH_ENV.what)?;
        }
        if self.shard.is_some() || !task.shard.is_empty() {
            Settings::get().ensure_experimental(mise_config::experimental::TASK_SHARD.what)?;
        }
        if self.retry.is_some() || task.retry.is_some_and(|retry| retry > 0) {
            Settings::get().ensure_experimental(mise_config::experimental::TASK_RETRY.what)?;
        }
        if let Some(path) = &task.file
            && path.exists()
            && !file::is_executable(path)
        {
            let dp = crate::file::display_path(path);
            // Only offer the fix where accepting it can change the answer. `make_executable` is a
            // no-op on Windows, so the prompt would take a "yes" and then fail anyway; the same
            // reasoning already keeps `make_task_executable` from running there.
            if cfg!(windows) {
                bail!(
                    "`{dp}` is not executable. {}",
                    file::make_executable_hint(path)
                )
            }
            let msg = format!("Script `{dp}` is not executable. Make it executable?");
            if ui::confirm(msg)?.is_yes() {
                file::make_executable(path)?;
            } else {
                bail!(
                    "`{dp}` is not executable. {}",
                    file::make_executable_hint(path)
                )
            }
        }
        Ok(())
    }

    /// Have the summary of this run say where its time went, and which tasks were
    /// slower than usual.
    #[cfg(unix)]
    fn explain_when_done(&self) {
        use mise_ui::run_summary;
        let slow = self
            .task_history
            .as_ref()
            .map(|history| history.take_slow());
        run_summary::request(
            slow.unwrap_or_default()
                .into_iter()
                .take(3)
                .map(|run| {
                    let ms = |ms| mise_util::time::format_duration(Duration::from_millis(ms));
                    run_summary::line(
                        "slower",
                        &format!(
                            "{}  {}, usually {}",
                            run.task,
                            ms(run.duration_ms),
                            ms(run.usual_ms)
                        ),
                    )
                })
                .collect(),
        );
    }

    fn timings(&self) -> bool {
        !self.quiet(None) && !self.no_timings
    }

    fn display_task_cache_stats(&self) {
        let stats = *self
            .executor
            .as_ref()
            .expect("executor must be initialized before displaying cache stats")
            .cache_stats
            .lock()
            .unwrap();
        let lookups = stats.hits.saturating_add(stats.misses);
        if lookups == 0 {
            safe_eprintln!("Task cache: no lookups");
            return;
        }
        let hit_rate = stats.hits.saturating_mul(100) / lookups;
        safe_eprintln!(
            "Task cache: {}/{} hits ({}%), {} restored, {} saved",
            stats.hits,
            lookups,
            hit_rate,
            ByteSize::b(stats.restored_bytes).display().iec(),
            crate::ui::time::format_duration(stats.time_saved),
        );
    }

    fn quiet(&self, task: Option<&Task>) -> bool {
        self.output_handler.as_ref().unwrap().quiet(task)
    }
}

/// Note a task's start for `mise tasks history`. A task with nothing to run, such as one that
/// only names dependencies, is not recorded: its duration is only the wait for them.
fn start_task_run(
    history: &crate::task::task_history::TaskHistory,
    task: &Task,
    env_resolved: Arc<std::sync::atomic::AtomicBool>,
) -> Option<crate::task::task_history::PendingRunId> {
    if !has_task_body(task) {
        return None;
    }
    Some(history.start(&task.name, task.args.clone(), env_resolved))
}

fn has_task_body(task: &Task) -> bool {
    task.file.is_some() || !task.run().is_empty()
}

/// Task arguments as history stores them: URL credentials and registered secrets removed, as
/// terminal output does, both found in the argument as written.
fn history_args(task: &Task) -> Vec<String> {
    task.args.iter().map(|a| history_arg(a)).collect()
}

fn history_arg(arg: &str) -> String {
    mise_util::redactions::redact_output_in_arg(arg)
}

/// Record how a started task ended.
async fn finish_task_run(
    history: &Arc<crate::task::task_history::TaskHistory>,
    task: &Task,
    id: crate::task::task_history::PendingRunId,
    result: &Result<crate::task::task_executor::TaskRunOutcome>,
    panicked: bool,
    cancelled: bool,
) {
    let (status, exit_code) = history_status(result, panicked, cancelled);
    // Redacted again now that the task's own env has registered its secrets.
    let args = history_args(task);
    let history = history.clone();
    // The write takes a file lock, so it stays off the async workers.
    if let Err(err) =
        tokio::task::spawn_blocking(move || history.finish(id, args, status, exit_code)).await
    {
        debug!("task history: {err}");
    }
}

/// How a finished task job appears in task history.
fn history_status(
    result: &Result<crate::task::task_executor::TaskRunOutcome>,
    panicked: bool,
    cancelled: bool,
) -> (crate::task::task_history::RunStatus, Option<i32>) {
    use crate::task::task_history::RunStatus;
    match result {
        Ok(outcome) if outcome.restored => (RunStatus::Cached, None),
        Ok(outcome) if outcome.did_work => (RunStatus::Ok, Some(0)),
        Ok(_) => (RunStatus::Skipped, None),
        Err(_) if panicked => (RunStatus::Failed, Some(1)),
        Err(err) if cancelled => (RunStatus::Cancelled, Error::get_exit_status(err)),
        Err(err) => (RunStatus::Failed, Error::get_exit_status(err)),
    }
}

/// Whether the task was abandoned before it started, so the run never reached it. A
/// Ctrl-C that ends the wait for a busy cache input command says so with a different
/// error than one that ends the wait for the task's own command.
fn never_started(err: &jdx_err::Report) -> bool {
    Error::is_task_interrupted_before_start(err)
        || (ctrlc::is_cancelled() && Error::is_stopped_before_start(err))
}

/// How a finished task job appears in the run report.
fn report_status(
    result: &Result<crate::task::task_executor::TaskRunOutcome>,
    panicked: bool,
    cancelled: bool,
) -> (TaskReportStatus, Option<i32>) {
    match result {
        Ok(outcome) if outcome.restored => (TaskReportStatus::Cached, None),
        Ok(outcome) if !outcome.did_work => (TaskReportStatus::Skipped, None),
        Ok(_) => (TaskReportStatus::Passed, Some(0)),
        // Abandoned before it started: the run never reached it.
        Err(err) if never_started(err) => (TaskReportStatus::NotRun, None),
        Err(err) => {
            let exit_code = if panicked {
                Some(1)
            } else {
                Error::get_exit_status(err)
            };
            let status = if cancelled {
                TaskReportStatus::Cancelled
            } else {
                TaskReportStatus::Failed
            };
            (status, exit_code)
        }
    }
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        message
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.as_str()
    } else {
        "unknown panic payload"
    }
}

fn display_task_help(task: &Task) -> Result<()> {
    let name = if task.display_name.is_empty() {
        &task.name
    } else {
        &task.display_name
    };
    info::inline_section("Task", name)?;
    if !task.aliases.is_empty() {
        info::inline_section("Aliases", task.aliases.join(", "))?;
    }
    if !task.description.is_empty() {
        info::inline_section("Description", &task.description)?;
    }
    info::inline_section(
        "Source",
        task.config_sources().iter().map(display_path).join(", "),
    )?;
    if !task.depends.is_empty() {
        info::inline_section("Depends on", task.depends.iter().join(", "))?;
    }
    let run = task.run();
    if !run.is_empty() {
        info::section("Run", run.iter().map(|e| e.to_string()).join("\n"))?;
    }
    miseprintln!();
    miseprintln!("This task does not accept any arguments.");
    let hint = if task.file.is_some() {
        "To define arguments, add #USAGE comments to the script file."
    } else {
        "To define arguments, add a `usage` field to the task definition in the config file."
    };
    miseprintln!("{hint}");
    miseprintln!("See https://mise.jdx.dev/tasks/task-configuration.html for more information.");
    Ok(())
}

/// Whether the task's usage spec takes `-h`/`--help` in `args` as a request for help.
///
/// Asks usage's parser rather than scanning the words, so a spec that disables help, a declared
/// flag named `-h`, and a flag's value are all kept as the arguments they are. Only the words are
/// read: no `choices run=` command runs, and environment values and defaults are not checked.
fn asks_for_help(spec: &usage::Spec, task_name: &str, args: &[String]) -> bool {
    use usage::parse::{Parser, TokenRole};
    let argv = once(task_name.to_string())
        .chain(args.iter().cloned())
        .collect_vec();
    let tokens = match Parser::new(spec)
        .without_running_commands()
        .explain_refused(&argv)
    {
        Ok(out) => out.tokens,
        Err(tokens) => tokens,
    };
    tokens
        .iter()
        .flat_map(|token| &token.roles)
        .any(|role| matches!(role, TokenRole::Builtin { spelling } if spelling == "-h" || spelling == "--help"))
}

fn render_usage_help(spec: &usage::Spec, args: &[String]) -> String {
    let cmd = usage_command_for_args(spec, args);
    let style = if console::colors_enabled() {
        usage::docs::cli::Style::COLOURED
    } else {
        usage::docs::cli::Style::PLAIN
    };
    usage::docs::cli::render_help_styled(spec, cmd, true, style)
}

/// Whether `args`, a task's arguments as parsed, ask for the task's help.
pub(crate) fn is_task_help(args: &[String]) -> bool {
    unescape_task_args(args)
        .iter()
        .any(|arg| arg == "--help" || arg == "-h")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// History matches a secret that is a whole URL in the argument as
    /// written, before its query token is marked.
    #[test]
    fn history_hides_an_argument_that_is_a_registered_url() {
        let url = "https://history-host-3b9a.example/private?token=T&path=HIDDEN";
        {
            let mut redactor = mise_util::redactions::GLOBAL_REDACTOR.lock().unwrap();
            *redactor = redactor.with_additional([url.to_string()]);
        }
        assert_eq!(history_arg(url), "[redacted]");
        assert_eq!(
            history_arg("https://other.example/x?token=T&ref=main"),
            "https://other.example/x?token=[redacted]&ref=main"
        );
    }

    #[test]
    fn test_panic_payload_message_from_static_str() {
        let payload: Box<dyn std::any::Any + Send> = Box::new("panic message");
        assert_eq!(panic_payload_message(&*payload), "panic message");
    }

    #[test]
    fn test_panic_payload_message_from_string() {
        let payload: Box<dyn std::any::Any + Send> = Box::new(String::from("panic message"));
        assert_eq!(panic_payload_message(&*payload), "panic message");
    }

    #[test]
    fn test_panic_payload_message_from_unknown_payload() {
        let payload: Box<dyn std::any::Any + Send> = Box::new(123usize);
        assert_eq!(panic_payload_message(&*payload), "unknown panic payload");
    }

    #[test]
    fn affected_patterns_expand_across_projects_and_preserve_arguments() {
        assert_eq!(
            affected_task_args(&[
                "build".into(),
                "--release".into(),
                ":::".into(),
                "//apps/...:test".into(),
                "unit".into(),
                ":::".into(),
                "node:@scope/app#lint".into(),
            ]),
            vec![
                "//...:build",
                "--release",
                ":::",
                "//apps/...:test",
                "unit",
                ":::",
                "node:@scope/app#lint",
            ]
        );
    }

    #[test]
    fn affected_paths_escape_terminal_control_characters() {
        assert_eq!(
            display_affected_path(std::path::Path::new("src/\x1b[2J\nfile.rs")),
            r"src/\u{1b}[2J\nfile.rs"
        );
        assert_eq!(
            display_affected_text("//app:\x1b]8;;https://example.com\x1b\\build"),
            r"//app:\u{1b}]8;;https://example.com\u{1b}\\build"
        );
    }
}
