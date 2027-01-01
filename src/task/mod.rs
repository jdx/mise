use crate::config::config_file::mise_toml::EnvList;
use crate::config::env_directive::EnvDirective;
use crate::config::{self, Config, SettingsExt};
use crate::tera::{contains_template_syntax, get_tera, render_str};
use crate::ui::tree::TreeItem;
use crate::{dirs, env, file};
use console::{measure_text_width, truncate_str};
use indexmap::IndexMap;
use itertools::Itertools;
use jdx_err::{Result, WrapErr};
use petgraph::prelude::*;
use serde::Serialize;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt::{Debug, Display, Formatter};
use std::hash::{Hash, Hasher};
use std::iter::once;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::{fmt, path};

/// Type alias for tracking failed tasks with their exit codes
pub(crate) type FailedTasks = Arc<std::sync::Mutex<Vec<(Task, Option<i32>)>>>;

pub mod builtin_shell;
mod decl;
pub mod declared_tools;
mod depends;
mod deps;
mod file_task;
mod late_env;
mod matching;
mod render;
pub mod run_report;
pub mod task_affected;
pub mod task_cache;
mod task_cache_audit;
pub(crate) mod task_cache_sandbox;
mod task_cache_store;
pub(crate) mod task_confirm;
pub mod task_context_builder;
mod task_dep;
mod task_env;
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
mod tool_value;
mod trust;
mod upstream_sources;
mod usage_script;
mod usage_spec;
// Some graph traversal APIs are currently consumed only by tests and follow-up
// workspace-task features.
#[allow(dead_code)]
pub mod workspace;

pub(crate) use decl::TaskBoolSources;
use file_task::name_from_path;
pub(crate) use file_task::{
    file_declares_secrets, file_has_decoded_template, file_may_declare_packages,
    header_declares_secrets, header_has_decoded_template,
};
pub use matching::{
    GetMatchingExt, TaskMapEntry, build_task_ref_map, extract_monorepo_path, resolve_task_pattern,
};
pub(crate) use matching::{split_monorepo_name, strip_extension, strip_task_name_extension};
use render::in_task_template_scope;
pub(crate) use render::{
    RunEntryExt, TaskTemplateExtras, exec_was_refused, tera_template_has_usage_ref,
};
pub(crate) use task_cache::TaskCacheOutput;
pub use task_cache::{TaskArtifactCache, TaskCacheConfig, TaskCacheMode};
pub(crate) use task_cache_audit::TaskCacheAudit;
pub(crate) use task_confirm::TaskConfirm;
pub(crate) use task_env::{
    clear_usage_env, env_contains_key, is_usage_env_key, literal_directive_values, reset,
};
pub use task_load_context::{TaskLoadContext, expand_colon_task_syntax, is_workspace_project_task};
pub(crate) use task_load_context::{expand_colon_task_syntax_in, monorepo_scope};
pub use task_output::{TaskOutput, TaskOutputExt};
pub use task_script_parser::{has_any_args_defined, has_any_usage_spec};
pub use task_source_gitignore::is_gitignore_entry;
pub(crate) use task_template::TaskTemplate;
pub(crate) use tool_value::TaskToolValueExt;
pub(crate) use upstream_sources::UpstreamSources;
pub use usage_script::usage_command_for_args;
pub(crate) use usage_script::{TaskScript, parse_task_usage_field};
pub(crate) use usage_spec::parse_usage_values_for_run_entries;
pub use usage_spec::{
    parse_usage_values_for_inspection, parse_usage_values_from_task, remove_spec_commands,
};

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
    pub(crate) source_baseline: Option<task_source_checker::SourceBaseline>,
    /// What `--secrets` or `--secrets-all` granted the task. The script is part of the task,
    /// so it receives the same grant, which its generated name would not find.
    pub cli_grant: Option<crate::secrets::SecretGrant>,
    /// Under `mise run --shard`, the slice the task chose. The script runs that slice rather
    /// than looking for the files again. Behind an `Arc`, as every `Task` carries this field.
    pub shard_slice: Option<Arc<(task_shard::Shard, Vec<String>)>>,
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
use crate::file::display_path;
use crate::ui::style;
pub(crate) use deps::task_key;
pub use deps::{
    Deps, TaskCompletionState, TaskCycleError, TaskDependencyState, TaskEdgeKind, TaskKey,
};
use task_dep::TaskDep;
use task_sources::TaskOutputs;
pub use task_sources::{RawOutputTemplates, TaskOutputsExt};

pub use mise_config::task::{
    NamedLock, RunEntry, Silent, TaskDaemons, TaskDecl, TaskLock, TaskRustCacheConfig,
    TaskToolValue, TaskToolValueMap, TaskWatchOptions,
};

#[derive(Debug, Default, Clone)]
pub(crate) struct EnvSelection {
    /// Environments whose config files give the task its env, vars and tools.
    mise_env: Option<String>,
    /// `dir` as written, when rendering replaced it
    raw_dir: Option<Box<str>>,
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
    /// The entries of `aliases` that are this task's own name with its project path shortened by
    /// `[monorepo.path_aliases]`. A file task answers to these without its script extension, as
    /// it does to its name. A slice, not a `Vec`, to keep `Task` small (see `parallel_parent`).
    pub(crate) path_alias_names: Box<[String]>,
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
    /// The config that supplied the effective remote include list.
    pub(crate) remote_include_config: Option<PathBuf>,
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
    pub(crate) bool_sources: TaskBoolSources,
    pub dir: Option<String>,
    /// `dir` is the output of a template render, not a template.
    ///
    /// `dir` is rendered once, when the task loads. What that pass substitutes (`{{ cwd }}`, an
    /// env value, `exec()` output) is data: a path that contains `{{ ... }}` is still a path, and
    /// rendering it again would run an `exec()` that came in as a directory name. Unset while
    /// `dir` is as written, which includes a template that failed to render.
    pub(crate) dir_rendered: bool,
    /// `mise_env` and what goes with it, which few tasks have. Boxed like `parallel_parent`,
    /// for the same reason.
    pub(crate) env_selection: Option<Box<EnvSelection>>,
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
    /// What the templates in the options of `tools` render another way for another platform,
    /// by tool. For `mise lock`.
    pub(crate) platform_tool_options:
        BTreeMap<String, Arc<crate::toolset::platform_options::PlatformOptions>>,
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
    pub packages: IndexMap<String, String>,
    /// Leading entries supplied by the workspace default, before explicit requirements.
    pub(crate) default_package_count: usize,
    /// The local TOML overlay that contributes packages to a file task.
    pub(crate) package_overlay_path: Option<PathBuf>,
    /// Named environment contributing package requirements through an overlay.
    pub(crate) package_environment: Option<String>,
    /// The package lock owner before fetching replaced a TOML task with a script.
    pub(crate) remote_package_owner: Option<PathBuf>,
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
    /// Digest of the script or included TOML bytes used for task discovery.
    pub(crate) declaration_hash: Option<blake3::Hash>,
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

    /// The local declaration read by discovery, independent of any remote
    /// command a TOML task may reference.
    pub fn declaration_snapshot(&self) -> Option<(&PathBuf, blake3::Hash)> {
        self.declaration_hash
            .map(|hash| (&self.config_source, hash))
    }

    pub fn config_sources(&self) -> Vec<&Path> {
        once(self.config_source.as_path())
            .chain(self.additional_config_sources.iter().map(PathBuf::as_path))
            .collect()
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
    /// A file task drops a known script extension ([`SCRIPT_EXTENSIONS`](matching::SCRIPT_EXTENSIONS)), so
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

    /// True when the `task.skip` setting names this task. A parallel script is part of its task,
    /// not a configured task, so a skipped task that shares its generated name does not skip it.
    pub fn skipped_by_setting(&self) -> bool {
        self.run_phase != TaskRunPhase::Script
            && config::Settings::get().task.skip.contains(&self.name)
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

    /// `mise_env`, when it names something.
    pub(crate) fn mise_env(&self) -> Option<&str> {
        // `,` names nothing, like an empty value
        self.mise_env_as_written()
            .filter(|names| names.split(',').any(|name| !name.trim().is_empty()))
    }

    pub fn mise_env_as_written(&self) -> Option<&str> {
        self.env_selection.as_ref()?.mise_env.as_deref()
    }

    pub(crate) fn set_mise_env(&mut self, mise_env: Option<String>) {
        if mise_env.is_some() || self.env_selection.is_some() {
            self.env_selection.get_or_insert_default().mise_env = mise_env;
        }
    }

    pub(crate) fn set_raw_dir(&mut self, raw_dir: Option<Box<str>>) {
        if raw_dir.is_some() || self.env_selection.is_some() {
            self.env_selection.get_or_insert_default().raw_dir = raw_dir;
        }
    }

    pub(crate) fn take_raw_dir(&mut self) -> Option<Box<str>> {
        self.env_selection.as_mut()?.raw_dir.take()
    }

    /// The environments this task's `mise_env` selects in place of the invocation's.
    pub(crate) fn environments(&self) -> Option<crate::env::TaskEnvironments> {
        self.mise_env().map(crate::env::TaskEnvironments::new)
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

    pub(crate) fn shell(&self) -> jdx_err::Result<Option<Vec<String>>> {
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
            path_alias_names: Box::default(),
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
            remote_include_config: None,
            late_secret_env: vec![],
            depends_post: vec![],
            wait_for: vec![],
            env: Default::default(),
            vars: Default::default(),
            inherited_env: Default::default(),
            overlay_env: vec![],
            overlay_vars: vec![],
            bool_sources: Default::default(),
            dir: None,
            dir_rendered: false,
            env_selection: None,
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
            platform_tool_options: BTreeMap::new(),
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
            declaration_hash: None,
            package_root: None,
            is_toml_include: false,
            name_from_file: false,
            config_precedence: usize::MAX,
            quiet: false,
            tools: Default::default(),
            packages: Default::default(),
            default_package_count: 0,
            package_overlay_path: None,
            package_environment: None,
            remote_package_owner: None,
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use std::path::PathBuf;

    use crate::config::Config;
    use crate::task::Task;

    use pretty_assertions::assert_eq;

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
    fn secrets_remote_source_covers_includes() {
        let t = Task {
            remote_include: Some("git::https://x/y.git//t".into()),
            ..Default::default()
        };
        assert!(t.secrets_remote_source().is_some());
        assert!(!t.is_remote());
        assert!(Task::default().secrets_remote_source().is_none());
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
}
