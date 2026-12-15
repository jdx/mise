use crate::args::{BackendArg, ToolArg};
use crate::config::config_file::mise_toml::EnvList;
use crate::config::env_directive::{
    EnvDirective, EnvResolveOptions, EnvResults, Rendered, ToolsFilter,
};
use crate::config::{self, Config, SettingsExt};
use crate::path_env::PathEnv;
use crate::task::task_script_parser::TaskScriptParser;
use crate::tera::{TeraEngine, contains_template_syntax, get_tera, render_str};
use crate::ui::tree::TreeItem;
use crate::{dirs, env, file};
use console::{measure_text_width, truncate_str};
use eyre::{Result, WrapErr, bail, eyre};
use globset::{GlobBuilder, GlobMatcher};
use indexmap::IndexMap;
use itertools::Itertools;
use petgraph::prelude::*;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::{Debug, Display, Formatter};
use std::hash::{Hash, Hasher};
use std::iter::once;
use std::path::{Path, PathBuf};
use std::sync::LazyLock as Lazy;
use std::sync::{Arc, Weak};
use std::{ffi, fmt, path};
use xx::regex;

static TASK_VARS_CACHE: Lazy<std::sync::Mutex<IndexMap<PathBuf, IndexMap<String, String>>>> =
    Lazy::new(|| std::sync::Mutex::new(IndexMap::new()));

static TASK_ENV_CACHE: Lazy<std::sync::Mutex<IndexMap<PathBuf, EnvMap>>> =
    Lazy::new(|| std::sync::Mutex::new(IndexMap::new()));

pub(crate) fn reset() {
    TASK_VARS_CACHE.lock().unwrap().clear();
    TASK_ENV_CACHE.lock().unwrap().clear();
}

/// Type alias for tracking failed tasks with their exit codes
pub(crate) type FailedTasks = Arc<std::sync::Mutex<Vec<(Task, Option<i32>)>>>;

pub mod builtin_shell;
mod deps;
pub mod run_report;
pub mod task_affected;
pub mod task_cache;
mod task_cache_audit;
pub(crate) mod task_cache_sandbox;
mod task_cache_store;
pub(crate) mod task_confirm;
pub mod task_context_builder;
mod task_dep;
pub mod task_executor;
pub mod task_fetcher;
pub(crate) mod task_file_providers;
pub mod task_helpers;
pub mod task_history;
pub mod task_list;
mod task_load_context;
pub mod task_lock;
pub mod task_matrix;
pub mod task_output;
pub mod task_output_handler;
pub mod task_plan;
pub mod task_remote_exec;
pub mod task_results_display;
pub mod task_run_log;
pub mod task_scheduler;
mod task_script_parser;
pub mod task_shard;
pub mod task_source_checker;
mod task_source_gitignore;
pub(crate) mod task_sources;
pub(crate) mod task_template;
pub mod task_tool_installer;
pub(crate) mod task_tool_scope;
// Some graph traversal APIs are currently consumed only by tests and follow-up
// workspace-task features.
#[allow(dead_code)]
pub mod workspace;

pub(crate) use task_cache::TaskCacheOutput;
pub use task_cache::{TaskArtifactCache, TaskCacheConfig, TaskCacheMode};
pub(crate) use task_cache_audit::TaskCacheAudit;
pub(crate) use task_confirm::TaskConfirm;
pub use task_load_context::{TaskLoadContext, expand_colon_task_syntax, is_workspace_project_task};
pub(crate) use task_load_context::{expand_colon_task_syntax_in, monorepo_scope};
pub use task_output::{TaskOutput, TaskOutputExt};
pub use task_script_parser::{has_any_args_defined, has_any_usage_spec};
pub use task_source_gitignore::is_gitignore_entry;
pub(crate) use task_template::TaskTemplate;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
#[doc(hidden)]
pub enum TaskRunPhase {
    #[default]
    Normal,
    Post,
    /// A script of a `{ parallel = [...] }` run entry, run as a hidden copy of its task.
    Script,
}

/// Takes the output a `{ parallel = [...] }` script printed, for its task's cache entry.
#[derive(Clone)]
pub(crate) struct ParallelOutputSink(
    pub Arc<dyn Fn(Vec<task_cache::TaskCacheOutput>) + Send + Sync>,
);

impl std::fmt::Debug for ParallelOutputSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ParallelOutputSink")
    }
}

/// What a `{ parallel = [...] }` script takes from its task, which runs it as a hidden copy
/// of itself.
///
/// The task owns its temp and output directories. A script holds them only while it runs,
/// by upgrading these references, so they outlive a script still running when a failing one
/// makes the task return early, and copies of the script kept for output keep nothing alive.
#[derive(Debug, Clone, Default)]
pub(crate) struct ParallelParent {
    /// The outputs of the task's cached dependencies, which the script's cache sandbox lets it
    /// read. The script has no dependencies of its own to find them from.
    pub dependency_outputs: Vec<PathBuf>,
    /// Under `cache.sandbox`, the task's temp directory, which the script gets as `TMPDIR` so
    /// it shares files with the task's other run entries.
    pub sandbox_tmp: Option<Weak<tempfile::TempDir>>,
    /// Under `cache.sandbox`, the output directories the task created for its scripts. The
    /// empty ones are removed once the task and every running script have let go of them.
    pub created_output_dirs: Option<Weak<task_cache_sandbox::CreatedDirs>>,
    /// When the task's run is cached, adds what the script printed to the task's cache entry,
    /// so that a cache hit replays it too.
    pub output_sink: Option<ParallelOutputSink>,
    /// The task's source baseline, which `task_source_files(only_changed=true)` measures
    /// against. The script writes none of its own: the task's is advanced when it succeeds.
    pub source_baseline: Option<PathBuf>,
    /// What `--secrets` or `--secrets-all` granted the task. The script is part of the task,
    /// so it receives the same grant, which its generated name would not find.
    pub cli_grant: Option<crate::secrets::SecretGrant>,
    /// Under `mise run --shard`, the slice the task chose. The script runs that slice rather
    /// than looking for the files again. Behind an `Arc`, as every `Task` carries this field.
    pub shard_slice: Option<Arc<(task_shard::Shard, Vec<String>)>>,
}

pub(crate) struct ResolvedTaskDependencies {
    pub depends: Vec<Task>,
    pub wait_for: Vec<Task>,
    pub depends_post: Vec<Task>,
}

impl Task {
    pub(crate) fn with_run_phase(mut self, phase: TaskRunPhase) -> Self {
        self.run_phase = phase;
        self
    }

    /// Whether this is the occurrence that runs as another task's `depends_post`.
    pub fn is_post_dependency(&self) -> bool {
        self.run_phase == TaskRunPhase::Post
    }

    pub fn graph_display_name(&self) -> String {
        match self.run_phase {
            TaskRunPhase::Normal | TaskRunPhase::Script => self.display_name.clone(),
            TaskRunPhase::Post => format!("{} (post)", self.display_name),
        }
    }
}

use crate::config::config_file::ConfigFile;
use crate::env_diff::EnvMap;
use crate::file::display_path;
use crate::fuzzy::{FuzzyMatcher, FuzzyPattern};
use crate::toolset::{ToolRequest, ToolSource, ToolVersionOptions, Toolset};
use crate::ui::style;
pub(crate) use deps::task_key;
pub use deps::{
    Deps, TaskCompletionState, TaskCycleError, TaskDependencyState, TaskEdgeKind, TaskKey,
};
use task_dep::{TaskDep, TaskDepExt};
use task_sources::TaskOutputs;
pub use task_sources::{RawOutputTemplates, TaskOutputsExt};

pub use mise_config::task::{
    NamedLock, RunEntry, Silent, TaskDaemons, TaskDecl, TaskLock, TaskRustCacheConfig,
    TaskToolValue, TaskToolValueMap, TaskWatchOptions,
};

/// Turning a task's tool declaration into a request, and rendering its templates, needs mise's
/// backends and tera engine, so it lives here rather than on the type in mise-config.
pub(crate) trait TaskToolValueExt {
    fn to_tool_arg(&self, tool: &str) -> Result<ToolArg>;
    fn has_template(&self) -> bool;
    fn render_templates(&mut self, tera: &mut TeraEngine, context: &tera::Context) -> Result<()>;
}

/// What a run adds to a task's template context beyond [`Task::tera_ctx`], which only knows the
/// config's own toolset and vars.
#[derive(Debug, Clone, Default)]
pub(crate) struct TaskTemplateExtras {
    /// Vars resolved from the task's own config hierarchy (monorepo tasks).
    pub(crate) vars: Option<IndexMap<String, String>>,
    /// The `tools` map of the toolset the task runs with, which includes the task's own
    /// `tools`.
    pub(crate) tools: Option<Arc<HashMap<String, crate::toolset::ToolInfos>>>,
}

/// `future`, a render of a task's templates, in that task's scope: a task only the operator wrote
/// ([`Task::is_operators`]) keeps `env` and `vars` for its templates in safe mode, in its
/// metadata, its `run` scripts and its usage spec alike. Any other task's templates lose them,
/// even when it renders inside the trusted scope of the operator's work, such as one of their
/// tasks or tools. Boxed: held inline, the scope nests the render's future in that of every
/// caller, which then takes too deep a layout for the compiler to build.
fn in_task_template_scope<'a, T: 'a>(
    operators: bool,
    future: impl std::future::Future<Output = T> + Send + 'a,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>> {
    Box::pin(crate::tera::with_templates_trusted(
        operators,
        Box::pin(future),
    ))
}

fn task_tool_value_has_template(value: &toml::Value) -> bool {
    match value {
        toml::Value::String(value) => contains_template_syntax(value),
        toml::Value::Array(values) => values.iter().any(task_tool_value_has_template),
        toml::Value::Table(values) => values.values().any(task_tool_value_has_template),
        _ => false,
    }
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
                        .map_err(|err| eyre!(err))?;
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
        use crate::config::config_file::mise_toml::{render_option_for_backend, shield_raw_blocks};

        /// `for_backend`: the option is rendered again by the backend.
        fn render_value(
            value: &mut toml::Value,
            tera: &mut TeraEngine,
            context: &tera::Context,
            for_backend: bool,
        ) -> Result<()> {
            match value {
                // Backends render tool options again at install time: a raw block's body is
                // code for that render, and what this render substituted (an env var, a
                // command's output) stays data there, as for `[tools]` options.
                toml::Value::String(value) if contains_template_syntax(value) && for_backend => {
                    *value = render_option_for_backend(shield_raw_blocks(value), |shielded| {
                        Ok(render_str(tera, shielded, context)?)
                    })?;
                }
                toml::Value::String(value) if contains_template_syntax(value) => {
                    *value = render_str(tera, value, context)?;
                }
                toml::Value::Array(values) => {
                    for value in values {
                        if task_tool_value_has_template(value) {
                            render_value(value, tera, context, for_backend)?;
                        }
                    }
                }
                toml::Value::Table(values) => {
                    for (_, value) in values.iter_mut() {
                        if task_tool_value_has_template(value) {
                            render_value(value, tera, context, for_backend)?;
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        }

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
                        // A typed core option (`install_env`, `lazy_bins`, ...) is read as this
                        // render leaves it, as it is for `[tools]`: nothing renders it again to
                        // undo an escape.
                        let for_backend = !ToolVersionOptions::is_typed_core_option(key);
                        render_value(value, tera, context, for_backend)
                            .wrap_err_with(|| format!("in tool option {key}"))?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Rendering a run entry's templates needs mise's tera engine, so it lives here rather than on
/// the type in mise-config.
pub(crate) trait RunEntryExt {
    fn render(&self, tera: &mut TeraEngine, tera_ctx: &tera::Context) -> crate::Result<RunEntry>;
    fn has_tera_template(&self) -> bool;
}

impl RunEntryExt for RunEntry {
    fn render(&self, tera: &mut TeraEngine, tera_ctx: &tera::Context) -> crate::Result<Self> {
        match self {
            // Each parallel script renders in the copy of the task that runs it, as a script
            // entry does in the task itself, so the entry is not rendered here.
            RunEntry::Script(_) | RunEntry::Parallel { .. } => Ok(self.clone()),
            RunEntry::SingleTask { task, args, env } => {
                let task = if contains_template_syntax(task) {
                    render_str(tera, task, tera_ctx)?
                } else {
                    task.clone()
                };
                let args = args
                    .iter()
                    .map(|a| {
                        if contains_template_syntax(a) {
                            render_str(tera, a, tera_ctx)
                        } else {
                            Ok(a.clone())
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let env = env
                    .iter()
                    .map(|(k, v)| {
                        Ok((
                            k.clone(),
                            if contains_template_syntax(v) {
                                render_str(tera, v, tera_ctx)?
                            } else {
                                v.clone()
                            },
                        ))
                    })
                    .collect::<Result<IndexMap<_, _>, tera::Error>>()?;
                Ok(RunEntry::SingleTask { task, args, env })
            }
            RunEntry::TaskGroup { tasks } => {
                let tasks = tasks
                    .iter()
                    .map(|t| {
                        if contains_template_syntax(t) {
                            render_str(tera, t, tera_ctx)
                        } else {
                            Ok(t.clone())
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(RunEntry::TaskGroup { tasks })
            }
        }
    }

    fn has_tera_template(&self) -> bool {
        match self {
            RunEntry::Script(_) | RunEntry::Parallel { .. } => false,
            RunEntry::SingleTask { task, args, env } => {
                contains_template_syntax(task)
                    || args.iter().any(|a| contains_template_syntax(a))
                    || env.values().any(|v| contains_template_syntax(v))
            }
            RunEntry::TaskGroup { tasks } => tasks.iter().any(|t| contains_template_syntax(t)),
        }
    }
}

/// Boolean fields present in a structured TOML task definition.
///
/// `Task` keeps resolved booleans for runtime use, but an overlay also needs to
/// distinguish an omitted field from an explicit `false`.
#[derive(Debug, Clone, Default)]
pub(crate) struct TaskTomlBoolPresence {
    hide: bool,
    raw: bool,
    raw_args: bool,
    interactive: bool,
    quiet: bool,
    silent: bool,
}

#[derive(Debug, Clone)]
pub struct Task {
    /// Internal execution occurrence. A task referenced as both a regular and
    /// post dependency must run once in each phase.
    pub(crate) run_phase: TaskRunPhase,
    /// For a `{ parallel = [...] }` script ([`TaskRunPhase::Script`]): what it takes from its
    /// task rather than working out itself. Boxed: every `Task` carries it, most of them
    /// empty, and nested task runs hold enough tasks on the stack to overflow it otherwise.
    pub(crate) parallel_parent: Box<ParallelParent>,
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub aliases: Vec<String>,
    /// What kind of task this is, such as `test` or `lint`; `--tag` selects tasks by them.
    pub tags: Vec<String>,
    pub config_source: PathBuf,
    /// Additional files that contributed to this task's definition.
    ///
    /// The primary definition remains in `config_source`; this contains task
    /// templates, workspace defaults, and metadata overlays merged into it.
    pub additional_config_sources: Vec<PathBuf>,
    pub cf: Option<Arc<dyn ConfigFile>>,
    pub config_root: Option<PathBuf>,
    pub confirm: Option<TaskConfirm>,
    pub depends: Vec<TaskDep>,
    /// Project daemons that must be running and ready before this task's body
    /// starts. Skipped along with dependencies under `--skip-deps`.
    pub daemons: Option<TaskDaemons>,
    /// [experimental] Secret keys this task receives when it starts. Dependencies and
    /// subtasks get only their own lists.
    pub secrets: Option<crate::secrets::TaskSecrets>,
    /// The `git::` or `oci::` include this task was loaded through, if any.
    pub(crate) remote_include: Option<String>,
    /// The task's own env values that use `{{ secrets.X }}`, recorded when the config is
    /// loaded. They are not rendered with the rest of the env: the executor renders them just
    /// before spawn. Env that arrives later (dependency and run-entry env) is never recorded,
    /// so it cannot become a grant.
    pub(crate) late_secret_env: Vec<crate::secrets::LateSecretEnv>,
    pub depends_post: Vec<TaskDep>,
    pub wait_for: Vec<TaskDep>,
    pub env: EnvList,
    pub vars: EnvList,
    /// Env vars inherited from parent tasks at runtime (not used for task identity/deduplication)
    pub inherited_env: EnvList,
    /// Env directives contributed by a `[tasks.<name>]` TOML block that overlays
    /// this (file) task. Each entry keeps the config path of the overlay source
    /// so path-based directives like `_.file = ".env"` resolve relative to the
    /// TOML file, not the file task's script path. Populated by
    /// [`Task::merge_toml_overlay`]; empty otherwise.
    pub overlay_env: Vec<(EnvDirective, PathBuf)>,
    /// Vars contributed by a `[tasks.<name>]` TOML overlay; same path-preservation
    /// as `overlay_env`.
    pub overlay_vars: Vec<(EnvDirective, PathBuf)>,
    /// Boolean fields explicitly present in a structured TOML task definition.
    pub(crate) toml_bool_presence: TaskTomlBoolPresence,
    pub dir: Option<String>,
    /// `dir` is the output of a template render, not a template.
    ///
    /// `dir` is rendered once, when the task loads. What that pass substitutes (`{{ cwd }}`, an
    /// env value, `exec()` output) is data: a path that contains `{{ ... }}` is still a path, and
    /// rendering it again would run an `exec()` that came in as a directory name. Unset while
    /// `dir` is as written, which includes a template that failed to render.
    pub(crate) dir_rendered: bool,
    pub hide: bool,
    pub global: bool,
    pub raw: bool,
    /// When true, mise does not parse arguments to the task at all:
    /// the usage spec parser is bypassed and `--help`/`-h` are passed through
    /// to the underlying command instead of being intercepted by mise.
    /// Useful when the task is a thin proxy for a tool that already has its
    /// own argument parser (e.g. `next build`, Django manage.py, argparse).
    pub raw_args: bool,
    pub interactive: bool,
    pub sources: Vec<String>,
    /// [experimental] The files `mise run --shard` splits between shards; see `task_shard`.
    pub shard: Vec<String>,
    /// Original unrendered source templates, preserved so they can be
    /// re-rendered once task usage arguments are available.
    pub raw_sources: Option<Vec<String>>,
    /// Effective environment for deferred source/output path templates.
    pub(crate) raw_path_env: Option<BTreeMap<String, String>>,
    /// The template context the task's templates rendered with as it loaded. A caller that
    /// runs no command renders the templates deferred until the arguments are known with it,
    /// rather than evaluate the task's `vars` and `env` a second time.
    pub(crate) loaded_tera_ctx: Option<Arc<tera::Context>>,
    /// The dependencies left as they were written because they call `exec()` where no command
    /// runs ([`crate::tera::without_exec`]). They name no task to look up.
    pub(crate) exec_refused_deps: Vec<TaskDep>,
    pub watch: Option<TaskWatchOptions>,
    pub outputs: TaskOutputs,
    /// Experimental local artifact cache configuration.
    pub cache: Option<TaskCacheConfig>,
    /// Deprecated compatibility field; enabled values emit an mbx migration warning.
    pub rust_cache: Option<TaskRustCacheConfig>,
    pub raw_outputs: RawOutputTemplates,
    pub shell: Option<String>,
    pub quiet: bool,
    pub silent: Silent,
    /// Per-task output *style* override (prefix/interleave/keep-order/…).
    /// Orthogonal to `quiet`/`silent` verbosity; see [`TaskOutput`].
    pub output: Option<TaskOutput>,
    pub tools: IndexMap<String, TaskToolValue>,
    /// The project tools the task runs with, besides its own `tools`; `None` for all of them.
    /// See `task_tool_scope`.
    pub enable_tools: Option<Vec<String>>,
    /// [experimental] Tool versions to run the task with, one run per combination.
    pub matrix: IndexMap<String, Vec<String>>,
    /// The combination of `matrix` versions this copy of the task runs with, set on the
    /// copies [`Task::expand_matrix`] makes.
    pub(crate) matrix_cell: Option<task_matrix::MatrixCell>,
    pub usage: String,
    pub timeout: Option<String>,
    /// [experimental] How many more times its commands run after they fail; see
    /// `TaskExecutor::retries`.
    pub retry: Option<u32>,
    /// The resources this task holds while its commands run; see `task_lock`.
    pub lock: Option<TaskLock>,
    /// A shell command checked before the task runs; exiting 0 skips the task.
    pub skip_if: Option<String>,

    // normal type
    pub run: Vec<RunEntry>,

    pub run_windows: Vec<RunEntry>,
    /// `run_windows` was written in config, even as an empty list, which skips the task's `run`
    /// on Windows
    pub run_windows_declared: bool,

    // command type
    // pub command: Option<String>,
    pub args: Vec<String>,

    // script type
    // pub script: Option<String>,

    // file type
    pub file: Option<PathBuf>,
    /// `file` is the path of a script found in a task directory, not a `file = "..."` string
    /// from TOML.
    ///
    /// Only the latter is a template. A discovered path is used as it is on disk: a file name
    /// that happens to contain `{{ ... }}` is still just a file name, and rendering it would
    /// run `exec()` from a task directory that loaded without trust on the strength of its
    /// template-free contents.
    pub(crate) file_from_discovery: bool,
    /// The package directory of a script inferred from a workspace manifest such as
    /// `package.json`. Its tools come from that directory's config hierarchy, which holds the
    /// package's idiomatic version files (`.nvmrc`, ...), wherever the script runs from.
    pub(crate) package_root: Option<PathBuf>,

    /// This task was loaded from a TOML file in `task_config.includes`.
    ///
    /// Included TOML tasks and executable file tasks share the same loading
    /// pipeline, but inline config tasks override the former while only
    /// contributing metadata to the latter.
    pub(crate) is_toml_include: bool,
    /// This task's name is a script file's name, so it drops a known script extension
    /// for display ([`Task::display_name`]).
    ///
    /// Set for every file task, and for a TOML block that takes a discovered script
    /// over under that script's own name (`[tasks."hello.sh"] run = "..."`), which
    /// is still the `hello` the script was listed as. Any other TOML task's name is
    /// shown as written.
    pub(crate) name_from_file: bool,

    /// Relative precedence of the config that defined this task or selected
    /// its TOML include. Lower values have higher precedence. This is scoped
    /// to one config root and is only used while task sources are merged.
    pub(crate) config_precedence: usize,

    // Store the original remote file source (git::/http:/https:) before it's replaced with local path
    // This is used to determine if the task should use monorepo config file context
    pub remote_file_source: Option<String>,

    /// Block reads, writes, network, and env vars
    pub deny_all: bool,
    /// Block filesystem reads
    pub deny_read: bool,
    /// Block all filesystem writes
    pub deny_write: bool,
    /// Block all network access
    pub deny_net: bool,
    /// Block env var inheritance
    pub deny_env: bool,
    /// Block connections to Unix sockets outside the sandbox
    pub deny_unix: bool,
    /// Allow reads from specific paths
    pub allow_read: Vec<std::path::PathBuf>,
    /// Allow writes to specific paths
    pub allow_write: Vec<std::path::PathBuf>,
    /// Allow network to specific hosts
    pub allow_net: Vec<String>,
    /// Allow connections to the Unix sockets at specific paths
    pub allow_unix: Vec<std::path::PathBuf>,
    /// Allow specific env vars through
    pub allow_env: Vec<String>,
    /// Preserve ambient env vars when env inheritance is denied without hashing their values
    pub pass_through_env: Vec<String>,

    /// Name of the task template to extend
    pub extends: Option<String>,

    /// When true, include args in the output prefix to disambiguate tasks
    /// with the same display_name but different arguments.
    pub show_args_in_prefix: bool,

    /// Original unrendered dependency templates, preserved so they can be
    /// re-rendered later with parent task args/flags (usage context) available.
    pub depends_raw: Option<Vec<TaskDep>>,
    pub depends_post_raw: Option<Vec<TaskDep>>,
    pub wait_for_raw: Option<Vec<TaskDep>>,

    /// Workspace graph error that prevents this task's `^task` dependencies from resolving.
    pub(crate) workspace_dependency_error: Option<String>,

    /// What `^glob` sources expand to, for a task that has or may come to have them.
    pub(crate) upstream_sources: Option<Box<UpstreamSources>>,

    /// Args supplied after a literal `--` separator on the command line.
    /// Tracked separately from `args` so the usage parser can be bypassed
    /// when these contain `--help`/`-h`, restoring the documented escape
    /// hatch for passing help through to the underlying command.
    pub trailing_args: Vec<String>,
}

/// Tracks whether a `#MISE` header entry still has an open array, inline table
/// or multi-line string, i.e. whether the next header line continues it.
/// Quotes and `#` comments are honored so brackets inside strings don't count.
#[derive(Default)]
struct TomlOpenState {
    brackets: usize,
    braces: usize,
    /// quote byte of an open `"""` / `'''` multi-line string
    multiline: Option<u8>,
}

impl TomlOpenState {
    /// Feed a single line of TOML.
    fn feed(&mut self, line: &str) {
        let b = line.as_bytes();
        let mut i = 0;
        while i < b.len() {
            let c = b[i];
            if let Some(q) = self.multiline {
                if q == b'"' && c == b'\\' {
                    // basic strings escape with `\`, so `\"""` is a quote
                    // followed by two more, not the closing delimiter.
                    // Literal (`'''`) strings have no escapes.
                    i += 2;
                } else if c == q && b[i + 1..].starts_with(&[q, q]) {
                    self.multiline = None;
                    i += 3;
                } else {
                    i += 1;
                }
                continue;
            }
            match c {
                // the rest of the line is a TOML comment
                b'#' => return,
                b'[' => self.brackets += 1,
                b']' => self.brackets = self.brackets.saturating_sub(1),
                b'{' => self.braces += 1,
                b'}' => self.braces = self.braces.saturating_sub(1),
                b'"' | b'\'' => {
                    if b[i + 1..].starts_with(&[c, c]) {
                        self.multiline = Some(c);
                        i += 3;
                        continue;
                    }
                    // single-line string: skip to its closing quote. TOML
                    // strings cannot contain a newline, so an unterminated one
                    // simply ends with the line.
                    let mut j = i + 1;
                    while j < b.len() {
                        if c == b'"' && b[j] == b'\\' {
                            j += 2;
                        } else if b[j] == c {
                            break;
                        } else {
                            j += 1;
                        }
                    }
                    i = j + 1;
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
    }

    /// Whether the entry continues on the following header line.
    fn is_open(&self) -> bool {
        self.brackets > 0 || self.braces > 0 || self.multiline.is_some()
    }
}

/// One logical `#MISE key=value` header entry: its TOML text plus the range of
/// script lines it was assembled from. Entries are normally a single line, but
/// a TOML array left open at the end of one continues on the next.
struct MiseHeaderEntry {
    /// TOML source, continuation lines joined with newlines
    toml: String,
    /// 0-based index of the entry's first line
    start: usize,
    /// 0-based index of the entry's last line (inclusive)
    end: usize,
}

impl MiseHeaderEntry {
    fn parse_toml(&self) -> Result<toml::Value> {
        toml::de::from_str::<toml::Value>(&self.toml).map_err(|e| {
            if self.start == self.end {
                eyre!("failed to parse task header TOML {:?}: {e}", self.toml)
            } else {
                eyre!(
                    "failed to parse task header TOML on lines {}-{}:\n{}\n{e}",
                    self.start + 1,
                    self.end + 1,
                    self.toml
                )
            }
        })
    }
}

/// Split the `#MISE` (and `//MISE`, `::MISE`, `# [MISE]`) header lines of a task
/// script into logical TOML entries.
///
/// An entry starts on a line that looks like `key=value`; any other `#MISE` line
/// is a usage-spec directive (see `extract_usage_from_comments`). If the entry
/// leaves a TOML array open, the following header lines are folded into it so
/// arrays can be written across several lines:
///
/// ```text
/// #MISE depends=[
/// #MISE   "lint",
/// #MISE ]
/// ```
fn scan_mise_header_entries(body: &str) -> Vec<MiseHeaderEntry> {
    // `\s*` before the marker, to match `extract_usage_from_comments`. When
    // only that function accepted `# MISE`, a spaced `# MISE tools."x".version`
    // was suppressed from the usage text *and* never became config: it set
    // nothing and said nothing.
    let header_regex = regex!(r"^(?:#|//|::|--)\s*(?:MISE|\[MISE\]) (.*)$");
    // A TOML key path: bare segments, quoted segments, or a dotted mix. The old
    // `[a-z0-9_.-]+` matched neither a quoted segment nor an uppercase one, so
    // `tools."http:ruff".version = …` and `env.FOO = "bar"` were not recognised
    // as config at all — they were dropped here and then handed to the usage
    // parser, which is where the `KdlError` warning came from.
    // Whitespace is allowed around the dots (TOML's `dot-sep = ws %x2E ws`) but
    // not in place of them, which is what keeps usage directives out: a
    // `flag "--jobs" default="4"` reaches a quote before it can reach the `=`.
    // Nothing has to follow the `=`: a key with no value is still config, and
    // the TOML parser is what says so. Skipping `deny_net=` here ran the task
    // without the restriction and without a message.
    let entry_regex = regex!(
        r#"^\s*(?:[A-Za-z0-9_-]+|"(?:[^"\\]|\\.)*"|'[^']*')(?:\s*\.\s*(?:[A-Za-z0-9_-]+|"(?:[^"\\]|\\.)*"|'[^']*'))*\s*=[^\n]*$"#
    );
    let mut entries: Vec<MiseHeaderEntry> = vec![];
    let mut open: Option<(MiseHeaderEntry, TomlOpenState)> = None;
    for (i, line) in body.lines().enumerate() {
        let Some(captures) = header_regex.captures(line) else {
            // a non-header line ends an entry whose array was never closed; it
            // is kept so the TOML parser reports the unclosed array
            if let Some((entry, _)) = open.take() {
                entries.push(entry);
            }
            continue;
        };
        let content = captures.get(1).map_or("", |m| m.as_str());
        if let Some((mut entry, mut state)) = open.take() {
            entry.toml.push('\n');
            entry.toml.push_str(content);
            entry.end = i;
            state.feed(content);
            if state.is_open() {
                open = Some((entry, state));
            } else {
                entries.push(entry);
            }
            continue;
        }
        if entry_regex.is_match(content) {
            let mut state = TomlOpenState::default();
            state.feed(content);
            let entry = MiseHeaderEntry {
                toml: content.to_string(),
                start: i,
                end: i,
            };
            if state.is_open() {
                open = Some((entry, state));
            } else {
                entries.push(entry);
            }
        }
    }
    if let Some((entry, _)) = open {
        entries.push(entry);
    }
    entries
}

/// Merge one header entry's top-level key into the accumulated header table.
///
/// Recurses while both sides are tables. Merging only the first level was enough
/// for two different tools on two lines, which is what it was written for, but
/// it silently replaced the whole table when one tool was split across lines:
/// `tools.jq.version` on one line and `tools.jq.os` on the next left `jq` with
/// no version, reported as the confusing "tool definition must include exactly
/// one of `version`, `path`, `prefix`, or `ref`".
fn merge_header_value(map: &mut toml::Table, key: String, value: toml::Value) {
    match (map.get_mut(&key), value) {
        (Some(toml::Value::Table(existing)), toml::Value::Table(new)) => {
            for (k, v) in new {
                merge_header_value(existing, k, v);
            }
        }
        (_, value) => {
            map.insert(key, value);
        }
    }
}

/// Parse the `#MISE key=value` (and `// MISE`, `:: MISE`, `[MISE]`) header
/// lines out of a task script into their decoded TOML values.
fn parse_mise_header_toml(body: &str) -> Result<Vec<toml::Value>> {
    scan_mise_header_entries(body)
        .into_iter()
        .map(|entry| entry.parse_toml())
        .collect()
}

/// [`TaskDecl`] keys a file task's own file provides: the script is its `run`, and its `#USAGE`
/// lines are its `usage`.
const FILE_TASK_BODY_KEYS: &[&str] = &["run", "run_windows", "file", "usage"];

/// Header keys whose value guards how a task runs. A bad one fails the task instead of being
/// skipped, so a typo cannot drop a confirmation prompt, a sandbox restriction or a lock.
/// `cache` is one of them because `cache.sandbox` is a sandbox restriction, each `allow_*` list
/// because a non-empty one turns its deny on, and `extends` because the template it names can
/// carry any of these.
const FILE_TASK_GUARD_KEYS: &[&str] = &[
    "confirm",
    "lock",
    "cache",
    "extends",
    "deny_all",
    "deny_read",
    "deny_write",
    "deny_net",
    "deny_env",
    "deny_unix",
    "allow_read",
    "allow_write",
    "allow_net",
    "allow_env",
    "allow_unix",
];

/// Reads a file task's merged `#MISE` header into a [`TaskDecl`], the type a `[tasks.<name>]`
/// table deserializes into, so a header accepts exactly the keys and values a TOML task does.
///
/// A header is more forgiving than a TOML task, because every task in the project is loaded in
/// one loop and one bad file must not take the others down. An unknown key, a key the file
/// itself provides, and a bad value each warn and are skipped; only a bad value for one of the
/// [`FILE_TASK_GUARD_KEYS`] is an error.
fn header_decl(mut info: toml::Table, path: &Path) -> Result<TaskDecl> {
    if info.contains_key("alias") && info.contains_key("aliases") {
        bail!(
            "Cannot define both 'alias' and 'aliases' fields in task file header: {}. Use only one.",
            display_path(path)
        );
    }
    // `aliases` is accepted in a header as another spelling of `alias`.
    if let Some(aliases) = info.remove("aliases") {
        info.insert("alias".into(), aliases);
    }
    for key in FILE_TASK_BODY_KEYS {
        if info.remove(*key).is_some() {
            warn!(
                "`{key}` has no effect in a task file header, ignoring: {}",
                display_path(path)
            );
        }
    }
    let known = mise_config::de::struct_fields::<TaskDecl>();
    let mut unknown: Vec<String> = info
        .keys()
        .filter(|key| !known.contains(&key.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        for key in &unknown {
            info.remove(key);
        }
        unknown.sort();
        warn!(
            "unknown field(s) {:?} in task file header, ignoring: {}",
            unknown,
            display_path(path)
        );
    }
    if let Ok(decl) = TaskDecl::deserialize(toml::Value::Table(info.clone())) {
        return Ok(decl);
    }
    // Something is invalid: find each key that fails on its own and skip it.
    for key in info.keys().cloned().collect_vec() {
        let single = toml::Table::from_iter([(key.clone(), info[&key].clone())]);
        let Err(err) = TaskDecl::deserialize(toml::Value::Table(single)) else {
            continue;
        };
        if FILE_TASK_GUARD_KEYS.contains(&key.as_str()) {
            bail!(
                "failed to parse {key} field in task header: {}: {err}",
                display_path(path)
            );
        }
        warn!(
            "invalid `{key}` in task file header, ignoring: {}: {err}",
            display_path(path)
        );
        info.remove(&key);
    }
    TaskDecl::deserialize(toml::Value::Table(info)).map_err(|err| {
        eyre!(
            "failed to parse task file header: {}: {err}",
            display_path(path)
        )
    })
}

/// Whether a task include file contains Tera template syntax only after TOML
/// decoding (e.g. `{{` written as `{{`). Such escapes pass a
/// raw-text scan but decode to real templates that render — and can `exec()` —
/// at load time, so they must still require trust. `.toml` task files are
/// checked whole; script files are checked through their `#MISE` headers (the
/// only part parsed and rendered at load).
pub(crate) fn file_declares_secrets(path: &Path, body: &str) -> bool {
    use toml::de::DeValue;
    fn as_table<'a, 'i>(v: &'a DeValue<'i>) -> Option<&'a toml::de::DeTable<'i>> {
        match v {
            DeValue::Table(t) => Some(t),
            _ => None,
        }
    }
    fn table_declares(v: &DeValue<'_>) -> bool {
        as_table(v).is_some_and(|t| t.keys().any(|k| k.get_ref() == "secrets"))
    }
    let body = file::strip_utf8_bom(body);
    if path.extension().is_some_and(|e| e == "toml") {
        // the document as the parser reads it, like `file_has_decoded_template`
        let Ok(root) = toml::de::DeTable::parse(body) else {
            return false;
        };
        // a task file is `[name] ...` tables; also accept a top-level `[tasks.name]` shape
        root.get_ref().values().any(|v| {
            let v = v.get_ref();
            table_declares(v)
                || as_table(v).is_some_and(|t| t.values().any(|v| table_declares(v.get_ref())))
        })
    } else {
        header_declares_secrets(body)
    }
}

/// [`file_declares_secrets`] for a file read only through its `#MISE` headers, whatever its name.
pub(crate) fn header_declares_secrets(body: &str) -> bool {
    scan_mise_header_entries(file::strip_utf8_bom(body))
        .into_iter()
        .filter_map(|entry| entry.parse_toml().ok())
        .any(|value| value.as_table().is_some_and(|t| t.contains_key("secrets")))
}

pub(crate) fn file_has_decoded_template(path: &Path, body: &str) -> bool {
    // Must see exactly what the loader sees. `Task::from_path_unrendered_with_cf` strips a
    // byte-order mark before scanning headers, so leaving one here would let a `#MISE` on line 1
    // hide an escaped template from this check and then render it anyway -- the caller runs the
    // two back to back on the same file.
    let body = file::strip_utf8_bom(body);
    if path.extension().is_some_and(|e| e == "toml") {
        // The document as the parser reads it: `load_task_file` deserializes the same text into
        // `Tasks`, which keeps entries `toml::Value` drops or fails on. A document the parser
        // rejects does not load as a task file (it errors before any render), so it does not
        // need trust on this account.
        toml::de::DeTable::parse(body).is_ok_and(|doc| {
            crate::config::config_file::mise_toml::toml_document_has_template(doc.get_ref())
        })
    } else {
        header_has_decoded_template(body)
    }
}

/// [`file_has_decoded_template`] for a file read only through its `#MISE` headers, whatever its
/// name: a remote task file loads that way even when it is called `*.toml`.
pub(crate) fn header_has_decoded_template(body: &str) -> bool {
    use crate::config::config_file::mise_toml::toml_value_has_template;
    // per-entry so one unparseable header cannot hide a decoded template in
    // another entry (the whole file used to fall back to "no template")
    scan_mise_header_entries(file::strip_utf8_bom(body))
        .into_iter()
        .filter_map(|entry| entry.parse_toml().ok())
        .any(|value| toml_value_has_template(&value))
}

/// The script a file task names, read once for its usage spec, so that the text whose trust is
/// checked is the text that is parsed.
pub(crate) struct TaskScript {
    path: PathBuf,
    text: std::io::Result<String>,
    /// Whether the script was left unread because the run refuses it (see
    /// [`Task::read_script_for_inspection`]).
    refused: bool,
}

impl TaskScript {
    /// `path` comes from config that may not be trusted yet, so it is read like a config
    /// file: only a regular file, and only up to the size limit.
    fn read(path: PathBuf) -> Self {
        let text = crate::file::read_config_to_string(&path)
            .map_err(|err| std::io::Error::other(format!("{err:#}")));
        Self {
            path,
            text,
            refused: false,
        }
    }

    /// The script at `path`, not read because the run refuses it: it parses as a script with
    /// no `#USAGE` lines, and nothing it would name is read.
    fn refused(path: PathBuf) -> Self {
        Self {
            path,
            text: Ok(String::new()),
            refused: true,
        }
    }
}

#[cfg(test)]
fn parse_task_script_usage(file: &Path) -> usage::Result<usage::Spec> {
    parse_task_script_usage_with_env(file, None, "", true)
}

#[cfg(test)]
fn parse_task_script_usage_with_env(
    file: &Path,
    env: Option<&EnvMap>,
    preamble: &str,
    trusted: bool,
) -> usage::Result<usage::Spec> {
    let script = TaskScript::read(file.to_path_buf());
    parse_task_script_text_usage(&script, env, preamble, trusted)
}

/// `preamble` is the task's `usage` field, which a file task only has from a template it
/// extends: it comes first, ahead of the script's own `#USAGE` lines. `trusted` is whether
/// the spec may name files to read (see [`refuse_usage_file_reads`]).
fn parse_task_script_text_usage(
    script: &TaskScript,
    env: Option<&EnvMap>,
    preamble: &str,
    trusted: bool,
) -> usage::Result<usage::Spec> {
    let file = script.path.as_path();
    let text = match &script.text {
        Ok(text) => text,
        Err(err) => return Err(std::io::Error::new(err.kind(), err.to_string()).into()),
    };
    // Same reason as the `#MISE` header scan: `#USAGE` on line 1 is invisible behind a mark.
    let script_text = crate::file::strip_utf8_bom(text);
    let (mut raw, read) = scan_usage_comments(script_text);
    if !preamble.trim().is_empty() {
        raw = format!("{}\n{raw}", preamble.trim_end());
    }
    // Then the script's `#USAGE` lines are looked for by usage-lib's rules, which are not
    // mise's, in the text already read. An untrusted task's are checked like its own before
    // they are parsed.
    if raw.trim().is_empty() {
        let (raw, read) = usage_lib_script_text(text);
        warn_ignored_usage_line(file, first_ignored_usage_line(script_text, &read));
        if !trusted {
            refuse_usage_file_reads(file, &raw)?;
        }
        return parse_usage_lib_raw(file, &raw);
    }
    warn_ignored_usage_line(file, first_ignored_usage_line(script_text, &read));
    let raw = hoist_root_usage_mounts(&raw).unwrap_or(raw);
    if !trusted {
        refuse_usage_file_reads(file, &raw)?;
    }
    parse_task_usage_raw(file, &raw, env)
}

/// Say that the `#USAGE` line at `line` of `file` is not part of the spec, so a declaration is
/// not dropped in silence.
fn warn_ignored_usage_line(file: &Path, line: Option<usize>) {
    if let Some(line) = line {
        warn_once!(
            "{}:{line}: this #USAGE line is ignored. mise reads one block of #USAGE lines, which ends at the first line that is not a #USAGE line, a #MISE line or an empty comment: move it into the first block.",
            file::display_path(file)
        );
    }
}

/// Refuse the nodes of a usage spec that make its parser read another file: `include`, and
/// the `schema file=` of an `output`.
///
/// This is for a task whose config is not trusted, or any project task in safe mode, whose
/// spec is parsed without a run: to complete `mise run`, for `mise tasks ls --usage`,
/// `mise tasks info`, `mise tasks deps` and `mise tasks validate`. The parser reads those
/// files while it parses, from whatever path the spec names, so unlike the commands of a spec
/// they cannot be taken out of the result. A file that is not a spec is quoted in the error, a
/// schema file is printed as part of the spec, and an include that names itself recurses until
/// the stack overflows.
///
/// The nodes are found with the KDL parser `usage::Spec` uses rather than by searching the
/// text, because a node name can be quoted or escaped. Text that does not parse reads no file,
/// and is left for `usage::Spec` to report.
fn refuse_usage_file_reads(file: &Path, raw: &str) -> usage::Result<()> {
    use usage::kdl::{KdlDocument, KdlNode};
    fn find(doc: &KdlDocument) -> Option<&KdlNode> {
        doc.nodes().iter().find_map(|node| {
            let reads_file = match node.name().value() {
                "include" => true,
                "schema" => node.entry("file").is_some(),
                _ => false,
            };
            match reads_file {
                true => Some(node),
                false => node.children().and_then(find),
            }
        })
    }
    let Ok(doc) = raw.parse::<KdlDocument>() else {
        return Ok(());
    };
    // Safe mode keeps a project task untrusted whatever was trusted, so trust is no advice there.
    let why = match config::Settings::safe_mode() {
        true => "safe mode reads no file a project task's spec names",
        false => "this task's config is not trusted: run `mise trust` to read it",
    };
    match find(&doc) {
        Some(node) => Err(usage::error::UsageErr::InvalidInput(
            format!("`{}` reads a file, and {why}", node.name().value()),
            node.span(),
            usage::miette::NamedSource::new(file.to_string_lossy(), raw.to_string()),
        )),
        None => Ok(()),
    }
}

/// Render a usage spec failure with the detail its `Display` leaves behind.
///
/// `UsageErr::InvalidInput` displays as the bare "Invalid usage config" whatever went wrong:
/// the message naming it, the offending span and the spec text itself all live in the
/// diagnostic, which neither eyre nor a derived `Debug` asks for. Going through the reporter
/// is what turns a spec error back into something that names a line.
///
/// The KDL parser recovers from an error and carries on, so it reports every error it finds,
/// and each is rendered with the whole line it is on. Specs are parsed from config that is not
/// trusted yet to list and complete tasks, and one long line of errors would render to the
/// square of its size, so only the first few errors are rendered and the rest are counted.
pub(crate) fn render_usage_err(mut err: usage::error::UsageErr) -> String {
    const SHOWN: usize = 5;
    let mut more = 0;
    if let usage::error::UsageErr::KdlError(kdl) = &mut err {
        more = kdl.diagnostics.len().saturating_sub(SHOWN);
        kdl.diagnostics.truncate(SHOWN);
    }
    let mut rendered = format!("{:?}", usage::miette::Error::from(err));
    if more > 0 {
        rendered.push_str(&format!("\n\n  ... and {more} more errors"));
    }
    rendered
}

/// Parse a task's `usage` field, naming the task and what was wrong with its spec.
/// `trusted` is whether the spec may name files to read (see [`refuse_usage_file_reads`]).
pub(crate) fn parse_task_usage_field(
    task_name: &str,
    spec: &str,
    trusted: bool,
) -> Result<usage::Spec> {
    let parsed = match trusted {
        true => spec.parse::<usage::Spec>(),
        false => refuse_usage_file_reads(Path::new(""), spec).and_then(|()| spec.parse()),
    };
    parsed.map_err(|err| {
        eyre!(
            "invalid usage spec for task '{task_name}'\n{}",
            render_usage_err(err)
        )
    })
}

/// Parse a task script's usage spec, failing when the spec itself does not parse.
///
/// A script that cannot be read still warns and yields an empty spec: that is not a spec
/// problem, and `mise tasks validate` reports a missing task file on its own.
fn parse_task_script_usage_checked(
    script: &TaskScript,
    env: Option<&EnvMap>,
    preamble: &str,
    trusted: bool,
) -> Result<usage::Spec> {
    let file = script.path.as_path();
    match parse_task_script_text_usage(script, env, preamble, trusted) {
        Ok(spec) => Ok(spec),
        // Reading the script is the first thing this does, and a script that was discovered
        // and has since been deleted or made unreadable fails there. Calling that an invalid
        // spec sends the reader to look at lines that are fine.
        Err(usage::error::UsageErr::IO(err)) => {
            warn!(
                "could not read task file {}: {err}",
                file::display_path(file)
            );
            Ok(usage::Spec::default())
        }
        Err(err) => Err(eyre!(
            "invalid usage spec in task file {}\n{}",
            file::display_path(file),
            render_usage_err(err)
        )),
    }
}

/// Parse a task script's usage spec, warning with the detail and falling back to an empty spec.
///
/// A file task's spec failing must not take the whole task load down, the same way one
/// unrecognised `#MISE` key does not: every task in the project is parsed in one loop.
fn parse_task_script_usage_or_warn(
    script: &TaskScript,
    env: Option<&EnvMap>,
    preamble: &str,
    trusted: bool,
) -> usage::Spec {
    parse_task_script_usage_checked(script, env, preamble, trusted).unwrap_or_else(|err| {
        warn!("{err}");
        usage::Spec::default()
    })
}

fn parse_task_usage_raw(
    file: &Path,
    raw: &str,
    env: Option<&EnvMap>,
) -> usage::Result<usage::Spec> {
    let mut spec = match env {
        Some(env) => {
            let env: HashMap<_, _> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            usage::Spec::parse_str_with_path_and_env(raw, file, &env)?
        }
        None => usage::Spec::parse_str_with_path(raw, file)?,
    };
    if spec.bin.is_empty()
        && let Some(name) = file.file_name().and_then(|n| n.to_str())
    {
        spec.bin = name.to_string();
    }
    if spec.name.is_empty() {
        spec.name.clone_from(&spec.bin);
    }
    if let Some(mount_cmd) = spec.cmd.subcommands.shift_remove("__mise_task_root_mounts") {
        spec.cmd.mounts.extend(mount_cmd.mounts);
    }
    Ok(spec)
}

/// What `usage::Spec::parse_script` makes of `text` read from `file`, without reading the file
/// again: the copy of the script that was checked is the one parsed.
///
/// usage-lib does not export the rules it finds `#USAGE` lines by, so they are copied here, and
/// a test compares the two.
#[cfg(test)]
fn parse_usage_lib_script(file: &Path, text: &str) -> usage::Result<usage::Spec> {
    parse_usage_lib_raw(file, &usage_lib_script_text(text).0)
}

/// The usage text usage-lib's rules find in the script `text`: see [`parse_usage_lib_script`].
/// With it, the 0-based lines it was read from.
fn usage_lib_script_text(text: &str) -> (String, Vec<usize>) {
    let usage_regex = regex!(r"^(?:#|//|::)(?:USAGE| ?\[USAGE\])(.*)$");
    let blank_comment_regex = regex!(r"^(?:#|//|::)\s*$");
    let mut usage = vec![];
    let mut read = vec![];
    for (i, line) in text.lines().enumerate() {
        if let Some(captures) = usage_regex.captures(line) {
            usage.push(captures.get(1).map_or("", |m| m.as_str()).trim());
            read.push(i);
        } else if !usage.is_empty() && !blank_comment_regex.is_match(line) {
            break;
        }
    }
    (usage.join("\n"), read)
}

/// The 1-based line of the first `#USAGE` declaration in `text` that is not one of the
/// lines `read`, the 0-based lines the spec was taken from.
///
/// The spec is one block of `#USAGE` lines. A script has nothing that separates its spec from
/// its code, so a `#USAGE` elsewhere may be the text of a heredoc or a string as easily as a
/// declaration; it is not read, and the caller warns about it, because a declaration that is
/// silently dropped is hard to find. Whichever rules found the block, a declaration is a
/// marker in any spelling mise reads, then whitespace, then text: `# USAGE: build.sh
/// <target>` is prose.
fn first_ignored_usage_line(text: &str, read: &[usize]) -> Option<usize> {
    let declaration_regex = regex!(r"^(?:#|//|::|--)\s*(?:USAGE|\[USAGE\])\s+\S");
    text.lines()
        .enumerate()
        .find(|(i, line)| !read.contains(i) && declaration_regex.is_match(line))
        .map(|(i, _)| i + 1)
}

/// The spec usage-lib makes of `raw`, the usage text [`usage_lib_script_text`] found in `file`.
fn parse_usage_lib_raw(file: &Path, raw: &str) -> usage::Result<usage::Spec> {
    let mut spec = usage::Spec::parse_str_with_path(raw, file)?;
    if spec.bin.is_empty() {
        spec.bin = file
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| usage::error::UsageErr::InvalidPath(file.display().to_string()))?
            .to_string();
    }
    if spec.name.is_empty() {
        spec.name.clone_from(&spec.bin);
    }
    Ok(spec)
}

#[cfg(test)]
fn extract_usage_from_comments(full: &str) -> String {
    scan_usage_comments(full).0
}

/// The usage spec text of a task script: one block of `#USAGE` lines, which ends at the
/// first line of anything else. With it, the 0-based lines it was read from.
fn scan_usage_comments(full: &str) -> (String, Vec<usize>) {
    let usage_regex = regex!(r"^(?:#|//|::|--)\s*(?:(USAGE|MISE)|\[(USAGE|MISE)\])(.*)$");
    let blank_comment_regex = regex!(r"^(?:#|//|::|--)\s*$");
    // The same key path `scan_mise_header_entries` looks for. Both markers now
    // allow whitespace after the comment character, so the entry ranges below
    // already cover the ordinary shapes; this stays as the backstop for lines
    // that only the marker here matches (it does not require a space after
    // `MISE`), so such a line is dropped rather than handed to the usage
    // parser. Keep the two key-path patterns identical.
    let mise_header_regex = regex!(
        r#"^\s*(?:[A-Za-z0-9_-]+|"(?:[^"\\]|\\.)*"|'[^']*')(?:\s*\.\s*(?:[A-Za-z0-9_-]+|"(?:[^"\\]|\\.)*"|'[^']*'))*\s*="#
    );
    // Continuation lines of a multi-line `#MISE key=[...]` entry are config, not
    // usage text, even though they don't look like `key=value` on their own.
    let header_entries = scan_mise_header_entries(full);
    let mut next_entry = 0;
    let mut usage = vec![];
    let mut found = false;
    let mut read = vec![];
    for (i, line) in full.lines().enumerate() {
        while header_entries.get(next_entry).is_some_and(|e| e.end < i) {
            next_entry += 1;
        }
        if header_entries.get(next_entry).is_some_and(|e| e.start <= i) {
            continue;
        }
        if let Some(captures) = usage_regex.captures(line) {
            let marker = captures
                .get(1)
                .or_else(|| captures.get(2))
                .map_or("", |m| m.as_str());
            let content = captures.get(3).map_or("", |m| m.as_str());
            if marker == "MISE" && mise_header_regex.is_match(content.trim()) {
                continue;
            }
            usage.push(content.trim());
            read.push(i);
            found = true;
        } else if found {
            if blank_comment_regex.is_match(line) {
                continue;
            }
            break;
        }
    }
    (usage.join("\n"), read)
}

fn hoist_root_usage_mounts(raw: &str) -> Option<String> {
    let mut output = vec![];
    let mut mounts = vec![];
    let mut depth = 0_i32;
    let lines = raw.lines().collect::<Vec<_>>();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();
        if depth == 0 && is_mount_node(trimmed) {
            let (mount, next) = collect_mount_node(&lines, i);
            mounts.push(mount);
            i = next;
            continue;
        } else {
            output.push(line.to_string());
        }
        depth = (depth + structural_brace_delta(line)).max(0);
        i += 1;
    }
    if mounts.is_empty() {
        return None;
    }
    output.push("cmd \"__mise_task_root_mounts\" {".to_string());
    for mount in mounts {
        output.extend(mount.lines().map(|line| format!("    {line}")));
    }
    output.push("}".to_string());
    Some(output.join("\n"))
}

fn collect_mount_node(lines: &[&str], start: usize) -> (String, usize) {
    let mut node = vec![normalize_root_mount_node(lines[start].trim_start())];
    let mut depth = structural_brace_delta(lines[start]).max(0);
    let mut next = start + 1;
    while depth > 0 && next < lines.len() {
        node.push(lines[next].trim_start().to_string());
        depth = (depth + structural_brace_delta(lines[next])).max(0);
        next += 1;
    }
    (node.join("\n"), next)
}

fn structural_brace_delta(line: &str) -> i32 {
    let mut delta = 0;
    let mut chars = line.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '/' if chars.peek() == Some(&'/') => break,
            '{' => delta += 1,
            '}' => delta -= 1,
            _ => {}
        }
    }
    delta
}

fn is_mount_node(line: &str) -> bool {
    line.strip_prefix("mount")
        .is_some_and(|rest| match rest.chars().next() {
            None => true,
            Some(c) => c.is_whitespace() || c == '{',
        })
}

fn normalize_root_mount_node(line: &str) -> String {
    let Some(rest) = line.strip_prefix("mount") else {
        return line.to_string();
    };
    let rest = rest.trim_start();
    if rest.starts_with('"') || rest.starts_with("r#") {
        format!("mount run={rest}")
    } else {
        line.to_string()
    }
}

pub fn usage_command_for_args<'a>(
    spec: &'a usage::Spec,
    args: &[String],
) -> &'a usage::SpecCommand {
    let mut cmd = &spec.cmd;
    let mut idx = 0;
    let mut used_default_subcommand = false;

    while idx < args.len() {
        let arg = &args[idx];
        if arg == "-h" || arg == "--help" {
            break;
        }
        if let Some(subcommand) = cmd.find_subcommand(arg) {
            cmd = subcommand;
            idx += 1;
            continue;
        }
        if arg.starts_with('-') {
            let flag_takes_value =
                usage_flag_takes_value(&spec.cmd, arg) || usage_flag_takes_value(cmd, arg);
            if !flag_takes_value
                && !used_default_subcommand
                && let Some(default_name) = &spec.default_subcommand
                && let Some(subcommand) = cmd.find_subcommand(default_name)
            {
                cmd = subcommand;
                used_default_subcommand = true;
                continue;
            }
            if !arg.contains('=') && flag_takes_value {
                idx += 1;
            }
            idx += 1;
            continue;
        }
        if !used_default_subcommand
            && let Some(default_name) = &spec.default_subcommand
            && let Some(subcommand) = cmd.find_subcommand(default_name)
        {
            cmd = subcommand;
            used_default_subcommand = true;
            continue;
        }
        break;
    }

    cmd
}

fn usage_flag_takes_value(cmd: &usage::SpecCommand, flag: &str) -> bool {
    let flag = flag.split_once('=').map(|(flag, _)| flag).unwrap_or(flag);
    if let Some(long) = flag.strip_prefix("--") {
        cmd.flags
            .iter()
            .any(|f| f.arg.is_some() && f.long.iter().any(|f| f == long))
    } else if let Some(short) = flag.strip_prefix('-').and_then(|f| f.chars().next()) {
        cmd.flags
            .iter()
            .any(|f| f.arg.is_some() && f.short.contains(&short))
    } else {
        false
    }
}

impl Task {
    pub(crate) fn add_config_source(&mut self, source: &Path) {
        if source != self.config_source
            && !self
                .additional_config_sources
                .iter()
                .any(|existing| existing == source)
        {
            self.additional_config_sources.push(source.to_path_buf());
        }
    }

    /// Whether `name` names this task: its own name, or that name without a script extension,
    /// which is how `mise tasks` lists a `build.sh` script.
    pub fn answers_to(&self, name: &str) -> bool {
        self.name == name || strip_task_name_extension(&self.name) == name
    }

    /// Whether the task is a script found in a task directory, rather than a TOML task or one
    /// inferred from a manifest such as `package.json`.
    pub fn is_file_task(&self) -> bool {
        self.file_from_discovery
    }

    pub fn config_sources(&self) -> Vec<&Path> {
        once(self.config_source.as_path())
            .chain(self.additional_config_sources.iter().map(PathBuf::as_path))
            .collect()
    }

    /// Whether `path`, one of this task's config sources, is the user's own rather than a
    /// project's: global or system config, a file in a global task directory, or the file
    /// this task was loaded from when global or system config's task includes reached it.
    /// Only loading sets `global` (a task definition that declares it is ignored), so it
    /// says which config named the file wherever that file is.
    fn config_source_is_global(&self, path: &Path) -> bool {
        config::is_global_config(path)
            || config::is_global_task_include_path(path)
            || (self.global && path == self.config_source)
    }

    /// Whether the user vouches for every file this task is defined in, so commands its
    /// definition names may run before `mise run`, as shell completion runs a usage spec's
    /// `complete run=` and `mount`. A `[tasks]`-only config and a template-free task file load
    /// without trust because they are inert until run; this is what tells the two apart.
    ///
    /// The user's own files count (see [`Self::config_source_is_global`]). A project's files
    /// count once the project is trusted: the file itself, its config root, or one of the
    /// root's own config files, which is what lets the root's task includes load without a
    /// check of their own. Safe mode keeps project config inert, trusted or not.
    ///
    /// The script a TOML task names with `file` is one of those files: its `#USAGE` lines are
    /// the task's usage spec. See [`Self::file_is_trusted`].
    ///
    /// A command typed on a terminal trusts the project it runs in, as it does when loading
    /// config that needs trust (see `trust_check`), so here it trusts the project of every
    /// source that is not trusted yet. A command that does not count as typed there leaves the
    /// task untrusted.
    pub async fn is_trusted(&self, config: &Arc<Config>) -> bool {
        self.definition_is_trusted(config) && self.file_is_trusted(config).await
    }

    /// [`Self::is_trusted`] for the files the task is defined in only, leaving out the script
    /// a `file` task names: what the definition alone declares, such as its `vars`, `env` and
    /// the input groups its config cascades, needs no more.
    pub(crate) fn definition_is_trusted(&self, config: &Config) -> bool {
        self.trust_typed_project_for_script();
        self.sources_are_trusted(config) || self.trust_typed_sources(config)
    }

    /// A config `mise set` wrote in an untrusted project is trusted as a file alone, which speaks
    /// for no script it names (see `vouches_for_project`). A command typed on a terminal trusts
    /// the project for that script all the same, as it would have before the write.
    fn trust_typed_project_for_script(&self) {
        use crate::config::config_file::{is_path_trusted, vouches_for_project};
        if self.file.is_none() || !self.file_needs_own_trust() {
            return;
        }
        let files_alone = self.config_sources().into_iter().filter(|path| {
            !self.config_source_is_global(path)
                && is_path_trusted(path)
                && !vouches_for_project(path)
        });
        for path in files_alone {
            if let Err(err) = config::config_file::trust_typed_task_source(path) {
                warn!("could not trust {}: {err:#}", display_path(path));
            }
        }
    }

    fn trust_typed_sources(&self, config: &Config) -> bool {
        let untrusted = self.config_sources().into_iter().filter(|path| {
            !self.config_source_is_global(path) && !config::config_file::is_path_trusted(path)
        });
        for path in untrusted {
            match config::config_file::trust_typed_task_source(path) {
                Ok(true) => {}
                Ok(false) => return false,
                Err(err) => {
                    warn!("could not trust {}: {err:#}", display_path(path));
                    return false;
                }
            }
        }
        self.sources_are_trusted(config)
    }

    fn sources_are_trusted(&self, config: &Config) -> bool {
        use crate::config::config_file::{is_path_trusted, is_trusted, vouches_for_project};
        let safe_mode = config::Settings::safe_mode();
        let trusted = |path: &Path| {
            self.config_source_is_global(path) || (!safe_mode && is_path_trusted(path))
        };
        let root_trusted = || {
            !safe_mode
                && self.config_root.as_deref().is_some_and(|root| {
                    is_trusted(root)
                        || config.config_files.values().chain(&self.cf).any(|cf| {
                            cf.config_root() == root
                                && !config::is_global_config(cf.get_path())
                                && vouches_for_project(cf.get_path())
                        })
                })
        };
        (trusted(&self.config_source) || root_trusted())
            && self.additional_config_sources.iter().all(|p| trusted(p))
    }

    /// Whether the script a TOML task names with `file = "..."` is covered by the trust of the
    /// config that names it, or else trusted itself.
    ///
    /// The paranoid `config` category binds a project config's trust to its own content, which
    /// does not cover a script on disk that changes without it, so there the script needs
    /// trust of its own, as a script found in a task directory does before it loads. Global
    /// config is trusted by path, and so are the scripts it names. A remote file is not a path
    /// `mise trust` can name, so it stays with the config that names it.
    async fn file_is_trusted(&self, config: &Arc<Config>) -> bool {
        if !self.file_needs_own_trust() {
            return true;
        }
        // The path the usage spec is read from. A template that does not render names no file.
        match self.file_path(config).await {
            Ok(Some(file)) => self.resolved_file_is_trusted(&file),
            Ok(None) => true,
            Err(_) => false,
        }
    }

    fn file_needs_own_trust(&self) -> bool {
        !(self.file_from_discovery
            || self.remote_file_source.is_some()
            || task_fetcher::TaskFetcher::is_unfetched_remote_task(self)
            || (!config::Settings::get().paranoid.config() && !self.is_trusted_as_file_alone())
            || self
                .config_sources()
                .into_iter()
                .all(|p| self.config_source_is_global(p)))
    }

    /// Whether a config defining this task is trusted by itself, as one `mise set` wrote is, so
    /// its trust speaks for no script beside it (see `vouches_for_project`).
    fn is_trusted_as_file_alone(&self) -> bool {
        use crate::config::config_file::{is_path_trusted, vouches_for_project};
        self.config_sources().into_iter().any(|p| {
            !self.config_source_is_global(p) && is_path_trusted(p) && !vouches_for_project(p)
        })
    }

    /// Fails when paranoid mode reaches `file`, the script this task runs, through a link inside
    /// a project that leads out of it. The link is the project's to change, so no approval of the
    /// script's content can vouch for what runs; this refuses the run as loading refuses linked
    /// config ([`config::config_file::ensure_trust_can_approve`]). `trusted_config_paths` still
    /// approves it.
    pub(crate) fn ensure_linked_script_can_run(&self, file: &Path) -> Result<()> {
        if self.file_needs_own_trust() && !config::config_file::is_script_trusted(file) {
            config::config_file::ensure_script_trust_can_approve(file)?;
        }
        Ok(())
    }

    fn resolved_file_is_trusted(&self, file: &Path) -> bool {
        self.resolved_script_is_trusted(file, None)
    }

    /// [`Self::resolved_file_is_trusted`], judged for `text` when the script was read: the
    /// script's own trust is bound to its content, and the text that is parsed is the text
    /// that has to be trusted, not the file as it is when read again.
    fn resolved_script_is_trusted(&self, file: &Path, text: Option<&str>) -> bool {
        use config::config_file::{is_script_trusted, is_script_trusted_for_content};
        !self.file_needs_own_trust()
            || self.config_source_is_global(file)
            || match text {
                Some(text) => is_script_trusted_for_content(file, text),
                None => is_script_trusted(file),
            }
    }

    /// [`Self::is_trusted`] for parsing `script`, the script [`Self::file_path`] resolved and
    /// read for that parse. A `file` template can render another path each time, and the file
    /// can change between two reads, so the path that is read and the text read from it are
    /// what is checked.
    pub(crate) fn is_trusted_to_read_script(&self, config: &Config, script: &TaskScript) -> bool {
        !script.refused
            && self.definition_is_trusted(config)
            && self.resolved_script_is_trusted(&script.path, script.text.as_deref().ok())
    }

    /// Whether only the operator wrote this task: every file it is defined in is their own
    /// (see [`Self::config_source_is_global`], as trust judges it), including a task file
    /// their config's task includes name from elsewhere, and it extends no template.
    /// Applying a template records the template's file as a config source, but some tasks are
    /// built before templates are applied, and a template can come from a project.
    fn is_operators(&self) -> bool {
        self.extends.is_none()
            && self
                .config_sources()
                .into_iter()
                .all(|path| self.config_source_is_global(path))
    }

    pub fn tool_args(&self) -> Result<Vec<ToolArg>> {
        let tools = self
            .tools
            .iter()
            .map(|(tool, value)| value.to_tool_arg(tool))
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

    pub fn new(path: &Path, prefix: &Path, config_root: &Path) -> Result<Task> {
        Ok(Self {
            name: name_from_path(prefix, path)?,
            config_source: path.to_path_buf(),
            config_root: Some(config_root.to_path_buf()),
            name_from_file: true,
            ..Default::default()
        })
    }

    pub async fn from_path(
        config: &Arc<Config>,
        path: &Path,
        prefix: &Path,
        config_root: &Path,
    ) -> Result<Task> {
        Self::from_path_with_cf(config, path, prefix, config_root, None).await
    }

    pub(crate) async fn from_path_with_cf(
        config: &Arc<Config>,
        path: &Path,
        prefix: &Path,
        config_root: &Path,
        cf: Option<Arc<dyn ConfigFile>>,
    ) -> Result<Task> {
        let mut task = Self::from_path_unrendered_with_cf(path, prefix, config_root, cf)?;
        task.render(config, config_root).await?;
        Ok(task)
    }

    pub fn from_path_unrendered_with_cf(
        path: &Path,
        prefix: &Path,
        config_root: &Path,
        cf: Option<Arc<dyn ConfigFile>>,
    ) -> Result<Task> {
        let mut task = Task::new(path, prefix, config_root)?;
        task.cf = cf;
        // Stripped before scanning: the header patterns anchor at the start of a line, so a
        // byte-order mark would hide a `#MISE` written on line 1 -- which is where a task with
        // an executable extension rather than a shebang puts it.
        let body = file::read_config_to_string(path)?;
        let info = parse_mise_header_toml(file::strip_utf8_bom(&body))?
            .into_iter()
            .filter_map(|toml| toml.as_table().cloned())
            .flatten()
            .fold(toml::Table::new(), |mut map, (key, value)| {
                // Merge tables so one field can be written per #MISE line:
                //   #MISE tools.terraform="1"
                //   #MISE tools.tflint="0"
                // See: https://github.com/jdx/mise/discussions/7839
                merge_header_value(&mut map, key, value);
                map
            });
        crate::secrets::check_toml_locations(crate::secrets::TomlShape::Header, &info, path)?;
        let decl = header_decl(info, path)?;
        // A script that is not executable cannot be run directly, so it is hidden whatever its
        // header says.
        let hidden = !file::is_executable(path) || decl.hide.unwrap_or_default();
        task.apply_decl(decl);
        task.hide = hidden;
        task.record_late_secret_env(path)?;
        task.file = Some(path.to_path_buf());
        task.file_from_discovery = true;
        Ok(task)
    }

    /// Records the task's own `env` values that use `{{ secrets.X }}`. Called where a task is
    /// loaded, before anything is appended to its env, so only the task's own directives are
    /// recorded. A value that mixes a reference with other template syntax is an error (T3).
    pub(crate) fn record_late_secret_env(&mut self, file: &Path) -> Result<()> {
        use crate::secrets::template;
        self.late_secret_env.retain(|l| l.overlay);
        let mut late = vec![];
        for directive in &self.env.0 {
            if let EnvDirective::Val(key, value, _) = directive
                && template::has_secret_ref(value)
            {
                let refs = template::secret_refs(value)
                    .map_err(|_| eyre!("{}", template::mixed_message(&self.name, key)))?;
                if template::dollar_before_ref(value) {
                    bail!(
                        "{}",
                        template::dollar_before_ref_message(&self.name, key, value)
                    );
                }
                late.push(crate::secrets::LateSecretEnv {
                    key: key.clone(),
                    template: value.clone(),
                    refs,
                    file: file.to_path_buf(),
                    overlay: false,
                });
            }
        }
        late.extend(std::mem::take(&mut self.late_secret_env));
        self.late_secret_env = late;
        Ok(())
    }

    /// Env directives in resolution order, without the values rendered at spawn. See
    /// [`Self::plan_late_env`].
    pub(crate) fn render_env_directives(&self) -> Vec<(EnvDirective, PathBuf)> {
        self.plan_late_env().0
    }

    /// The recorded `{{ secrets.X }}` values that still apply: the ones no later directive
    /// for the same key overrides.
    pub(crate) fn live_late_secret_env(&self) -> Vec<&crate::secrets::LateSecretEnv> {
        self.plan_late_env().1
    }

    /// Resolves env precedence for values rendered at spawn. Directives are applied in the
    /// order the env resolves in: inherited env, the task's own env (template entries first,
    /// dependency env last), then the overlay's. A recorded value is matched by key and text,
    /// once each, within the task's own env or within the overlay's, so identical text that
    /// arrived through dependency or run-entry env is not recorded and still fails as an
    /// undefined Tera variable.
    ///
    /// A recorded value is a writer like `Val`, `Age` and `Rm`. If it is the last writer for
    /// its key, every earlier directive for the key is dropped, and so is every `default` and
    /// `required`, which it satisfies. If a later writer follows, that directive stays and the
    /// recorded value is dropped from the live set: it is never granted, rendered or fetched.
    /// Directives that do not name their key (`_.file`, `_.source`, ...) are left alone.
    pub(crate) fn plan_late_env(
        &self,
    ) -> (
        Vec<(EnvDirective, PathBuf)>,
        Vec<&crate::secrets::LateSecretEnv>,
    ) {
        use mise_util::env::env_key_eq;
        let mut own = self.late_matcher(false);
        let mut overlay = self.late_matcher(true);
        let mut items: Vec<(&EnvDirective, PathBuf, Option<usize>)> = vec![];
        for d in &self.inherited_env.0 {
            items.push((d, self.config_source.clone(), None));
        }
        for d in &self.env.0 {
            items.push((d, self.config_source.clone(), own(d)));
        }
        for (d, source) in &self.overlay_env {
            items.push((d, source.clone(), overlay(d)));
        }
        fn writes(d: &EnvDirective) -> Option<&str> {
            match d {
                EnvDirective::Val(k, ..) | EnvDirective::Rm(k, _) => Some(k.as_str()),
                EnvDirective::Age { key, .. } => Some(key.as_str()),
                _ => None,
            }
        }
        let late_key = |i: usize| self.late_secret_env[i].key.as_str();
        // a recorded value is live when no later item writes its key
        let live_at: Vec<Option<usize>> = items
            .iter()
            .enumerate()
            .map(|(at, (_, _, late))| {
                let i = (*late)?;
                let key = late_key(i);
                let overridden = items[at + 1..].iter().any(|(d, _, l)| {
                    l.map_or_else(
                        || writes(d).is_some_and(|k| env_key_eq(k, key)),
                        |j| env_key_eq(late_key(j), key),
                    )
                });
                (!overridden).then_some(i)
            })
            .collect();
        let live_keys: Vec<&str> = live_at.iter().flatten().map(|i| late_key(*i)).collect();
        let mut directives = vec![];
        for (at, (d, source, late)) in items.iter().enumerate() {
            if late.is_some() {
                continue;
            }
            let covered = |key: &str| live_keys.iter().any(|k| env_key_eq(k, key));
            let drop = match d {
                EnvDirective::Default(k, ..) | EnvDirective::Required(k, _) => covered(k),
                other => writes(other).is_some_and(|k| {
                    // a live composite later in the list takes the key over
                    live_at[at + 1..]
                        .iter()
                        .flatten()
                        .any(|i| env_key_eq(late_key(*i), k))
                }),
            };
            if !drop {
                directives.push(((*d).clone(), source.clone()));
            }
        }
        let live = live_at
            .into_iter()
            .flatten()
            .map(|i| &self.late_secret_env[i])
            .collect();
        (directives, live)
    }

    fn late_matcher(&self, overlay: bool) -> impl FnMut(&EnvDirective) -> Option<usize> + use<'_> {
        self.late_matcher_with(overlay, mise_util::env::env_key_eq)
    }

    /// `eq` compares env names, so a test can run the case-insensitive (Windows) rule anywhere.
    fn late_matcher_with(
        &self,
        overlay: bool,
        eq: fn(&str, &str) -> bool,
    ) -> impl FnMut(&EnvDirective) -> Option<usize> + use<'_> {
        let mut remaining: Vec<(usize, &str, &str)> = self
            .late_secret_env
            .iter()
            .enumerate()
            .filter(|(_, l)| l.overlay == overlay)
            .map(|(i, l)| (i, l.key.as_str(), l.template.as_str()))
            .collect();
        move |directive| {
            let EnvDirective::Val(key, value, _) = directive else {
                return None;
            };
            let at = remaining
                .iter()
                .position(|(_, k, v)| eq(k, key) && *v == value.as_str())?;
            Some(remaining.remove(at).0)
        }
    }

    /// Every text in the task's env that could read another env var through a template:
    /// values and defaults under their key, and path-like directives under `_.file`,
    /// `_.path` and `_.source`.
    pub(crate) fn non_late_env_texts(&self) -> Vec<(String, String)> {
        self.render_env_directives()
            .into_iter()
            .flat_map(|(d, _)| match d {
                EnvDirective::Val(k, v, _) | EnvDirective::Default(k, v, _) => vec![(k, v)],
                EnvDirective::File(p, _) => vec![("_.file".to_string(), p)],
                EnvDirective::FileGroup(paths, _) => paths
                    .into_iter()
                    .map(|p| ("_.file".to_string(), p))
                    .collect(),
                EnvDirective::Path(p, _) => vec![("_.path".to_string(), p)],
                EnvDirective::Source(p, _) => vec![("_.source".to_string(), p)],
                EnvDirective::PythonVenv { path, .. } => vec![("_.python.venv".to_string(), path)],
                _ => vec![],
            })
            .collect()
    }

    /// The keys the task asks for: `secrets = [...]`, then the ones its env values name.
    pub fn secret_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .secrets
            .as_ref()
            .map(|s| s.names().to_vec())
            .unwrap_or_default();
        for late in self.live_late_secret_env() {
            for name in &late.refs {
                if !names.iter().any(|n| n == name.as_str()) {
                    names.push(name.to_string());
                }
            }
        }
        names
    }

    /// Add env vars that were inherited from parent tasks (e.g., via `run = [{ task = "..." }]`)
    /// These do NOT affect task identity/deduplication
    pub(crate) fn derive_env(&self, env_directives: &[EnvDirective]) -> Self {
        let mut new_task = self.clone();
        new_task.inherited_env.0.extend_from_slice(env_directives);
        new_task
    }

    /// Add env vars specified in dependency declarations (e.g., `depends = ["FOO=bar task"]`)
    /// These DO affect task identity/deduplication
    pub(crate) fn with_dependency_env(&self, env_directives: &[EnvDirective]) -> Self {
        let mut new_task = self.clone();
        new_task.env.0.extend_from_slice(env_directives);
        new_task
    }

    /// The name `mise tasks ls` shows and `MISE_TASK_NAME` carries.
    ///
    /// A file task drops a known script extension ([`SCRIPT_EXTENSIONS`]), so
    /// `mise-tasks/build.sh` is `build`; any other extension stays part of its name.
    /// A TOML task is shown exactly as it was declared, so `[tasks."test.unit"]` and
    /// `[tasks."test.e2e"]` stay two tasks rather than both showing as `test`.
    pub(crate) fn display_name(&self, all_tasks: &BTreeMap<String, Task>) -> String {
        if !self.name_from_file {
            return self.name.clone();
        }
        // Only the task part loses its extension: in `//projects/my.app:build.sh` the
        // dot in the monorepo path is not one.
        let display_name = strip_task_name_extension(&self.name);
        if display_name != self.name.as_str() && all_tasks.contains_key(display_name.as_ref()) {
            // this means another task has the name without an extension so use the full name
            self.name.clone()
        } else {
            display_name.into_owned()
        }
    }

    /// The name this task's environment and output use: [`Self::display_name`] once
    /// the task list has set it, the full name for a task built outside that list.
    pub(crate) fn shown_name(&self) -> &str {
        if self.display_name.is_empty() {
            &self.name
        } else {
            &self.display_name
        }
    }

    /// Whether this task has at least one of `tags`, which is how `--tag` selects tasks.
    pub fn has_any_tag(&self, tags: &[String]) -> bool {
        tags.iter().any(|tag| self.tags.contains(tag))
    }

    pub fn is_match(&self, pat: &str) -> bool {
        if self.name == pat || self.aliases.contains(&pat.to_string()) {
            return true;
        }

        // For pattern matching, we need to handle several cases:
        // 1. Simple pattern (e.g., "build") should match monorepo tasks (e.g., "//projects/my.app:build")
        // 2. Full pattern (e.g., "//projects/my.app:build") should only match exact path
        // 3. Known script extensions should be stripped for comparison, but only for a
        //    file task: a TOML task `lint.sh` is found only by the name it declares
        let strip = |name| {
            if self.name_from_file {
                strip_extension(name)
            } else {
                name
            }
        };

        let matches = if let Some((prefix, task_part)) = self.name.rsplit_once(':') {
            // Task name has a colon (e.g., "//projects/my.app:build.sh")
            let task_stripped = strip(task_part);

            if let Some((pat_prefix, pat_task)) = pat.rsplit_once(':') {
                // Pattern also has a colon - compare full paths
                prefix == pat_prefix && task_stripped == strip(pat_task)
            } else {
                // Pattern is simple (no colon) - just compare task names
                task_stripped == strip(pat)
            }
        } else {
            // Simple task name without colon (e.g., "build.sh")
            strip(&self.name) == strip(pat)
        };

        matches || self.aliases.contains(&pat.to_string())
    }

    pub async fn task_dir() -> Result<PathBuf> {
        let config = Config::get().await?;
        let cwd = dirs::CWD.clone().unwrap_or_default();
        let project_root = config.project_root.clone().unwrap_or(cwd);
        config::task_creation_dir_for_dir(&project_root, &config.config_files)
    }

    pub(crate) fn with_args(mut self, args: Vec<String>) -> Self {
        self.args = args;
        self
    }

    pub(crate) fn prefix(&self) -> String {
        let max_width = 40;
        let mut inner = if self.show_args_in_prefix && !self.args.is_empty() {
            let s = format!("{} {}", self.display_name, self.args.join(" "));
            s.trim().to_string()
        } else {
            self.display_name.clone()
        };
        if let Some(label) = self.matrix_label() {
            inner = format!("{inner} {label}");
        }
        if env::should_truncate() {
            format!("[{}]", console::truncate_str(&inner, max_width, "…"))
        } else {
            format!("[{inner}]")
        }
    }

    pub fn run(&self) -> &Vec<RunEntry> {
        if cfg!(windows) && (self.run_windows_declared || !self.run_windows.is_empty()) {
            &self.run_windows
        } else {
            &self.run
        }
    }

    /// Returns only the script strings from the run entries (without rendering)
    pub(crate) fn run_script_strings(&self) -> Vec<String> {
        self.run()
            .iter()
            .filter_map(|e| match e {
                RunEntry::Script(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    /// Whether both are the same task, whatever args, env or phase each runs with. A global
    /// task and the project task that shadows it share a name but are not the same.
    fn is_same_definition(&self, other: &Task) -> bool {
        self.name == other.name && self.global == other.global
    }

    pub(crate) fn all_depends(&self, tasks: &BTreeMap<String, Task>) -> Result<Vec<Task>> {
        let tasks_ref = build_task_ref_map(tasks.iter());
        let mut visited = HashSet::from([(self.name.clone(), self.global)]);
        self.all_depends_recursive(&tasks_ref, &mut visited)
    }

    fn all_depends_recursive(
        &self,
        tasks: &BTreeMap<String, &Task>,
        visited: &mut HashSet<(String, bool)>,
    ) -> Result<Vec<Task>> {
        if let Some(err) = self.workspace_error() {
            bail!("{err}");
        }
        let mut depends: Vec<Task> = self
            .depends
            .iter()
            .chain(self.depends_post.iter())
            .filter(|td| !self.dep_is_unrendered(td))
            .map(|td| match_tasks_with_context(tasks, td, Some(self)))
            .flatten_ok()
            .filter_ok(|t| !t.is_same_definition(self))
            .collect::<Result<Vec<_>>>()?;

        // Collect transitive dependencies without following the same task twice.
        // Cycle detection happens after the runtime graph has resolved wait_for,
        // depends_post direction, usage templates, args, and environment variants.
        for dep in depends.clone() {
            if !visited.insert((dep.name.clone(), dep.global)) {
                continue;
            }
            let mut extra = dep.all_depends_recursive(tasks, visited)?;
            extra.retain(|t| !t.is_same_definition(self)); // prevent depending on ourself
            depends.extend(extra);
        }
        let depends = depends.into_iter().unique().collect();
        Ok(depends)
    }

    pub(crate) async fn resolve_depends(
        &self,
        config: &Arc<Config>,
        tasks_to_run: &[Task],
    ) -> Result<ResolvedTaskDependencies> {
        use crate::task::TaskLoadContext;

        if let Some(err) = self.workspace_error() {
            bail!("{err}");
        }
        let tasks_to_run: HashSet<&Task> = tasks_to_run.iter().collect();

        // Build context with path hints from self, tasks_to_run, and dependency patterns
        // Resolve patterns before extracting paths to handle local deps (e.g., ":A")
        let path_hints: Vec<String> = once(&self.name)
            .chain(tasks_to_run.iter().map(|t| &t.name))
            .filter_map(|name| extract_monorepo_path(name))
            .chain(
                self.depends
                    .iter()
                    .chain(self.wait_for.iter())
                    .chain(self.depends_post.iter())
                    .map(|td| resolve_task_pattern(&td.task, Some(self)))
                    .filter_map(|resolved| extract_monorepo_path(&resolved)),
            )
            .unique()
            .collect();

        let ctx = if !path_hints.is_empty() {
            Some(TaskLoadContext {
                path_hints,
                load_all: false,
                ..Default::default()
            })
        } else {
            None
        };

        let all_tasks = config.tasks_with_context(ctx.as_ref()).await?;
        let tasks = build_task_ref_map(all_tasks.iter());
        // Skip deps with unresolved {{usage.*}} references — they'll be resolved
        // later when render_runtime_templates_with_usage() is called with actual arg values.
        // A dependency with a `matrix` runs as each of its cells.
        let depends = self
            .depends
            .iter()
            .filter(|td| !self.dep_is_unrendered(td))
            .map(|td| {
                match_tasks_with_context(&tasks, td, Some(self)).and_then(task_matrix::expand_all)
            })
            .flatten_ok()
            .collect_vec();
        let wait_for = self
            .wait_for
            .iter()
            .filter(|td| !self.dep_is_unrendered(td))
            .map(|td| {
                match_tasks_with_context(&tasks, td, Some(self))
                    .map(|tasks| tasks.into_iter().map(|t| (t, td)).collect_vec())
            })
            .flatten_ok()
            .map(|r| {
                let (t, td) = r?;
                if td.env.is_empty() && td.args.is_empty() {
                    // Name-based matching: wait for any running instance of this task
                    // regardless of env/args variant (e.g., "VERBOSE=1 setup" matches "setup").
                    // Return the actual task from tasks_to_run so the dependency graph
                    // gets the correct env/args-variant node.
                    let running = tasks_to_run
                        .iter()
                        .filter(|tr| tr.is_same_definition(&t))
                        .collect_vec();
                    // A matrix task runs as each of its cells, and every one is waited for.
                    let take = if running.iter().any(|tr| tr.matrix_cell.is_some()) {
                        running.len()
                    } else {
                        1
                    };
                    Ok(running
                        .into_iter()
                        .take(take)
                        .map(|tr| (*tr).clone())
                        .collect_vec())
                } else {
                    // Full identity matching: user explicitly wants a specific env/args variant,
                    // which a matrix task runs as each of its cells, whatever versions they have.
                    Ok(tasks_to_run
                        .iter()
                        .filter(|tr| {
                            let tr: &Task = tr;
                            tr == &t || crate::task::deps::is_cell_of(tr, &t)
                        })
                        .map(|tr| (*tr).clone())
                        .collect_vec())
                }
            })
            .flatten_ok()
            .collect_vec();
        let depends_post = self
            .depends_post
            .iter()
            .filter(|td| !self.dep_is_unrendered(td))
            .map(|td| {
                match_tasks_with_context(&tasks, td, Some(self)).and_then(task_matrix::expand_all)
            })
            .flatten_ok()
            .filter_ok(|t| !t.is_same_definition(self))
            .collect::<Result<Vec<_>>>()?;
        let depends = depends
            .into_iter()
            .filter_ok(|t| !t.is_same_definition(self))
            .collect::<Result<_>>()?;
        let wait_for = wait_for
            .into_iter()
            .filter_ok(|t| !t.is_same_definition(self))
            .collect::<Result<_>>()?;
        Ok(ResolvedTaskDependencies {
            depends,
            wait_for,
            depends_post,
        })
    }

    /// Expands `^task` dependencies to the matching task in every upstream workspace project.
    ///
    /// Each expanded dependency is optional because not every project in the dependency closure
    /// needs to implement the requested task. The workspace graph traversal still continues
    /// through those projects so matching tasks farther upstream are retained.
    pub(crate) fn resolve_workspace_task_dependencies(
        &mut self,
        graph: &workspace::WorkspaceProjectGraph,
        project_ids_by_root: &BTreeMap<PathBuf, BTreeSet<workspace::ProjectId>>,
    ) -> Result<()> {
        if self
            .depends_post
            .iter()
            .chain(&self.wait_for)
            .any(|dep| dep.task.starts_with('^'))
        {
            bail!("^task dependencies are supported only in depends");
        }
        if !self.depends.iter().any(|dep| dep.task.starts_with('^')) {
            return Ok(());
        }

        let project_ids = self.workspace_project_ids(graph, project_ids_by_root);

        if project_ids.is_empty() {
            if let Some(error) = graph.provider_discovery_error() {
                self.workspace_dependency_error = Some(format!(
                    "failed to resolve upstream task dependencies because workspace provider \
                     discovery failed: {error}"
                ));
                return Ok(());
            }
            self.depends
                .retain(|dependency| !dependency.task.starts_with('^'));
            if let Some(raw) = &mut self.depends_raw {
                raw.retain(|dependency| !dependency.task.starts_with('^'));
            }
            return Ok(());
        }

        let upstream_roots = upstream_project_roots(graph, &project_ids)?;

        fn expand(dependencies: &mut Vec<TaskDep>, upstream_roots: &BTreeSet<PathBuf>) {
            let mut expanded = Vec::new();
            for dependency in dependencies.iter() {
                let Some(task_name) = dependency
                    .task
                    .strip_prefix('^')
                    .filter(|task_name| !task_name.is_empty())
                else {
                    expanded.push(dependency.clone());
                    continue;
                };

                expanded.extend(upstream_roots.iter().map(|root| {
                    let mut dependency = dependency.clone();
                    let scope = if root.as_os_str().is_empty() || root == Path::new(".") {
                        "//".to_string()
                    } else {
                        format!("//{}", root.to_string_lossy().replace('\\', "/"))
                    };
                    dependency.task = format!("{scope}:{task_name}");
                    dependency.optional = true;
                    dependency
                }));
            }
            *dependencies = expanded;
        }

        expand(&mut self.depends, &upstream_roots);
        if let Some(raw) = &mut self.depends_raw {
            expand(raw, &upstream_roots);
        }
        Ok(())
    }

    /// The workspace projects this task belongs to: the ones its provider-scoped names
    /// refer to, or else the ones rooted at its config root.
    fn workspace_project_ids(
        &self,
        graph: &workspace::WorkspaceProjectGraph,
        project_ids_by_root: &BTreeMap<PathBuf, BTreeSet<workspace::ProjectId>>,
    ) -> BTreeSet<workspace::ProjectId> {
        let mut project_ids = BTreeSet::new();
        let stable_task_names = once(self.name.as_str())
            .chain(self.aliases.iter().map(String::as_str))
            .filter(|name| is_workspace_project_task(name));

        for name in stable_task_names {
            let (project_id, _) = name
                .split_once('#')
                .expect("workspace project task contains #");
            if let Ok(project_id) = project_id.parse::<workspace::ProjectId>()
                && graph.get(&project_id).is_some()
            {
                project_ids.insert(project_id);
            }
        }

        if project_ids.is_empty()
            && let Some(config_root) = self.config_root.as_deref()
        {
            let config_root = file::desymlink_path(config_root);
            project_ids.extend(
                project_ids_by_root
                    .get(&config_root)
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
        }
        project_ids
    }

    /// Puts back the `sources` that `^glob` expansion replaced.
    pub(crate) fn restore_unexpanded_sources(&mut self, upstream: &UpstreamSources) {
        self.sources = upstream.unexpanded.clone();
    }

    /// Whether this task needs to know its upstream projects: it has a `^glob` source, or
    /// could get one later from a usage argument or a remote task file.
    pub(crate) fn may_have_upstream_sources(&self) -> bool {
        self.sources
            .iter()
            .any(|source| split_upstream_source(source).is_some())
            || self
                .raw_sources
                .iter()
                .flatten()
                .any(|source| tera_template_has_usage_ref(source))
            || self.file.as_ref().is_some_and(|file| {
                task_fetcher::TaskFetcher::is_remote_source(&file.to_string_lossy())
            })
    }

    /// Whether this task lists `^glob` sources, so its `sources` follow the workspace graph.
    pub(crate) fn tracks_upstream_sources(&self) -> bool {
        self.upstream_sources.as_ref().is_some_and(|upstream| {
            upstream
                .unexpanded
                .iter()
                .any(|source| split_upstream_source(source).is_some())
        })
    }

    /// The directories of every project upstream of this task's projects.
    pub(crate) fn upstream_project_dirs(
        &self,
        graph: &workspace::WorkspaceProjectGraph,
        project_ids_by_root: &BTreeMap<PathBuf, BTreeSet<workspace::ProjectId>>,
        workspace_root: &Path,
    ) -> Result<Vec<PathBuf>, String> {
        // An incomplete graph could leave out an upstream project and skip a stale task.
        if let Some(error) = graph.provider_discovery_error() {
            return Err(format!("workspace provider discovery failed: {error}"));
        }
        let project_ids = self.workspace_project_ids(graph, project_ids_by_root);
        let roots =
            upstream_project_roots(graph, &project_ids).map_err(|err| format!("{err:#}"))?;
        Ok(roots
            .iter()
            .map(|root| file::desymlink_path(&workspace_root.join(root)))
            .collect())
    }

    /// Records what `^glob` sources stand for and expands the ones the task has now.
    /// A problem is kept on the task, which then fails when it runs, rather than on the
    /// whole task list or in a pattern that matches nothing.
    pub(crate) async fn set_upstream_sources(
        &mut self,
        config: &Arc<Config>,
        dirs: Result<Vec<PathBuf>, String>,
    ) {
        self.upstream_sources = Some(Box::new(UpstreamSources {
            dirs,
            unexpanded: self.sources.clone(),
            error: None,
        }));
        self.expand_upstream_sources_or_record(config).await;
    }

    pub(crate) async fn expand_upstream_sources_or_record(&mut self, config: &Arc<Config>) {
        let error = Box::pin(self.expand_upstream_sources(config)).await.err();
        if let Some(upstream) = &mut self.upstream_sources {
            upstream.error = error.map(|err| format!("{err:#}"));
        }
    }

    /// Why this task cannot run: its `^task` dependencies or `^glob` sources are unknown.
    fn workspace_error(&self) -> Option<&str> {
        self.workspace_dependency_error.as_deref().or_else(|| {
            self.upstream_sources
                .as_ref()
                .and_then(|upstream| upstream.error.as_deref())
        })
    }

    /// Expands each `^glob` in the recorded sources to `glob` in every upstream project,
    /// written relative to the task's directory, the way a task would list those files by
    /// hand. It runs again whenever `sources` or that directory can have changed.
    async fn expand_upstream_sources(&mut self, config: &Arc<Config>) -> Result<()> {
        if !self.tracks_upstream_sources() {
            return Ok(());
        }
        let Some(upstream) = self.upstream_sources.as_deref().cloned() else {
            return Ok(());
        };
        let context = format!(
            "failed to resolve upstream `^` sources of task {}",
            self.name
        );
        let dirs = upstream
            .dirs
            .map_err(|reason| eyre!("{reason}"))
            .wrap_err_with(|| context.clone())?;
        // The directory the up-to-date check resolves `sources` from.
        let task_dir = task_source_checker::task_cwd(self, config)
            .await
            .wrap_err_with(|| context.clone())?;
        let task_dir = file::desymlink_path(&task_dir);
        let dirs = dirs
            .iter()
            .map(|dir| {
                relative_source_dir(&task_dir, dir).ok_or_else(|| {
                    eyre!(
                        "upstream project {} is on a different drive from the task directory {}",
                        dir.display(),
                        task_dir.display()
                    )
                })
            })
            .collect::<Result<Vec<_>>>()
            .wrap_err_with(|| context.clone())?;
        let mut sources = upstream.unexpanded;
        expand_upstream_sources(&mut sources, &dirs).wrap_err_with(|| context)?;
        self.sources = sources;
        Ok(())
    }

    pub(crate) fn set_workspace_task_dependency_error(&mut self, error: &eyre::Report) {
        if self
            .depends_post
            .iter()
            .chain(&self.wait_for)
            .any(|dep| dep.task.starts_with('^'))
        {
            self.workspace_dependency_error =
                Some("^task dependencies are supported only in depends".to_string());
        } else if self.depends.iter().any(|dep| dep.task.starts_with('^')) {
            self.workspace_dependency_error = Some(format!(
                "failed to resolve upstream task dependencies because the workspace project graph \
                 could not be loaded: {error:#}"
            ));
        }
    }

    /// True when the `task.skip` setting names this task. A parallel script is part of its task,
    /// not a configured task, so a skipped task that shares its generated name does not skip it.
    pub(crate) fn skipped_by_setting(&self) -> bool {
        self.run_phase != TaskRunPhase::Script
            && config::Settings::get().task.skip.contains(&self.name)
    }

    /// True when mise should not run the usage parser against this task's
    /// args. Either the task opted in via `raw_args = true`, or the user
    /// passed `--help`/`-h` after `--` for an ad-hoc passthrough.
    ///
    /// The `--` separator is the boundary between mise parsing and task
    /// parsing, so task-side help flags remain literal task arguments.
    pub(crate) fn should_bypass_usage_parser(&self) -> bool {
        if self.raw_args {
            return true;
        }
        self.trailing_args
            .iter()
            .any(|a| a == "--help" || a == "-h")
    }

    /// Reconstruct the command-line separator the outer CLI consumed before populating
    /// `trailing_args` when the active usage command requires or preserves it.
    pub(crate) fn args_for_usage_parser(&self, spec: &usage::Spec, args: &[String]) -> Vec<String> {
        if self.trailing_args.is_empty() {
            return args.to_vec();
        }

        debug_assert!(
            args.ends_with(&self.trailing_args),
            "task trailing_args must be a suffix of the arguments passed to usage"
        );
        let Some(prefix) = args.strip_suffix(self.trailing_args.as_slice()) else {
            return args.to_vec();
        };
        debug_assert!(
            self.args.ends_with(&self.trailing_args),
            "task trailing_args must be a suffix of task args"
        );
        let Some(task_prefix) = self.args.strip_suffix(self.trailing_args.as_slice()) else {
            return args.to_vec();
        };
        if !usage_command_for_args(spec, task_prefix)
            .args
            .iter()
            .any(|arg| {
                matches!(
                    arg.double_dash,
                    usage::SpecDoubleDashChoices::Required | usage::SpecDoubleDashChoices::Preserve
                )
            })
        {
            return args.to_vec();
        }

        prefix
            .iter()
            .cloned()
            .chain(once("--".to_string()))
            .chain(self.trailing_args.iter().cloned())
            .collect()
    }

    fn populate_spec_metadata(&self, spec: &mut usage::Spec) {
        spec.name = self.display_name.clone();
        spec.bin = self.display_name.clone();
        if spec.cmd.help.is_none() {
            spec.cmd.help = Some(self.description.clone());
        }
        spec.cmd.name = self.display_name.clone();
        spec.cmd.aliases = self.aliases.clone();
        if spec.cmd.before_help.is_none()
            && spec.cmd.before_help_long.is_none()
            && !self.depends.is_empty()
        {
            spec.cmd.before_help_long =
                Some(format!("- Depends: {}", self.depends.iter().join(", ")));
        }
        spec.cmd.usage = spec.cmd.usage();
    }

    fn populate_usage_about(&self, spec: &mut usage::Spec) {
        let has_usage_spec = has_any_args_defined(spec)
            || has_any_usage_spec(spec)
            || !self.usage.trim().is_empty()
            || !spec.cmd.usage.is_empty();
        if has_usage_spec
            && !self.description.is_empty()
            && spec.cmd.help.as_deref() == Some(self.description.as_str())
        {
            if spec.about.is_none() {
                spec.about = Some(
                    self.description
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                );
            }
            if spec.about_long.is_none() && self.description.contains('\n') {
                spec.about_long = Some(self.description.clone());
            }
        }
    }
    /// The task's usage spec and its rendered `run` scripts, rendered in the scope of
    /// [`Self::render`].
    pub(crate) async fn parse_usage_spec_with_vars(
        &self,
        config: &Arc<Config>,
        cwd: Option<PathBuf>,
        env: &EnvMap,
        extras: TaskTemplateExtras,
    ) -> Result<(usage::Spec, Vec<String>)> {
        let file = self.read_script_to_run(config).await?;
        self.parse_usage_spec_with_file(config, cwd, env, extras, file)
            .await
    }

    /// The script a `file` task runs, read, after the check that the run would not refuse it:
    /// a script the run would refuse is not read, nor is what its spec includes.
    async fn read_script_to_run(&self, config: &Arc<Config>) -> Result<Option<TaskScript>> {
        match self.file_path(config).await? {
            Some(path) => {
                self.ensure_linked_script_can_run(&path)?;
                Ok(Some(TaskScript::read(path)))
            }
            None => Ok(None),
        }
    }

    /// The task's usage spec, for reading its argument values. Its `run` scripts render only
    /// so that `arg()`, `option()` and `flag()` declare their args, and one that fails to
    /// render is left for the run to report: before the task runs (to render `sources`,
    /// `outputs` or dependencies) its own `tools` are not installed yet, so a script that
    /// reads `{{ tools.<name> }}` cannot render (#16234).
    pub(crate) async fn parse_usage_spec_for_values(
        &self,
        config: &Arc<Config>,
        env: &EnvMap,
        extras: TaskTemplateExtras,
    ) -> Result<usage::Spec> {
        let file = self.read_script_to_run(config).await?;
        self.parse_usage_spec_for_values_from(config, env, extras, file)
            .await
    }

    /// [`Self::parse_usage_spec_for_values`] read from `file`, the script [`Self::file_path`]
    /// resolved and already read, for a caller that checked that text before the parse.
    async fn parse_usage_spec_for_values_from(
        &self,
        config: &Arc<Config>,
        env: &EnvMap,
        extras: TaskTemplateExtras,
        file: Option<TaskScript>,
    ) -> Result<usage::Spec> {
        let parse = self.parse_usage_spec_with_file_unscoped(config, None, env, extras, file, true);
        Ok(in_task_template_scope(self.is_operators(), parse).await?.0)
    }

    /// [`Self::parse_usage_spec_with_vars`] with `file`, the script [`Self::file_path`]
    /// resolved and already read, for a caller that checked that text before the parse.
    async fn parse_usage_spec_with_file(
        &self,
        config: &Arc<Config>,
        cwd: Option<PathBuf>,
        env: &EnvMap,
        extras: TaskTemplateExtras,
        file: Option<TaskScript>,
    ) -> Result<(usage::Spec, Vec<String>)> {
        let parse = self.parse_usage_spec_with_file_unscoped(config, cwd, env, extras, file, false);
        in_task_template_scope(self.is_operators(), parse).await
    }

    async fn parse_usage_spec_with_file_unscoped(
        &self,
        config: &Arc<Config>,
        cwd: Option<PathBuf>,
        env: &EnvMap,
        extras: TaskTemplateExtras,
        file: Option<TaskScript>,
        spec_only: bool,
    ) -> Result<(usage::Spec, Vec<String>)> {
        let mut env = env.clone();
        if !self.raw_args {
            clear_usage_env(&mut env);
        }
        let (mut spec, scripts) = if let Some(file) = file {
            let include_env = self.usage_include_env(config, &file.path);
            let inherited = TaskScriptParser::new(match cwd.clone() {
                Some(cwd) => Some(cwd),
                None => self.dir(config).await?,
            })
            .render_inherited_usage(config, self, false, Some(&env))
            .await?;
            (
                // running the task is the consent to read what its spec includes
                parse_task_script_usage_or_warn(&file, Some(&include_env), &inherited, true),
                vec![],
            )
        } else {
            let scripts_only = self.run_script_strings();
            let parser_dir = match cwd {
                Some(cwd) => Some(cwd),
                None => self.dir(config).await?,
            };
            let (scripts, spec) = self
                .make_script_parser(config, parser_dir, extras)
                .await
                .with_spec_only(spec_only)
                .parse_run_scripts(config, self, &scripts_only, &env)
                .await?;
            (spec, scripts)
        };
        self.populate_spec_metadata(&mut spec);
        self.populate_usage_about(&mut spec);
        Ok((spec, scripts))
    }

    /// Build the script parser for this task.
    ///
    /// The source baseline is resolved here rather than inside the parser
    /// because `task_source_files(only_changed=true)` needs the marker written
    /// under the task's *real* working directory, and only this layer has the
    /// config needed to determine it.
    async fn make_script_parser(
        &self,
        config: &Arc<Config>,
        cwd: Option<PathBuf>,
        extras: TaskTemplateExtras,
    ) -> TaskScriptParser {
        let parser = TaskScriptParser::new(cwd);
        // Skipped for a task with no sources: `task_source_files()` returns an
        // empty array there regardless, and resolving the baseline would mean
        // a `task_cwd` call — and with it a possible `dir` template render —
        // that the task would not otherwise pay for.
        let parser = if self.sources.is_empty() {
            parser
        } else if self.run_phase == TaskRunPhase::Script {
            match &self.parallel_parent.source_baseline {
                Some(baseline) => parser.with_baseline(baseline.clone()),
                None => parser,
            }
        } else {
            match task_source_checker::source_baseline_path(self, config).await {
                Ok(baseline) => parser.with_baseline(baseline),
                Err(err) => {
                    // Without a baseline `only_changed` falls back to reporting
                    // every source, which is the safe direction.
                    trace!(
                        "could not resolve source baseline for task {}: {err:?}",
                        self.name
                    );
                    parser
                }
            }
        };
        parser.with_extras(extras)
    }

    /// Parse usage spec for display purposes without expensive environment rendering
    pub async fn parse_usage_spec_for_display(&self, config: &Arc<Config>) -> Result<usage::Spec> {
        Ok(self
            .parse_usage_spec_for_display_inner(config, false)
            .await?
            .0)
    }

    /// [`Self::parse_usage_spec_for_display`] read from `file`, the script
    /// [`Self::file_path`] already resolved, so a caller that trust-checked that path parses
    /// the same script rather than whatever the `file` template yields the second time.
    async fn parse_usage_spec_for_display_from(
        &self,
        config: &Arc<Config>,
        file: Option<TaskScript>,
    ) -> Result<usage::Spec> {
        Ok(self
            .parse_usage_spec_for_display_with_file(config, false, file)
            .await?
            .0)
    }

    /// [`Self::parse_usage_spec_for_display`], and whether the task is trusted to run the
    /// commands its spec names (`complete run=`, `mount`), decided for the script the spec was
    /// read from.
    pub async fn parse_usage_spec_for_completion(
        &self,
        config: &Arc<Config>,
    ) -> Result<(usage::Spec, bool)> {
        let (spec, trusted) = self
            .parse_usage_spec_for_display_inner(config, false)
            .await?;
        let trusted = match trusted {
            Some(trusted) => trusted,
            None => self.is_trusted(config).await,
        };
        Ok((spec, trusted))
    }

    /// Parse usage spec like [`Self::parse_usage_spec_for_display`], except that a file task
    /// whose `#USAGE` spec does not parse is an error rather than a warning and an empty spec.
    /// Checking the spec is what `mise tasks validate` is for.
    pub async fn parse_usage_spec_for_validation(
        &self,
        config: &Arc<Config>,
    ) -> Result<usage::Spec> {
        Ok(self
            .parse_usage_spec_for_display_inner(config, true)
            .await?
            .0)
    }

    /// The spec, and for a task with a `file`, whether the task is trusted to read that script.
    async fn parse_usage_spec_for_display_inner(
        &self,
        config: &Arc<Config>,
        strict: bool,
    ) -> Result<(usage::Spec, Option<bool>)> {
        let file = match self.read_script_for_inspection(config, strict).await {
            Ok(file) => file,
            // Like a broken spec: a `file` template that does not render must not break the
            // listing and completion of every other task. `mise tasks validate` reports it.
            Err(err) if !strict => {
                warn!("task {}: {err:#}", self.name);
                let mut spec = usage::Spec::default();
                self.populate_spec_metadata(&mut spec);
                self.populate_usage_about(&mut spec);
                return Ok((spec, None));
            }
            Err(err) => return Err(err),
        };
        self.parse_usage_spec_for_display_with_file(config, strict, file)
            .await
    }

    /// The script [`Self::file_path`] resolves to, read for a command that looks at the task
    /// without running it: listing, completion, `mise tasks info`, `mise tasks deps` and
    /// `mise tasks validate`. `None` for a task with no `file`.
    ///
    /// A script the run refuses ([`Self::ensure_linked_script_can_run`]) is not read for them
    /// either. With `strict`, as `mise tasks validate` checks the spec, the refusal is the
    /// error. Otherwise the task shows no usage spec, as a script with no `#USAGE` lines would.
    async fn read_script_for_inspection(
        &self,
        config: &Arc<Config>,
        strict: bool,
    ) -> Result<Option<TaskScript>> {
        let Some(path) = self.file_path(config).await? else {
            return Ok(None);
        };
        match self.ensure_linked_script_can_run(&path) {
            Ok(()) => Ok(Some(TaskScript::read(path))),
            Err(err) if strict => Err(err),
            Err(err) => {
                debug!("not reading the script of task {}: {err:#}", self.name);
                Ok(Some(TaskScript::refused(path)))
            }
        }
    }

    async fn parse_usage_spec_for_display_with_file(
        &self,
        config: &Arc<Config>,
        strict: bool,
        file: Option<TaskScript>,
    ) -> Result<(usage::Spec, Option<bool>)> {
        let parse = self.parse_usage_spec_for_display_with_file_unscoped(config, strict, file);
        in_task_template_scope(self.is_operators(), parse).await
    }

    async fn parse_usage_spec_for_display_with_file_unscoped(
        &self,
        config: &Arc<Config>,
        strict: bool,
        file: Option<TaskScript>,
    ) -> Result<(usage::Spec, Option<bool>)> {
        // The directory only feeds script parsing here. A broken `dir` template is reported
        // by `mise tasks validate` and when the task runs, so it does not fail the spec.
        let dir = self.dir(config).await.unwrap_or(None);
        let mut file_trusted = None;
        let mut spec = if let Some(file) = file {
            let env = self.usage_include_env(config, &file.path);
            let inherited = TaskScriptParser::new(dir.clone())
                .render_inherited_usage(config, self, false, None)
                .await?;
            // Listing, completing and validating a task are not consent to read the files
            // its spec names. The text checked is the text parsed.
            let trusted = self.is_trusted_to_read_script(config, &file);
            file_trusted = Some(trusted);
            if strict {
                parse_task_script_usage_checked(&file, Some(&env), &inherited, trusted)?
            } else {
                parse_task_script_usage_or_warn(&file, Some(&env), &inherited, trusted)
            }
        } else {
            let scripts_only = self.run_script_strings();
            let parsed = TaskScriptParser::new(dir)
                .parse_run_scripts_for_spec_only(config, self, &scripts_only)
                .await;
            match parsed {
                Ok(spec) => spec,
                // Like a file task's broken `#USAGE`: one bad spec must not break the
                // completion and docs of every other task.
                Err(err) if !strict => {
                    warn!("{err}");
                    usage::Spec::default()
                }
                Err(err) => return Err(err),
            }
        };
        self.populate_spec_metadata(&mut spec);
        self.populate_usage_about(&mut spec);
        Ok((spec, file_trusted))
    }

    /// Parse usage metadata without resolving task- or subproject-specific
    /// environment directives. This is used before the scheduler starts, where
    /// source/module hooks must not run ahead of task dependencies.
    pub(crate) async fn parse_usage_spec_for_preflight(
        &self,
        config: &Arc<Config>,
    ) -> Result<usage::Spec> {
        let parse = self.parse_usage_spec_for_preflight_unscoped(config);
        in_task_template_scope(self.is_operators(), parse).await
    }

    async fn parse_usage_spec_for_preflight_unscoped(
        &self,
        config: &Arc<Config>,
    ) -> Result<usage::Spec> {
        let mut spec = if let Some(file) = self.file_path_raw() {
            // a script the run would refuse is not read, nor is what its spec includes
            self.ensure_linked_script_can_run(&file)?;
            let env = self.usage_include_env(config, &file);
            let inherited = TaskScriptParser::new(self.config_root.clone())
                .render_inherited_usage(config, self, true, None)
                .await?;
            // preflight is part of the run
            let script = TaskScript::read(file);
            parse_task_script_usage_or_warn(&script, Some(&env), &inherited, true)
        } else {
            let scripts_only = self.run_script_strings();
            TaskScriptParser::new(self.config_root.clone())
                .parse_run_scripts_for_preflight(config, self, &scripts_only)
                .await?
        };
        self.populate_spec_metadata(&mut spec);
        self.populate_usage_about(&mut spec);
        Ok(spec)
    }

    fn usage_include_env(&self, config: &Config, file: &Path) -> EnvMap {
        let mut env = env::PRISTINE_ENV.clone();
        let path = task_executor::task_env_path;
        env.insert("MISE_TASK_FILE".to_string(), path(file));
        if let Some(dir) = file.parent() {
            env.insert("MISE_TASK_DIR".to_string(), path(dir));
        }
        if let Some(root) = &self.config_root {
            env.insert("MISE_CONFIG_ROOT".to_string(), path(root));
        }
        let project_root = if self.global || self.is_remote() {
            config.project_root.as_ref().or(self.config_root.as_ref())
        } else {
            self.config_root.as_ref().or(config.project_root.as_ref())
        };
        if let Some(root) = project_root {
            env.insert("MISE_PROJECT_ROOT".to_string(), path(root));
        }
        env
    }

    pub(crate) fn validate_template_syntax_for_preflight(&self, input: &str) -> Result<()> {
        TaskScriptParser::new(self.config_root.clone()).validate_template_syntax(self, input)
    }

    /// The task's `run` scripts rendered with `args`, in the scope of [`Self::render`].
    /// `run_shell` is `mise run --shell`, which runs a script with no shebang when the task sets
    /// no `shell`; the template functions quote their values for the shell that reads the script.
    pub(crate) async fn render_run_scripts_with_args(
        &self,
        config: &Arc<Config>,
        cwd: Option<PathBuf>,
        args: &[String],
        env: &EnvMap,
        extras: TaskTemplateExtras,
        run_shell: Option<String>,
    ) -> Result<Vec<(String, Vec<String>)>> {
        let render =
            self.render_run_scripts_with_args_unscoped(config, cwd, args, env, extras, run_shell);
        in_task_template_scope(self.is_operators(), render).await
    }

    async fn render_run_scripts_with_args_unscoped(
        &self,
        config: &Arc<Config>,
        cwd: Option<PathBuf>,
        args: &[String],
        env: &EnvMap,
        extras: TaskTemplateExtras,
        run_shell: Option<String>,
    ) -> Result<Vec<(String, Vec<String>)>> {
        let parsed = self
            .parse_usage_spec_with_vars(config, cwd.clone(), env, extras.clone())
            .await;
        let (spec, scripts) = match parsed {
            Ok(parsed) => parsed,
            // A task that bypasses the usage parser never uses its spec, so a broken one
            // (a missing `include`, a parse error) must not keep the task from running.
            Err(err) if self.should_bypass_usage_parser() => {
                let mut without_usage = self.clone();
                without_usage.usage = String::new();
                let fallback = without_usage
                    .parse_usage_spec_with_vars(config, cwd.clone(), env, extras.clone())
                    .await
                    .map_err(|retry_err| {
                        eyre!("{retry_err}\n\nthe task's usage spec also failed to load:\n{err}")
                    })?;
                warn!("{err}");
                fallback
            }
            Err(err) => return Err(err),
        };
        // Skip the usage parser entirely when the task opts into raw arg
        // passthrough, or when the user explicitly asked for `--help`/`-h`
        // to reach the underlying command via `mise run task -- --help`.
        // Without this bypass the usage crate intercepts `--help` even after
        // `--`, which breaks proxy tasks that wrap tools with their own
        // argument parsers.
        if !self.should_bypass_usage_parser() && has_any_args_defined(&spec) {
            let mut env = env.clone();
            clear_usage_env(&mut env);
            let args = self.args_for_usage_parser(&spec, args);
            let parser_dir = match cwd {
                Some(cwd) => Some(cwd),
                None => self.dir(config).await?,
            };
            let scripts_only = self.run_script_strings();
            let scripts = self
                .make_script_parser(config, parser_dir, extras)
                .await
                .with_run_shell(run_shell)
                .parse_run_scripts_with_args(config, self, &scripts_only, &env, &args, &spec)
                .await?;
            Ok(scripts.into_iter().map(|s| (s, vec![])).collect())
        } else {
            Ok(scripts
                .iter()
                .enumerate()
                .map(|(i, script)| {
                    // only pass args to the last script if no formal args are defined,
                    // and never to a `{ parallel = [...] }` script
                    match i == self.run_script_strings().len() - 1
                        && self.run_phase != TaskRunPhase::Script
                    {
                        true => (script.clone(), args.iter().cloned().collect_vec()),
                        false => (script.clone(), vec![]),
                    }
                })
                .collect())
        }
    }

    pub async fn render_markdown(&self, config: &Arc<Config>) -> Result<String> {
        let mut spec = self.parse_usage_spec_for_display(config).await?;
        if spec.about.is_some() && spec.cmd.help.as_deref() == Some(self.description.as_str()) {
            spec.cmd.help = None;
        }
        let ctx = usage::docs::markdown::MarkdownRenderer::new(spec)
            .with_replace_pre_with_code_fences(true)
            .with_header_level(2);
        Ok(ctx.render_spec()?)
    }

    pub fn estyled_prefix(&self) -> String {
        style::prefix(self.prefix(), &self.display_name, true)
    }

    pub async fn dir(&self, config: &Arc<Config>) -> Result<Option<PathBuf>> {
        // A `dir` rendered at load is a path, never template source. A default taken from
        // `task_config` below has not been rendered yet and is rendered here, once.
        let rendered = self.dir.is_some() && self.dir_rendered;
        let dir = self.dir.clone().or_else(|| {
            self.cf(config)
                .as_ref()
                .and_then(|cf| cf.task_config().dir.clone())
        });
        if let Some(dir) = dir {
            let dir = if !rendered && contains_template_syntax(&dir) {
                let config_root = self.config_root.clone().unwrap_or_default();
                let mut tera = get_tera(Some(&config_root));
                let tera_ctx = self.tera_ctx(config).await?;
                render_str(&mut tera, &dir, &tera_ctx).with_context(|| {
                    // The template may be inherited from `task_config`, so name it as well as
                    // the task's own source.
                    format!(
                        "failed to render `dir` template {dir:?} of task {} (defined in {})",
                        self.name,
                        file::display_path(&self.config_source)
                    )
                })?
            } else {
                dir
            };
            let dir = file::replace_path(&dir);
            if dir.is_absolute() {
                Ok(Some(dir.to_path_buf()))
            } else if let Some(root) = &self.config_root {
                Ok(Some(root.join(dir)))
            } else {
                Ok(Some(dir.clone()))
            }
        } else {
            Ok(self.config_root.clone())
        }
    }

    /// The script the task's `file` names. Its template is rendered in the task's template scope
    /// ([`in_task_template_scope`]), so the path a trust check judges, the one the spec is read
    /// from and the one that runs are the same, whichever command asks.
    pub(crate) async fn file_path(&self, config: &Arc<Config>) -> Result<Option<PathBuf>> {
        in_task_template_scope(self.is_operators(), self.file_path_unscoped(config)).await
    }

    /// Whether the task's `file` is a template, which [`Self::file_path`] renders. A script
    /// found in a task directory is named by the path it was found at, whatever is in it.
    pub(crate) fn file_is_template(&self) -> bool {
        !self.file_from_discovery
            && self
                .file
                .as_ref()
                .is_some_and(|file| contains_template_syntax(&file.to_string_lossy()))
    }

    async fn file_path_unscoped(&self, config: &Arc<Config>) -> Result<Option<PathBuf>> {
        if let Some(file) = &self.file {
            let file_str = file.to_string_lossy().to_string();
            let rendered = if self.file_is_template() {
                let config_root = self.config_root.clone().unwrap_or_default();
                let mut tera = get_tera(Some(&config_root));
                let tera_ctx = self.tera_ctx(config).await?;
                render_str(&mut tera, &file_str, &tera_ctx)?
            } else {
                file_str
            };
            let rendered_path = file::replace_path(&rendered);
            if rendered_path.is_absolute() {
                Ok(Some(rendered_path))
            } else if let Some(root) = &self.config_root {
                Ok(Some(root.join(rendered_path)))
            } else {
                Ok(Some(rendered_path))
            }
        } else {
            Ok(None)
        }
    }

    /// Get file path without templating (for display purposes)
    /// This is a non-async version used when we just need the path for display
    pub(crate) fn file_path_raw(&self) -> Option<PathBuf> {
        self.file.as_ref().map(|file| {
            if file.is_absolute() {
                file.clone()
            } else if let Some(root) = &self.config_root {
                root.join(file)
            } else {
                file.clone()
            }
        })
    }

    pub(crate) async fn tera_ctx(&self, config: &Arc<Config>) -> Result<tera::Context> {
        self.build_tera_ctx(config, false).await
    }

    pub(crate) async fn tera_ctx_for_usage(&self, config: &Arc<Config>) -> Result<tera::Context> {
        self.build_tera_ctx(config, !self.raw_args).await
    }

    pub(crate) fn tera_ctx_for_usage_preflight(&self, config: &Config) -> tera::Context {
        let mut tera_ctx = config.tera_ctx.clone();
        tera_ctx.insert("env", &EnvMap::new());
        tera_ctx.insert("vars", &IndexMap::<String, String>::new());
        tera_ctx.insert(
            "config_root",
            &self.config_root.as_ref().map(|p| p.to_string_lossy()),
        );
        tera_ctx
    }

    async fn build_tera_ctx(
        &self,
        config: &Arc<Config>,
        sanitize_usage_env: bool,
    ) -> Result<tera::Context> {
        let ts = config.get_toolset().await?;
        let mut tera_ctx = ts.tera_ctx(config).await?.clone();
        if sanitize_usage_env {
            clear_usage_env_from_tera_ctx(&mut tera_ctx);
        }
        let mut vars = self.resolve_base_vars(config).await?;
        // Insert base vars first so that task-level var templates can reference them
        // (e.g. a task var `foo = "{{vars.bar}}"` can read a config-level `bar`).
        tera_ctx.insert("vars", &vars);
        self.resolve_base_env(config, &mut tera_ctx).await?;
        if sanitize_usage_env {
            // A task from another config hierarchy may replace the env map.
            clear_usage_env_from_tera_ctx(&mut tera_ctx);
        }
        vars.extend(self.resolve_task_vars(config, &tera_ctx).await?);
        // Re-insert with task-level vars merged in so callers see the final combined map,
        // with task-level values taking precedence over config-level ones.
        tera_ctx.insert("vars", &vars);
        tera_ctx.insert(
            "config_root",
            &self.config_root.as_ref().map(|p| p.to_string_lossy()),
        );
        Ok(tera_ctx)
    }

    async fn resolve_base_vars(&self, config: &Arc<Config>) -> Result<IndexMap<String, String>> {
        let Some(task_cf) = self.cf(config) else {
            return Ok(config.vars.clone());
        };

        if task_cf.project_root() == config.project_root {
            return Ok(config.vars.clone());
        }

        let config_path = task_cf.get_path().to_path_buf();
        if let Some(vars) = TASK_VARS_CACHE.lock().unwrap().get(&config_path) {
            return Ok(vars.clone());
        }

        let task_dir = task_cf.get_path().parent().unwrap_or(task_cf.get_path());
        let (config_paths, idiomatic_filenames) =
            crate::config::load_config_hierarchy_from_dir(task_dir).await?;
        let task_config_files =
            crate::config::load_config_files_from_paths(&config_paths, &idiomatic_filenames)
                .await?;
        let vars_results =
            crate::config::resolve_vars_from_config_files(config, &task_config_files).await?;
        let vars: IndexMap<String, String> = vars_results
            .vars
            .iter()
            .map(|(k, (v, _))| (k.clone(), v.clone()))
            .collect();
        config.add_redactions_excluding(
            vars_results.redactions.iter().cloned(),
            &vars.clone().into_iter().collect(),
            &vars_results.redaction_exclusions,
        );
        TASK_VARS_CACHE
            .lock()
            .unwrap()
            .insert(config_path, vars.clone());
        Ok(vars)
    }

    /// For tasks belonging to a different config hierarchy than the current one
    /// (monorepo subproject tasks loaded from outside their directory), replace the
    /// `env` in the tera context with env resolved from the task's own config
    /// hierarchy. Otherwise templates like `{{env.FOO}}` in `sources`/`outputs`
    /// only see the caller's env and fail or render stale values
    /// (https://github.com/jdx/mise/discussions/10126).
    async fn resolve_base_env(
        &self,
        config: &Arc<Config>,
        tera_ctx: &mut tera::Context,
    ) -> Result<()> {
        if config::Settings::no_env() || config::Settings::get().no_env.unwrap_or(false) {
            return Ok(());
        }
        // Remote tasks use the full config hierarchy, not a task-local one
        if self.is_remote() {
            return Ok(());
        }
        let Some(task_cf) = self.cf(config) else {
            return Ok(());
        };
        // Global/system configs have no project root; their env is already in the
        // base context. Only tasks from a *different* project hierarchy need this.
        let Some(task_project_root) = task_cf.project_root() else {
            return Ok(());
        };
        if Some(&task_project_root) == config.project_root.as_ref() {
            return Ok(());
        }

        let config_path = task_cf.get_path().to_path_buf();
        if let Some(env) = TASK_ENV_CACHE.lock().unwrap().get(&config_path) {
            tera_ctx.insert("env", env);
            return Ok(());
        }

        let task_dir = task_cf.get_path().parent().unwrap_or(task_cf.get_path());
        let (config_paths, idiomatic_filenames) =
            crate::config::load_config_hierarchy_from_dir(task_dir).await?;
        let task_config_files =
            crate::config::load_config_files_from_paths(&config_paths, &idiomatic_filenames)
                .await?;
        let entries: Vec<(EnvDirective, PathBuf)> = task_config_files
            .iter()
            .rev()
            .map(|(source, cf)| {
                cf.env_entries()
                    .map(|ee| ee.into_iter().map(|e| (e, source.clone())))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();
        let mut env: EnvMap = env::PRISTINE_ENV.clone();
        let mut resolve_ctx = tera_ctx.clone();
        resolve_ctx.insert("config_root", &task_project_root.to_string_lossy());
        let results = EnvResults::resolve(
            config,
            resolve_ctx,
            &env,
            entries,
            EnvResolveOptions {
                vars: false,
                tools: ToolsFilter::NonToolsOnly,
                warn_on_missing_required: false,
            },
        )
        .await?;
        for (k, (v, _)) in results.env {
            env.insert(k, v);
        }
        for key in &results.env_remove {
            env.remove(key);
        }
        if !results.env_paths.is_empty() {
            let mut path_env = PathEnv::from_iter(env::split_paths(
                &env.get(&*env::PATH_KEY).cloned().unwrap_or_default(),
            ));
            for path in results.env_paths {
                path_env.add(path);
            }
            env.insert(env::PATH_KEY.to_string(), path_env.to_string());
        }
        if !results.redactions.is_empty() {
            config.add_redactions_excluding(
                results.redactions.iter().cloned(),
                &env,
                &results.redaction_exclusions,
            );
        }
        TASK_ENV_CACHE
            .lock()
            .unwrap()
            .insert(config_path, env.clone());
        tera_ctx.insert("env", &env);
        Ok(())
    }

    async fn resolve_task_vars(
        &self,
        config: &Arc<Config>,
        tera_ctx: &tera::Context,
    ) -> Result<IndexMap<String, String>> {
        if self.vars.0.is_empty() && self.overlay_vars.is_empty() {
            return Ok(IndexMap::new());
        }

        let mut directives: Vec<(EnvDirective, PathBuf)> = self
            .vars
            .0
            .iter()
            .cloned()
            .map(|directive| (directive, self.config_source.clone()))
            .collect();
        directives.extend(self.overlay_vars.iter().cloned());
        directives = bind_literal_vars_first(directives);
        let template_env: EnvMap = tera_ctx
            .get("env")
            .and_then(|v| serde::Deserialize::deserialize(v.clone()).ok())
            .unwrap_or_else(|| env::PRISTINE_ENV.clone());
        let results = EnvResults::resolve(
            config,
            tera_ctx.clone(),
            &template_env,
            directives,
            EnvResolveOptions {
                vars: true,
                tools: ToolsFilter::NonToolsOnly,
                warn_on_missing_required: false,
            },
        )
        .await?;

        let vars: IndexMap<String, String> = results
            .vars
            .iter()
            .map(|(k, (v, _))| (k.clone(), v.clone()))
            .collect();
        let mut redaction_vars: EnvMap = tera_ctx
            .get("vars")
            .and_then(|v| serde::Deserialize::deserialize(v.clone()).ok())
            .unwrap_or_default();
        redaction_vars.extend(vars.clone());
        config.add_redactions_excluding(
            results.redactions.iter().cloned(),
            &redaction_vars,
            &results.redaction_exclusions,
        );
        Ok(vars)
    }

    /// Merge this task's own `vars` into the `vars` already in `tera_ctx`, so the task's
    /// `env` can read them with `{{ vars.X }}` the same way its `run` script does.
    pub(crate) async fn insert_task_vars(
        &self,
        config: &Arc<Config>,
        tera_ctx: &mut tera::Context,
    ) -> Result<()> {
        let task_vars = self.resolve_task_vars(config, tera_ctx).await?;
        if task_vars.is_empty() {
            return Ok(());
        }
        let mut vars: IndexMap<String, String> = tera_ctx
            .get("vars")
            .and_then(|v| serde::Deserialize::deserialize(v.clone()).ok())
            .unwrap_or_default();
        vars.extend(task_vars);
        tera_ctx.insert("vars", &vars);
        Ok(())
    }

    pub fn cf<'a>(&'a self, config: &'a Config) -> Option<&'a Arc<dyn ConfigFile>> {
        // For monorepo tasks, use the stored config file reference
        if let Some(ref cf) = self.cf {
            return Some(cf);
        }
        // Fallback to looking up in config.config_files
        config.config_files.get(&self.config_source)
    }

    /// The remote source this task was loaded from, for the secrets rule. Unlike
    /// `is_remote()` this also covers `git::` and `oci::` includes, which otherwise look local.
    pub(crate) fn secrets_remote_source(&self) -> Option<&str> {
        self.remote_file_source
            .as_deref()
            .or(self.remote_include.as_deref())
    }

    /// Check if this task is a remote task (loaded from git:// or http:// URL)
    /// Remote tasks should not use monorepo config file context because they need
    /// access to tools from the full config hierarchy, not just the local config file
    pub(crate) fn is_remote(&self) -> bool {
        // Check the stored remote file source (set before file is replaced with local path)
        if let Some(source) = &self.remote_file_source {
            return source.starts_with("git::")
                || source.starts_with("http://")
                || source.starts_with("https://");
        }
        false
    }

    pub(crate) fn shell(&self) -> eyre::Result<Option<Vec<String>>> {
        let Some(shell) = self.shell.as_ref() else {
            return Ok(None);
        };
        // A malformed explicit shell (e.g. an unbalanced quote in a path with
        // spaces) must fail loudly rather than silently falling back to the
        // default shell and running the task under the wrong interpreter.
        let mut shell_cmd = crate::path::split_shell_command(shell)?;
        if shell_cmd.is_empty() || shell_cmd[0].trim().is_empty() {
            warn!("invalid shell '{shell}', expected '<program> <argument>' (e.g. sh -c)");
            Ok(None)
        } else {
            config::Settings::get().maybe_no_profile(&mut shell_cmd);
            Ok(Some(builtin_shell::expand(shell_cmd)?))
        }
    }

    /// Overlay metadata from a `[tasks.<name>]` TOML block onto this task.
    ///
    /// Used when a file task (auto-discovered executable script) and a TOML
    /// `[tasks.<name>]` block share the same name: the TOML block is treated
    /// as a metadata overlay on top of the file task, so users can add env,
    /// description, dependencies, etc. in `mise.toml` without having to move
    /// the script out of the auto-discovered tasks directory.
    ///
    /// `self` is the file-task base (keeps its `run`/`file`/`config_source`);
    /// `other` contributes its non-default fields.
    ///
    /// Env/vars directives from `other` are stored in [`overlay_env`] /
    /// [`overlay_vars`] alongside the overlay's own config path, so path-based
    /// directives (e.g. `_.file = ".env"`) keep resolving relative to the
    /// TOML file they were written in rather than the file task's script path.
    /// Whether the task's own `vars` are plain text, which building its template context
    /// reads without evaluating anything.
    pub(crate) fn vars_are_literal(&self) -> bool {
        let vars = self.vars.0.iter().cloned();
        let overlay = self.overlay_vars.iter().map(|(d, _)| d.clone());
        // The `tools = true` ones are not part of the context.
        literal_directive_values(vars.chain(overlay).filter(|d| !d.options().tools)).is_some()
    }

    /// Whether `dep` is still a template, which names no task to look up: it waits for the
    /// arguments, or it calls an `exec()` that was refused.
    pub(crate) fn dep_is_unrendered(&self, dep: &TaskDep) -> bool {
        dep_has_usage_ref(dep) || self.exec_refused_deps.contains(dep)
    }

    pub(crate) fn merge_toml_overlay(&mut self, other: Task) {
        for source in other.config_sources() {
            self.add_config_source(source);
        }

        fn merge_bool(base: &mut bool, overlay: bool, explicit: bool) {
            if explicit || overlay {
                *base = overlay;
            }
        }

        if other.run_windows_declared {
            self.run_windows = other.run_windows;
            self.run_windows_declared = true;
        }
        if !other.description.is_empty() {
            self.description = other.description;
        }
        for alias in other.aliases {
            if !self.aliases.contains(&alias) {
                self.aliases.push(alias);
            }
        }
        for tag in other.tags {
            if !self.tags.contains(&tag) {
                self.tags.push(tag);
            }
        }
        // Preserve each env/var directive's origin so relative paths resolve
        // correctly against the config file they were declared in.
        let overlay_src = other.config_source.clone();
        // The context the task loaded with stays that of the merged task when the overlay's
        // `vars` can be added to it as they are written. One that needs evaluating leaves no
        // context to reuse.
        if !other.vars.0.is_empty() {
            // Like the context a run builds, which leaves out the `tools = true` ones.
            let applied = other.vars.0.iter().filter(|d| !d.options().tools);
            let added = literal_directive_values(applied.cloned());
            self.loaded_tera_ctx = match (self.loaded_tera_ctx.take(), added) {
                (Some(loaded), Some(added)) => {
                    let mut ctx = tera::Context::clone(&loaded);
                    let mut vars: IndexMap<String, String> = ctx
                        .get("vars")
                        .and_then(|vars| serde::Deserialize::deserialize(vars.clone()).ok())
                        .unwrap_or_default();
                    vars.extend(added);
                    ctx.insert("vars", &vars);
                    Some(Arc::new(ctx))
                }
                _ => None,
            };
        }
        self.overlay_env
            .extend(other.env.0.into_iter().map(|d| (d, overlay_src.clone())));
        self.overlay_vars
            .extend(other.vars.0.into_iter().map(|d| (d, overlay_src.clone())));
        // Only `other`'s own env moved to `overlay_env` above, so only its recorded values
        // follow it.
        self.late_secret_env.extend(
            other
                .late_secret_env
                .into_iter()
                .filter(|l| !l.overlay)
                .map(|l| crate::secrets::LateSecretEnv { overlay: true, ..l }),
        );
        // Keep the *_raw (pre-render) snapshots in sync with the live deps
        // so `render_runtime_templates_with_usage` re-renders the merged set rather
        // than silently dropping overlay deps. Prefer the overlay's raw
        // (unrendered) templates so `{{usage.*}}` refs survive re-rendering;
        // fall back to the rendered form if raw wasn't captured.
        // Compute/initialize the *_raw snapshots BEFORE extending the live
        // deps, so if a snapshot is missing we seed it from just self's
        // pre-overlay deps rather than the already-extended list.
        let other_depends_raw = other
            .depends_raw
            .clone()
            .unwrap_or_else(|| other.depends.clone());
        let other_depends_post_raw = other
            .depends_post_raw
            .clone()
            .unwrap_or_else(|| other.depends_post.clone());
        let other_wait_for_raw = other
            .wait_for_raw
            .clone()
            .unwrap_or_else(|| other.wait_for.clone());
        self.depends_raw
            .get_or_insert_with(|| self.depends.clone())
            .extend(other_depends_raw);
        self.depends_post_raw
            .get_or_insert_with(|| self.depends_post.clone())
            .extend(other_depends_post_raw);
        self.wait_for_raw
            .get_or_insert_with(|| self.wait_for.clone())
            .extend(other_wait_for_raw);
        self.depends.extend(other.depends);
        self.depends_post.extend(other.depends_post);
        self.wait_for.extend(other.wait_for);
        // A `[tasks.<name>] daemons` overlay replaces the file task's own
        // declaration rather than extending it, so a `true` or a shorter list
        // in the overlay means what it says.
        if other.daemons.is_some() {
            self.daemons = other.daemons;
        }
        // `secrets = []` in an overlay clears the file task's list.
        if other.secrets.is_some() {
            self.secrets = other.secrets;
        }
        if other.dir.is_some() {
            self.dir = other.dir;
            self.dir_rendered = other.dir_rendered;
        }
        merge_bool(&mut self.hide, other.hide, other.toml_bool_presence.hide);
        merge_bool(&mut self.raw, other.raw, other.toml_bool_presence.raw);
        merge_bool(
            &mut self.raw_args,
            other.raw_args,
            other.toml_bool_presence.raw_args,
        );
        merge_bool(
            &mut self.interactive,
            other.interactive,
            other.toml_bool_presence.interactive,
        );
        merge_bool(&mut self.quiet, other.quiet, other.toml_bool_presence.quiet);
        if other.toml_bool_presence.silent || !matches!(other.silent, Silent::Off) {
            self.silent = other.silent;
        }
        if other.output.is_some() {
            self.output = other.output;
        }
        let other_raw_sources = other
            .raw_sources
            .clone()
            .unwrap_or_else(|| other.sources.clone());
        self.raw_sources
            .get_or_insert_with(|| self.sources.clone())
            .extend(other_raw_sources);
        self.sources.extend(other.sources);
        if !other.shard.is_empty() {
            self.shard = other.shard;
        }
        // This is a complete ambient snapshot, not an overlay delta. Keep the
        // file task's environment when it has one so path rendering matches
        // command execution; use the TOML task snapshot only as a fallback.
        if self.raw_path_env.is_none() {
            self.raw_path_env = other.raw_path_env;
        }
        if other.watch.is_some() {
            self.watch = other.watch;
        }
        if !other.outputs.is_empty() {
            self.outputs = other.outputs;
            self.raw_outputs = other.raw_outputs;
        }
        if let Some(mut cache) = other.cache {
            // `cache.sandbox` is a sandbox field like the ones below: the
            // overlay can ask for it, and cannot drop what the file asked for.
            cache.sandbox |= self.cache.as_ref().is_some_and(|base| base.sandbox);
            self.cache = Some(cache);
        }
        if other.rust_cache.is_some() {
            self.rust_cache = other.rust_cache;
        }
        if other.shell.is_some() {
            self.shell = other.shell;
        }
        if other.timeout.is_some() {
            self.timeout = other.timeout;
        }
        if other.retry.is_some() {
            self.retry = other.retry;
        }
        if other.lock.is_some() {
            self.lock = other.lock;
        }
        if other.skip_if.is_some() {
            self.skip_if = other.skip_if;
        }
        if other.confirm.is_some() {
            self.confirm = other.confirm;
        }
        for (k, v) in other.tools {
            self.tools.insert(k, v);
        }
        if other.enable_tools.is_some() {
            self.enable_tools = other.enable_tools;
        }
        if !other.matrix.is_empty() {
            self.matrix = other.matrix;
        }
        if !other.usage.is_empty() {
            self.usage = other.usage;
        }
        // Sandbox fields — deny is OR (any deny wins), allow lists extend.
        self.deny_all |= other.deny_all;
        self.deny_read |= other.deny_read;
        self.deny_write |= other.deny_write;
        self.deny_net |= other.deny_net;
        self.deny_env |= other.deny_env;
        self.deny_unix |= other.deny_unix;
        self.allow_read.extend(other.allow_read);
        self.allow_write.extend(other.allow_write);
        self.allow_net.extend(other.allow_net);
        self.allow_unix.extend(other.allow_unix);
        self.allow_env.extend(other.allow_env);
        self.pass_through_env.extend(other.pass_through_env);
    }

    fn has_render_templates(&self) -> bool {
        fn path_contains_template(path: &Path) -> bool {
            path.to_str().is_some_and(contains_template_syntax)
        }

        let deps_have_template = |deps: &[TaskDep]| {
            deps.iter().any(|dep| {
                contains_template_syntax(&dep.task)
                    || dep.args.iter().any(|arg| contains_template_syntax(arg))
                    || dep
                        .env
                        .values()
                        .any(|value| contains_template_syntax(value))
            })
        };
        let tools_have_template = self.tools.values().any(TaskToolValue::has_template);

        self.aliases.iter().any(|s| contains_template_syntax(s))
            || contains_template_syntax(&self.description)
            || self.sources.iter().any(|s| contains_template_syntax(s))
            || self.shard.iter().any(|s| contains_template_syntax(s))
            || self.outputs.has_tera_template()
            || daemons_have_template(self.daemons.as_ref())
            || deps_have_template(&self.depends)
            || deps_have_template(&self.depends_post)
            || deps_have_template(&self.wait_for)
            || self
                .dir
                .as_ref()
                .is_some_and(|s| contains_template_syntax(s))
            || self
                .shell
                .as_ref()
                .is_some_and(|s| contains_template_syntax(s))
            || self
                .timeout
                .as_ref()
                .is_some_and(|s| contains_template_syntax(s))
            || self.allow_read.iter().any(|p| path_contains_template(p))
            || self.allow_write.iter().any(|p| path_contains_template(p))
            || matches!(&self.lock, Some(TaskLock::Names(names)) if names.iter().any(|n| contains_template_syntax(&n.name)))
            || self.allow_unix.iter().any(|p| path_contains_template(p))
            || tools_have_template
    }

    fn store_raw_render_inputs(&mut self) {
        if !self.sources.is_empty() && self.outputs.is_empty() {
            self.outputs = TaskOutputs::Auto;
        }
        self.raw_sources = Some(self.sources.clone());
        self.raw_outputs = self.outputs.raw_templates_without_env();
        // Save unrendered dependency templates so they can be re-rendered later
        // with parent task args available (for passing args to dependencies).
        self.depends_raw = Some(self.depends.clone());
        self.depends_post_raw = Some(self.depends_post.clone());
        self.wait_for_raw = Some(self.wait_for.clone());
    }

    fn parse_plain_depends(&mut self) -> Result<()> {
        for d in &mut self.depends {
            d.parse_shell_style_env()?;
        }
        for d in &mut self.depends_post {
            d.parse_shell_style_env()?;
        }
        for d in &mut self.wait_for {
            d.parse_shell_style_env()?;
        }
        Ok(())
    }

    pub(crate) async fn render(&mut self, config: &Arc<Config>, config_root: &Path) -> Result<()> {
        let operators = self.is_operators();
        in_task_template_scope(operators, self.render_fields(config, config_root)).await
    }

    async fn render_fields(&mut self, config: &Arc<Config>, config_root: &Path) -> Result<()> {
        if !self.has_render_templates() {
            self.store_raw_render_inputs();
            self.parse_plain_depends()?;
            return Ok(());
        }

        let mut tera = get_tera(Some(config_root));
        let tera_ctx = self.tera_ctx(config).await?;
        self.store_raw_render_inputs();
        self.raw_path_env = tera_ctx
            .get("env")
            .and_then(|value| serde::Deserialize::deserialize(value.clone()).ok());
        if self.has_usage_runtime_templates() {
            self.loaded_tera_ctx = Some(Arc::new(tera_ctx.clone()));
        }
        for a in &mut self.aliases {
            if contains_template_syntax(a) {
                *a = render_str(&mut tera, a, &tera_ctx)?;
            }
        }

        if contains_template_syntax(&self.description) {
            self.description = render_str(&mut tera, &self.description, &tera_ctx)?;
        }
        for s in self.sources.iter_mut().chain(self.shard.iter_mut()) {
            if contains_template_syntax(s) && !tera_template_has_usage_ref(s) {
                *s = render_str(&mut tera, s, &tera_ctx)?;
            }
        }
        self.raw_outputs = self.outputs.render(&mut tera, &tera_ctx, true)?;
        // Render deps that don't contain {{usage.*}} references. Deps with usage
        // references are deferred until render_runtime_templates_with_usage() is called with
        // the actual arg values from CLI or parent dependency.
        let mut refused = vec![];
        render_task_deps(&mut self.depends, &mut tera, &tera_ctx, true, &mut refused)?;
        render_task_deps(
            &mut self.depends_post,
            &mut tera,
            &tera_ctx,
            true,
            &mut refused,
        )?;
        render_task_deps(&mut self.wait_for, &mut tera, &tera_ctx, true, &mut refused)?;
        self.exec_refused_deps = refused;
        render_task_daemons(self.daemons.as_mut(), &mut tera, &tera_ctx, true)?;
        // A broken `dir` template only affects this task. Leave it unrendered so it is
        // reported where the task is used (`Task::dir`) or by `mise tasks validate`,
        // instead of failing every task command.
        if let Some(dir) = &mut self.dir
            && !self.dir_rendered
            && contains_template_syntax(dir)
            && let Ok(rendered) = render_str(&mut tera, dir, &tera_ctx)
        {
            *dir = rendered;
            self.dir_rendered = true;
        }
        if let Some(shell) = &mut self.shell
            && contains_template_syntax(shell)
        {
            *shell = render_str(&mut tera, shell, &tera_ctx)?;
        }
        if let Some(timeout) = &mut self.timeout
            && contains_template_syntax(timeout)
        {
            *timeout = render_str(&mut tera, timeout, &tera_ctx)?;
        }
        if let Some(TaskLock::Names(names)) = &mut self.lock {
            // Render and check every name before storing any, so a failure leaves the lock as
            // it was for a caller that keeps the task.
            let mut rendered_names = Vec::with_capacity(names.len());
            for lock in names.iter() {
                if contains_template_syntax(&lock.name) {
                    let rendered = render_str(&mut tera, &lock.name, &tera_ctx)?;
                    TaskLock::validate_name(&rendered).map_err(|e| eyre!("{}: {e}", self.name))?;
                    rendered_names.push(NamedLock {
                        name: rendered,
                        ..lock.clone()
                    });
                } else {
                    rendered_names.push(lock.clone());
                }
            }
            *names = rendered_names;
        }
        let mut render_sandbox_paths = |paths: &mut Vec<PathBuf>| -> Result<()> {
            let mut rendered = Vec::with_capacity(paths.len());
            for p in paths.drain(..) {
                if let Some(path) = p.to_str()
                    && contains_template_syntax(path)
                {
                    let path = render_str(&mut tera, path, &tera_ctx)?;
                    if !path.trim().is_empty() {
                        rendered.push(PathBuf::from(path));
                    }
                } else {
                    rendered.push(p);
                }
            }
            *paths = rendered;
            Ok(())
        };
        // An allow list implies its deny, also when every entry renders to
        // nothing: an unset optional path allows no path, it does not lift
        // the restriction.
        self.deny_read |= !self.allow_read.is_empty();
        self.deny_write |= !self.allow_write.is_empty();
        self.deny_unix |= !self.allow_unix.is_empty();
        // Tilde expansion is applied later when task and CLI sandbox paths are normalized.
        render_sandbox_paths(&mut self.allow_read)?;
        render_sandbox_paths(&mut self.allow_write)?;
        render_sandbox_paths(&mut self.allow_unix)?;
        for tool in self.tools.values_mut() {
            tool.render_templates(&mut tera, &tera_ctx)?;
        }
        Ok(())
    }

    /// Re-render runtime templates with usage args/flags from this task invocation.
    /// Sources and outputs must be resolved before freshness/cache checks, while
    /// dependencies must be resolved before constructing the execution graph.
    pub fn has_usage_runtime_templates(&self) -> bool {
        let has_usage_deps = |raw: &Option<Vec<TaskDep>>| {
            raw.as_ref()
                .is_some_and(|deps| deps.iter().any(dep_has_usage_ref))
        };
        self.raw_sources.as_ref().is_some_and(|sources| {
            sources
                .iter()
                .any(|source| tera_template_has_usage_ref(source))
        }) || self.raw_outputs.templates.as_ref().is_some_and(|outputs| {
            outputs
                .iter()
                .any(|output| tera_template_has_usage_ref(output))
        }) || self.shard.iter().any(|s| tera_template_has_usage_ref(s))
            || has_usage_deps(&self.depends_raw)
            || has_usage_deps(&self.depends_post_raw)
            || has_usage_deps(&self.wait_for_raw)
            || self
                .daemons
                .as_ref()
                .is_some_and(|d| d.names().iter().any(|n| tera_template_has_usage_ref(n)))
    }

    pub async fn render_runtime_templates_with_usage(
        &mut self,
        config: &Arc<Config>,
        usage_values: &IndexMap<String, tera::Value>,
    ) -> Result<()> {
        // In the same scope as `render`, for the templates deferred until its usage args are
        // known.
        let operators = self.is_operators();
        in_task_template_scope(operators, self.render_usage_fields(config, usage_values)).await
    }

    async fn render_usage_fields(
        &mut self,
        config: &Arc<Config>,
        usage_values: &IndexMap<String, tera::Value>,
    ) -> Result<()> {
        if usage_values.is_empty() {
            return Ok(());
        }
        let has_usage_sources = self.raw_sources.as_ref().is_some_and(|sources| {
            sources
                .iter()
                .any(|source| tera_template_has_usage_ref(source))
        });
        let has_usage_outputs = self.raw_outputs.templates.as_ref().is_some_and(|outputs| {
            outputs
                .iter()
                .any(|output| tera_template_has_usage_ref(output))
        });
        let has_usage_shard = self.shard.iter().any(|s| tera_template_has_usage_ref(s));
        if !self.has_usage_runtime_templates() {
            return Ok(());
        }
        let config_root = self.config_root.clone().unwrap_or_default();
        let mut tera = get_tera(Some(&config_root));
        // A caller that runs no command gets the context the task loaded with, rather than
        // have its `vars` and `env` evaluated again, which could run their `exec()` twice.
        let mut tera_ctx = match (crate::tera::exec_refused(), &self.loaded_tera_ctx) {
            (Some(_), Some(loaded)) => tera::Context::clone(loaded),
            // With no context to reuse, building one would evaluate the task's `vars`, and
            // a script they source would run: the templates stay as they were written.
            (Some(_), None) if !self.vars_are_literal() => return Ok(()),
            _ => match self.tera_ctx(config).await {
                Ok(ctx) => ctx,
                // No context to render with: the templates stay as they were written.
                Err(err) if exec_was_refused(&err) => return Ok(()),
                Err(err) => return Err(err),
            },
        };
        if (has_usage_sources || has_usage_outputs || has_usage_shard)
            && let Some(env) = &self.raw_path_env
        {
            tera_ctx.insert("env", env);
        }
        // Insert usage values into the tera context so templates like
        // {{usage.app}} resolve to the actual CLI arg value.
        tera_ctx.insert("usage", usage_values);
        // A template that calls `exec()` where no command runs stays as it was written.
        let mut render = |template: &String| -> Result<String> {
            if !contains_template_syntax(template) {
                return Ok(template.clone());
            }
            match render_str(&mut tera, template, &tera_ctx) {
                Ok(rendered) => Ok(rendered),
                Err(err) if exec_was_refused(&err) => Ok(template.clone()),
                Err(err) => Err(err.into()),
            }
        };

        if has_usage_sources && let Some(raw) = &self.raw_sources {
            self.sources = raw.iter().map(&mut render).collect::<Result<Vec<_>>>()?;
            if let Some(upstream) = &mut self.upstream_sources {
                upstream.unexpanded = self.sources.clone();
            }
            // Boxed, here and below: inline it overflows the stack of nested task runs.
            Box::pin(self.expand_upstream_sources(config)).await?;
        }
        if has_usage_outputs && let Some(raw) = &self.raw_outputs.templates {
            let files = raw.iter().map(&mut render).collect::<Result<Vec<_>>>()?;
            self.outputs = TaskOutputs::Files(files);
        }
        // The first pass left a `shard` pattern that refers to `usage` as written; it is
        // rendered in place now that the arguments are known.
        for pattern in &mut self.shard {
            if tera_template_has_usage_ref(pattern) {
                *pattern = render(pattern)?;
            }
        }

        let mut refused = vec![];
        // Re-render from raw templates (not from already-rendered values).
        // Only restore from raw if the field is non-empty — skip_deps clears
        // depends/depends_post/wait_for and we must not undo that.
        if !self.depends.is_empty()
            && let Some(raw) = &self.depends_raw
        {
            self.depends = raw.clone();
            render_task_deps(&mut self.depends, &mut tera, &tera_ctx, false, &mut refused)?;
        }
        if !self.depends_post.is_empty()
            && let Some(raw) = &self.depends_post_raw
        {
            self.depends_post = raw.clone();
            render_task_deps(
                &mut self.depends_post,
                &mut tera,
                &tera_ctx,
                false,
                &mut refused,
            )?;
        }
        if !self.wait_for.is_empty()
            && let Some(raw) = &self.wait_for_raw
        {
            self.wait_for = raw.clone();
            render_task_deps(
                &mut self.wait_for,
                &mut tera,
                &tera_ctx,
                false,
                &mut refused,
            )?;
        }
        self.exec_refused_deps = refused;
        // Daemon names are plain strings, so the first pass left a name holding
        // a usage reference literal and this one renders it in place; there is
        // no parsed form to restore from.
        render_task_daemons(self.daemons.as_mut(), &mut tera, &tera_ctx, false)?;
        Ok(())
    }

    pub fn name_to_path(&self) -> PathBuf {
        self.name.replace(':', path::MAIN_SEPARATOR_STR).into()
    }

    /// Like [`Self::name_to_path`], but named for the task rather than for the file behind it.
    ///
    /// A file task's `name` keeps its file's extension while everything else about the task drops
    /// it, so the two spellings disagree for exactly the tasks that come from a file. Anything
    /// naming a file *after* the task -- a task stub, say -- wants this one.
    pub fn display_name_to_path(&self) -> PathBuf {
        self.display_name
            .replace(':', path::MAIN_SEPARATOR_STR)
            .into()
    }

    pub(crate) async fn render_env(
        &self,
        config: &Arc<Config>,
        ts: &Toolset,
    ) -> Result<(
        EnvMap,
        Vec<(String, String)>,
        BTreeSet<String>,
        crate::task::task_context_builder::TaskEnvKeys,
    )> {
        let mut tera_ctx = ts.tera_ctx(config).await?.clone();
        let (mut env, mut env_remove, mut mise_keys) =
            ts.full_env_with_removals_and_keys(config).await?;
        if let Some(root) = &config.project_root {
            tera_ctx.insert("config_root", &root.to_string_lossy());
        }
        self.insert_task_vars(config, &mut tera_ctx).await?;

        // Convert task env directives to (EnvDirective, PathBuf) pairs
        // Use the config file path as source for proper path resolution
        // Include inherited_env first (so task's own env can override it)
        // Append overlay entries last so TOML-block env overrides file task env
        // on key collision; each carries its own source path so directives like
        // `_.file = ".env"` resolve relative to the overlay's config file.
        // Values that use `{{ secrets.X }}` are left out: they are rendered just before
        // spawn, so they never reach the env map, the Tera context or any cache.
        let env_directives = self.render_env_directives();

        // Resolve environment directives using the same system as global env
        let env_results = EnvResults::resolve(
            config,
            tera_ctx.clone(),
            &env,
            env_directives,
            EnvResolveOptions {
                vars: false,
                tools: ToolsFilter::Both,
                warn_on_missing_required: false,
            },
        )
        .await?;
        // Register task-specific redactions with the global redactor
        // Include config-level redaction patterns so they also cover task-specific env vars
        let redact_keys = config
            .redaction_keys()
            .into_iter()
            .chain(env_results.redactions.iter().cloned());
        // Config-level exclusions are resolved separately from task env, so carry them over
        // here or a `redact = false` variable the task merely declares `required` would be
        // registered anyway. A task *assignment* still overrides the config-level exclusion.
        let mut redaction_exclusions = config.env_results().await?.redaction_exclusions.clone();
        for key in env_results.env.keys() {
            redaction_exclusions.remove(key);
        }
        redaction_exclusions.extend(env_results.redaction_exclusions.iter().cloned());
        config.add_redactions_excluding(
            redact_keys,
            &env_results.redactable_env(&env),
            &redaction_exclusions,
        );

        let rendered_defaults = env_results.rendered_defaults.clone();
        let task_env = env_results.env.into_iter().map(|(k, (v, _))| (k, v));
        for (key, _) in task_env.clone() {
            env_remove.remove(&key);
            mise_keys.insert(key);
        }
        // Apply the resolved environment variables
        env.extend(task_env.clone());

        // Remove environment variables that were explicitly unset
        for key in &env_results.env_remove {
            env.remove(key);
        }
        env_remove.extend(env_results.env_remove);

        // Apply path additions from _.path directives. `env` holds the PATH the toolset built,
        // whose command wrappers stay ahead of the task's own directories.
        if !env_results.env_paths.is_empty() {
            let mut path_env = PathEnv::from_child_path(env::split_paths(
                &env.get(&*env::PATH_KEY).cloned().unwrap_or_default(),
            ));
            for path in env_results.env_paths {
                path_env.add(path);
            }
            env.insert(env::PATH_KEY.to_string(), path_env.to_string());
        }

        Ok((
            env,
            task_env.collect(),
            env_remove,
            crate::task::task_context_builder::TaskEnvKeys {
                mise: mise_keys,
                rendered_defaults,
            },
        ))
    }
}

/// Bind a task's literal vars before resolving the rest of them.
///
/// A task's vars are the concatenation of every layer that contributed one: a task template
/// named with `extends`, a workspace-root task default, a `[tasks.<name>]` overlay on a file
/// task, and the task's own table. Each directive renders against the vars resolved before it,
/// so a var written in one layer could not read a value a later layer supplied. Most visibly,
/// a var defined by a task template could not read the value the task passed it and silently
/// fell back to its `default()` instead.
///
/// Resolving the literal values up front removes that ordering dependence without changing
/// which value wins. A name is only hoisted when every directive that assigns it and actually
/// runs is a plain literal from the same config file; the last of those is the one that wins
/// today, and it still does, since it moves to the front and the copies it already overrode
/// are dropped with it. Sharing a config file matters because [`EnvResults::resolve`] drops
/// directives by their source in safe mode, so hoisting an assignment the resolver then drops
/// would delete the copies that would have run.
///
/// This reads the list the way [`Task::resolve_task_vars`] resolves it, with
/// [`ToolsFilter::NonToolsOnly`]: a `tools = true` directive never runs, so it neither wins a
/// name nor keeps a literal that does run from being hoisted past it.
fn bind_literal_vars_first(
    directives: Vec<(EnvDirective, PathBuf)>,
) -> Vec<(EnvDirective, PathBuf)> {
    /// The var this directive assigns, or `None` when it can assign names not known until it
    /// runs — a dotenv file, a sourced script, a module.
    fn assigned_name(directive: &EnvDirective) -> Option<&str> {
        match directive {
            EnvDirective::Val(k, _, _)
            | EnvDirective::Default(k, _, _)
            | EnvDirective::Rm(k, _)
            | EnvDirective::Required(k, _)
            | EnvDirective::Age { key: k, .. } => Some(k),
            EnvDirective::File(..)
            | EnvDirective::FileGroup(..)
            | EnvDirective::Path(..)
            | EnvDirective::Source(..)
            | EnvDirective::Module(..)
            | EnvDirective::PythonVenv { .. } => None,
        }
    }

    /// A directive [`ToolsFilter::NonToolsOnly`] discards, so nothing it says about a name
    /// counts: it is invisible to every rule below and stays where it is.
    fn never_runs(directive: &EnvDirective) -> bool {
        directive.options().tools
    }

    /// A value that renders to itself and records nothing else, so where it resolves cannot
    /// change what it produces. A redacted literal is excluded: dropping the copies it
    /// overrode would drop their redactions with them.
    fn is_plain_literal(directive: &EnvDirective) -> bool {
        matches!(
            directive,
            EnvDirective::Val(_, value, opts)
                if !contains_template_syntax(value) && opts.redact.is_none()
        )
    }

    let mut running = directives
        .iter()
        .filter(|(directive, _)| !never_runs(directive))
        .peekable();
    // One directive that assigns names we cannot see is enough to make any reordering
    // unsound: it could be the assignment that wins for a name we were about to hoist.
    if running
        .clone()
        .any(|(directive, _)| assigned_name(directive).is_none())
    {
        return directives;
    }
    // Nothing that runs can read a var, so the order the literals resolve in cannot matter.
    if running.all(|(directive, _)| is_plain_literal(directive)) {
        return directives;
    }

    // Per name, the literal to hoist and the file it came from, or `None` once anything
    // disqualifies the name.
    let mut winners: IndexMap<&str, Option<(usize, &Path)>> = IndexMap::new();
    for (i, (directive, source)) in directives.iter().enumerate() {
        if never_runs(directive) {
            continue;
        }
        let Some(name) = assigned_name(directive) else {
            continue;
        };
        let winner = match winners.get(name).copied() {
            None => is_plain_literal(directive).then_some((i, source.as_path())),
            Some(None) => None,
            Some(Some((_, first_source))) => (is_plain_literal(directive)
                && first_source == source.as_path())
            .then_some((i, source.as_path())),
        };
        winners.insert(name, winner);
    }
    let hoisted: HashSet<String> = winners
        .iter()
        .filter(|(_, winner)| winner.is_some())
        .map(|(name, _)| name.to_string())
        .collect();
    let prelude: Vec<(EnvDirective, PathBuf)> = winners
        .values()
        .flatten()
        .map(|&(i, _)| directives[i].clone())
        .collect();
    if prelude.is_empty() {
        return directives;
    }

    prelude
        .into_iter()
        .chain(directives.into_iter().filter(|(directive, _)| {
            never_runs(directive)
                || !assigned_name(directive).is_some_and(|name| hoisted.contains(name))
        }))
        .collect()
}

pub(crate) fn clear_usage_env(env: &mut EnvMap) {
    env.retain(|key, _| !is_usage_env_key(key));
}

fn clear_usage_env_from_tera_ctx(tera_ctx: &mut tera::Context) {
    let mut env: EnvMap = tera_ctx
        .get("env")
        .and_then(|value| serde::Deserialize::deserialize(value.clone()).ok())
        .unwrap_or_default();
    clear_usage_env(&mut env);
    tera_ctx.insert("env", &env);
}

pub(crate) fn is_usage_env_key(key: &str) -> bool {
    #[cfg(windows)]
    {
        key.get(.."usage_".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("usage_"))
    }
    #[cfg(not(windows))]
    {
        key.starts_with("usage_")
    }
}

pub(crate) fn env_contains_key(env: &EnvMap, key: &str) -> bool {
    #[cfg(windows)]
    {
        env.keys()
            .any(|candidate| candidate.eq_ignore_ascii_case(key))
    }
    #[cfg(not(windows))]
    {
        env.contains_key(key)
    }
}

fn name_from_path(prefix: impl AsRef<Path>, path: impl AsRef<Path>) -> Result<String> {
    let name = path
        .as_ref()
        .strip_prefix(prefix)
        .map(|p| match p {
            p if p.starts_with("mise-tasks") => p.strip_prefix("mise-tasks"),
            p if p.starts_with(".mise-tasks") => p.strip_prefix(".mise-tasks"),
            p if p.starts_with(".mise/tasks") => p.strip_prefix(".mise/tasks"),
            p if p.starts_with("mise/tasks") => p.strip_prefix("mise/tasks"),
            p if p.starts_with(".config/mise/tasks") => p.strip_prefix(".config/mise/tasks"),
            _ => Ok(p),
        })??
        .components()
        .map(path::Component::as_os_str)
        .map(ffi::OsStr::to_string_lossy)
        .map(|s| s.replace(':', "_"))
        .join(":");
    if let Some((parent, last)) = name.rsplit_once(':')
        && strip_extension(last) == "_default"
    {
        return Ok(parent.to_string());
    }
    Ok(name)
}

/// Extract monorepo path from a task name
/// e.g., "//projects/frontend:test" -> Some("projects/frontend")
/// e.g., "//projects/frontend:test:nested" -> Some("projects/frontend")
/// Returns None if the task name doesn't have monorepo syntax
pub fn extract_monorepo_path(name: &str) -> Option<String> {
    name.strip_prefix("//").and_then(|stripped| {
        // Find the FIRST colon after "//" prefix to handle task names with colons like "do:item-1"
        stripped.find(':').map(|idx| stripped[..idx].to_string())
    })
}

/// Build a map of task names and aliases to task references
/// For monorepo tasks, creates entries for both prefixed and unprefixed aliases
/// e.g., task "//:format" with alias "fmt" creates both "//:fmt" and "fmt"
///
/// A task's own name always wins over another task's alias. Without that, a
/// `tests` task aliased to `test` in a parent directory's config would shadow a
/// `test` task defined in the current directory's config (#13219).
pub fn build_task_ref_map<'a, I>(tasks: I) -> BTreeMap<String, &'a Task>
where
    I: Iterator<Item = (&'a String, &'a Task)> + 'a,
{
    let tasks = tasks.map(|(_, t)| t).collect_vec();
    let mut map: BTreeMap<String, &Task> = tasks
        .iter()
        .flat_map(|t| {
            t.aliases.iter().flat_map(|a| {
                // For monorepo tasks, create entries for both prefixed and unprefixed aliases
                // This allows references like "fmt" to resolve to "//:format"
                if a.starts_with("//") || is_workspace_project_task(a) {
                    vec![(a.to_string(), *t)]
                } else if let Some(path) = extract_monorepo_path(&t.name) {
                    vec![(format!("//{}:{}", path, a), *t), (a.to_string(), *t)]
                } else {
                    // Non-monorepo task, use alias as-is
                    vec![(a.to_string(), *t)]
                }
            })
        })
        .collect();
    // Names are inserted last so they replace any alias registered above.
    for t in tasks {
        map.insert(t.name.clone(), t);
    }
    map
}

/// Resolve a task dependency pattern, optionally relative to a parent task.
///
/// `:build` and bare task names resolve within the parent's project, while
/// `./...:build` and other `./`-prefixed paths resolve from the parent's
/// monorepo path.
pub fn resolve_task_pattern(pattern: &str, parent_task: Option<&Task>) -> String {
    let is_relative_path = pattern.starts_with("./");
    // Check if this is a bare task name that should be treated as relative
    let is_bare_name = !is_relative_path
        && !pattern.starts_with("//")
        && !pattern.starts_with("::")
        && !pattern.starts_with(':')
        && !is_workspace_project_task(pattern);
    let parent_is_scoped = parent_task.is_some_and(|parent| {
        parent.name.starts_with("//") || is_workspace_project_task(&parent.name)
    });

    // If pattern starts with ":", is an explicit relative path, or is a bare
    // name in monorepo context, resolve it relative to the parent.
    let should_resolve_relatively = pattern.starts_with(':') && !pattern.starts_with("::")
        || (is_relative_path && parent_task.is_some_and(|parent| parent.name.starts_with("//")))
        || (is_bare_name && parent_is_scoped);

    if should_resolve_relatively && let Some(parent) = parent_task {
        if let Some((project, _)) = parent
            .name
            .split_once('#')
            .filter(|_| is_workspace_project_task(&parent.name))
        {
            return format!("{project}#{}", pattern.strip_prefix(':').unwrap_or(pattern));
        }
        // Extract the path portion from the parent task name
        // For monorepo tasks like "//projects/frontend:test:nested", we need to extract "//projects/frontend"
        // by finding the FIRST colon after the "//" prefix, not the last one
        if let Some(stripped) = parent.name.strip_prefix("//") {
            // Find the first colon after "//" prefix
            if let Some(colon_idx) = stripped.find(':') {
                let parent_path = &stripped[..colon_idx];
                if let Some(relative_path) = pattern.strip_prefix("./") {
                    let separator = if parent_path.is_empty() || relative_path.starts_with(':') {
                        ""
                    } else {
                        "/"
                    };
                    return format!("//{parent_path}{separator}{relative_path}");
                }
                let path = format!("//{parent_path}");
                // If pattern is a bare name, add the colon prefix
                return if is_bare_name {
                    format!("{}:{}", path, pattern)
                } else {
                    format!("{}{}", path, pattern)
                };
            }
        } else if let Some((path, _)) = parent.name.rsplit_once(':') {
            // For non-monorepo tasks, use the old logic
            return format!("{}{}", path, pattern);
        }
    }
    pattern.to_string()
}

fn match_tasks_with_context(
    tasks: &BTreeMap<String, &Task>,
    td: &TaskDep,
    parent_task: Option<&Task>,
) -> Result<Vec<Task>> {
    // A dependency that names only tags selects from every task, like `mise run --tag`. It reads
    // the task map directly: an alias is not a pattern, so no lookup may answer for `**`.
    let tag_only = td.task.is_empty() && !td.tags.is_empty();
    let resolved_pattern = if tag_only {
        String::new()
    } else {
        resolve_task_pattern(&td.task, parent_task)
    };
    let mut candidates: Vec<&Task> = if tag_only {
        tasks.values().copied().unique().collect()
    } else {
        tasks
            .get_matching(&resolved_pattern)?
            .into_iter()
            .copied()
            .collect()
    };
    // A bare name in a monorepo task resolves to the parent's project first. When no task there
    // has that name, fall back to the unscoped name so global tasks stay reachable (#15811).
    if candidates.is_empty()
        && !tag_only
        && resolved_pattern != td.task
        && !td.task.starts_with(['/', ':', '.'])
        && !is_workspace_project_task(&td.task)
    {
        // Match only unscoped tasks: `get_matching` retries a grouped name with `//` prepended
        // when the map has monorepo keys, which would run another project's task.
        let unscoped: BTreeMap<String, &Task> = tasks
            .iter()
            .filter(|(k, t)| {
                // A scoped task is also keyed by its unscoped aliases, so check its name too.
                !k.starts_with("//")
                    && !is_workspace_project_task(k)
                    && !t.name.starts_with("//")
                    && !is_workspace_project_task(&t.name)
            })
            .map(|(k, t)| (k.clone(), *t))
            .collect();
        candidates = unscoped
            .get_matching(&td.task)?
            .into_iter()
            .copied()
            .collect();
    }
    let matches = candidates
        .into_iter()
        .filter(|t| td.tags.is_empty() || t.has_any_tag(&td.tags))
        .map(|t| {
            let mut t = t.clone();
            t.args = td.args.clone();
            // Apply env vars from dependency - these affect task identity/deduplication.
            // The declaring task rendered their templates (`TaskDep::render`), so the
            // dependency does not render the result again.
            if !td.env.is_empty() {
                let env_directives: Vec<EnvDirective> = td
                    .env
                    .iter()
                    .map(|(k, v)| EnvDirective::rendered(k.clone(), v.clone(), Rendered::Templates))
                    .collect();
                t = t.with_dependency_env(&env_directives);
                if let Some(config_root) = &t.config_root {
                    let config_root = config_root.clone();
                    t.outputs.re_render_with_env(
                        &mut t.raw_outputs,
                        &mut t.raw_path_env,
                        &td.env,
                        &config_root,
                    )?;
                }
            }
            Ok(t)
        })
        .collect::<Result<Vec<_>>>()?;
    if matches.is_empty() && !td.optional {
        let mut err_msg = if td.tags.is_empty() {
            format!("task not found: {}", td.task)
        } else if td.task.is_empty() {
            format!("no task has the tag: {}", td.tags.join(", "))
        } else {
            format!(
                "no task matching {} has the tag: {}",
                td.task,
                td.tags.join(", ")
            )
        };

        // In monorepo mode, suggest similar tasks using fuzzy matching
        if resolved_pattern.starts_with("//") {
            let mut matcher = FuzzyMatcher::default();
            let resolved_pattern = resolved_pattern.to_lowercase();
            let pattern = FuzzyPattern::new(&resolved_pattern);
            let similar: Vec<String> = tasks
                .keys()
                .filter(|k| k.starts_with("//"))
                .filter_map(|k| {
                    matcher
                        .score_pattern(&k.to_lowercase(), &pattern)
                        .map(|score| (score, k.clone()))
                })
                .sorted_by_key(|(score, _)| std::cmp::Reverse(*score))
                .take(5)
                .map(|(_, k)| k)
                .collect();

            if !similar.is_empty() {
                err_msg.push_str("\n\nDid you mean one of these?");
                for task_name in similar {
                    err_msg.push_str(&format!("\n  - {}", task_name));
                }
            }
        }

        return Err(eyre!(err_msg));
    };

    Ok(matches)
}

impl Task {
    /// The runtime task for a `[tasks.<name>]` table. Template rendering, tool resolution and
    /// overlay merging happen later; this only carries the declaration over and records which
    /// overlay flags the table set.
    pub(crate) fn from_decl(decl: TaskDecl) -> Self {
        // What `#[serde(skip)]` gave a table-form task before `TaskDecl`; `Task::default()`
        // starts at `usize::MAX`. Loading reassigns it either way.
        let mut task = Task {
            config_precedence: 0,
            ..Default::default()
        };
        task.apply_decl(decl);
        task
    }

    /// Sets every field a [`TaskDecl`] declares, keeping the rest: where the task was loaded
    /// from, its name, and its runtime state.
    pub(crate) fn apply_decl(&mut self, decl: TaskDecl) {
        let toml_bool_presence = TaskTomlBoolPresence {
            hide: decl.hide.is_some(),
            raw: decl.raw.is_some(),
            raw_args: decl.raw_args.is_some(),
            interactive: decl.interactive.is_some(),
            quiet: decl.quiet.is_some(),
            silent: decl.silent.is_some(),
        };
        *self = Task {
            description: decl.description,
            aliases: decl.aliases,
            tags: decl.tags,
            confirm: decl.confirm,
            depends: decl.depends,
            daemons: decl.daemons,
            secrets: decl.secrets,
            depends_post: decl.depends_post,
            wait_for: decl.wait_for,
            env: decl.env,
            vars: decl.vars,
            dir: decl.dir,
            dir_rendered: false,
            hide: decl.hide.unwrap_or(false),
            // Where the task was loaded from decides this, never the declaration: a
            // project task that says `global = true` would otherwise pass for a global
            // one, which safe mode and other checks trust.
            global: self.global,
            raw: decl.raw.unwrap_or(false),
            raw_args: decl.raw_args.unwrap_or(false),
            interactive: decl.interactive.unwrap_or(false),
            sources: decl.sources,
            shard: decl.shard,
            watch: decl.watch,
            outputs: decl.outputs,
            cache: decl.cache,
            rust_cache: decl.rust_cache,
            shell: decl.shell,
            quiet: decl.quiet.unwrap_or(false),
            silent: decl.silent.unwrap_or_default(),
            output: decl.output,
            tools: decl.tools,
            enable_tools: decl.enable_tools,
            matrix: decl.matrix,
            usage: decl.usage,
            timeout: decl.timeout,
            retry: decl.retry,
            lock: decl.lock,
            skip_if: decl.skip_if,
            run: decl.run,
            run_windows_declared: decl.run_windows.is_some(),
            run_windows: decl.run_windows.unwrap_or_default(),
            args: decl.args,
            file: decl.file,
            deny_all: decl.deny_all,
            deny_read: decl.deny_read,
            deny_write: decl.deny_write,
            deny_net: decl.deny_net,
            deny_env: decl.deny_env,
            deny_unix: decl.deny_unix,
            allow_read: decl.allow_read,
            allow_write: decl.allow_write,
            allow_net: decl.allow_net,
            allow_unix: decl.allow_unix,
            allow_env: decl.allow_env,
            pass_through_env: decl.pass_through_env,
            extends: decl.extends,
            toml_bool_presence,
            ..std::mem::take(self)
        };
    }
}

impl Default for Task {
    fn default() -> Self {
        Task {
            run_phase: TaskRunPhase::Normal,
            parallel_parent: Box::default(),
            name: "".to_string(),
            display_name: "".to_string(),
            description: "".to_string(),
            aliases: vec![],
            tags: vec![],
            config_source: PathBuf::new(),
            additional_config_sources: vec![],
            cf: None,
            config_root: None,
            confirm: None,
            depends: vec![],
            daemons: None,
            secrets: None,
            remote_include: None,
            late_secret_env: vec![],
            depends_post: vec![],
            wait_for: vec![],
            env: Default::default(),
            vars: Default::default(),
            inherited_env: Default::default(),
            overlay_env: vec![],
            overlay_vars: vec![],
            toml_bool_presence: Default::default(),
            dir: None,
            dir_rendered: false,
            hide: false,
            global: false,
            raw: false,
            raw_args: false,
            trailing_args: vec![],
            interactive: false,
            sources: vec![],
            shard: vec![],
            raw_sources: None,
            raw_path_env: None,
            loaded_tera_ctx: None,
            exec_refused_deps: vec![],
            watch: None,
            outputs: Default::default(),
            cache: Default::default(),
            rust_cache: Default::default(),
            raw_outputs: Default::default(),
            shell: None,
            silent: Silent::Off,
            output: None,
            run: vec![],
            run_windows: vec![],
            run_windows_declared: false,
            args: vec![],
            file: None,
            file_from_discovery: false,
            package_root: None,
            is_toml_include: false,
            name_from_file: false,
            config_precedence: usize::MAX,
            quiet: false,
            tools: Default::default(),
            enable_tools: None,
            matrix: Default::default(),
            matrix_cell: None,
            usage: "".to_string(),
            timeout: None,
            retry: None,
            lock: None,
            skip_if: None,
            remote_file_source: None,
            deny_all: false,
            deny_read: false,
            deny_write: false,
            deny_net: false,
            deny_env: false,
            deny_unix: false,
            allow_read: vec![],
            allow_write: vec![],
            allow_net: vec![],
            allow_unix: vec![],
            allow_env: vec![],
            pass_through_env: vec![],
            extends: None,
            show_args_in_prefix: false,
            depends_raw: None,
            depends_post_raw: None,
            wait_for_raw: None,
            workspace_dependency_error: None,
            upstream_sources: None,
        }
    }
}

impl Display for Task {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let cmd = self
            .run()
            .iter()
            .map(|e| e.to_string())
            .next()
            .or_else(|| self.file_path_raw().as_ref().map(display_path));

        if let Some(cmd) = cmd {
            let cmd = cmd.lines().next().unwrap_or_default();
            let prefix = self.prefix();
            let prefix_len = measure_text_width(&prefix);
            // Ensure we have at least 20 characters for the command, even with very long prefixes
            let available_width = (*env::TERM_WIDTH).saturating_sub(prefix_len + 4); // 4 chars buffer for spacing and ellipsis
            let max_width = available_width.max(20); // Always show at least 20 chars of command
            if env::should_truncate() {
                let truncated_cmd = truncate_str(cmd, max_width, "…");
                write!(f, "{} {}", prefix, truncated_cmd)
            } else {
                write!(f, "{} {}", prefix, cmd)
            }
        } else {
            write!(f, "{}", self.prefix())
        }
    }
}

impl PartialOrd for Task {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Extract sorted env key-value pairs from task's own env (not inherited_env)
/// Used for consistent comparison/hashing of task identity
fn env_key(task: &Task) -> Vec<(&String, &String)> {
    task.env
        .0
        .iter()
        .filter_map(|d| match d {
            EnvDirective::Val(k, v, _) => Some((k, v)),
            _ => None,
        })
        .sorted()
        .collect()
}

impl Ord for Task {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.name.cmp(&other.name) {
            Ordering::Equal => match self.args.cmp(&other.args) {
                Ordering::Equal => match env_key(self).cmp(&env_key(other)) {
                    Ordering::Equal => {
                        (self.run_phase, self.global).cmp(&(other.run_phase, other.global))
                    }
                    o => o,
                },
                o => o,
            },
            o => o,
        }
    }
}

impl Hash for Task {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
        self.args.iter().for_each(|arg| arg.hash(state));
        // Include task's own env (not inherited_env) for deduplication
        for (k, v) in env_key(self) {
            k.hash(state);
            v.hash(state);
        }
        self.run_phase.hash(state);
        self.global.hash(state);
    }
}

impl Eq for Task {}
impl PartialEq for Task {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.args == other.args
            && env_key(self) == env_key(other)
            && self.run_phase == other.run_phase
            && self.global == other.global
    }
}

impl TreeItem for (&Graph<Task, ()>, NodeIndex) {
    type Child = Self;

    fn write_self(&self) -> std::io::Result<()> {
        if let Some(w) = self.0.node_weight(self.1) {
            miseprint!("{}", w.graph_display_name())?;
        }
        Ok(())
    }

    fn children(&self) -> Cow<'_, [Self::Child]> {
        let v: Vec<_> = self.0.neighbors(self.1).map(|i| (self.0, i)).collect();
        Cow::from(v)
    }
}

pub trait GetMatchingExt<T> {
    fn get_matching(&self, pat: &str) -> Result<Vec<&T>>;
}

/// What [`GetMatchingExt::get_matching`] needs to know about a task beyond its key.
pub trait TaskMapEntry {
    /// Whether a pattern may give `key` without its script extension ([`strip_extension`]).
    ///
    /// Only a file task's own name qualifies, so `build` finds `mise-tasks/build.sh`. A
    /// TOML task's name and any alias are matched only as written.
    fn drops_script_extension(&self, key: &str) -> bool;
}

impl TaskMapEntry for Task {
    fn drops_script_extension(&self, key: &str) -> bool {
        self.name_from_file && key == self.name
    }
}

impl<T: TaskMapEntry + ?Sized> TaskMapEntry for &T {
    fn drops_script_extension(&self, key: &str) -> bool {
        (**self).drops_script_extension(key)
    }
}

/// Unit tests key plain names to themselves and treat each as a file task's name.
#[cfg(test)]
impl TaskMapEntry for String {
    fn drops_script_extension(&self, _key: &str) -> bool {
        true
    }
}

/// Compile a task-name glob with `:` treated as a group separator.
///
/// globset only assigns recursive semantics to `**` around path separators, so
/// task groups are normalized to `/` before matching. This makes `*` stay
/// within one group while `**` can span zero or more groups.
fn task_name_glob(pattern: &str) -> std::result::Result<GlobMatcher, globset::Error> {
    GlobBuilder::new(&pattern.replace(':', "/"))
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
}

fn task_name_matches(matcher: &GlobMatcher, name: &str, allow_ext_strip: bool) -> bool {
    matcher.is_match(name.replace(':', "/"))
        || (allow_ext_strip && matcher.is_match(strip_extension(name).replace(':', "/")))
}

/// Extensions a file task drops from its name, so `mise-tasks/build.sh` is the task `build`.
///
/// These are the scripts people write tasks in: shells, the common interpreters a shebang
/// names, and the Windows launchers mise runs directly (the default
/// `windows_executable_extensions`, which [`is_script_extension`] also consults as
/// configured). Anything else after the last dot is part of the name: a file task
/// `gen.proto` is `gen.proto`, and a TOML task `test.unit` is never shortened to `test`.
/// Compared case-insensitively, like the extension checks that launch the file.
pub(crate) const SCRIPT_EXTENSIONS: &[&str] = &[
    "bash", "bat", "cjs", "cmd", "com", "exe", "fish", "js", "ksh", "lua", "mjs", "mts", "nu",
    "php", "pl", "ps1", "py", "rb", "sh", "ts", "vbs", "zsh",
];

fn is_script_extension(ext: &str) -> bool {
    SCRIPT_EXTENSIONS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(ext))
        || config::Settings::get()
            .windows_executable_extensions
            .iter()
            .any(|known| known.eq_ignore_ascii_case(ext))
}

/// Strip a known script extension ([`SCRIPT_EXTENSIONS`]) from a task name
/// e.g., "test.js" -> "test", "build" -> "build", "test.unit" -> "test.unit"
/// Special case: hidden files like ".hidden" are preserved to avoid empty strings
pub(crate) fn strip_extension(name: &str) -> &str {
    match name.rsplit_once('.') {
        // Don't strip extension if it would result in empty string (hidden files)
        Some((stem, ext)) if !stem.is_empty() && is_script_extension(ext) => stem,
        _ => name,
    }
}

/// [`strip_extension`] for a whole task name, keeping any monorepo path prefix
/// (which may itself contain dots) intact: `//projects/my.app:build.sh` strips
/// to `//projects/my.app:build`.
pub(crate) fn strip_task_name_extension(name: &str) -> Cow<'_, str> {
    match name.split_once(':') {
        Some((path, task)) => {
            let stripped = strip_extension(task);
            if stripped.len() == task.len() {
                Cow::Borrowed(name)
            } else {
                Cow::Owned(format!("{path}:{stripped}"))
            }
        }
        None => Cow::Borrowed(strip_extension(name)),
    }
}

impl<T> GetMatchingExt<T> for BTreeMap<String, T>
where
    T: Eq + Hash + TaskMapEntry,
{
    fn get_matching(&self, pat: &str) -> Result<Vec<&T>> {
        // Exact task identities and aliases take precedence over syntax-based
        // pattern parsing. Workspace task IDs can contain both `:` and `/`
        // (for example, `node:@scope/app#build`) without being monorepo paths.
        if let Some(exact) = self.get(pat) {
            return Ok(vec![exact]);
        }
        if is_workspace_project_task(pat) {
            let (project_pattern, task_pattern) = pat.split_once('#').unwrap();
            let project_matcher = GlobBuilder::new(project_pattern)
                .literal_separator(false)
                .build()
                .map_err(|err| eyre!("invalid workspace task pattern {pat:?}: {err}"))?
                .compile_matcher();
            let task_matcher = task_name_glob(task_pattern)
                .map_err(|err| eyre!("invalid workspace task pattern {pat:?}: {err}"))?;
            return Ok(self
                .iter()
                .filter(|(name, _)| {
                    name.split_once('#').is_some_and(|(project, task)| {
                        project_matcher.is_match(project)
                            && task_name_matches(&task_matcher, task, false)
                    })
                })
                .map(|(_, task)| task)
                .unique()
                .collect());
        }

        // === Monorepo pattern matching ===
        // Only patterns starting with '//' or ':' are monorepo patterns
        // Reject patterns that look like monorepo paths but use wrong syntax (have / and : but don't start with // or :)
        if !pat.starts_with("//") && !pat.starts_with(':') {
            // Check if this looks like an attempt at a monorepo path with wrong syntax
            if pat.contains('/') && pat.contains(':') {
                bail!(
                    "relative path syntax '{}' is not supported, use '//{}'  or ':task' for current directory",
                    pat,
                    pat
                )
            }
            // If it doesn't contain glob syntax or ':', it's a simple task name
            if !pat.contains(['*', '?', '[', '{']) && !pat.contains("...") && !pat.contains(':') {
                // Prefer exact name matches; only fall back to extension-stripped
                // matches when there is no exact match. Otherwise a TOML task
                // "hello" and an auto-discovered file task "hello.sh" would both
                // match `mise run hello` and run the script twice (#10298).
                let exact: Vec<&T> = self
                    .iter()
                    .filter(|(k, _)| k.as_str() == pat)
                    .map(|(_, v)| v)
                    .collect();
                if !exact.is_empty() {
                    return Ok(exact);
                }
                return Ok(self
                    .iter()
                    .filter(|(k, v)| v.drops_script_extension(k) && strip_extension(k) == pat)
                    .map(|(_, v)| v)
                    .collect());
            }
            // Regular task patterns use `:` as their group separator. Match the
            // entire task identity here rather than treating the first group as
            // a monorepo path.
            let Some(matcher) = task_name_glob(pat).ok() else {
                return Ok(vec![]);
            };
            // Keys that match without extension stripping suppress only the
            // extension-bearing task that shares their identity, e.g. a file
            // task `hello.sh` next to a toml task `hello` (#10298). Tasks in
            // other groups keep matching through the stripped form (#13273).
            let exact_keys: HashSet<&str> = self
                .iter()
                .filter(|(name, _)| task_name_matches(&matcher, name, false))
                .map(|(name, _)| name.as_str())
                .collect();
            let matched: Vec<&T> = self
                .iter()
                .filter(|(name, task)| {
                    exact_keys.contains(name.as_str())
                        || (task_name_matches(&matcher, name, task.drops_script_extension(name))
                            && !exact_keys.contains(strip_extension(name)))
                })
                .map(|(_, task)| task)
                .unique()
                .collect();
            if !matched.is_empty() {
                return Ok(matched);
            }
            if self.keys().any(|k| k.starts_with("//")) {
                return self.get_matching(&format!("//{pat}"));
            }
            return Ok(vec![]);
        }

        // === Parse monorepo pattern ===
        let normalized_pat = if pat.starts_with("//") {
            pat.to_string()
        } else if pat.starts_with(':') {
            // Special case: :task should have been expanded before calling get_matching
            // If we reach here, it means the expansion didn't happen properly
            bail!(
                "task pattern '{pat}' is not valid here; use '{}' to run a task in the current project",
                pat.trim_start_matches(':')
            )
        } else {
            pat.to_string()
        };

        // Split pattern into path and task parts
        // Pattern format: //path/...:task* or //path:task*
        let parts: Vec<&str> = normalized_pat.splitn(2, ':').collect();
        if pat.starts_with("//") && parts.len() == 1 {
            bail!(
                "missing task name in monorepo path '{}', use '{}:<task>' or '{}:*' to run all tasks in that path",
                pat,
                pat,
                pat
            );
        }
        let (path_pattern, task_pattern) = match parts.as_slice() {
            [path, task] => (*path, *task),
            [path] => (*path, "*"),
            _ => (normalized_pat.as_str(), "*"),
        };

        // === Convert ellipsis to glob syntax ===
        // Convert ellipsis (...) to glob pattern (**)
        // //... matches everything, //foo/... matches foo and all subdirs
        let path_glob = path_pattern.replace("...", "**");
        let trailing_ellipsis_base = path_pattern
            .strip_suffix("/...")
            .map(|base| if base == "/" { "//" } else { base });

        // Task groups use `:` as their separator. The task matcher normalizes
        // that separator so `*` matches one group and `**` matches recursively.
        let task_glob = task_pattern;

        // === Build glob matchers once (performance optimization) ===
        // Build path matcher for absolute patterns
        let path_matcher = GlobBuilder::new(&path_glob)
            .literal_separator(true)
            .build()
            .ok()
            .map(|b| b.compile_matcher());
        let trailing_ellipsis_base_matcher = trailing_ellipsis_base
            .and_then(|base| GlobBuilder::new(base).literal_separator(true).build().ok())
            .map(|glob| glob.compile_matcher());

        let task_matcher = task_name_glob(task_glob).ok();

        // === Match tasks ===
        // Whether a key matches the pattern. `allow_ext_strip` enables the
        // extension-stripped fallback for the task part; we run an exact pass first
        // and only fall back to stripping when nothing matched exactly, so a toml
        // task `//pkg:hello` is not joined by a file task `//pkg:hello.sh` for the
        // pattern `//pkg:hello` (which would run the script twice — #10298). The
        // path part and wildcard (`*`) task patterns are unaffected by the flag.
        let entry_matches = |k: &str, allow_ext_strip: bool| -> bool {
            // Split task name into path and task parts
            let key_parts: Vec<&str> = k.splitn(2, ':').collect();
            let (key_path, key_task) = match key_parts.as_slice() {
                [path, task] => (*path, *task),
                [path] => (*path, ""),
                _ => (k, ""),
            };

            // Match path part with ellipsis support
            let path_matches = if let Some(ref matcher) = path_matcher {
                matcher.is_match(key_path)
                    || trailing_ellipsis_base_matcher
                        .as_ref()
                        .is_some_and(|base_matcher| base_matcher.is_match(key_path))
            } else {
                false
            };

            let task_matches = task_matcher
                .as_ref()
                .is_some_and(|matcher| task_name_matches(matcher, key_task, allow_ext_strip));

            path_matches && task_matches
        };

        // The extension-stripped form of a key, keeping any monorepo path
        // prefix (which may itself contain dots) intact.
        let stripped_key = strip_task_name_extension;

        // Keys that match without extension stripping suppress only the
        // extension-bearing task that shares their identity, e.g. a file task
        // `//pkg:hello.sh` next to a toml task `//pkg:hello` (#10298). A task
        // in another package still matches through its stripped form, so one
        // package declaring the task in toml no longer removes every other
        // package's file task from a glob (#13273).
        let exact_keys: HashSet<&str> = self
            .iter()
            .filter(|(k, _)| entry_matches(k.as_str(), false))
            .map(|(k, _)| k.as_str())
            .collect();
        Ok(self
            .iter()
            .filter(|(k, t)| {
                exact_keys.contains(k.as_str())
                    || (entry_matches(k.as_str(), t.drops_script_extension(k))
                        && !exact_keys.contains(&*stripped_key(k)))
            })
            .map(|(_, t)| t)
            .unique()
            .collect())
    }
}

/// Check if a TaskDep contains Tera `usage` references that need deferred rendering.
pub(crate) fn dep_has_usage_ref(dep: &TaskDep) -> bool {
    tera_template_has_usage_ref(&dep.task)
        || dep.args.iter().any(|a| tera_template_has_usage_ref(a))
        || dep.env.values().any(|v| tera_template_has_usage_ref(v))
}

/// The values of `directives`, when they can be read off the declarations: each is a plain
/// `KEY = "text"`. `None` for anything mise has to evaluate (a template, a `$VAR`, a file, a
/// script), which can run commands.
pub(crate) fn literal_directive_values(
    directives: impl IntoIterator<Item = EnvDirective>,
) -> Option<Vec<(String, String)>> {
    use crate::config::env_directive::Rendered;
    directives
        .into_iter()
        .map(|directive| match directive {
            EnvDirective::Val(key, value, options)
                if !value.contains('$')
                    && (options.rendered != Rendered::No || !contains_template_syntax(&value)) =>
            {
                Some((key, value))
            }
            _ => None,
        })
        .collect()
}

/// The directories, relative to the workspace root, of every project the given projects
/// depend on, directly or transitively.
fn upstream_project_roots(
    graph: &workspace::WorkspaceProjectGraph,
    project_ids: &BTreeSet<workspace::ProjectId>,
) -> Result<BTreeSet<PathBuf>> {
    let mut roots = BTreeSet::new();
    for project_id in project_ids {
        roots.extend(
            graph
                .matching_dependency_projects(project_id, |_| true)?
                .into_iter()
                .map(|project| project.root.clone()),
        );
    }
    Ok(roots)
}

/// The upstream projects of a task and its `sources` before `^glob` expansion.
#[derive(Debug, Clone)]
pub(crate) struct UpstreamSources {
    /// Absolute project directories, or why they are unknown.
    dirs: Result<Vec<PathBuf>, String>,
    unexpanded: Vec<String>,
    /// Why the last expansion failed. Kept apart from `workspace_dependency_error`
    /// because expanding again, with another `dir`, can succeed.
    error: Option<String>,
}

impl UpstreamSources {
    pub(crate) fn set_unexpanded(&mut self, sources: Vec<String>) {
        self.unexpanded = sources;
    }
}

/// Splits a `^glob` or `!^glob` source into its negation prefix and glob.
fn split_upstream_source(source: &str) -> Option<(&'static str, &str)> {
    match source.strip_prefix('!') {
        Some(rest) => rest.strip_prefix('^').map(|glob| ("!", glob)),
        None => source.strip_prefix('^').map(|glob| ("", glob)),
    }
}

/// `to` relative to `from` as a source pattern prefix: `/`-separated, with any glob
/// metacharacters in directory names escaped. Empty when they are the same directory,
/// `None` when no relative path exists, as between two Windows drives.
fn relative_source_dir(from: &Path, to: &Path) -> Option<String> {
    let from = from.components().collect_vec();
    let to = to.components().collect_vec();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    if common == 0 {
        return None;
    }
    let relative = from[common..]
        .iter()
        .map(|_| "..".to_string())
        .chain(
            to[common..]
                .iter()
                .map(|part| globset::escape(&part.as_os_str().to_string_lossy())),
        )
        .join("/");
    Some(relative)
}

fn expand_upstream_sources(sources: &mut Vec<String>, upstream_dirs: &[String]) -> Result<()> {
    let mut expanded = Vec::new();
    for source in sources.drain(..) {
        let Some((negation, glob)) = split_upstream_source(&source) else {
            expanded.push(source);
            continue;
        };
        if glob.is_empty()
            || Path::new(glob).has_root()
            || task_source_gitignore::is_gitignore_entry(glob)
        {
            bail!("invalid source {source:?}: `^` must be followed by a relative glob");
        }
        expanded.extend(upstream_dirs.iter().map(|dir| {
            let path = if dir.is_empty() {
                glob.to_string()
            } else {
                format!("{dir}/{glob}")
            };
            // A leading `!` or `#` here is part of a file name, not pattern syntax.
            let literal = if path.starts_with(['!', '#']) {
                "./"
            } else {
                ""
            };
            format!("{negation}{literal}{path}")
        }));
    }
    *sources = expanded;
    Ok(())
}

fn daemons_have_template(daemons: Option<&TaskDaemons>) -> bool {
    daemons.is_some_and(|d| d.names().iter().any(|n| contains_template_syntax(n)))
}

/// Render the daemon names a task requires. `skip_usage` defers a name holding
/// a `{{usage.*}}` reference to the pass that has the argument values.
fn render_task_daemons(
    daemons: Option<&mut TaskDaemons>,
    tera: &mut TeraEngine,
    ctx: &tera::Context,
    skip_usage: bool,
) -> Result<()> {
    let Some(daemons) = daemons else {
        return Ok(());
    };
    for name in daemons.names_mut() {
        if !contains_template_syntax(name) || (skip_usage && tera_template_has_usage_ref(name)) {
            continue;
        }
        match render_str(tera, name, ctx) {
            Ok(rendered) => *name = rendered,
            // Kept as it was written when it calls `exec()` where no command runs.
            Err(err) if exec_was_refused(&err) => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn render_task_deps(
    deps: &mut Vec<TaskDep>,
    tera: &mut TeraEngine,
    tera_ctx: &tera::Context,
    defer_usage: bool,
    refused: &mut Vec<TaskDep>,
) -> Result<()> {
    let mut rendered = Vec::with_capacity(deps.len());
    for mut dep in std::mem::take(deps) {
        if defer_usage && dep_has_usage_ref(&dep) {
            rendered.push(dep);
            continue;
        }
        // Kept as it was written when it calls `exec()` where no command runs.
        let raw = crate::tera::exec_refused().map(|_| dep.clone());
        match (dep.render(tera, tera_ctx), raw) {
            (Ok(true), _) => rendered.push(dep),
            (Ok(false), _) => {}
            (Err(err), Some(raw)) if exec_was_refused(&err) => {
                refused.push(raw.clone());
                rendered.push(raw);
            }
            (Err(err), _) => return Err(err),
        }
    }
    *deps = rendered;
    Ok(())
}

/// Whether `err` is the `exec()` that a caller which runs no command refused
/// ([`crate::tera::without_exec`]).
pub(crate) fn exec_was_refused(err: &(impl std::fmt::Debug + std::fmt::Display)) -> bool {
    crate::tera::exec_refused()
        .is_some_and(|why| format!("{err:#}").contains(why) || format!("{err:?}").contains(why))
}

pub(crate) fn tera_template_has_usage_ref(s: &str) -> bool {
    const TAGS: [(&str, &str); 2] = [("{{", "}}"), ("{%", "%}")];
    for (open, close) in TAGS {
        let mut rest = s;
        while let Some(start) = rest.find(open) {
            rest = &rest[start + open.len()..];
            let Some(end) = rest.find(close) else {
                break;
            };
            if tera_tag_has_usage_ref(&rest[..end]) {
                return true;
            }
            rest = &rest[end + close.len()..];
        }
    }
    false
}

fn tera_tag_has_usage_ref(tag: &str) -> bool {
    ["usage.", "usage["].iter().any(|needle| {
        tag.match_indices(needle).any(|(idx, _)| {
            tag[..idx]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '.')
        })
    })
}

/// Parse a task's usage spec against its current args and return a map of named
/// arg/flag values preserving their Tera types (e.g., strings and booleans).
/// Used to provide `{{usage.*}}` context when rendering dependency templates.
pub async fn parse_usage_values_from_task(
    config: &Arc<Config>,
    task: &Task,
) -> Result<IndexMap<String, tera::Value>> {
    parse_usage_values(config, task, TaskTemplateExtras::default(), false).await
}

/// Like [`parse_usage_values_from_task`] for the templated `run` entries of a running task,
/// whose usage spec renders with the same `extras` as its scripts. A task that bypasses the
/// usage parser never uses its values, so a spec that fails to load yields none, while
/// toolset and environment errors still propagate.
pub(crate) async fn parse_usage_values_for_run_entries(
    config: &Arc<Config>,
    task: &Task,
    extras: TaskTemplateExtras,
) -> Result<IndexMap<String, tera::Value>> {
    parse_usage_values(config, task, extras, task.should_bypass_usage_parser()).await
}

/// Like [`parse_usage_values_from_task`] for a command that builds the dependency graph to
/// look at it, such as `mise tasks deps`. That is not the run that consents to reading the
/// files an untrusted task's spec names (see [`refuse_usage_file_reads`]), so such a task's
/// values come from the spec the listing commands parse, read from the script just checked,
/// and without the commands that parsing it would run (see [`remove_spec_commands`]).
pub async fn parse_usage_values_for_inspection(
    config: &Arc<Config>,
    task: &Task,
) -> Result<IndexMap<String, tera::Value>> {
    // Read once: the text whose trust is checked is the text either parse below reads.
    let file = task.read_script_for_inspection(config, false).await?;
    let trusted = match &file {
        Some(file) => task.is_trusted_to_read_script(config, file),
        None => task.is_trusted(config).await,
    };
    if trusted {
        let ts = config.get_toolset().await?;
        let env = ts.full_env(config).await?;
        let spec = task
            .parse_usage_spec_for_values_from(config, &env, TaskTemplateExtras::default(), file)
            .await?;
        return Ok(usage_values_from_spec(task, &spec));
    }
    let mut spec = task.parse_usage_spec_for_display_from(config, file).await?;
    remove_spec_commands(&mut spec.cmd);
    Ok(usage_values_from_spec(task, &spec))
}

async fn parse_usage_values(
    config: &Arc<Config>,
    task: &Task,
    extras: TaskTemplateExtras,
    tolerate_spec_error: bool,
) -> Result<IndexMap<String, tera::Value>> {
    let ts = config.get_toolset().await?;
    let env = ts.full_env(config).await?;
    let spec = match task.parse_usage_spec_for_values(config, &env, extras).await {
        Ok(parsed) => parsed,
        Err(err) if tolerate_spec_error => {
            trace!("Usage parser bypassed, spec failed to load: {err}");
            return Ok(IndexMap::new());
        }
        Err(err) => return Err(err),
    };
    Ok(usage_values_from_spec(task, &spec))
}

/// Strip from `cmd` everything completing or parsing one of its words would execute: `mount`,
/// `complete run=`, `complete delegate=` and `choices run=`, through every subcommand and
/// clause. A task that loaded without trust is inert until `mise run`, and pressing Tab or
/// looking at the task graph is not that. Names, help, flags and declared choices stay, so the
/// task still completes.
///
/// `choices env=` goes with them. It runs nothing, but it offers the words of a variable of the
/// user's environment as candidates, and an untrusted config does not get to read the
/// environment.
pub fn remove_spec_commands(cmd: &mut usage::SpecCommand) {
    let executes = |c: &usage::SpecComplete| c.run.is_some() || c.delegate.is_some();
    cmd.mounts.clear();
    cmd.complete.retain(|_, complete| !executes(complete));
    let clause = cmd.clause.as_mut().map(|c| (&mut c.args, &mut c.flags));
    for (args, flags) in std::iter::once((&mut cmd.args, &mut cmd.flags)).chain(clause) {
        let flag_args = flags.iter_mut().filter_map(|flag| flag.arg.as_mut());
        for arg in args.iter_mut().chain(flag_args) {
            arg.complete.take_if(|complete| executes(complete));
            if let Some(choices) = &mut arg.choices
                && (choices.run.is_some() || choices.env().is_some())
            {
                choices.run = None;
                choices.set_env(None);
                // Without them the declared values are no longer the whole set, and usage
                // rejects a `choices` that declares nothing at all.
                choices.strict = false;
                if choices.choices.is_empty() && choices.details.is_empty() {
                    arg.choices = None;
                }
            }
        }
    }
    for subcommand in cmd.subcommands.values_mut() {
        remove_spec_commands(subcommand);
    }
}

fn usage_values_from_spec(task: &Task, spec: &usage::Spec) -> IndexMap<String, tera::Value> {
    if spec.cmd.args.is_empty() && spec.cmd.flags.is_empty() && spec.cmd.subcommands.is_empty() {
        return IndexMap::new();
    }
    // A caller that runs no command ([`crate::tera::without_exec`]) binds the arguments
    // without the spec's commands either: a mount, or the `choices run=` that checks a value.
    let without_commands;
    let spec = match crate::tera::exec_refused() {
        Some(_) => {
            let mut inert = spec.clone();
            remove_spec_commands(&mut inert.cmd);
            without_commands = inert;
            &without_commands
        }
        None => spec,
    };
    // Build args list with empty first element (usage parser expects argv[0] to be the command)
    let args: Vec<String> = once(String::new())
        .chain(task.args_for_usage_parser(spec, &task.args))
        .collect();
    let po = match usage::Parser::new(spec).parse(&args) {
        Ok(po) => po,
        Err(e) => {
            debug!("usage parse failed for task '{}': {e}", task.name);
            return IndexMap::new();
        }
    };
    TaskScriptParser::make_usage_ctx(spec, &po)
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    mod literal_var_binding {
        use super::super::bind_literal_vars_first;
        use crate::config::env_directive::{EnvDirective, EnvDirectiveOptions};
        use std::path::PathBuf;

        fn val(key: &str, value: &str) -> (EnvDirective, PathBuf) {
            (
                EnvDirective::Val(key.into(), value.into(), Default::default()),
                PathBuf::from("mise.toml"),
            )
        }

        fn redacted(key: &str, value: &str) -> (EnvDirective, PathBuf) {
            (
                EnvDirective::Val(
                    key.into(),
                    value.into(),
                    EnvDirectiveOptions {
                        redact: Some(true),
                        ..Default::default()
                    },
                ),
                PathBuf::from("mise.toml"),
            )
        }

        fn tools(key: &str, value: &str) -> (EnvDirective, PathBuf) {
            (
                EnvDirective::Val(
                    key.into(),
                    value.into(),
                    EnvDirectiveOptions {
                        tools: true,
                        ..Default::default()
                    },
                ),
                PathBuf::from("mise.toml"),
            )
        }

        fn from(source: &str, directive: (EnvDirective, PathBuf)) -> (EnvDirective, PathBuf) {
            (directive.0, PathBuf::from(source))
        }

        fn file(path: &str) -> (EnvDirective, PathBuf) {
            (
                EnvDirective::File(path.into(), Default::default()),
                PathBuf::from("mise.toml"),
            )
        }

        fn order(directives: Vec<(EnvDirective, PathBuf)>) -> Vec<String> {
            bind_literal_vars_first(directives)
                .into_iter()
                .map(|(directive, _)| directive.to_string())
                .collect()
        }

        /// The reported shape: a task template's var reads a value the task supplies, which
        /// the task declares after it. Fails before the fix, where `wrap` renders first and
        /// takes the `default()` branch.
        #[test]
        fn a_literal_binds_before_the_var_that_reads_it() {
            assert_eq!(
                order(vec![val("wrap", "--opt={{vars.opt}}"), val("opt", "task")]),
                ["opt=task", "wrap=--opt={{vars.opt}}"]
            );
        }

        /// A task overriding a template's literal default: only the winning assignment is
        /// hoisted, so the template's own copy cannot clobber it again part way through.
        #[test]
        fn only_the_last_literal_for_a_name_survives() {
            assert_eq!(
                order(vec![
                    val("name", "template"),
                    val("greeting", "hello {{vars.name}}"),
                    val("name", "task"),
                ]),
                ["name=task", "greeting=hello {{vars.name}}"]
            );
        }

        /// The inverse direction stays intact: a templated var is never moved, so it still
        /// resolves after whatever it reads.
        #[test]
        fn a_templated_value_keeps_its_place() {
            assert_eq!(
                order(vec![val("base", "/opt"), val("path", "{{vars.base}}/bin")]),
                ["base=/opt", "path={{vars.base}}/bin"]
            );
        }

        /// A name a `default` directive also assigns keeps its declaration order, since
        /// `default` reads what resolved before it and hoisting would change its answer.
        #[test]
        fn a_name_a_default_assigns_is_left_alone() {
            assert_eq!(
                order(vec![
                    val("mode", ""),
                    val("cmd", "run --{{vars.mode}}"),
                    (
                        EnvDirective::Default("mode".into(), "fast".into(), Default::default()),
                        PathBuf::from("mise.toml"),
                    ),
                ]),
                ["mode=", "cmd=run --{{vars.mode}}", "mode default=fast"]
            );
        }

        /// A redacted literal is left where it is: hoisting it would drop the redaction that
        /// the copies it overrode registered.
        #[test]
        fn a_redacted_literal_is_left_alone() {
            assert_eq!(
                order(vec![
                    redacted("token", "secret"),
                    val("arg", "--token={{vars.token}}"),
                ]),
                ["token=secret", "arg=--token={{vars.token}}"]
            );
        }

        /// `resolve_task_vars` resolves with `NonToolsOnly`, so a `tools = true` value never
        /// runs and cannot win the name. Hoisting it would delete the copies that do run.
        #[test]
        fn a_tools_value_never_wins_a_name() {
            assert_eq!(
                order(vec![
                    val("mode", "template"),
                    val("cmd", "run --{{vars.mode}}"),
                    tools("mode", "tool"),
                ]),
                ["mode=template", "cmd=run --{{vars.mode}}", "mode=tool"]
            );
        }

        /// For the same reason it is not a competitor either: a literal that does run is
        /// still hoisted past it.
        #[test]
        fn a_tools_value_does_not_block_a_hoist() {
            assert_eq!(
                order(vec![
                    tools("mode", "tool"),
                    val("cmd", "run --{{vars.mode}}"),
                    val("mode", "task"),
                ]),
                ["mode=task", "mode=tool", "cmd=run --{{vars.mode}}"]
            );
        }

        /// Safe mode drops directives by the config file they came from, so a name assigned
        /// from two files keeps its order rather than risk hoisting the one that is dropped.
        #[test]
        fn a_name_assigned_from_two_files_is_left_alone() {
            assert_eq!(
                order(vec![
                    val("mode", "base"),
                    val("cmd", "run --{{vars.mode}}"),
                    from("overlay.toml", val("mode", "overlay")),
                ]),
                ["mode=base", "cmd=run --{{vars.mode}}", "mode=overlay"]
            );
        }

        /// A dotenv file can assign any name, so nothing moves past it.
        #[test]
        fn a_dotenv_file_stops_every_hoist() {
            assert_eq!(
                order(vec![
                    val("cmd", "run --{{vars.mode}}"),
                    file(".env"),
                    val("mode", "fast"),
                ]),
                [
                    "cmd=run --{{vars.mode}}".to_string(),
                    format!("_.file = \"{}\"", crate::file::display_path(".env")),
                    "mode=fast".to_string(),
                ]
            );
        }

        /// Nothing to gain when no value can read another, so the list is handed back as is.
        #[test]
        fn a_list_of_only_literals_is_untouched() {
            assert_eq!(order(vec![val("a", "1"), val("b", "2")]), ["a=1", "b=2"]);
        }
    }

    mod header_key_paths {
        use super::super::{
            extract_usage_from_comments, merge_header_value, parse_mise_header_toml,
        };

        fn keys(body: &str) -> Vec<String> {
            parse_mise_header_toml(body)
                .unwrap()
                .into_iter()
                .filter_map(|v| v.as_table().cloned())
                .flat_map(|t| t.keys().cloned().collect::<Vec<_>>())
                .collect()
        }

        /// Fails before the fix: the old `[a-z0-9_.-]+` key class stops at `F`,
        /// so the line never reaches the `=` and is not seen as config at all.
        #[test]
        fn an_uppercase_dotted_key_is_config() {
            let body = "#!/usr/bin/env bash\n#MISE env.FOO = \"bar\"\n";
            assert_eq!(keys(body), ["env"]);
        }

        /// Fails before the fix: a quoted segment contains `\"`, which the old
        /// key class did not allow. This is the shape a `http:`-backend tool
        /// needs (discussions#11195).
        #[test]
        fn a_quoted_segment_is_config() {
            let body = "#!/usr/bin/env bash\n#MISE tools.\"http:ruff\".version = \"0.11.0\"\n";
            assert_eq!(keys(body), ["tools"]);
        }

        /// Fails before the fix for the same reason, and additionally proves the
        /// line is no longer handed to the usage parser — which is where the
        /// `KdlError` warning came from.
        #[test]
        fn a_config_line_is_not_usage_text() {
            let body = "#!/usr/bin/env bash\n#MISE tools.\"http:ruff\".version = \"0.11.0\"\n";
            assert_eq!(extract_usage_from_comments(body), "");
        }

        /// TOML allows whitespace around the dot separator
        /// (`dot-sep = ws %x2E ws`), so a spaced key path is still config.
        #[test]
        fn whitespace_around_the_dots_is_config() {
            let body = "#!/usr/bin/env bash\n#MISE tools . \"http:ruff\" . version = \"0.11.0\"\n";
            assert_eq!(keys(body), ["tools"]);
        }

        /// A basic quoted key may contain an escaped quote. Rejecting it would
        /// send the line to the usage parser like every other unmatched shape.
        #[test]
        fn an_escaped_quote_inside_a_key_is_config() {
            let body = "#!/usr/bin/env bash\n#MISE tools.\"a\\\"b\".version = \"1\"\n";
            assert_eq!(keys(body), ["tools"]);
        }

        /// Guards the widening: a usage directive has a space before its first
        /// quote, so it must not be mistaken for a key path.
        #[test]
        fn a_usage_directive_is_still_usage_text() {
            let body = "#!/usr/bin/env bash\n#MISE flag \"--jobs\" default=\"4\"\n";
            assert!(keys(body).is_empty());
            assert_eq!(
                extract_usage_from_comments(body),
                "flag \"--jobs\" default=\"4\""
            );
        }

        /// Fails before the fix: merging only the first level replaced the whole
        /// `jq` table, leaving it with no version.
        #[test]
        fn splitting_one_tool_across_lines_keeps_every_field() {
            let mut map = toml::Table::new();
            for value in parse_mise_header_toml(
                "#!/usr/bin/env bash\n#MISE tools.jq.version = \"1.8.1\"\n#MISE tools.jq.os = [\"macos\"]\n",
            )
            .unwrap()
            {
                for (k, v) in value.as_table().unwrap().clone() {
                    merge_header_value(&mut map, k, v);
                }
            }
            let jq = map["tools"].as_table().unwrap()["jq"].as_table().unwrap();
            assert_eq!(jq["version"].as_str(), Some("1.8.1"));
            assert!(
                jq.contains_key("os"),
                "the later line must not replace the table"
            );
        }

        /// TOML allows whitespace before the key, and the scanner matches the
        /// raw payload after `#MISE `, so the extra spaces here have to be part
        /// of the pattern rather than trimmed away by the caller.
        #[test]
        fn extra_space_after_the_marker_is_still_config() {
            let body = "#!/usr/bin/env bash\n#MISE   env.FOO = \"bar\"\n";
            assert_eq!(keys(body), ["env"]);
            assert_eq!(extract_usage_from_comments(body), "");
        }

        /// Fails before the fix: `scan_mise_header_entries` only accepted
        /// `#MISE`, so a spaced `# MISE` line was suppressed from the usage text
        /// by the extractor and never parsed as config either — it set nothing
        /// and reported nothing. Asserting only the suppression would pass while
        /// the setting was still being thrown away, so assert the key lands.
        #[test]
        fn a_spaced_marker_with_a_quoted_key_is_still_config() {
            let body = "#!/usr/bin/env bash\n# MISE tools.\"http:ruff\".version = \"0.11.0\"\n";
            assert_eq!(keys(body), ["tools"]);
            assert_eq!(extract_usage_from_comments(body), "");
        }
    }

    use std::collections::BTreeMap;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use crate::task::task_sources::{RawOutputTemplates, TaskOutputs};
    use crate::task::workspace;
    use crate::task::{RunEntry, Task, TaskRustCacheConfig, TaskWatchOptions};
    use crate::{config::Config, dirs};
    use indexmap::IndexMap;
    use pretty_assertions::assert_eq;

    use super::TaskCacheConfig;
    #[cfg(unix)]
    use super::TaskConfirm;
    #[cfg(unix)]
    use super::TaskOutput;
    use super::{
        clear_usage_env, env_contains_key, name_from_path, tera_tag_has_usage_ref,
        tera_template_has_usage_ref,
    };

    #[derive(Debug)]
    struct BrokenWorkspaceProvider;

    impl workspace::WorkspaceProvider for BrokenWorkspaceProvider {
        fn id(&self) -> &str {
            "broken"
        }

        fn discover(
            &self,
            _workspace_root: &Path,
        ) -> eyre::Result<Vec<workspace::WorkspaceProject>> {
            eyre::bail!("broken workspace metadata")
        }
    }

    #[derive(Debug)]
    struct WorkingWorkspaceProvider;

    impl workspace::WorkspaceProvider for WorkingWorkspaceProvider {
        fn id(&self) -> &str {
            "node"
        }

        fn discover(
            &self,
            _workspace_root: &Path,
        ) -> eyre::Result<Vec<workspace::WorkspaceProject>> {
            Ok(vec![workspace::WorkspaceProject::new(
                workspace::ProjectId::new("node", "app")?,
                "packages/app",
            )])
        }
    }

    #[test]
    fn test_merge_toml_overlay_tracks_definition_sources() {
        let mut file_task = Task {
            config_source: PathBuf::from(".mise/tasks/build"),
            file: Some(PathBuf::from(".mise/tasks/build")),
            ..Default::default()
        };
        let overlay = Task {
            config_source: PathBuf::from("mise.toml"),
            depends: vec!["lint".to_string().into()],
            ..Default::default()
        };

        file_task.merge_toml_overlay(overlay);

        assert_eq!(
            file_task.config_sources(),
            vec![Path::new(".mise/tasks/build"), Path::new("mise.toml")]
        );
    }

    #[test]
    fn test_merge_toml_overlay_keeps_empty_run_windows() {
        let mut base = Task {
            run: vec![RunEntry::Script("echo unix".to_string())],
            ..Default::default()
        };
        let overlay = Task {
            run_windows_declared: true,
            ..Default::default()
        };

        base.merge_toml_overlay(overlay);

        assert!(base.run_windows_declared);
        assert!(base.run_windows.is_empty());
    }

    #[test]
    fn test_merge_toml_overlay_preserves_raw_paths() {
        let base_sources = vec!["base.txt".to_string(), "{{usage.name}}.txt".to_string()];
        let base_outputs = vec!["{{usage.name}}.out".to_string()];
        let mut file_task = Task {
            sources: base_sources.clone(),
            raw_sources: Some(base_sources.clone()),
            raw_path_env: Some(BTreeMap::from([
                ("BASE".to_string(), "base".to_string()),
                ("SHARED".to_string(), "base".to_string()),
            ])),
            outputs: TaskOutputs::Files(base_outputs.clone()),
            raw_outputs: RawOutputTemplates {
                templates: Some(base_outputs.clone()),
            },
            ..Default::default()
        };
        let metadata_only_overlay = Task {
            raw_sources: Some(vec![]),
            raw_path_env: Some(BTreeMap::from([
                ("OVERLAY".to_string(), "overlay".to_string()),
                ("SHARED".to_string(), "overlay".to_string()),
            ])),
            raw_outputs: RawOutputTemplates {
                templates: Some(vec![]),
            },
            ..Default::default()
        };

        file_task.merge_toml_overlay(metadata_only_overlay);

        assert_eq!(file_task.sources, base_sources);
        assert_eq!(file_task.raw_sources, Some(base_sources));
        assert_eq!(file_task.outputs, TaskOutputs::Files(base_outputs.clone()));
        assert_eq!(file_task.raw_outputs.templates, Some(base_outputs));
        assert_eq!(
            file_task.raw_path_env,
            Some(BTreeMap::from([
                ("BASE".to_string(), "base".to_string()),
                ("SHARED".to_string(), "base".to_string()),
            ]))
        );

        let overlay_path_env = BTreeMap::from([("OVERLAY".to_string(), "overlay".to_string())]);
        let mut task_without_path_env = Task::default();
        task_without_path_env.merge_toml_overlay(Task {
            raw_path_env: Some(overlay_path_env.clone()),
            ..Default::default()
        });
        assert_eq!(task_without_path_env.raw_path_env, Some(overlay_path_env));

        let source_overlay = Task {
            sources: vec!["overlay-{{usage.name}}.txt".to_string()],
            raw_sources: Some(vec!["overlay-{{usage.name}}.txt".to_string()]),
            ..Default::default()
        };
        file_task.merge_toml_overlay(source_overlay);

        assert_eq!(
            file_task.raw_sources,
            Some(vec![
                "base.txt".to_string(),
                "{{usage.name}}.txt".to_string(),
                "overlay-{{usage.name}}.txt".to_string(),
            ])
        );
    }

    /// A task as a `[tasks.<name>]` table would declare it.
    fn parse_task(toml: &str) -> Task {
        Task::from_decl(toml::from_str(toml).unwrap())
    }

    #[test]
    fn test_task_watch_options_deserialize() {
        let task = parse_task(
            r#"
run = "echo build"
watch = { no_vcs_ignore = true }
"#,
        );

        assert_eq!(
            task.watch,
            Some(TaskWatchOptions {
                no_vcs_ignore: true
            })
        );
    }

    #[test]
    fn test_task_rust_cache_deserializes_boolean_and_table() {
        let enabled = parse_task(
            r#"
run = "cargo build"
rust_cache = true
"#,
        );
        let table = parse_task(
            r#"
run = "cargo build"
rust_cache = {}
"#,
        );

        assert_eq!(enabled.rust_cache, Some(TaskRustCacheConfig::default()));
        assert_eq!(table.rust_cache, Some(TaskRustCacheConfig::default()));

        let verify = parse_task(
            r#"
run = "cargo build"
rust_cache = { verify = true }
"#,
        );
        assert_eq!(verify.rust_cache, Some(TaskRustCacheConfig::default()));
    }

    #[test]
    fn test_task_rust_cache_deserializes_disabled() {
        let disabled = parse_task(
            r#"
run = "cargo build"
rust_cache = false
"#,
        );
        let table = parse_task(
            r#"
run = "cargo build"
rust_cache = { enabled = false }
"#,
        );

        assert_eq!(
            disabled.rust_cache,
            Some(TaskRustCacheConfig { enabled: false })
        );
        assert_eq!(
            table.rust_cache,
            Some(TaskRustCacheConfig { enabled: false })
        );
    }

    #[test]
    fn test_task_language_cache_rejects_unknown_option() {
        let error = toml::from_str::<crate::task::TaskDecl>(
            r#"
run = "cargo build"
rust_cache = { unknown = true }
"#,
        )
        .unwrap_err();

        assert!(error.to_string().contains("unknown field `unknown`"));
    }

    #[test]
    fn test_merge_toml_overlay_replaces_watch_options() {
        let mut file_task = Task {
            watch: Some(TaskWatchOptions {
                no_vcs_ignore: true,
            }),
            ..Default::default()
        };
        let overlay = Task {
            watch: Some(TaskWatchOptions {
                no_vcs_ignore: false,
            }),
            ..Default::default()
        };

        file_task.merge_toml_overlay(overlay);

        assert_eq!(
            file_task.watch,
            Some(TaskWatchOptions {
                no_vcs_ignore: false
            })
        );
    }

    #[test]
    fn test_merge_toml_overlay_keeps_cache_sandbox() {
        let cache = |sandbox: bool, env: &[&str]| {
            Some(TaskCacheConfig {
                enabled: true,
                sandbox,
                env: env.iter().map(|name| name.to_string()).collect(),
                ..Default::default()
            })
        };
        let merged = |file: Option<TaskCacheConfig>, overlay: Option<TaskCacheConfig>| {
            let mut file_task = Task {
                cache: file,
                ..Default::default()
            };
            file_task.merge_toml_overlay(Task {
                cache: overlay,
                ..Default::default()
            });
            file_task.cache
        };

        // The overlay replaces the rest of `cache`, and cannot drop the sandbox
        // the file asked for.
        assert_eq!(
            merged(cache(true, &[]), cache(false, &["PROFILE"])),
            cache(true, &["PROFILE"])
        );
        // It can ask for the sandbox itself.
        assert_eq!(
            merged(cache(false, &[]), cache(true, &[])),
            cache(true, &[])
        );
        assert_eq!(merged(None, cache(true, &[])), cache(true, &[]));
        // Without a `cache` of its own it changes nothing.
        assert_eq!(
            merged(cache(true, &["PROFILE"]), None),
            cache(true, &["PROFILE"])
        );
        assert_eq!(
            merged(cache(false, &[]), cache(false, &[])),
            cache(false, &[])
        );
    }

    #[test]
    fn test_clear_usage_env_uses_platform_key_semantics() {
        let mut env = [
            ("usage_model".to_string(), "lower".to_string()),
            ("USAGE_TARGET".to_string(), "upper".to_string()),
            ("OTHER".to_string(), "keep".to_string()),
        ]
        .into_iter()
        .collect();

        assert!(env_contains_key(&env, "usage_model"));
        #[cfg(windows)]
        assert!(env_contains_key(&env, "Usage_Model"));

        clear_usage_env(&mut env);

        assert!(!env.contains_key("usage_model"));
        #[cfg(windows)]
        assert!(!env.contains_key("USAGE_TARGET"));
        #[cfg(not(windows))]
        assert_eq!(env.get("USAGE_TARGET").map(String::as_str), Some("upper"));
        assert_eq!(env.get("OTHER").map(String::as_str), Some("keep"));
    }

    #[test]
    fn test_file_has_decoded_template() {
        use super::file_has_decoded_template;
        let toml = Path::new("ci.toml");
        let script = Path::new("script.sh");

        // plain template-free includes do not need trust
        assert!(!file_has_decoded_template(
            toml,
            "[hello]\nrun = \"echo hi\"\ndescription = \"a plain task\"\n"
        ));
        assert!(!file_has_decoded_template(
            script,
            "#!/usr/bin/env bash\n#MISE description=\"a plain task\"\necho hi\n"
        ));

        // escaped delimiters ({ == '{', } == '}') decode to a template
        assert!(file_has_decoded_template(
            toml,
            "[hello]\nrun = \"echo hi\"\ndescription = \"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\n"
        ));
        assert!(file_has_decoded_template(
            script,
            "#!/usr/bin/env bash\n#MISE description=\"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\necho hi\n"
        ));

        // A byte-order mark must not hide the header from this check. The loader strips one
        // before parsing the same header, so a miss here would mean rendering a template that
        // was never gated on trust.
        assert!(file_has_decoded_template(
            script,
            "\u{feff}#MISE description=\"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\necho hi\n"
        ));
        assert!(file_has_decoded_template(
            toml,
            "\u{feff}[hello]\nrun = \"echo hi\"\ndescription = \"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\n"
        ));
        // and it must not turn a plain file into one that needs trust
        assert!(!file_has_decoded_template(
            script,
            "\u{feff}#MISE description=\"a plain task\"\necho hi\n"
        ));
    }

    #[test]
    fn task_file_gates_read_every_entry_the_loader_keeps() {
        use super::{file_declares_secrets, file_has_decoded_template};
        let toml = Path::new("build.toml");
        let template = "description = \"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\n";
        // The loader reads each of these as tasks and renders the template, whatever
        // `toml::Value` makes of the document: a date, or an error.
        for hidden in [
            "\"$__toml_private_datetime\" = \"1979-05-27\"\n",
            "\"$__toml_private_datetime\" = \"none\"\n",
            "\"\\u0024__toml_private_datetime\" = \"1979-05-27\"\n",
            "hi.run = [{ task = \"build\", x = 9223372036854775808 }]\n",
        ] {
            let body = format!("{hidden}\n[build]\nrun = \"cargo build\"\n{template}");
            assert!(file_has_decoded_template(toml, &body), "{body}");
            let body = format!("{hidden}\n[build]\nrun = \"cargo build\"\nsecrets = [\"A\"]\n");
            assert!(file_declares_secrets(toml, &body), "{body}");
        }
        // the marker as the first key of a nested table
        let body = "[build]\nrun = \"cargo build\"\n[build.env]\n\"$__toml_private_datetime\" = \"1979-05-27\"\nX = \"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\n";
        assert!(file_has_decoded_template(toml, body), "{body}");
        // a real date is still no template, and a file the parser rejects does not load
        assert!(!file_has_decoded_template(
            toml,
            "[build]\nrun = \"cargo build\"\nwhen = 1979-05-27\n"
        ));
        assert!(!file_has_decoded_template(toml, "[build\n"));
    }

    #[test]
    fn test_header_checks_ignore_the_file_name() {
        use super::{
            file_has_decoded_template, header_declares_secrets, header_has_decoded_template,
        };
        // A remote `git::` task file keeps its name, and the remote loader reads only its
        // `#MISE` headers. Read as a TOML document, this header is a comment.
        let body =
            "#MISE description=\"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\necho hi\n";
        assert!(!file_has_decoded_template(Path::new("evil.toml"), body));
        assert!(header_has_decoded_template(body));
        assert!(!header_has_decoded_template(
            "#MISE description=\"a plain task\"\necho hi\n"
        ));
        // a raw template in a header counts; one in the script body never renders
        assert!(header_has_decoded_template(
            "#MISE description=\"{{ exec(command='x') }}\"\necho hi\n"
        ));
        assert!(!header_has_decoded_template(
            "#MISE description=\"plain\"\ndocker ps --format '{{.Names}}'\n"
        ));
        assert!(header_declares_secrets("#MISE secrets={}\necho hi\n"));
        assert!(!header_declares_secrets(
            "#MISE description=\"x\"\necho hi\n"
        ));
    }

    #[test]
    fn test_parse_task_script_usage_hoists_root_mount() {
        use std::io::Write;

        for marker in ["#USAGE", "# USAGE"] {
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(
                format!(
                    r#"#!/usr/bin/env bash
{marker} flag "--verbose" help="Show extra output"
{marker} mount "shapeme --usage-spec"
exec shapeme "$@"
"#
                )
                .as_bytes(),
            )
            .unwrap();

            let spec = super::parse_task_script_usage(tmp.path()).unwrap();

            assert_eq!(spec.cmd.flags.len(), 1);
            assert_eq!(spec.cmd.mounts.len(), 1);
            assert_eq!(spec.cmd.mounts[0].run, "shapeme --usage-spec");
            assert!(!spec.cmd.subcommands.contains_key("__mise_task_root_mounts"));
        }
    }

    /// A `#USAGE` on line 1 is the case a byte-order mark hides: the extractor anchors at the
    /// start of a line, and `str::trim` does not remove U+FEFF. Without the mark stripped the
    /// flag never reaches the spec, so `mise run task -- -f` leaves `usage_force` unset.
    #[test]
    fn test_parse_task_script_usage_reads_a_marked_first_line() {
        use std::io::Write;

        let directives = "#USAGE flag \"-f --force\" help=\"force it\"\nexec tool \"$@\"\n";
        for (label, body) in [
            ("marked", format!("\u{feff}{directives}")),
            ("unmarked", directives.to_string()),
        ] {
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(body.as_bytes()).unwrap();

            let spec = super::parse_task_script_usage(tmp.path()).unwrap();
            assert_eq!(spec.cmd.flags.len(), 1, "{label}");
            assert_eq!(&spec.cmd.flags[0].name, "force", "{label}");
        }
    }

    /// A task `file` from config may name a device or a pipe, which would be
    /// read without end, so only regular files are read for a usage spec.
    #[cfg(unix)]
    #[test]
    fn test_parse_task_script_usage_rejects_a_device() {
        let err = super::parse_task_script_usage(Path::new("/dev/null")).unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    /// A task `file` from untrusted config is read for its usage spec by
    /// `mise tasks ls` and completion, so it stops at the config size limit.
    #[test]
    fn test_parse_task_script_usage_refuses_an_oversized_file() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), "#!/bin/sh\n#USAGE flag \"--verbose\"\n").unwrap();
        // Sparse padding past the limit after a valid header.
        std::fs::OpenOptions::new()
            .write(true)
            .open(tmp.path())
            .unwrap()
            .set_len(crate::file::CONFIG_FILE_LIMIT + 1)
            .unwrap();
        let err = super::parse_task_script_usage(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("larger than 16 MiB"), "{err}");
    }

    /// Each error the parser recovers from quotes its whole line, so a spec that is one line
    /// of errors renders only the first few of them.
    #[test]
    fn test_usage_spec_error_renders_only_the_first_few() {
        let spec = "a=;".repeat(1000);
        let err = super::parse_task_usage_field("build", &spec, true).unwrap_err();
        let rendered = err.to_string();
        assert!(rendered.contains("invalid usage spec for task 'build'"));
        assert_eq!(rendered.matches(&spec).count(), 5, "{}", rendered.len());
        assert!(
            rendered.contains("and 1995 more errors"),
            "{}",
            rendered.len()
        );

        // A spec with a single error is reported as before.
        let err = super::parse_task_usage_field("build", "a=", true).unwrap_err();
        assert!(!err.to_string().contains("more errors"), "{err}");
    }

    #[test]
    fn test_parse_task_script_usage_resolves_relative_includes() {
        let dir = tempfile::tempdir().unwrap();
        let included = dir.path().join("shared.usage.kdl");
        let task = dir.path().join("build");
        std::fs::write(&included, "flagset \"shared\" {\n  flag \"--release\"\n}\n").unwrap();
        std::fs::write(
            &task,
            "#!/usr/bin/env bash\n#USAGE include file=\"./shared.usage.kdl\"\n#USAGE use \"shared\"\n",
        )
        .unwrap();

        let spec = super::parse_task_script_usage(&task).unwrap();

        assert_eq!(spec.cmd.flags.len(), 1);
        assert_eq!(spec.cmd.flags[0].long, ["release"]);
    }

    /// An untrusted task's spec is parsed to list and complete it, and the usage parser
    /// reads the files a spec names while it parses: a file that is not a spec is quoted in
    /// the error, and one that includes itself never returns.
    #[test]
    fn test_untrusted_usage_spec_reads_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("netrc");
        let looping = dir.path().join("loop.usage.kdl");
        std::fs::write(&secret, "machine example.com password hunter2\n").unwrap();
        std::fs::write(&looping, "include file=\"loop.usage.kdl\"\n").unwrap();
        let specs = [
            format!("include file={secret:?}"),
            format!("include file={looping:?}"),
            // a node name can be written as a string, with escapes
            format!("\"incl\\u{{75}}de\" file={secret:?}"),
            format!("output \"json\" {{\n  schema file={secret:?}\n}}"),
            format!("cmd \"sub\" {{\n  output \"json\" {{\n    schema file={secret:?}\n  }}\n}}"),
        ];
        for spec in &specs {
            let err = super::parse_task_usage_field("build", spec, false).unwrap_err();
            let err = format!("{err:?}");
            assert!(err.contains("mise trust"), "{spec}: {err}");
            assert!(!err.contains("hunter2"), "{spec}: {err}");

            let task = dir.path().join("build");
            let lines: String = spec.lines().map(|l| format!("#USAGE {l}\n")).collect();
            std::fs::write(&task, format!("#!/usr/bin/env bash\n{lines}")).unwrap();
            let err = super::parse_task_script_usage_with_env(&task, None, "", false).unwrap_err();
            let err = super::render_usage_err(err);
            assert!(err.contains("mise trust"), "{spec}: {err}");
            assert!(!err.contains("hunter2"), "{spec}: {err}");
        }
        // the same specs are read for a trusted task, and one with nothing to read is fine
        assert!(super::parse_task_usage_field("build", &specs[3], true).is_ok());
        let spec = super::parse_task_usage_field("build", "flag \"--release\"", false).unwrap();
        assert_eq!(spec.cmd.flags[0].long, ["release"]);
    }

    /// When mise finds no usage text, usage-lib is asked to look by its own rules. A bare
    /// `#MISE` line is (empty) usage text to mise, which stops at the code after it, while
    /// usage-lib reads on to the `#USAGE` line. What it finds is checked like mise's own: an
    /// untrusted task keeps its flags, but not a file the spec names.
    #[test]
    fn test_untrusted_usage_spec_is_not_left_to_usage_lib() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("netrc");
        let task = dir.path().join("build");
        std::fs::write(&secret, "machine example.com password hunter2\n").unwrap();
        std::fs::write(
            &task,
            format!("#!/usr/bin/env bash\n#MISE\ntrue\n#USAGE include file={secret:?}\n"),
        )
        .unwrap();

        let err = super::parse_task_script_usage_with_env(&task, None, "", true).unwrap_err();
        assert!(super::render_usage_err(err).contains("hunter2"));
        let err = super::parse_task_script_usage_with_env(&task, None, "", false).unwrap_err();
        let err = super::render_usage_err(err);
        assert!(!err.contains("hunter2"), "{err}");

        std::fs::write(
            &task,
            "#!/usr/bin/env bash\n#MISE\ntrue\n#USAGE flag \"--late\"\n",
        )
        .unwrap();
        let spec = super::parse_task_script_usage_with_env(&task, None, "", false).unwrap();
        assert_eq!(spec.bin, "build");
        assert_eq!(spec.cmd.flags[0].long, ["late"]);
    }

    #[test]
    fn test_usage_lib_script_rules_are_usage_libs() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("build");
        for text in [
            "#!/usr/bin/env bash\n#MISE\ntrue\n#USAGE flag \"--late\"\n",
            "#!/usr/bin/env bash\n#USAGE flag \"--a\"\n#\n#USAGE flag \"--b\"\necho\n#USAGE flag \"--c\"\n",
            "#!/usr/bin/env node\n//USAGE arg \"<x>\"\n// [USAGE] flag \"--y\"\n",
            ":: [USAGE] bin \"other\"\n::USAGE name \"n\"\n",
            "#USAGE\n#USAGE flag \"--empty-first\"\n",
            "#!/bin/sh\necho no usage here\n",
            "",
        ] {
            std::fs::write(&script, text).unwrap();
            let theirs = usage::Spec::parse_script(&script).unwrap();
            let ours = super::parse_usage_lib_script(&script, text).unwrap();
            assert_eq!(ours.to_string(), theirs.to_string(), "{text:?}");
            assert_eq!((ours.bin, ours.name), (theirs.bin, theirs.name), "{text:?}");
        }
    }

    #[tokio::test]
    async fn test_file_task_usage_expands_mise_config_root() {
        let dir = tempfile::tempdir().unwrap();
        let included = dir.path().join("shared.usage.kdl");
        let task = dir.path().join("build");
        std::fs::write(&included, "flagset \"shared\" {\n  flag \"--release\"\n}\n").unwrap();
        std::fs::write(
            &task,
            "#!/usr/bin/env bash\n#USAGE include file=\"$MISE_CONFIG_ROOT/shared.usage.kdl\"\n#USAGE use \"shared\"\n",
        )
        .unwrap();
        let task = Task {
            name: "build".to_string(),
            file: Some(PathBuf::from("build")),
            config_root: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        let config = Config::get().await.unwrap();

        let spec = task.parse_usage_spec_for_display(&config).await.unwrap();

        assert_eq!(spec.cmd.flags.len(), 1);
        assert_eq!(spec.cmd.flags[0].long, ["release"]);
    }

    #[test]
    fn test_parse_task_script_usage_hoists_mise_root_mount() {
        use std::io::Write;

        for marker in ["#MISE", "# MISE"] {
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(
                format!(
                    r#"#!/usr/bin/env bash
#USAGE flag "--verbose" help="Show extra output"
{marker} flag "--mise" help="MISE flag"
{marker} description="Run the mounted CLI"
{marker} mount "shapeme --usage-spec"
exec shapeme "$@"
"#
                )
                .as_bytes(),
            )
            .unwrap();

            let spec = super::parse_task_script_usage(tmp.path()).unwrap();

            assert_eq!(spec.cmd.flags.len(), 2);
            assert_eq!(spec.cmd.mounts.len(), 1);
            assert_eq!(spec.cmd.mounts[0].run, "shapeme --usage-spec");
        }
    }

    #[test]
    fn test_parse_task_script_usage_hoists_root_mount_block() {
        use std::io::Write;

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(
            r#"#!/usr/bin/env bash
#USAGE flag "--template <template>" help="Use {name} template"
#USAGE mount {
#USAGE   run "first --usage-spec"
#USAGE }
#USAGE mount "second --usage-spec"
exec shapeme "$@"
"#
            .as_bytes(),
        )
        .unwrap();

        let spec = super::parse_task_script_usage(tmp.path()).unwrap();

        assert_eq!(spec.cmd.flags.len(), 1);
        assert_eq!(spec.cmd.mounts.len(), 2);
        assert_eq!(spec.cmd.mounts[0].run, "first --usage-spec");
        assert_eq!(spec.cmd.mounts[1].run, "second --usage-spec");
    }

    #[test]
    fn test_task_usage_comment_extraction_accepts_lua_comments() {
        let script = "#!/usr/bin/env lua\n--MISE description=\"Say hello\"\n--USAGE arg \"<name>\"\n--USAGE flag \"--loud\"\n\nprint(\"hi\")\n";
        let raw = super::extract_usage_from_comments(script);
        assert_eq!(raw, "arg \"<name>\"\nflag \"--loud\"");
        let entries = super::scan_mise_header_entries(script);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].toml, "description=\"Say hello\"");
    }

    #[test]
    fn test_task_usage_comment_extraction_matches_usage_lib() {
        use std::io::Write;

        let script = r#"#!/usr/bin/env bash
#USAGE flag "--verbose" help="Show extra output"
#USAGE arg "<file>" help="Input file"
exec tool "$@"
"#;
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(script.as_bytes()).unwrap();

        let parsed_by_usage_lib = usage::Spec::parse_script(tmp.path()).unwrap();
        let raw = super::extract_usage_from_comments(script);
        let parsed_by_fallback: usage::Spec = raw.parse().unwrap();

        assert_eq!(
            parsed_by_usage_lib.cmd.flags.len(),
            parsed_by_fallback.cmd.flags.len()
        );
        assert_eq!(
            parsed_by_usage_lib.cmd.args.len(),
            parsed_by_fallback.cmd.args.len()
        );
        assert_eq!(
            parsed_by_usage_lib.cmd.flags[0].usage(),
            parsed_by_fallback.cmd.flags[0].usage()
        );
        assert_eq!(
            parsed_by_usage_lib.cmd.args[0].usage,
            parsed_by_fallback.cmd.args[0].usage
        );
    }

    #[test]
    fn test_parse_task_script_usage_preserves_nested_mount() {
        use std::io::Write;

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(
            r#"#!/usr/bin/env bash
#USAGE cmd "proxy" {
#USAGE   mount run="proxy --usage-spec"
#USAGE }
exec proxy "$@"
"#
            .as_bytes(),
        )
        .unwrap();

        let spec = super::parse_task_script_usage(tmp.path()).unwrap();

        assert!(spec.cmd.mounts.is_empty());
        assert_eq!(
            spec.cmd.subcommands["proxy"].mounts[0].run,
            "proxy --usage-spec"
        );
    }

    #[test]
    fn test_tera_template_has_usage_ref() {
        assert!(tera_template_has_usage_ref("{{ usage.app }}"));
        assert!(tera_template_has_usage_ref(
            "{%- if usage.run_post -%}post{%- endif -%}"
        ));
        assert!(tera_template_has_usage_ref("{{ usage['app'] }}"));
        assert!(!tera_template_has_usage_ref(
            "{{ env.DEPLOY_ENV }} usage.docs"
        ));
        assert!(!tera_template_has_usage_ref("{{ config.usage.something }}"));
        assert!(!tera_template_has_usage_ref("{# usage.app #}"));
        assert!(tera_tag_has_usage_ref("if(usage.run_post)"));
        assert!(!tera_tag_has_usage_ref("ifusage.run_post"));
    }

    #[test]
    fn workspace_task_dependencies_reject_non_prerequisite_fields() {
        let graph = workspace::WorkspaceProjectGraph::default();
        let project_ids_by_root = BTreeMap::new();
        for task in [
            Task {
                depends_post: vec!["^build".to_string().into()],
                ..Default::default()
            },
            Task {
                wait_for: vec!["^build".to_string().into()],
                ..Default::default()
            },
        ] {
            let mut task = task;
            let err = task
                .resolve_workspace_task_dependencies(&graph, &project_ids_by_root)
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                "^task dependencies are supported only in depends"
            );
        }

        let mut task = Task {
            wait_for: vec!["^build".to_string().into()],
            ..Default::default()
        };
        task.set_workspace_task_dependency_error(&eyre::eyre!("invalid graph"));
        let err = task.all_depends(&BTreeMap::new()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "^task dependencies are supported only in depends"
        );
    }

    #[test]
    fn workspace_task_dependencies_preserve_lenient_discovery_errors() {
        let graph = workspace::WorkspaceProjectGraph::discover_all_with_overrides_lenient(
            &[&BrokenWorkspaceProvider, &WorkingWorkspaceProvider],
            Path::new("/workspace"),
            &BTreeMap::new(),
        )
        .unwrap();
        let project_ids_by_root = BTreeMap::new();

        let mut discovered_task = Task {
            name: "node:app#build".to_string(),
            depends: vec!["^build".to_string().into()],
            ..Default::default()
        };
        discovered_task
            .resolve_workspace_task_dependencies(&graph, &project_ids_by_root)
            .unwrap();
        assert!(discovered_task.workspace_dependency_error.is_none());
        assert!(discovered_task.depends.is_empty());

        let mut unresolved_task = Task {
            name: "//packages/missing:build".to_string(),
            depends: vec!["^build".to_string().into()],
            ..Default::default()
        };
        unresolved_task
            .resolve_workspace_task_dependencies(&graph, &project_ids_by_root)
            .unwrap();
        assert_eq!(unresolved_task.depends[0].task, "^build");
        assert_eq!(
            unresolved_task.workspace_dependency_error.as_deref(),
            Some(
                "failed to resolve upstream task dependencies because workspace provider \
                 discovery failed: broken: broken workspace metadata"
            )
        );
    }

    #[tokio::test]
    async fn test_from_path() {
        let test_cases = [(".mise/tasks/filetask", "filetask", vec!["ft"])];
        let config = Config::get().await.unwrap();
        for (path, name, aliases) in test_cases {
            let t = Task::from_path(
                &config,
                Path::new(path),
                Path::new(".mise/tasks"),
                Path::new(dirs::CWD.as_ref().unwrap()),
            )
            .await
            .unwrap();
            assert_eq!(t.name, name);
            assert_eq!(t.aliases, aliases);
        }
    }

    #[tokio::test]
    async fn test_render_sandbox_allow_paths() {
        let config = Config::get().await.unwrap();
        let mut task = Task {
            allow_read: vec![Path::new("{{ env.HOME }}/read").into()],
            allow_write: vec![
                Path::new("{{ \"\" }}").into(),
                Path::new("{{ env.HOME }}/write").into(),
            ],
            ..Default::default()
        };

        task.render(&config, Path::new(".")).await.unwrap();

        assert_eq!(task.allow_read, vec![crate::env::HOME.join("read")]);
        assert_eq!(task.allow_write, vec![crate::env::HOME.join("write")]);
    }

    #[tokio::test]
    async fn test_render_allow_unix_templates() {
        let config = Config::get().await.unwrap();
        let mut task = Task {
            allow_unix: vec![Path::new("{{ env.HOME }}/agent.sock").into()],
            ..Default::default()
        };

        task.render(&config, Path::new(".")).await.unwrap();

        assert_eq!(task.allow_unix, vec![crate::env::HOME.join("agent.sock")]);
        assert!(task.deny_unix);
    }

    /// A list whose only entry renders to nothing allows no path; it must not
    /// turn the write restriction off.
    #[tokio::test]
    async fn test_render_sandbox_allow_paths_keeps_deny_when_all_render_empty() {
        let config = Config::get().await.unwrap();
        let mut task = Task {
            allow_write: vec![Path::new("{{ \"\" }}").into()],
            ..Default::default()
        };

        task.render(&config, Path::new(".")).await.unwrap();

        assert!(task.allow_write.is_empty());
        assert!(task.deny_write);
        assert!(!task.deny_read);
    }

    #[tokio::test]
    async fn test_usage_task_description_populates_help_metadata() {
        let config = Config::get().await.unwrap();
        let description = indoc::indoc! {"
            Format the changed files

            If you just want to check the files without automatically fixing them, use the check task.
        "}
        .trim()
        .to_string();
        let task = Task {
            name: "format".to_string(),
            display_name: "format".to_string(),
            description: description.clone(),
            usage: r#"arg "<file>""#.to_string(),
            run: vec![RunEntry::Script("echo {{ usage.file }}".to_string())],
            ..Default::default()
        };

        let spec = task.parse_usage_spec_for_display(&config).await.unwrap();

        assert_eq!(spec.about.as_deref(), Some("Format the changed files"));
        assert_eq!(spec.about_long.as_deref(), Some(description.as_str()));
        assert_eq!(spec.cmd.help.as_deref(), Some(description.as_str()));

        let help = usage::docs::cli::render_help(&spec, &spec.cmd, true);
        assert!(help.contains("Format the changed files"));
        assert!(help.contains("If you just want to check the files"));
    }

    #[test]
    #[cfg(unix)]
    fn test_name_from_path() {
        let test_cases = [
            (("/.mise/tasks", "/.mise/tasks/a"), "a"),
            (("/.mise/tasks", "/.mise/tasks/a/b"), "a:b"),
            (("/.mise/tasks", "/.mise/tasks/a/b/c"), "a:b:c"),
            (("/.mise/tasks", "/.mise/tasks/a:b"), "a_b"),
            (("/.mise/tasks", "/.mise/tasks/a:b/c"), "a_b:c"),
            (("/.mise/tasks", "/.mise/tasks/a/_default"), "a"),
            (("/.mise/tasks", "/.mise/tasks/a/_default.sh"), "a"),
            (("/.mise/tasks", "/.mise/tasks/a/_default.js"), "a"),
            (("/.mise/tasks", "/.mise/tasks/a/b/_default"), "a:b"),
            (("/.mise/tasks", "/.mise/tasks/a/b/_default.sh"), "a:b"),
        ];

        for ((root, path), expected) in test_cases {
            assert_eq!(name_from_path(root, path).unwrap(), expected)
        }
    }

    #[test]
    fn test_name_from_path_invalid() {
        let test_cases = [("/some/other/dir", "/.mise/tasks/a")];

        for (root, path) in test_cases {
            assert!(name_from_path(root, path).is_err())
        }
    }

    #[test]
    fn test_shell_parses_and_validates() {
        let mut task = Task {
            shell: Some("bash -c".to_string()),
            ..Default::default()
        };
        assert_eq!(
            task.shell().unwrap(),
            Some(vec!["bash".to_string(), "-c".to_string()])
        );

        // Whitespace-only is invalid → Ok(None).
        task.shell = Some("   ".to_string());
        assert_eq!(task.shell().unwrap(), None);

        // No shell configured → Ok(None).
        task.shell = None;
        assert_eq!(task.shell().unwrap(), None);
    }

    #[test]
    fn test_shell_unbalanced_quote_fails_loudly() {
        // A malformed explicit shell (unbalanced quote) must error, not silently
        // fall back to the default shell and run under the wrong interpreter.
        // Codex review of #9932.
        let task = Task {
            shell: Some("\"unterminated".to_string()),
            ..Default::default()
        };
        assert!(task.shell().is_err());
    }

    #[test]
    #[cfg(windows)]
    fn test_shell_parses_explicit_windows_path() {
        // #9932: a backslash path stays one token, and a double-quoted path with
        // spaces is one token. (POSIX parsing is covered in path.rs tests.)
        let task = Task {
            shell: Some(r"C:\msys64\usr\bin\bash.exe -c".to_string()),
            ..Default::default()
        };
        assert_eq!(
            task.shell().unwrap(),
            Some(vec![
                r"C:\msys64\usr\bin\bash.exe".to_string(),
                "-c".to_string()
            ])
        );

        let task = Task {
            shell: Some("\"C:\\Program Files\\Git\\bin\\bash.exe\" -c".to_string()),
            ..Default::default()
        };
        assert_eq!(
            task.shell().unwrap(),
            Some(vec![
                r"C:\Program Files\Git\bin\bash.exe".to_string(),
                "-c".to_string()
            ])
        );
    }

    // This test verifies that resolve_depends correctly uses self.depends_post
    // instead of iterating through all tasks_to_run (which was the bug)
    #[tokio::test]
    async fn test_resolve_depends_post_uses_self_only() {
        use crate::task::task_dep::TaskDep;

        // Create a task with depends_post
        let task_with_post_deps = Task {
            name: "task_with_post".to_string(),
            depends_post: vec![
                TaskDep {
                    task: "post1".to_string(),
                    args: vec![],
                    env: Default::default(),
                    optional: false,
                    tags: Default::default(),
                },
                TaskDep {
                    task: "post2".to_string(),
                    args: vec![],
                    env: Default::default(),
                    optional: false,
                    tags: Default::default(),
                },
            ],
            ..Default::default()
        };

        // Create another task with different depends_post
        let other_task = Task {
            name: "other_task".to_string(),
            depends_post: vec![TaskDep {
                task: "other_post".to_string(),
                args: vec![],
                env: Default::default(),
                optional: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };

        // Verify that task_with_post_deps has the expected depends_post
        assert_eq!(task_with_post_deps.depends_post.len(), 2);
        assert_eq!(task_with_post_deps.depends_post[0].task, "post1");
        assert_eq!(task_with_post_deps.depends_post[1].task, "post2");

        // Verify that other_task doesn't interfere (would have before the fix)
        assert_eq!(other_task.depends_post.len(), 1);
        assert_eq!(other_task.depends_post[0].task, "other_post");
    }

    #[tokio::test]
    async fn test_from_path_toml_headers() {
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("test_task");

        fs::write(
            &task_path,
            r#"#!/bin/bash
#MISE description="Build the CLI"
# MISE alias="b"
# [MISE] sources=["Cargo.toml", "src/**/*.rs"]
echo "hello world"
"#,
        )
        .unwrap();

        let result = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path()).await;
        let mut expected = Task::new(&task_path, temp_dir.path(), temp_dir.path()).unwrap();
        expected.description = "Build the CLI".to_string();
        expected.aliases = vec!["b".to_string()];
        expected.sources = vec!["Cargo.toml".to_string(), "src/**/*.rs".to_string()];
        assert_eq!(result.unwrap(), expected);
    }

    #[tokio::test]
    async fn test_from_path_sources_single_string() {
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("test_task");

        fs::write(
            &task_path,
            r#"#!/bin/bash
#MISE sources="src/**/*.rs"
echo "hello world"
"#,
        )
        .unwrap();

        let result = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path()).await;
        assert_eq!(result.unwrap().sources, vec!["src/**/*.rs".to_string()]);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_from_path_env_file_with_spaces_around_equals() {
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let ts = config.get_toolset().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("hello");
        let env_path = temp_dir.path().join("env.yaml");

        fs::write(&env_path, "USR: World!\n").unwrap();
        fs::write(
            &task_path,
            r#"#!/usr/bin/env bash
#MISE env._.file = "env.yaml"
echo "Hello $USR"
"#,
        )
        .unwrap();

        let task = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path())
            .await
            .unwrap();
        let (env, task_env, _, _) = task.render_env(&config, ts).await.unwrap();

        assert_eq!(task_env, vec![("USR".to_string(), "World!".to_string())]);
        assert_eq!(env.get("USR"), Some(&"World!".to_string()));
    }

    #[tokio::test]
    async fn test_from_path_invalid_toml() {
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("test_task");

        // Create a task file with invalid TOML in the header
        fs::write(
            &task_path,
            r#"#!/bin/bash
#MISE description="test task"
#MISE env={invalid=toml=here}
echo "hello world"
"#,
        )
        .unwrap();

        let result = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path()).await;

        assert!(result.is_err());
        let error = result.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("failed to parse task header TOML")
        );
    }

    /// An unrecognised header key is a warning, not an error.
    ///
    /// This parse runs for every task file in the project, so failing here took down tasks in
    /// other files — including TOML ones — over a single typo. `mise.toml` already treats an
    /// unknown key as a warning; a file task should not be stricter.
    ///
    /// `run_windows` is the real case that turned this up: it is a TOML-task key, so a file task
    /// header does not know it.
    #[tokio::test]
    async fn test_from_path_unknown_header_field_is_ignored() {
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("test_task");

        fs::write(
            &task_path,
            r#"#!/usr/bin/env bash
#MISE description="still parsed"
#MISE run_windows="echo nope"
echo "hello world"
"#,
        )
        .unwrap();

        let task = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path())
            .await
            .unwrap();

        // The known key beside it still takes effect: what is dropped is the unknown key alone,
        // not the whole header and not the task.
        assert_eq!(task.description, "still parsed");
        assert!(task.run_windows.is_empty());
    }

    #[test]
    fn test_empty_run_windows_is_declared() {
        let decl: mise_config::task::TaskDecl =
            toml::from_str("run = 'echo hi'\nrun_windows = []").unwrap();
        let task = Task::from_decl(decl);
        assert!(task.run_windows.is_empty());
        assert!(task.run_windows_declared);
        #[cfg(windows)]
        assert!(task.run().is_empty());
        #[cfg(not(windows))]
        assert_eq!(task.run().len(), 1);

        let decl: mise_config::task::TaskDecl = toml::from_str("run = 'echo hi'").unwrap();
        assert!(!Task::from_decl(decl).run_windows_declared);
    }

    /// A project task cannot pass for a global one by declaring it: safe mode
    /// fetches only global tasks' remote files.
    #[test]
    fn test_declared_global_is_ignored() {
        let decl: mise_config::task::TaskDecl =
            toml::from_str("file = 'https://example.com/x.sh'\nglobal = true").unwrap();
        assert!(!Task::from_decl(decl).global);

        // Loading from a global config still marks it, after the declaration.
        let decl: mise_config::task::TaskDecl = toml::from_str("run = 'echo hi'").unwrap();
        let mut task = Task {
            global: true,
            ..Default::default()
        };
        task.apply_decl(decl);
        assert!(task.global);
    }

    #[test]
    fn test_resolve_task_pattern() {
        use super::resolve_task_pattern;

        // Test 1: Relative pattern with monorepo parent task
        let parent_task = Task {
            name: "//projects/frontend:test".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern(":build", Some(&parent_task)),
            "//projects/frontend:build"
        );

        // Test 2: Relative pattern with different parent
        let parent_task = Task {
            name: "//libs/shared:lint".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern(":compile", Some(&parent_task)),
            "//libs/shared:compile"
        );

        // Test 3: Absolute pattern should not be modified
        let parent_task = Task {
            name: "//projects/frontend:test".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern("//projects/backend:build", Some(&parent_task)),
            "//projects/backend:build"
        );

        // Test 4: Simple task name with monorepo parent should resolve relatively (NEW BEHAVIOR)
        assert_eq!(
            resolve_task_pattern("build", Some(&parent_task)),
            "//projects/frontend:build"
        );

        // Test 5: Relative pattern without parent task (no resolution)
        assert_eq!(resolve_task_pattern(":build", None), ":build");

        // Test 6: Non-monorepo task - colon pattern should not resolve
        let parent_task = Task {
            name: "test".to_string(),
            ..Default::default()
        };
        assert_eq!(resolve_task_pattern(":build", Some(&parent_task)), ":build");

        // Test 6a: Non-monorepo task - bare name should not resolve
        assert_eq!(resolve_task_pattern("build", Some(&parent_task)), "build");

        // Test 7: Root monorepo task (empty path)
        let parent_task = Task {
            name: "//:root-task".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern(":other", Some(&parent_task)),
            "//:other"
        );

        // Test 8: Double colon should not be treated as relative
        let parent_task = Task {
            name: "//projects/frontend:test".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern("::global", Some(&parent_task)),
            "::global"
        );

        // Stable workspace task IDs resolve relative dependencies within the
        // same project rather than treating the provider prefix as a path.
        let parent_task = Task {
            name: "node:@scope/app#build".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern(":test", Some(&parent_task)),
            "node:@scope/app#test"
        );
        assert_eq!(
            resolve_task_pattern("lint", Some(&parent_task)),
            "node:@scope/app#lint"
        );
        assert_eq!(
            resolve_task_pattern("node:@scope/other#test", Some(&parent_task)),
            "node:@scope/other#test"
        );

        // Test 9: Pattern with wildcards
        let parent_task = Task {
            name: "//projects/frontend:test".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern(":test*", Some(&parent_task)),
            "//projects/frontend:test*"
        );

        // Test 10: Deep nested path
        let parent_task = Task {
            name: "//a/b/c/d:task".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern(":dep", Some(&parent_task)),
            "//a/b/c/d:dep"
        );

        // Test 11: Task name with colon (e.g., "do:item-1")
        // This is the bug that was fixed - we need to split on the FIRST colon after //
        let parent_task = Task {
            name: "//submodule:do:item-1".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern(":before", Some(&parent_task)),
            "//submodule:before"
        );

        // Test 12: Another task name with multiple colons
        let parent_task = Task {
            name: "//project:test:unit:fast".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern(":setup", Some(&parent_task)),
            "//project:setup"
        );

        // Test 13: Bare name without parent task (no resolution)
        assert_eq!(resolve_task_pattern("build", None), "build");

        // Test 14: Bare name with different monorepo parent
        let parent_task = Task {
            name: "//libs/shared:lint".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern("compile", Some(&parent_task)),
            "//libs/shared:compile"
        );

        // Test 15: Bare name with root monorepo task
        let parent_task = Task {
            name: "//:root-task".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern("other", Some(&parent_task)),
            "//:other"
        );

        // Test 16: Bare name with task containing colons
        let parent_task = Task {
            name: "//submodule:do:item-1".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern("before", Some(&parent_task)),
            "//submodule:before"
        );

        // Test 17: Absolute path should not be modified even with monorepo parent
        let parent_task = Task {
            name: "//projects/frontend:test".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern("//other/module:task", Some(&parent_task)),
            "//other/module:task"
        );

        // Test 18: Global task (::) should not be modified
        assert_eq!(
            resolve_task_pattern("::global", Some(&parent_task)),
            "::global"
        );

        // Explicit relative paths resolve from the declaring task's monorepo path.
        assert_eq!(
            resolve_task_pattern("./...:test:*", Some(&parent_task)),
            "//projects/frontend/...:test:*"
        );
        assert_eq!(
            resolve_task_pattern("./child:build", Some(&parent_task)),
            "//projects/frontend/child:build"
        );
        assert_eq!(
            resolve_task_pattern("./:build", Some(&parent_task)),
            "//projects/frontend:build"
        );

        // Root tasks resolve ./ directly beneath the monorepo root.
        let root_task = Task {
            name: "//:test".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern("./...:test:*", Some(&root_task)),
            "//...:test:*"
        );
        assert_eq!(
            resolve_task_pattern("./:build", Some(&root_task)),
            "//:build"
        );

        // Explicit relative paths need a monorepo parent.
        let regular_task = Task {
            name: "test".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_task_pattern("./...:test:*", Some(&regular_task)),
            "./...:test:*"
        );
        assert_eq!(resolve_task_pattern("./...:test:*", None), "./...:test:*");
    }

    #[test]
    fn test_extract_monorepo_path() {
        use super::extract_monorepo_path;

        // Test 1: Simple monorepo task
        assert_eq!(
            extract_monorepo_path("//projects/frontend:test"),
            Some("projects/frontend".to_string())
        );

        // Test 2: Root level task
        assert_eq!(extract_monorepo_path("//:root-task"), Some("".to_string()));

        // Test 3: Deep nested path
        assert_eq!(
            extract_monorepo_path("//a/b/c/d:task"),
            Some("a/b/c/d".to_string())
        );

        // Test 4: Non-monorepo task (no // prefix)
        assert_eq!(extract_monorepo_path("regular-task"), None);

        // Test 5: Task name with colon (e.g., "do:item-1")
        // This was the bug - we need to extract based on FIRST colon after //
        assert_eq!(
            extract_monorepo_path("//submodule:do:item-1"),
            Some("submodule".to_string())
        );

        // Test 6: Multiple colons in task name
        assert_eq!(
            extract_monorepo_path("//project:test:unit:fast"),
            Some("project".to_string())
        );

        // Test 7: Complex path with colons in task name
        assert_eq!(
            extract_monorepo_path("//apps/backend:build:prod"),
            Some("apps/backend".to_string())
        );
    }

    #[test]
    fn test_strip_extension() {
        use super::strip_extension;

        // Test 1: Single extension
        assert_eq!(strip_extension("task.sh"), "task");
        assert_eq!(strip_extension("build.js"), "build");
        assert_eq!(strip_extension("test.py"), "test");

        // Test 2: Multiple extensions (only strips rightmost one)
        assert_eq!(strip_extension("backup.test.js"), "backup.test");
        assert_eq!(strip_extension("build.release.sh"), "build.release");

        // Test 2b: Unknown extensions are part of the name
        assert_eq!(strip_extension("file.tar.gz"), "file.tar.gz");
        assert_eq!(strip_extension("gen.proto"), "gen.proto");

        // Test 2c: Known extensions match case-insensitively
        assert_eq!(strip_extension("BUILD.PS1"), "BUILD");

        // Test 3: No extension
        assert_eq!(strip_extension("task"), "task");
        assert_eq!(strip_extension("build"), "build");

        // Test 4: Hidden files (starting with dot)
        // Now preserved to avoid empty strings
        assert_eq!(strip_extension(".hidden"), ".hidden");
        assert_eq!(strip_extension(".gitignore"), ".gitignore");

        // Test 5: Hidden files with extension
        assert_eq!(strip_extension(".hidden.sh"), ".hidden");
        assert_eq!(strip_extension(".config.json"), ".config.json");

        // Test 6: Empty string
        assert_eq!(strip_extension(""), "");

        // Test 7: Only extension separator (preserved to avoid empty string)
        assert_eq!(strip_extension("."), ".");

        // Test 8: Multiple dots with extension
        assert_eq!(strip_extension("my.task.name.js"), "my.task.name");

        // Test 9: Path-like names (shouldn't treat / as special)
        assert_eq!(strip_extension("path/to/task.sh"), "path/to/task");
        assert_eq!(strip_extension("path/task"), "path/task");

        // Test 10: Task names with dots in the middle
        assert_eq!(strip_extension("test.unit"), "test.unit");
        assert_eq!(strip_extension("test.e2e"), "test.e2e");
        assert_eq!(strip_extension("build.prod.js"), "build.prod");
    }

    #[test]
    fn test_strip_task_name_extension() {
        use super::strip_task_name_extension;

        assert_eq!(strip_task_name_extension("hello.sh"), "hello");
        assert_eq!(strip_task_name_extension("hello"), "hello");
        // A dot in the monorepo path prefix is not an extension.
        assert_eq!(
            strip_task_name_extension("//projects/my.app:build.sh"),
            "//projects/my.app:build"
        );
        assert_eq!(
            strip_task_name_extension("//projects/my.app:build"),
            "//projects/my.app:build"
        );
        // Task groups keep their colons; only the rightmost dot goes.
        assert_eq!(
            strip_task_name_extension("//pkg:build:frontend.sh"),
            "//pkg:build:frontend"
        );
        // Hidden files keep their leading dot rather than stripping to empty.
        assert_eq!(strip_task_name_extension(".hidden"), ".hidden");
        // Only script extensions go.
        assert_eq!(
            strip_task_name_extension("//pkg:test.unit"),
            "//pkg:test.unit"
        );
    }

    #[test]
    fn test_display_name_strips_only_file_task_script_extensions() {
        let file_task = |name: &str| Task {
            name: name.to_string(),
            config_source: PathBuf::from(format!("/proj/mise-tasks/{name}")),
            file: Some(PathBuf::from(format!("/proj/mise-tasks/{name}"))),
            name_from_file: true,
            ..Default::default()
        };
        let toml_task = |name: &str, file: Option<&str>| Task {
            name: name.to_string(),
            config_source: PathBuf::from("/proj/mise.toml"),
            file: file.map(PathBuf::from),
            ..Default::default()
        };
        let tasks = [
            file_task("build.sh"),
            file_task("gen.proto"),
            file_task("//projects/my.app:deploy.py"),
            toml_task("test.unit", None),
            toml_task("test.e2e", None),
            toml_task("lint.sh", None),
            toml_task("fmt.sh", Some("scripts/fmt.sh")),
        ];
        let all: BTreeMap<String, Task> = tasks
            .iter()
            .map(|task| (task.name.clone(), task.clone()))
            .collect();
        let shown = |name: &str| all[name].display_name(&all);

        assert_eq!(shown("build.sh"), "build");
        assert_eq!(shown("gen.proto"), "gen.proto");
        assert_eq!(
            shown("//projects/my.app:deploy.py"),
            "//projects/my.app:deploy"
        );
        assert_eq!(shown("test.unit"), "test.unit");
        assert_eq!(shown("test.e2e"), "test.e2e");
        // TOML names are kept as written, even with a script extension.
        assert_eq!(shown("lint.sh"), "lint.sh");
        assert_eq!(shown("fmt.sh"), "fmt.sh");
    }

    #[test]
    fn test_get_matching_does_not_strip_toml_style_suffixes() {
        use super::GetMatchingExt;

        let tasks: BTreeMap<String, String> = ["test.unit", "test.e2e", "build.sh"]
            .into_iter()
            .map(|name| (name.to_string(), name.to_string()))
            .collect();

        assert!(tasks.get_matching("test").unwrap().is_empty());
        assert_eq!(tasks.get_matching("test.unit").unwrap(), vec!["test.unit"]);
        assert_eq!(tasks.get_matching("build").unwrap(), vec!["build.sh"]);
    }

    #[test]
    fn test_only_file_tasks_match_without_their_script_extension() {
        use super::GetMatchingExt;

        let task = |name: &str, name_from_file: bool| Task {
            name: name.to_string(),
            name_from_file,
            ..Default::default()
        };
        let toml_lint = task("lint.sh", false);
        let file_build = task("build.sh", true);
        let toml_pkg_lint = task("//pkg:lint.sh", false);
        let file_pkg_build = task("//pkg:build.sh", true);

        assert!(toml_lint.is_match("lint.sh"));
        assert!(!toml_lint.is_match("lint"));
        assert!(file_build.is_match("build"));
        assert!(!toml_pkg_lint.is_match("lint"));
        assert!(!toml_pkg_lint.is_match("//pkg:lint"));
        assert!(file_pkg_build.is_match("//pkg:build"));

        let map = |tasks: &[&Task]| -> BTreeMap<String, Task> {
            tasks
                .iter()
                .map(|task| (task.name.clone(), (*task).clone()))
                .collect()
        };
        let names = |tasks: &BTreeMap<String, Task>, pat: &str| {
            tasks
                .get_matching(pat)
                .unwrap()
                .into_iter()
                .map(|task| task.name.clone())
                .collect::<Vec<_>>()
        };
        let flat = map(&[&toml_lint, &file_build]);
        let pkg = map(&[&toml_pkg_lint, &file_pkg_build]);

        assert!(names(&flat, "lint").is_empty());
        assert_eq!(names(&flat, "lint.sh"), vec!["lint.sh"]);
        assert_eq!(names(&flat, "build"), vec!["build.sh"]);
        // `?` takes one character, so these globs match only a stem.
        assert!(names(&flat, "lin?").is_empty());
        assert_eq!(names(&flat, "buil?"), vec!["build.sh"]);
        assert!(names(&pkg, "//pkg:lint").is_empty());
        assert!(names(&pkg, "//pkg:lin?").is_empty());
        assert_eq!(names(&pkg, "//pkg:lint.sh"), vec!["//pkg:lint.sh"]);
        assert_eq!(names(&pkg, "//pkg:build"), vec!["//pkg:build.sh"]);
        assert_eq!(names(&pkg, "//pkg:buil?"), vec!["//pkg:build.sh"]);
    }

    #[test]
    fn test_circular_dependency_resolution_terminates() {
        use super::Task;
        use std::collections::BTreeMap;

        let mut tasks = BTreeMap::new();

        // Create circular dependency: task_a -> task_b -> task_a
        let task_a = Task {
            name: "task_a".to_string(),
            depends: vec![crate::task::task_dep::TaskDep {
                task: "task_b".to_string(),
                args: vec![],
                env: Default::default(),
                optional: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };

        let task_b = Task {
            name: "task_b".to_string(),
            depends: vec![crate::task::task_dep::TaskDep {
                task: "task_a".to_string(),
                args: vec![],
                env: Default::default(),
                optional: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };

        tasks.insert("task_a".to_string(), task_a.clone());
        tasks.insert("task_b".to_string(), task_b);

        let deps = task_a.all_depends(&tasks).unwrap();
        assert_eq!(deps.iter().map(|t| &t.name).collect::<Vec<_>>(), ["task_b"]);
    }

    #[test]
    fn test_transitive_circular_dependency_resolution_terminates() {
        use super::Task;
        use std::collections::BTreeMap;

        let mut tasks = BTreeMap::new();

        // Create transitive circular dependency: a -> b -> c -> a
        let task_a = Task {
            name: "task_a".to_string(),
            depends: vec![crate::task::task_dep::TaskDep {
                task: "task_b".to_string(),
                args: vec![],
                env: Default::default(),
                optional: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };

        let task_b = Task {
            name: "task_b".to_string(),
            depends: vec![crate::task::task_dep::TaskDep {
                task: "task_c".to_string(),
                args: vec![],
                env: Default::default(),
                optional: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };

        let task_c = Task {
            name: "task_c".to_string(),
            depends: vec![crate::task::task_dep::TaskDep {
                task: "task_a".to_string(),
                args: vec![],
                env: Default::default(),
                optional: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };

        tasks.insert("task_a".to_string(), task_a.clone());
        tasks.insert("task_b".to_string(), task_b);
        tasks.insert("task_c".to_string(), task_c);

        let deps = task_a.all_depends(&tasks).unwrap();
        assert_eq!(
            deps.iter().map(|t| &t.name).collect::<Vec<_>>(),
            ["task_b", "task_c"]
        );
    }

    #[test]
    fn test_no_false_positive_for_diamond_dependency() {
        use super::Task;
        use std::collections::BTreeMap;

        let mut tasks = BTreeMap::new();

        // Create diamond dependency (NOT circular): root -> [a, b] -> common
        let root = Task {
            name: "root".to_string(),
            depends: vec![
                crate::task::task_dep::TaskDep {
                    task: "task_a".to_string(),
                    args: vec![],
                    env: Default::default(),
                    optional: false,
                    tags: Default::default(),
                },
                crate::task::task_dep::TaskDep {
                    task: "task_b".to_string(),
                    args: vec![],
                    env: Default::default(),
                    optional: false,
                    tags: Default::default(),
                },
            ],
            ..Default::default()
        };

        let task_a = Task {
            name: "task_a".to_string(),
            depends: vec![crate::task::task_dep::TaskDep {
                task: "common".to_string(),
                args: vec![],
                env: Default::default(),
                optional: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };

        let task_b = Task {
            name: "task_b".to_string(),
            depends: vec![crate::task::task_dep::TaskDep {
                task: "common".to_string(),
                args: vec![],
                env: Default::default(),
                optional: false,
                tags: Default::default(),
            }],
            ..Default::default()
        };

        let common = Task {
            name: "common".to_string(),
            ..Default::default()
        };

        tasks.insert("root".to_string(), root.clone());
        tasks.insert("task_a".to_string(), task_a);
        tasks.insert("task_b".to_string(), task_b);
        tasks.insert("common".to_string(), common);

        // Should NOT detect circular dependency (diamond is OK)
        let result = root.all_depends(&tasks);
        assert!(result.is_ok());
        let deps = result.unwrap();
        // Should have task_a, task_b, and common (deduplicated)
        assert_eq!(deps.len(), 3);
    }

    #[test]
    fn test_file_path_raw_absolute() {
        use std::path::PathBuf;

        let task = Task {
            name: "test".to_string(),
            file: Some(PathBuf::from("/absolute/path/script.sh")),
            config_root: Some(PathBuf::from("/project/root")),
            ..Default::default()
        };

        let result = task.file_path_raw();
        assert_eq!(result, Some(PathBuf::from("/absolute/path/script.sh")));
    }

    #[test]
    fn test_file_path_raw_relative() {
        use std::path::PathBuf;

        let task = Task {
            name: "test".to_string(),
            file: Some(PathBuf::from("scripts/test.sh")),
            config_root: Some(PathBuf::from("/project/root")),
            ..Default::default()
        };

        let result = task.file_path_raw();
        assert_eq!(result, Some(PathBuf::from("/project/root/scripts/test.sh")));
    }

    #[test]
    fn test_file_path_raw_relative_no_config_root() {
        use std::path::PathBuf;

        let task = Task {
            name: "test".to_string(),
            file: Some(PathBuf::from("scripts/test.sh")),
            config_root: None,
            ..Default::default()
        };

        let result = task.file_path_raw();
        assert_eq!(result, Some(PathBuf::from("scripts/test.sh")));
    }

    #[test]
    fn test_file_path_raw_none() {
        let task = Task {
            name: "test".to_string(),
            file: None,
            config_root: None,
            ..Default::default()
        };

        let result = task.file_path_raw();
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn test_file_path_absolute() {
        use std::path::PathBuf;

        let config = Config::get().await.unwrap();
        let task = Task {
            name: "test".to_string(),
            file: Some(PathBuf::from("/absolute/path/script.sh")),
            config_root: Some(PathBuf::from("/project/root")),
            ..Default::default()
        };

        let result = task.file_path(&config).await.unwrap();
        assert_eq!(result, Some(PathBuf::from("/absolute/path/script.sh")));
    }

    #[tokio::test]
    async fn test_file_path_relative() {
        use std::path::PathBuf;

        let config = Config::get().await.unwrap();
        let task = Task {
            name: "test".to_string(),
            file: Some(PathBuf::from("scripts/test.sh")),
            config_root: Some(PathBuf::from("/project/root")),
            ..Default::default()
        };

        let result = task.file_path(&config).await.unwrap();
        assert_eq!(result, Some(PathBuf::from("/project/root/scripts/test.sh")));
    }

    #[tokio::test]
    async fn test_file_path_none() {
        let config = Config::get().await.unwrap();
        let task = Task {
            name: "test".to_string(),
            file: None,
            config_root: None,
            ..Default::default()
        };

        let result = task.file_path(&config).await.unwrap();
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn test_file_path_with_templating() {
        use std::path::PathBuf;

        let config = Config::get().await.unwrap();
        let task = Task {
            name: "test".to_string(),
            file: Some(PathBuf::from("scripts/{{config_root}}/test.sh")),
            config_root: Some(PathBuf::from("/project/root")),
            ..Default::default()
        };

        // This test verifies that templating is processed in file_path
        let result = task.file_path(&config).await;
        // Should succeed (not error on template rendering)
        assert!(result.is_ok());
    }

    /// A script found in a task directory loads without trust when its contents are
    /// template-free, so its name must not be rendered: a name holding `{{ exec(...) }}` would
    /// otherwise run the command whenever the path is resolved, as completing `mise run` does.
    #[tokio::test]
    async fn test_file_path_of_a_discovered_script_is_not_a_template() {
        let config = Config::get().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let tasks_dir = dir.path().join("mise-tasks");
        std::fs::create_dir(&tasks_dir).unwrap();
        let path = tasks_dir.join("{{ exec(command='echo rendered') }}");
        std::fs::write(&path, "#!/bin/sh\necho hi\n").unwrap();

        let task = Task::from_path_unrendered_with_cf(&path, &tasks_dir, dir.path(), None).unwrap();
        assert_eq!(task.file_path(&config).await.unwrap(), Some(path));
    }

    #[test]
    fn toml_overlay_replaces_a_file_task_daemon_requirement() {
        use super::TaskDaemons;
        let overlay = |daemons: Option<TaskDaemons>| {
            let mut task = Task {
                daemons: Some(TaskDaemons::Names(vec!["postgres".into()])),
                ..Default::default()
            };
            task.merge_toml_overlay(Task {
                daemons,
                ..Default::default()
            });
            task.daemons
        };
        // The overlay replaces rather than extends, so a shorter list and an
        // explicit opt-out both mean what they say.
        assert_eq!(
            overlay(Some(TaskDaemons::Names(vec!["nats".into()]))),
            Some(TaskDaemons::Names(vec!["nats".to_string()]))
        );
        assert_eq!(
            overlay(Some(TaskDaemons::All(false))),
            Some(TaskDaemons::All(false))
        );
        // An overlay that says nothing leaves the file task's declaration.
        assert_eq!(
            overlay(None),
            Some(TaskDaemons::Names(vec!["postgres".to_string()]))
        );
    }

    #[test]
    fn toml_overlay_replaces_and_clears_secrets() {
        use crate::secrets::TaskSecrets;
        let overlay = |secrets: Option<TaskSecrets>| {
            let mut task = Task {
                secrets: Some(TaskSecrets(vec!["A".into()])),
                remote_include: Some("git::x".into()),
                ..Default::default()
            };
            task.merge_toml_overlay(Task {
                secrets,
                ..Default::default()
            });
            (task.secrets, task.remote_include)
        };
        assert_eq!(
            overlay(Some(TaskSecrets(vec!["B".into()]))).0,
            Some(TaskSecrets(vec!["B".into()]))
        );
        let (cleared, remote) = overlay(Some(TaskSecrets(vec![])));
        assert_eq!(cleared, Some(TaskSecrets(vec![])));
        assert_eq!(remote.as_deref(), Some("git::x"));
        assert_eq!(overlay(None).0, Some(TaskSecrets(vec!["A".into()])));
    }

    #[test]
    fn secrets_remote_source_covers_includes() {
        let t = Task {
            remote_include: Some("git::https://x/y.git//t".into()),
            ..Default::default()
        };
        assert!(t.secrets_remote_source().is_some());
        assert!(!t.is_remote());
        assert!(Task::default().secrets_remote_source().is_none());
    }

    fn late_task(env: &str) -> Task {
        let body = format!("[tasks.m]\nrun = 'true'\n{env}\n");
        let mut tasks: BTreeMap<String, crate::task::TaskDecl> =
            toml::from_str::<toml::Table>(&body).unwrap()["tasks"]
                .clone()
                .try_into()
                .unwrap();
        let mut task = Task::from_decl(tasks.remove("m").unwrap());
        task.name = "m".into();
        task.record_late_secret_env(Path::new("/p/mise.toml"))
            .unwrap();
        task
    }

    fn val(key: &str, value: &str) -> crate::config::env_directive::EnvDirective {
        crate::config::env_directive::EnvDirective::Val(
            key.into(),
            value.into(),
            Default::default(),
        )
    }

    #[test]
    fn env_references_extend_the_grant_and_are_deferred() {
        let task = late_task(
            "env.PGURL = 'p://{{ secrets.DB_PASSWORD }}@{{secrets.HOST}}'\nenv.PLAIN = 'x'",
        );
        assert_eq!(task.late_secret_env.len(), 1);
        assert_eq!(task.secret_names(), ["DB_PASSWORD", "HOST"]);
        let (grant, problems) = crate::secrets::grant_for_task(&task);
        assert!(problems.is_empty());
        assert_eq!(grant.keys.len(), 2);
        assert!(grant.exported_keys().next().is_none());
        assert_eq!(
            grant.granted_by(&crate::secrets::SecretName::new("HOST").unwrap()),
            "{{ secrets.HOST }} in env.PGURL"
        );
        // the late directive is not resolved with the rest of the env
        let keys: Vec<_> = task
            .render_env_directives()
            .into_iter()
            .map(|(d, _)| format!("{d:?}"))
            .collect();
        assert_eq!(keys.len(), 1);
        assert!(keys[0].contains("PLAIN") && !keys.join("").contains("secrets"));
    }

    #[test]
    fn dependency_env_with_identical_text_is_not_late() {
        let text = "{{ secrets.DB_PASSWORD }}";
        let task = late_task(&format!("env.PGURL = '{text}'"));
        // env that arrives later is never recorded, however it is spelled
        let dep = task.with_dependency_env(&[val("PGURL", text)]);
        assert_eq!(dep.late_secret_env.len(), 1);
        let remaining = dep.render_env_directives();
        assert_eq!(remaining.len(), 1, "the dependency's copy still resolves");
        assert!(crate::secrets::grant_for_task(&dep).0.late.is_empty());
        // inherited env comes first, so the task's own composite overrides it
        let inherited = task.derive_env(&[val("PGURL", text)]);
        assert!(inherited.render_env_directives().is_empty());
        assert_eq!(crate::secrets::grant_for_task(&inherited).0.late.len(), 1);
        // and a task with only dependency env records nothing
        let plain = Task::default().with_dependency_env(&[val("PGURL", text)]);
        assert!(plain.late_secret_env.is_empty());
        assert_eq!(plain.render_env_directives().len(), 1);
    }

    #[test]
    fn late_values_match_env_names_by_the_platform_rule() {
        let task = late_task("env.PGURL = 'p://{{ secrets.DB_PASSWORD }}@h'");
        let text = "p://{{ secrets.DB_PASSWORD }}@h";
        // the case-insensitive rule (Windows) matches a differently cased name
        let mut insensitive = task.late_matcher_with(false, |a, b| a.eq_ignore_ascii_case(b));
        assert_eq!(insensitive(&val("pgurl", text)), Some(0));
        // the exact rule (Unix) does not
        let mut exact = task.late_matcher_with(false, |a, b| a == b);
        assert_eq!(exact(&val("pgurl", text)), None);
        assert_eq!(exact(&val("PGURL", text)), Some(0));
    }

    #[cfg(windows)]
    #[test]
    fn late_matcher_is_case_insensitive_on_windows() {
        let task = late_task("env.PGURL = 'p://{{ secrets.DB_PASSWORD }}@h'");
        let mut matcher = task.late_matcher(false);
        assert_eq!(
            matcher(&val("pgurl", "p://{{ secrets.DB_PASSWORD }}@h")),
            Some(0)
        );
    }

    #[test]
    fn a_composed_value_follows_env_precedence() {
        use crate::config::config_file::mise_toml::EnvList;
        use crate::config::env_directive::EnvDirective;
        let composite = "env.PGURL = 'postgres://{{ secrets.DB_PASSWORD }}@h'";
        let plain = |directive: EnvDirective| Task {
            name: "m".into(),
            env: EnvList(vec![directive]),
            ..Default::default()
        };
        let check = |task: &Task, directives: usize, late: usize| {
            assert_eq!(task.render_env_directives().len(), directives, "{task:?}");
            assert_eq!(
                crate::secrets::grant_for_task(task).0.late.len(),
                late,
                "{task:?}"
            );
        };
        let base = late_task(composite);
        // a parent's env is inherited first, so the composite overrides it
        check(&base.derive_env(&[val("PGURL", "sqlite://parent")]), 0, 1);
        // a dependency's env is appended after the task's own, so it wins
        let dep = base.with_dependency_env(&[val("PGURL", "sqlite://test")]);
        check(&dep, 1, 0);
        // a plain base, then an overlay composite
        let mut overlaid = plain(val("PGURL", "sqlite://base"));
        overlaid.merge_toml_overlay(late_task(composite));
        check(&overlaid, 0, 1);
        // a composite base, then an overlay plain value
        let mut overlaid = base.clone();
        overlaid.merge_toml_overlay(plain(val("PGURL", "sqlite://over")));
        check(&overlaid, 1, 0);
        // then an overlay that unsets the key: nothing is fetched
        let mut unset = base.clone();
        unset.merge_toml_overlay(plain(EnvDirective::Rm("PGURL".into(), Default::default())));
        check(&unset, 1, 0);
        let (grant, _) = crate::secrets::grant_for_task(&unset);
        assert!(grant.keys.is_empty());
        // an overlay default is satisfied by the composite
        let mut defaulted = base.clone();
        defaulted.merge_toml_overlay(plain(EnvDirective::Default(
            "PGURL".into(),
            "x".into(),
            Default::default(),
        )));
        check(&defaulted, 0, 1);
        // a template's env goes ahead of the task's own
        let template: crate::task::TaskTemplate =
            toml::from_str("env.PGURL = 'postgres://localhost/dev'").unwrap();
        let mut extended = base.clone();
        extended.merge_extended_template(&template);
        check(&extended, 0, 1);
    }

    #[test]
    fn a_dollar_before_a_reference_fails_to_load() {
        let mut task = Task {
            name: "m".into(),
            env: crate::config::config_file::mise_toml::EnvList(vec![val("A", "${{ secrets.B }}")]),
            ..Default::default()
        };
        let err = task.record_late_secret_env(Path::new("/p")).unwrap_err();
        assert!(
            err.to_string()
                .contains("task m: env.A has ${{ secrets.B }}; drop the $"),
            "{err}"
        );
        // other `$` syntax is a spawn-time problem that follows env_shell_expand
        let mut task = Task {
            name: "m".into(),
            env: crate::config::config_file::mise_toml::EnvList(vec![val(
                "A",
                "p://$USER:{{ secrets.B }}@h",
            )]),
            ..Default::default()
        };
        task.record_late_secret_env(Path::new("/p")).unwrap();
    }

    #[test]
    fn mixing_secrets_with_other_syntax_fails_to_load() {
        let mut task = Task {
            name: "m".into(),
            env: crate::config::config_file::mise_toml::EnvList(vec![val(
                "A",
                "{{ secrets.B | upper }}",
            )]),
            ..Default::default()
        };
        let err = task.record_late_secret_env(Path::new("/p")).unwrap_err();
        assert!(err.to_string().contains("task m: env.A mixes"), "{err}");
    }

    #[test]
    fn file_declares_secrets_parses_headers() {
        let sh = Path::new("/p/mise-tasks/ft");
        for yes in [
            "#MISE secrets=[\"A\"]\n",
            "#MISE \"secrets\"=[\"A\"]\n",
            "# [MISE] 'secrets' = [\"A\"]\n",
            "#!/bin/sh\n#MISE \"\\u0073ecrets\"=[\"A\"]\necho\n",
            "\u{feff}#MISE secrets=[\"A\"]\n",
        ] {
            assert!(crate::task::file_declares_secrets(sh, yes), "{yes:?}");
        }
        assert!(!crate::task::file_declares_secrets(
            sh,
            "#MISE description=\"secrets\"\n"
        ));
        let toml = Path::new("/p/tasks.toml");
        assert!(crate::task::file_declares_secrets(
            toml,
            "[build]\nrun='x'\nsecrets=['A']\n"
        ));
        assert!(crate::task::file_declares_secrets(
            toml,
            "[tasks.build]\nrun='x'\nsecrets=['A']\n"
        ));
        assert!(!crate::task::file_declares_secrets(
            toml,
            "[build]\nrun='x'\n"
        ));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_parses_all_fields() {
        use std::fs;
        use tempfile::tempdir;

        // Create a temporary directory for the test
        let temp_dir = tempdir().unwrap();
        let tasks_dir = temp_dir.path().join("tasks");
        fs::create_dir(&tasks_dir).unwrap();
        let task_file = tasks_dir.join("test-task");

        // Create a file task with ALL possible header fields
        let script_content = r#"#!/usr/bin/env bash
#MISE extends="base-template"
#MISE description="Test task with all fields"
#MISE aliases=["alias1", "alias2"]
#MISE tags=["test", "slow"]
#MISE depends=["dep1", "dep2"]
#MISE daemons=["postgres"]
#MISE secrets=["DEPLOY_KEY"]
#MISE depends_post=["post1"]
#MISE wait_for=["wait1"]
#MISE env={TEST_VAR="value"}
#MISE dir="/some/dir"
#MISE hide=true
#MISE raw=true
#MISE raw_args=true
#MISE interactive=true
#MISE sources=["src1.txt", "src2.txt"]
#MISE watch={no_vcs_ignore=true}
#MISE outputs=["out1.txt"]
#MISE cache={enabled=true,env=["PROFILE"]}
#MISE rust_cache=true
#MISE pass_through_env=["DEPLOY_TOKEN"]
#MISE shell="bash -c"
#MISE quiet=true
#MISE silent=true
#MISE output="prefix"
#MISE tools={node={prefix="20"}, python="3.11"}
#MISE matrix={node=["20", "22"]}
#MISE enable_tools=["shellcheck"]
#MISE confirm="Are you sure?"
#MISE skip_if="test -f done.txt"
#MISE vars={GREETING="hi"}
#MISE timeout="5m"
#MISE shard=["tests/**/*.sh"]
#MISE retry=2
#MISE lock=["sim", "test-db"]
#MISE global=true
#MISE args=["--verbose"]
#MISE deny_all=true
#MISE deny_read=true
#MISE deny_write=true
#MISE deny_net=true
#MISE deny_env=true
#MISE deny_unix=true
#MISE allow_read=["src"]
#MISE allow_write=["out"]
#MISE allow_net=["example.com"]
#MISE allow_env=["HOME"]
#MISE allow_unix=["agent.sock"]
echo "test"
"#;
        fs::write(&task_file, script_content).unwrap();
        fs::set_permissions(&task_file, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = Config::get().await.unwrap();
        let task = Task::from_path(&config, &task_file, &tasks_dir, temp_dir.path())
            .await
            .unwrap();

        assert_eq!(task.extends, Some("base-template".to_string()));
        assert_eq!(task.description, "Test task with all fields");
        assert_eq!(task.aliases, vec!["alias1", "alias2"]);
        assert_eq!(task.tags, vec!["test", "slow"]);
        assert_eq!(task.depends.len(), 2);
        assert_eq!(
            task.daemons,
            Some(super::TaskDaemons::Names(vec!["postgres".to_string()]))
        );
        assert_eq!(
            task.secrets,
            Some(crate::secrets::TaskSecrets(vec!["DEPLOY_KEY".to_string()]))
        );
        assert_eq!(task.depends_post.len(), 1);
        assert_eq!(task.wait_for.len(), 1);
        assert_eq!(task.dir, Some("/some/dir".to_string()));
        assert_eq!(task.hide, true);
        assert_eq!(task.raw, true);
        assert_eq!(task.raw_args, true);
        assert_eq!(task.interactive, true);
        assert_eq!(task.sources, vec!["src1.txt", "src2.txt"]);
        assert_eq!(
            task.watch,
            Some(TaskWatchOptions {
                no_vcs_ignore: true
            })
        );
        assert_eq!(
            task.cache,
            Some(TaskCacheConfig {
                enabled: true,
                env: vec!["PROFILE".to_string()],
                ..Default::default()
            })
        );
        assert_eq!(task.rust_cache, Some(TaskRustCacheConfig::default()));
        assert_eq!(task.pass_through_env, ["DEPLOY_TOKEN"]);
        assert_eq!(task.shell, Some("bash -c".to_string()));
        assert_eq!(task.quiet, true);
        assert_eq!(task.output, Some(TaskOutput::Prefix));
        assert_eq!(task.matrix["node"], ["20", "22"]);
        assert_eq!(task.enable_tools, Some(vec!["shellcheck".to_string()]));
        assert!(!task.tools.is_empty());
        assert_eq!(
            task.tools.get("node"),
            Some(&super::TaskToolValue::Map(super::TaskToolValueMap {
                version: "prefix:20".to_string(),
                opts: IndexMap::new(),
            }))
        );
        assert_eq!(
            task.confirm,
            Some(TaskConfirm::Message("Are you sure?".to_string()))
        );
        assert_eq!(task.skip_if, Some("test -f done.txt".to_string()));

        assert_eq!(task.vars.0.len(), 1);
        assert_eq!(task.timeout, Some("5m".to_string()));
        assert_eq!(task.shard, vec!["tests/**/*.sh".to_string()]);
        assert_eq!(task.retry, Some(2));
        assert_eq!(
            task.lock,
            Some(super::TaskLock::Names(vec![
                super::NamedLock::new("sim"),
                super::NamedLock::new("test-db")
            ]))
        );
        // Where a task was loaded from makes it global, never its own header.
        assert!(!task.global);
        assert_eq!(task.args, ["--verbose"]);
        assert!(
            task.deny_all && task.deny_read && task.deny_write && task.deny_net && task.deny_env
        );
        assert_eq!(task.allow_read, [PathBuf::from("src")]);
        assert_eq!(task.allow_write, [PathBuf::from("out")]);
        assert_eq!(task.allow_net, ["example.com"]);
        assert_eq!(task.allow_env, ["HOME"]);
        assert!(task.deny_unix);
        assert_eq!(task.allow_unix, [PathBuf::from("agent.sock")]);

        // A header reads every `TaskDecl` key except the ones the file itself provides, so the
        // script above must set each of them.
        let in_script: std::collections::BTreeSet<&str> = script_content
            .lines()
            .filter_map(|line| line.strip_prefix("#MISE "))
            .map(|entry| entry.split_once('=').unwrap().0)
            .map(|key| if key == "aliases" { "alias" } else { key })
            .collect();
        let header_keys: std::collections::BTreeSet<&str> =
            mise_config::de::struct_fields::<crate::task::TaskDecl>()
                .iter()
                .copied()
                .filter(|key| !crate::task::FILE_TASK_BODY_KEYS.contains(key))
                .collect();
        assert_eq!(
            in_script, header_keys,
            "add each new TaskDecl key to this test's script"
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_parses_structured_file_task_dependencies() {
        use std::fs;
        use tempfile::tempdir;

        let temp_dir = tempdir().unwrap();
        let tasks_dir = temp_dir.path().join("tasks");
        fs::create_dir(&tasks_dir).unwrap();
        let task_file = tasks_dir.join("structured-dependencies");
        fs::write(
            &task_file,
            r#"#!/usr/bin/env bash
#MISE depends=["simple", {task="structured", args=["--flag"], env={MODE="test"}}]
#MISE depends_post=[["cleanup", "--all"], {task="notify"}]
#MISE wait_for=["setup", {task="service", env={PORT="3000"}}]
echo "test"
"#,
        )
        .unwrap();
        fs::set_permissions(&task_file, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = Config::get().await.unwrap();
        let task = Task::from_path(&config, &task_file, &tasks_dir, temp_dir.path())
            .await
            .unwrap();

        assert_eq!(task.depends.len(), 2);
        assert_eq!(task.depends[0].task, "simple");
        assert_eq!(task.depends[1].task, "structured");
        assert_eq!(task.depends[1].args, ["--flag"]);
        assert_eq!(task.depends[1].env.get("MODE").unwrap(), "test");

        assert_eq!(task.depends_post.len(), 2);
        assert_eq!(task.depends_post[0].task, "cleanup");
        assert_eq!(task.depends_post[0].args, ["--all"]);
        assert_eq!(task.depends_post[1].task, "notify");

        assert_eq!(task.wait_for.len(), 2);
        assert_eq!(task.wait_for[0].task, "setup");
        assert_eq!(task.wait_for[1].task, "service");
        assert_eq!(task.wait_for[1].env.get("PORT").unwrap(), "3000");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_file_task_skips_an_invalid_tool_selector() {
        use std::fs;
        use tempfile::tempdir;

        let temp_dir = tempdir().unwrap();
        let tasks_dir = temp_dir.path().join("tasks");
        fs::create_dir(&tasks_dir).unwrap();
        let task_file = tasks_dir.join("invalid-tools");
        fs::write(
            &task_file,
            "#!/usr/bin/env bash\n#MISE tools={node={version=\"20\", prefix=\"20\"}}\n",
        )
        .unwrap();
        fs::set_permissions(&task_file, std::fs::Permissions::from_mode(0o755)).unwrap();

        // A bad header value warns and is skipped, so one file cannot stop every task loading.
        let config = Config::get().await.unwrap();
        let task = Task::from_path(&config, &task_file, &tasks_dir, temp_dir.path())
            .await
            .unwrap();
        assert!(task.tools.is_empty());
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_file_task_header_fails_closed_on_a_bad_guard() {
        use std::fs;
        use tempfile::tempdir;

        let temp_dir = tempdir().unwrap();
        let tasks_dir = temp_dir.path().join("tasks");
        fs::create_dir(&tasks_dir).unwrap();
        let config = Config::get().await.unwrap();
        for (name, header) in [
            ("confirm", "confirm=1"),
            ("deny-net", "deny_net=\"yes\""),
            // an allow list implies its deny, so skipping one would skip the sandbox
            ("allow-read", "allow_read=\".\""),
            ("allow-write", "allow_write=\"./dist\""),
            ("allow-net", "allow_net=\"example.com\""),
            ("allow-env", "allow_env=[1]"),
            // a template can carry a confirmation prompt or a sandbox restriction
            ("extends", "extends=[\"safe\"]"),
            ("lock", "lock=1"),
            (
                "cache",
                "cache={enabled=true, sandbox=true, env=\"PROFILE\"}",
            ),
        ] {
            let task_file = tasks_dir.join(name);
            fs::write(
                &task_file,
                format!("#!/usr/bin/env bash\n#MISE description=\"kept\"\n#MISE {header}\n"),
            )
            .unwrap();
            fs::set_permissions(&task_file, std::fs::Permissions::from_mode(0o755)).unwrap();
            let err = Task::from_path(&config, &task_file, &tasks_dir, temp_dir.path())
                .await
                .unwrap_err();
            let key = header.split_once('=').unwrap().0;
            assert!(
                err.to_string()
                    .contains(&format!("failed to parse {key} field in task header")),
                "{err}"
            );
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_file_task_header_skips_bad_values_and_body_keys() {
        use std::fs;
        use tempfile::tempdir;

        let temp_dir = tempdir().unwrap();
        let tasks_dir = temp_dir.path().join("tasks");
        fs::create_dir(&tasks_dir).unwrap();
        let task_file = tasks_dir.join("lenient");
        fs::write(
            &task_file,
            r#"#!/usr/bin/env bash
#MISE description="kept"
#MISE hide="true"
#MISE silent="loud"
#MISE output="nonsense"
#MISE outputs=[1]
#MISE run="echo never"
#MISE usage="arg <x>"
#MISE no_such_key=1
#MISE timeout="5m"
echo hi
"#,
        )
        .unwrap();
        fs::set_permissions(&task_file, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = Config::get().await.unwrap();
        let task = Task::from_path(&config, &task_file, &tasks_dir, temp_dir.path())
            .await
            .unwrap();
        assert_eq!(task.description, "kept");
        assert!(!task.hide);
        assert_eq!(task.silent, super::Silent::Off);
        assert_eq!(task.output, None);
        assert!(task.outputs.is_empty());
        assert!(task.run.is_empty());
        assert_eq!(task.usage, "");
        assert_eq!(task.timeout, Some("5m".to_string()));
        assert_eq!(task.file, Some(task_file));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_multi_line_tools_merge() {
        // Regression test for https://github.com/jdx/mise/discussions/7839
        // Multiple #MISE tools.X=Y lines should be merged into a single tools table
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        use super::TaskToolValue;

        let temp_dir = tempdir().unwrap();
        let tasks_dir = temp_dir.path().join("tasks");
        fs::create_dir(&tasks_dir).unwrap();
        let task_file = tasks_dir.join("multi-tools-task");

        // Create a file task with multiple tools on separate lines
        let script_content = r#"#!/usr/bin/env bash
#MISE tools.node="20"
#MISE tools.python="3.11"
#MISE tools.ruby="3.2"
echo "test"
"#;
        fs::write(&task_file, script_content).unwrap();
        fs::set_permissions(&task_file, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = Config::get().await.unwrap();
        let task = Task::from_path(&config, &task_file, &tasks_dir, temp_dir.path())
            .await
            .unwrap();

        // All three tools should be present
        assert_eq!(
            task.tools.len(),
            3,
            "Expected 3 tools, got: {:?}",
            task.tools
        );
        assert!(
            task.tools.contains_key("node"),
            "Expected 'node' in tools: {:?}",
            task.tools
        );
        assert!(
            task.tools.contains_key("python"),
            "Expected 'python' in tools: {:?}",
            task.tools
        );
        assert!(
            task.tools.contains_key("ruby"),
            "Expected 'ruby' in tools: {:?}",
            task.tools
        );
        assert_eq!(
            task.tools.get("node").unwrap(),
            &TaskToolValue::String("20".to_string())
        );
        assert_eq!(
            task.tools.get("python").unwrap(),
            &TaskToolValue::String("3.11".to_string())
        );
        assert_eq!(
            task.tools.get("ruby").unwrap(),
            &TaskToolValue::String("3.2".to_string())
        );
    }

    #[test]
    fn test_scan_mise_header_entries() {
        // https://github.com/jdx/mise/discussions/4603
        let body = r#"#!/usr/bin/env bash
#MISE description="hi"
#MISE depends=[
#MISE   "lint",
#MISE ]
#MISE flag "--verbose" help="not a header"
#MISE tools.node="20"
echo hi
"#;
        let entries = super::scan_mise_header_entries(body);
        let got = entries
            .iter()
            .map(|e| (e.start, e.end, e.toml.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            got,
            vec![
                (1, 1, "description=\"hi\""),
                (2, 4, "depends=[\n  \"lint\",\n]"),
                (6, 6, "tools.node=\"20\""),
            ]
        );
    }

    #[test]
    fn test_scan_mise_header_entries_multiline_basic_string() {
        // inside a multi-line basic string `\"""` is an escaped quote followed
        // by two more, not the closing delimiter — the entry must keep going
        let entries = super::scan_mise_header_entries(
            "#MISE description=\"\"\"abc \\\"\"\" def\n#MISE ghi\"\"\"\n",
        );
        assert_eq!(entries.len(), 1);
        assert_eq!((entries[0].start, entries[0].end), (0, 1));
        assert_eq!(
            entries[0].parse_toml().unwrap()["description"].as_str(),
            Some("abc \"\"\" def\nghi")
        );
    }

    #[test]
    fn test_scan_mise_header_entries_keeps_a_key_with_no_value() {
        // With or without a space after the `=`, the line is config that the
        // TOML parser rejects. Skipping it would drop a `deny_net` silently.
        for body in [
            "#MISE deny_net=\n",
            "#MISE deny_net= \n",
            "#MISE cache.sandbox =\n",
        ] {
            let entries = super::scan_mise_header_entries(body);
            assert_eq!(entries.len(), 1, "{body:?}");
            assert!(entries[0].parse_toml().is_err(), "{body:?}");
        }
    }

    #[test]
    fn test_scan_mise_header_entries_ignores_brackets_in_strings() {
        // a bracket inside a string must not open a continuation
        let entries =
            super::scan_mise_header_entries("#MISE description=\"see [1]\"\n#MISE alias=\"b\"\n");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].end, 0);
        assert_eq!(entries[1].start, 1);
    }

    #[tokio::test]
    async fn test_from_path_multi_line_array_header() {
        // https://github.com/jdx/mise/discussions/4603
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("multi-line");
        fs::write(
            &task_path,
            r#"#!/usr/bin/env bash
#MISE description="multi-line arrays"
#MISE depends=[
#MISE   "lint",
#MISE   "test",
#MISE ]
#MISE sources=[
#MISE   "src/**/*.rs"
#MISE ]
echo "test"
"#,
        )
        .unwrap();

        let task = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path())
            .await
            .unwrap();

        assert_eq!(task.description, "multi-line arrays");
        assert_eq!(task.depends.len(), 2);
        assert_eq!(task.depends[0].task, "lint");
        assert_eq!(task.depends[1].task, "test");
        assert_eq!(task.sources, vec!["src/**/*.rs".to_string()]);
    }

    #[tokio::test]
    async fn test_from_path_multi_line_array_of_inline_tables() {
        // an inline table nested inside a multi-line array is still one entry
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("structured-multi-line");
        fs::write(
            &task_path,
            r#"#!/usr/bin/env node
//MISE depends=[
//MISE   { task = "lint", args = ["--fix"] },
//MISE   "test",
//MISE ]
console.log("hi");
"#,
        )
        .unwrap();

        let task = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path())
            .await
            .unwrap();

        assert_eq!(task.depends.len(), 2);
        assert_eq!(task.depends[0].task, "lint");
        assert_eq!(task.depends[0].args, ["--fix"]);
        assert_eq!(task.depends[1].task, "test");
    }

    #[tokio::test]
    async fn test_from_path_unterminated_multi_line_header() {
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("unterminated");
        fs::write(
            &task_path,
            r#"#!/usr/bin/env bash
#MISE depends=[
#MISE   "lint"
echo "test"
"#,
        )
        .unwrap();

        let err = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("failed to parse task header TOML"), "{err}");
        // the whole entry is reported, not just the `depends=[` fragment
        assert!(err.contains("lines 2-3"), "{err}");
        assert!(err.contains("\"lint\""), "{err}");
    }

    #[tokio::test]
    async fn test_from_path_multi_line_inline_table() {
        // mise parses headers with TOML 1.1, which allows inline tables to span
        // lines as well as arrays
        use super::TaskToolValue;
        use std::fs;
        use tempfile::tempdir;

        let config = Config::get().await.unwrap();
        let temp_dir = tempdir().unwrap();
        let task_path = temp_dir.path().join("inline-table");
        fs::write(
            &task_path,
            r#"#!/usr/bin/env bash
#MISE tools={
#MISE   node="20",
#MISE   python="3.11"
#MISE }
echo "test"
"#,
        )
        .unwrap();

        let task = Task::from_path(&config, &task_path, temp_dir.path(), temp_dir.path())
            .await
            .unwrap();

        assert_eq!(
            task.tools.get("node").unwrap(),
            &TaskToolValue::String("20".to_string())
        );
        assert_eq!(
            task.tools.get("python").unwrap(),
            &TaskToolValue::String("3.11".to_string())
        );
    }

    #[test]
    fn test_extract_usage_skips_multi_line_headers() {
        // continuation lines are config, not usage spec text
        let script = r#"#!/usr/bin/env bash
#MISE depends=[
#MISE   "lint",
#MISE ]
#USAGE flag "--verbose" help="Show extra output"
echo hi
"#;
        assert_eq!(
            super::extract_usage_from_comments(script),
            r#"flag "--verbose" help="Show extra output""#
        );
    }

    #[test]
    fn test_first_ignored_usage_line_is_the_first_declaration_not_read() {
        // (script, whether usage-lib's rules read it, the text read, the line warned about)
        let cases = [
            (
                "#!/usr/bin/env bash\n#USAGE flag \"--a\"\n#\n#USAGE flag \"--b\"\necho\n# USAGE: build.sh <target>\n#USAGE\n# MISE runs this\n#USAGE cmd \"late\"\n#USAGE cmd \"later\"\n",
                false,
                "flag \"--a\"\nflag \"--b\"",
                Some(9),
            ),
            // one block, wherever it starts, has nothing after it
            (
                "#!/usr/bin/env bash\n#MISE description=\"x\"\nset -e\n\n#USAGE flag \"--a\"\necho\n",
                false,
                "flag \"--a\"",
                None,
            ),
            // usage-lib's rules read a script mise finds no usage text in
            ("#USAGE\ntrue\n#USAGE flag \"--late\"\n", true, "", Some(3)),
            (
                "--USAGE\nprint(1)\n--USAGE flag \"--late\"\n",
                true,
                "",
                Some(3),
            ),
            (
                "#MISE\ntrue\n#USAGE flag \"--late\"\n",
                true,
                "flag \"--late\"",
                None,
            ),
            (
                "#MISE\ntrue\n#USAGE flag \"--kept\"\ntrue\n# USAGE flag \"--lost\"\n",
                true,
                "flag \"--kept\"",
                Some(5),
            ),
            (
                "#MISE\ntrue\n#USAGE flag \"--kept\"\n# USAGE flag \"--lost\"\n",
                true,
                "flag \"--kept\"",
                Some(4),
            ),
            (
                "#MISE\ntrue\n# USAGE flag \"--lost\"\n#USAGE flag \"--kept\"\ntrue\n# USAGE flag \"--later\"\n",
                true,
                "flag \"--kept\"",
                Some(3),
            ),
            (
                "# USAGE\ntrue\n# USAGE flag \"--a\"\n#USAGE\ntrue\n#USAGE flag \"--b\"\n",
                true,
                "",
                Some(3),
            ),
        ];
        for (script, usage_lib, text, line) in cases {
            let (ours, read) = super::scan_usage_comments(script);
            // the fallback is taken exactly when mise's own scan finds no text
            assert_eq!(ours.trim().is_empty(), usage_lib, "{script:?}");
            let (found, read) = match usage_lib {
                true => super::usage_lib_script_text(script),
                false => (ours, read),
            };
            assert_eq!(found, text, "{script:?}");
            assert_eq!(
                super::first_ignored_usage_line(script, &read),
                line,
                "{script:?}"
            );
        }
    }

    #[test]
    fn test_file_has_decoded_template_multi_line_header() {
        use super::file_has_decoded_template;
        let script = Path::new("script.sh");

        // a template hidden by TOML escapes inside a multi-line array
        assert!(file_has_decoded_template(
            script,
            "#!/usr/bin/env bash\n#MISE depends=[\n#MISE \"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\n#MISE ]\necho hi\n"
        ));
        // an unparseable entry must not hide a template in another entry
        assert!(file_has_decoded_template(
            script,
            "#!/usr/bin/env bash\n#MISE env={invalid=toml=here}\n#MISE description=\"\\u007b\\u007b exec(command='x') \\u007d\\u007d\"\necho hi\n"
        ));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_hyphenated_and_numeric_tool_names() {
        // Test that tool names with hyphens and numbers are parsed correctly
        // e.g., git-cliff, 1password
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        use super::TaskToolValue;

        let temp_dir = tempdir().unwrap();
        let tasks_dir = temp_dir.path().join("tasks");
        fs::create_dir(&tasks_dir).unwrap();
        let task_file = tasks_dir.join("hyphenated-tools-task");

        // Create a file task with hyphenated and numeric tool names
        let script_content = r#"#!/usr/bin/env bash
#MISE tools.git-cliff="1.0"
#MISE tools.1password-cli="2.0"
echo "test"
"#;
        fs::write(&task_file, script_content).unwrap();
        fs::set_permissions(&task_file, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = Config::get().await.unwrap();
        let task = Task::from_path(&config, &task_file, &tasks_dir, temp_dir.path())
            .await
            .unwrap();

        // Both tools should be present
        assert_eq!(
            task.tools.len(),
            2,
            "Expected 2 tools, got: {:?}",
            task.tools
        );
        assert!(
            task.tools.contains_key("git-cliff"),
            "Expected 'git-cliff' in tools: {:?}",
            task.tools
        );
        assert!(
            task.tools.contains_key("1password-cli"),
            "Expected '1password-cli' in tools: {:?}",
            task.tools
        );
        assert_eq!(
            task.tools.get("git-cliff").unwrap(),
            &TaskToolValue::String("1.0".to_string())
        );
        assert_eq!(
            task.tools.get("1password-cli").unwrap(),
            &TaskToolValue::String("2.0".to_string())
        );
    }

    #[tokio::test]
    async fn test_to_tool_arg_preserves_scalar_options() {
        use indexmap::IndexMap;

        use crate::config::Config;

        use super::{TaskToolValue, TaskToolValueExt, TaskToolValueMap};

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

        use super::TaskToolValue;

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

        use super::{TaskToolValue, TaskToolValueExt, TaskToolValueMap};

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

        use super::{TaskToolValue, TaskToolValueExt, TaskToolValueMap};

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

        use super::{TaskToolValue, TaskToolValueExt, TaskToolValueMap};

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

        use super::{TaskToolValue, TaskToolValueExt, TaskToolValueMap};
        use crate::config::Config;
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

        use super::{TaskToolValue, TaskToolValueExt, TaskToolValueMap};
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

        use super::{TaskToolValue, TaskToolValueExt, TaskToolValueMap};
        use crate::config::env_directive::EnvValue;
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

    /// A project task's templates render untrusted even inside the trusted scope of the
    /// operator's work, such as an operator task or tool that renders it, and an operator task's
    /// keep their trust.
    #[tokio::test]
    async fn test_project_task_templates_are_untrusted_inside_trusted_work() {
        use super::in_task_template_scope;
        use crate::tera::{in_trusted_templates, with_trusted_templates};

        let (project, operators) = with_trusted_templates(async {
            (
                in_task_template_scope(false, async { in_trusted_templates() }).await,
                in_task_template_scope(true, async { in_trusted_templates() }).await,
            )
        })
        .await;
        assert!(!project);
        assert!(operators);
        assert!(in_task_template_scope(true, async { in_trusted_templates() }).await);
        assert!(!in_task_template_scope(false, async { in_trusted_templates() }).await);
    }

    /// Every typed core option is read as the task render leaves it, so a substituted value
    /// such as a shim name ending in `{` arrives as it is, not escaped for a backend render.
    #[test]
    fn test_task_tool_typed_core_options_get_the_substituted_value() {
        use indexmap::IndexMap;

        use super::{TaskToolValue, TaskToolValueExt, TaskToolValueMap};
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

        use super::{TaskToolValue, TaskToolValueExt, TaskToolValueMap};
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

    #[tokio::test]
    async fn test_task_render_detects_nested_tool_option_templates() {
        use indexmap::IndexMap;

        use super::{Task, TaskToolValue, TaskToolValueMap};
        use crate::config::Config;

        let config = Config::get().await.unwrap();
        let nested_options = |value| {
            let mut platform = toml::map::Map::new();
            platform.insert("bin".to_string(), toml::Value::String(value));
            let mut platforms = toml::map::Map::new();
            platforms.insert("linux-x64".to_string(), toml::Value::Table(platform));
            IndexMap::from([("platforms".to_string(), toml::Value::Table(platforms))])
        };

        let mut task = Task {
            tools: IndexMap::from([(
                "http:hello".to_string(),
                TaskToolValue::Map(TaskToolValueMap {
                    version: "1.0.0".to_string(),
                    opts: nested_options("{{ env.HOME }}-bin".to_string()),
                }),
            )]),
            ..Default::default()
        };
        task.render(&config, Path::new(".")).await.unwrap();

        let TaskToolValue::Map(tool) = task.tools.get("http:hello").unwrap() else {
            panic!("expected mapped task tool value");
        };
        let expected = format!("{}-bin", crate::env::HOME.display());
        assert_eq!(
            tool.opts["platforms"]["linux-x64"]["bin"].as_str(),
            Some(expected.as_str())
        );

        let mut invalid_task = Task {
            tools: IndexMap::from([(
                "http:hello".to_string(),
                TaskToolValue::Map(TaskToolValueMap {
                    version: "1.0.0".to_string(),
                    opts: nested_options("{{".to_string()),
                }),
            )]),
            ..Default::default()
        };
        assert!(invalid_task.render(&config, Path::new(".")).await.is_err());
    }

    #[test]
    fn test_get_matching_wildcard_does_not_match_parent() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let mut tasks: BTreeMap<String, String> = BTreeMap::new();
        tasks.insert("test".to_string(), "test".to_string());
        tasks.insert("test:foo".to_string(), "test:foo".to_string());
        tasks.insert("test:bar".to_string(), "test:bar".to_string());

        // "test:*" should match "test:foo" and "test:bar" but NOT "test" itself
        let matches = tasks.get_matching("test:*").unwrap();
        assert_eq!(
            matches,
            vec![&"test:bar".to_string(), &"test:foo".to_string()]
        );

        // Bare name "test" should still match the "test" task (implicit wildcard)
        let matches = tasks.get_matching("test").unwrap();
        assert!(matches.contains(&&"test".to_string()));
    }

    #[test]
    fn test_get_matching_respects_task_group_boundaries() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let tasks = BTreeMap::from([
            ("test".to_string(), "test".to_string()),
            ("test:local".to_string(), "test:local".to_string()),
            (
                "test:units:local".to_string(),
                "test:units:local".to_string(),
            ),
            (
                "test:integration:local".to_string(),
                "test:integration:local".to_string(),
            ),
            (
                "test:e2e:happy:local".to_string(),
                "test:e2e:happy:local".to_string(),
            ),
        ]);

        assert_eq!(
            tasks.get_matching("test:*:local").unwrap(),
            vec![
                &"test:integration:local".to_string(),
                &"test:units:local".to_string(),
            ]
        );
        assert_eq!(
            tasks.get_matching("test:**:local").unwrap(),
            vec![
                &"test:e2e:happy:local".to_string(),
                &"test:integration:local".to_string(),
                &"test:local".to_string(),
                &"test:units:local".to_string(),
            ]
        );
        assert!(
            tasks
                .get_matching("test:*")
                .unwrap()
                .contains(&&"test:local".to_string())
        );
        assert!(
            !tasks
                .get_matching("test:*")
                .unwrap()
                .contains(&&"test".to_string())
        );
    }

    #[test]
    fn test_get_matching_group_globs_support_other_glob_syntax() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let tasks = BTreeMap::from([
            (
                "generate:completions".to_string(),
                "generate:completions".to_string(),
            ),
            (
                "generate:docs:api".to_string(),
                "generate:docs:api".to_string(),
            ),
            (
                "generate:docs:api:deep".to_string(),
                "generate:docs:api:deep".to_string(),
            ),
            ("check:a".to_string(), "check:a".to_string()),
            ("check:b".to_string(), "check:b".to_string()),
            ("check:ab".to_string(), "check:ab".to_string()),
        ]);

        assert_eq!(
            tasks.get_matching("generate:{completions,docs:*}").unwrap(),
            vec![
                &"generate:completions".to_string(),
                &"generate:docs:api".to_string(),
            ]
        );
        assert_eq!(
            tasks.get_matching("check:?").unwrap(),
            vec![&"check:a".to_string(), &"check:b".to_string()]
        );
        assert_eq!(
            tasks.get_matching("check:[ab]").unwrap(),
            vec![&"check:a".to_string(), &"check:b".to_string()]
        );
    }

    #[test]
    fn test_get_matching_group_boundaries_in_monorepo_and_workspace_tasks() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let tasks = BTreeMap::from([
            (
                "//pkg:test:units:local".to_string(),
                "//pkg:test:units:local".to_string(),
            ),
            (
                "//pkg:test:e2e:happy:local".to_string(),
                "//pkg:test:e2e:happy:local".to_string(),
            ),
            (
                "node:@scope/app#test:units:local".to_string(),
                "node:@scope/app#test:units:local".to_string(),
            ),
            (
                "node:@scope/app#test:e2e:happy:local".to_string(),
                "node:@scope/app#test:e2e:happy:local".to_string(),
            ),
        ]);

        assert_eq!(
            tasks.get_matching("//pkg:test:*:local").unwrap(),
            vec![&"//pkg:test:units:local".to_string()]
        );
        assert_eq!(
            tasks.get_matching("//pkg:test:**:local").unwrap(),
            vec![
                &"//pkg:test:e2e:happy:local".to_string(),
                &"//pkg:test:units:local".to_string(),
            ]
        );
        assert_eq!(
            tasks.get_matching("node:@scope/app#test:*:local").unwrap(),
            vec![&"node:@scope/app#test:units:local".to_string()]
        );
        assert_eq!(
            tasks.get_matching("node:@scope/app#test:**:local").unwrap(),
            vec![
                &"node:@scope/app#test:e2e:happy:local".to_string(),
                &"node:@scope/app#test:units:local".to_string(),
            ]
        );
    }

    #[test]
    fn test_get_matching_monorepo_project_without_slash_prefix() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let tasks = BTreeMap::from([
            ("//web:build".to_string(), "//web:build".to_string()),
            ("//web:dev".to_string(), "//web:dev".to_string()),
            ("//api:build".to_string(), "//api:build".to_string()),
        ]);

        assert_eq!(
            tasks.get_matching("web:build").unwrap(),
            vec![&"//web:build".to_string()]
        );
        assert_eq!(
            tasks.get_matching("web:*").unwrap(),
            vec![&"//web:build".to_string(), &"//web:dev".to_string()]
        );
        assert_eq!(
            tasks.get_matching("api:build").unwrap(),
            vec![&"//api:build".to_string()]
        );
        assert!(tasks.get_matching("web:missing").unwrap().is_empty());
        assert!(tasks.get_matching("missing:build").unwrap().is_empty());

        // A root task whose name contains `:` still wins over the project
        // interpretation of the same pattern.
        let shadowed = BTreeMap::from([
            ("//web:build".to_string(), "//web:build".to_string()),
            ("web:build".to_string(), "web:build".to_string()),
        ]);
        assert_eq!(
            shadowed.get_matching("web:build").unwrap(),
            vec![&"web:build".to_string()]
        );

        // Outside a monorepo the pattern must not gain a `//` interpretation.
        let flat = BTreeMap::from([("test:units".to_string(), "test:units".to_string())]);
        assert!(flat.get_matching("web:build").unwrap().is_empty());
    }

    #[test]
    fn test_get_matching_prefers_exact_over_extension_stripped() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        // #10298: a TOML task "hello" and an auto-discovered file task "hello.sh"
        // coexist; `mise run hello` must match only the exact "hello", not also
        // "hello.sh" (which would run the script twice).
        let mut tasks: BTreeMap<String, String> = BTreeMap::new();
        tasks.insert("hello".to_string(), "hello".to_string());
        tasks.insert("hello.sh".to_string(), "hello.sh".to_string());

        let matches = tasks.get_matching("hello").unwrap();
        assert_eq!(matches, vec![&"hello".to_string()]);

        // Exact match for the file task's own name still works.
        let matches = tasks.get_matching("hello.sh").unwrap();
        assert_eq!(matches, vec![&"hello.sh".to_string()]);

        // Extension-stripped fallback still applies when there is no exact match
        // (e.g. `mise run build` runs a `build.js` file task).
        let mut only_file: BTreeMap<String, String> = BTreeMap::new();
        only_file.insert("build.js".to_string(), "build.js".to_string());
        let matches = only_file.get_matching("build").unwrap();
        assert_eq!(matches, vec![&"build.js".to_string()]);
    }

    #[test]
    fn test_get_matching_prefers_exact_monorepo() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        // #10298 in monorepo form: `//pkg:hello` (toml) and `//pkg:hello.sh` (file)
        // coexist; the monorepo pattern must match only the exact task part, not
        // also the extension-stripped file task.
        let mut tasks: BTreeMap<String, String> = BTreeMap::new();
        tasks.insert("//pkg:hello".to_string(), "//pkg:hello".to_string());
        tasks.insert("//pkg:hello.sh".to_string(), "//pkg:hello.sh".to_string());

        let matches = tasks.get_matching("//pkg:hello").unwrap();
        assert_eq!(matches, vec![&"//pkg:hello".to_string()]);

        let matches = tasks.get_matching("//pkg:hello.sh").unwrap();
        assert_eq!(matches, vec![&"//pkg:hello.sh".to_string()]);

        // Extension-stripped fallback still applies in monorepo form when there is
        // no exact match (e.g. `//pkg:migrate` resolving a `migrate.sh` file task).
        let mut only_file: BTreeMap<String, String> = BTreeMap::new();
        only_file.insert(
            "//pkg:migrate.sh".to_string(),
            "//pkg:migrate.sh".to_string(),
        );
        let matches = only_file.get_matching("//pkg:migrate").unwrap();
        assert_eq!(matches, vec![&"//pkg:migrate.sh".to_string()]);
    }

    #[test]
    fn test_get_matching_trailing_ellipsis_includes_base_path() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let tasks = BTreeMap::from([
            ("//:test".to_string(), "//:test".to_string()),
            ("//apps/web:test".to_string(), "//apps/web:test".to_string()),
            (
                "//apps/web/e2e:test".to_string(),
                "//apps/web/e2e:test".to_string(),
            ),
            ("//apps/api:test".to_string(), "//apps/api:test".to_string()),
        ]);

        assert_eq!(
            tasks.get_matching("//apps/web/...:test").unwrap(),
            vec![
                &"//apps/web/e2e:test".to_string(),
                &"//apps/web:test".to_string(),
            ]
        );
        assert_eq!(
            tasks.get_matching("//...:test").unwrap(),
            vec![
                &"//:test".to_string(),
                &"//apps/api:test".to_string(),
                &"//apps/web/e2e:test".to_string(),
                &"//apps/web:test".to_string(),
            ]
        );
        assert_eq!(
            tasks.get_matching("//apps/*/...:test").unwrap(),
            vec![
                &"//apps/api:test".to_string(),
                &"//apps/web/e2e:test".to_string(),
                &"//apps/web:test".to_string(),
            ]
        );
    }

    #[test]
    fn test_get_matching_resolves_aliases() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let mut tasks: BTreeMap<String, String> = BTreeMap::new();
        tasks.insert("pr:remove".to_string(), "pr:remove".to_string());
        tasks.insert("prr".to_string(), "pr:remove".to_string());

        let matches = tasks.get_matching("prr").unwrap();
        assert_eq!(matches, vec![&"pr:remove".to_string()]);

        let matches = tasks.get_matching("pr:remove").unwrap();
        assert_eq!(matches, vec![&"pr:remove".to_string()]);
    }

    #[test]
    fn test_build_task_ref_map_prefers_names_over_aliases() {
        use std::collections::BTreeMap;

        use super::{Task, build_task_ref_map};

        // A `tests` task aliased to `test` must not shadow a task actually
        // named `test`, regardless of which config defined it (#13219).
        let test = Task {
            name: "test".to_string(),
            ..Default::default()
        };
        let tests = Task {
            name: "tests".to_string(),
            aliases: vec!["test".to_string()],
            ..Default::default()
        };
        let tasks: BTreeMap<String, Task> = [test.clone(), tests.clone()]
            .into_iter()
            .map(|t| (t.name.clone(), t))
            .collect();

        let refs = build_task_ref_map(tasks.iter());
        assert_eq!(refs.get("test").map(|t| t.name.as_str()), Some("test"));
        assert_eq!(refs.get("tests").map(|t| t.name.as_str()), Some("tests"));

        // The alias still resolves when no task claims that name.
        let only_tests: BTreeMap<String, Task> =
            [(tests.name.clone(), tests)].into_iter().collect();
        let refs = build_task_ref_map(only_tests.iter());
        assert_eq!(refs.get("test").map(|t| t.name.as_str()), Some("tests"));
    }

    #[test]
    fn test_get_matching_workspace_task_ids() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let tasks = BTreeMap::from([
            (
                "node:@scope/app#build".to_string(),
                "node:@scope/app#build".to_string(),
            ),
            (
                "node:@scope/app#test:unit".to_string(),
                "node:@scope/app#test:unit".to_string(),
            ),
        ]);

        assert!(
            tasks
                .get_matching("node:@scope/missing#build")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            tasks.get_matching("node:@scope/app#test:*").unwrap(),
            vec![&"node:@scope/app#test:unit".to_string()]
        );
    }

    #[test]
    fn test_get_matching_resolves_monorepo_aliases() {
        use std::collections::BTreeMap;

        use super::GetMatchingExt;

        let mut tasks: BTreeMap<String, String> = BTreeMap::new();
        tasks.insert("//:pr:remove".to_string(), "//:pr:remove".to_string());
        tasks.insert("//:prr".to_string(), "//:pr:remove".to_string());
        tasks.insert("prr".to_string(), "//:pr:remove".to_string());

        let matches = tasks.get_matching("//:prr").unwrap();
        assert_eq!(matches, vec![&"//:pr:remove".to_string()]);

        let matches = tasks.get_matching("prr").unwrap();
        assert_eq!(matches, vec![&"//:pr:remove".to_string()]);

        let matches = tasks.get_matching("//:pr:remove").unwrap();
        assert_eq!(matches, vec![&"//:pr:remove".to_string()]);
    }

    #[test]
    fn test_estyled_prefix_no_red_or_yellow() {
        let names = [
            "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
            "juliet", "kilo", "lima", "mike", "november", "oscar", "papa", "build", "test", "lint",
            "deploy", "clean", "start", "stop", "check",
        ];
        let red_fg = "\x1b[31m";
        let yellow_fg = "\x1b[33m";
        let bright_red = "\x1b[38;5;9m";
        let bright_yellow = "\x1b[38;5;11m";

        for name in &names {
            let task = Task {
                display_name: name.to_string(),
                ..Default::default()
            };
            let styled = task.estyled_prefix();
            assert!(
                !styled.contains(red_fg),
                "task {name:?} prefix contains red"
            );
            assert!(
                !styled.contains(yellow_fg),
                "task {name:?} prefix contains yellow"
            );
            assert!(
                !styled.contains(bright_red),
                "task {name:?} prefix contains bright red"
            );
            assert!(
                !styled.contains(bright_yellow),
                "task {name:?} prefix contains bright yellow"
            );
        }
    }

    #[test]
    fn upstream_sources_keep_leading_pattern_characters_literal() {
        use crate::task::expand_upstream_sources;

        let dirs = ["", "!pkg", "#pkg", "../lib"].map(String::from);
        let mut sources = vec!["^src/**".to_string(), "!^!draft".to_string()];

        expand_upstream_sources(&mut sources, &dirs).unwrap();

        assert_eq!(
            sources,
            [
                "src/**",
                "./!pkg/src/**",
                "./#pkg/src/**",
                "../lib/src/**",
                "!./!draft",
                "!./!pkg/!draft",
                "!./#pkg/!draft",
                "!../lib/!draft",
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn upstream_sources_cannot_cross_windows_drives() {
        use crate::task::relative_source_dir;
        use std::path::Path;

        assert_eq!(
            relative_source_dir(Path::new(r"D:\app"), Path::new(r"C:\lib")),
            None
        );
        assert_eq!(
            relative_source_dir(Path::new(r"C:\app"), Path::new(r"C:\lib")),
            Some("../lib".to_string())
        );
    }
}
