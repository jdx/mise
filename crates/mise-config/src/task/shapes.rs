//! The declaration types behind the schema for the task fields that accept several shapes: a
//! string or a list, a name or a table, and the like.
//!
//! [`TaskDecl`](super::TaskDecl) and [`TaskConfig`](super::TaskConfig) keep the runtime type of
//! each of these fields and take their schema from the type here, through `schemars(with = ..)`.
//! Nothing parses into these types: they describe what the parsers in `super` accept, and
//! `schema_matches_parser` checks every config in the docs and the e2e tests against both. The
//! doc comments are the descriptions in `schema/mise.json`; notes for Rust readers go in plain
//! comments.

use std::collections::BTreeMap;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};

use crate::schema::{EnvVarValue, refs};

// A task, or a template, may name its aliases as one string or a list of them.
#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum TaskAlias {
    /// alias for this task
    One(String),
    /// alias for this task
    Many(Vec<TaskAliasName>),
}

/// alias for this task
#[derive(JsonSchema)]
pub struct TaskAliasName(pub String);

// A task, or a template, may name its tags as one string or a list of them.
#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum TaskTags {
    /// what kind of task this is, such as `test` or `lint`; `mise run --tag` and `mise tasks ls --tag` select tasks by it
    One(String),
    /// what kind of task this is, such as `test`, `lint` or `slow`; `mise run --tag` and `mise tasks ls --tag` select tasks by them
    Many(Vec<TaskTagName>),
}

/// a tag, such as `test`, `lint` or `slow`
#[derive(JsonSchema)]
pub struct TaskTagName(pub String);

/// resources this task holds while its commands run, so runs that need the same one wait their turn
#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum TaskLockDecl {
    /// `true` lets one run of this task at a time across every worktree of its repository; `false` takes no lock
    Task(bool),
    /// a lock shared by every task on this machine that names it
    One(TaskLockEntry),
    /// locks shared by every task on this machine that names them, taken in sorted order
    Many(Vec<TaskLockEntry>),
}

/// a lock shared by every task on this machine that names it
#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum TaskLockEntry {
    /// a lock name shared by every task on this machine that names it; the task holds one of its slots
    Name(TaskLockName),
    /// a lock shared by every task on this machine that names it, of which the task holds `count` slots
    Table(TaskLockTable),
}

/// a lock name shared by every task on this machine that names it
#[derive(JsonSchema)]
#[schemars(extend("pattern" = "^(?![^,]*:\\d+$)[^,]*\\S[^,]*$"))]
pub struct TaskLockName(pub String);

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = crate::schema::unevaluated)]
pub struct TaskLockTable {
    /// a lock name shared by every task on this machine that names it
    pub name: TaskLockName,
    /// how many of the lock's slots the task holds while it runs; `task.lock_pools` sets how many slots the lock has, one unless it says more, and a count above that is lowered to it
    #[schemars(range(min = 1))]
    pub count: Option<u32>,
    /// take the lock only on a machine whose `task.lock_pools` declares this name, so a project can join a pool where one exists without serializing runs where none does; the default is to take it everywhere
    pub if_pool: Option<bool>,
}

/// prompt to answer before this task's own command runs, after its dependencies
#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum TaskConfirmDecl {
    /// confirmation message before running this task
    Message(String),
    /// confirmation message before running this task with optional default value and custom answer labels
    Table(TaskConfirmTable),
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = crate::schema::unevaluated)]
pub struct TaskConfirmTable {
    /// confirmation message before running this task
    pub message: String,
    /// default value for confirmation (yes/no/true/false)
    #[schemars(extend("enum" = ["yes", "no", "y", "n", "true", "false"]))]
    pub default: Option<String>,
    /// custom label for the affirmative answer
    pub yes: Option<String>,
    /// custom label for the negative answer
    pub no: Option<String>,
}

// `depends`, `depends_post` and `wait_for` take the same shapes and say what they are for.
macro_rules! task_dependencies {
    ($name:ident, $doc:literal, $what:literal) => {
        #[doc = $doc]
        #[derive(JsonSchema)]
        #[serde(untagged)]
        #[schemars(transform = crate::schema::one_of)]
        pub enum $name {
            #[doc = $what]
            One(String),
            #[doc = $what]
            Many(#[schemars(schema_with = "dependency_items")] ()),
            Table(#[schemars(schema_with = "refs::task_dependency_table")] ()),
        }
    };
}

task_dependencies!(
    TaskDepends,
    "tasks that must finish before this task runs",
    "task with args to run before this task"
);
task_dependencies!(
    TaskDependsPost,
    "tasks to run after this task finishes",
    "task with args to run after this task"
);
task_dependencies!(
    TaskWaitFor,
    "tasks to wait for if they are already scheduled, without adding them to the run",
    "task with args to wait for completion first"
);

fn dependency_items(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type": "array", "items": {"$ref": "#/$defs/task_dependency_item"}})
}

/// task name and args
#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum TaskDependencyItem {
    One(String),
    Args(#[schemars(length(min = 1))] Vec<String>),
    Table(#[schemars(schema_with = "refs::task_dependency_table")] ()),
}

/// A dependency table needs a `task`, or a `tag` that is not an empty list; the parser rejects
/// anything else.
fn needs_a_selector(schema: &mut Schema) {
    crate::schema::unevaluated(schema);
    schema.insert(
        "anyOf".into(),
        serde_json::json!([
            {"required": ["task"]},
            {
                "required": ["tag"],
                "properties": {"tag": {"anyOf": [{"type": "string"}, {"type": "array", "minItems": 1}]}}
            }
        ]),
    );
}

/// task dependency with args, env, and optional flag
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = needs_a_selector)]
pub struct TaskDependencyTable {
    /// task name, alias, or pattern; needed unless `tag` is set
    pub task: Option<String>,
    /// select the tasks that have this tag, or any of these tags; with `task`, only the tasks it matches that have one
    pub tag: Option<TaskTags>,
    /// arguments to pass to the task
    pub args: Option<Vec<String>>,
    /// environment variables to set for this dependency only
    pub env: Option<BTreeMap<String, EnvVarValue>>,
    /// do not fail when the task name or pattern has no matches
    pub optional: Option<bool>,
}

/// project daemons that must be running and ready before this task runs
#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(
    transform = crate::schema::one_of,
    transform = crate::experimental::DAEMONS.labels()
)]
pub enum TaskDaemonsDecl {
    /// true requires every daemon declared in [daemons]
    All(bool),
    /// a daemon declared in [daemons]
    One(crate::task::TaskDaemon),
    /// daemons declared in [daemons]
    Many(Vec<crate::task::TaskDaemon>),
}

/// files or directories this task creates; compared with `sources` to skip the task when it is up to date
#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum TaskOutputsDecl {
    /// files created by this task (entries starting with `!` are excluded; use `\!` to escape a literal `!` prefix)
    Many(Vec<TaskOutputPattern>),
    /// glob pattern or path to files created by this task (entries starting with `!` are excluded)
    One(String),
    Auto(TaskOutputsAuto),
}

/// glob pattern or path to files created by this task (entries starting with `!` are excluded)
#[derive(JsonSchema)]
pub struct TaskOutputPattern(pub String);

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = crate::schema::unevaluated)]
pub struct TaskOutputsAuto {
    /// automatically touch an internal tracked file instead of specifying outputs; `false` is the same as leaving `outputs` unset
    pub auto: bool,
}

/// files this task reads; mise skips the task when none changed since its outputs were written
#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum TaskSourcesDecl {
    /// files that this task depends on (entries starting with `!` are excluded; use `\!` to escape a literal `!` prefix)
    Many(Vec<TaskSourcePattern>),
    /// glob pattern or path to files that this task depends on (entries starting with `!` are excluded)
    One(String),
}

/// glob pattern or path to files that this task depends on (entries starting with `!` are excluded)
#[derive(JsonSchema)]
pub struct TaskSourcePattern(pub String);

/// files `mise run --shard` splits between shards; each shard's task gets its share in `MISE_SHARD_FILES`
#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(
    transform = crate::schema::one_of,
    transform = crate::experimental::TASK_SHARD.labels()
)]
pub enum TaskShardDecl {
    /// files to split between shards, matched like `sources` (entries starting with `!` are excluded)
    Many(Vec<TaskShardPattern>),
    /// glob pattern or path to files to split between shards
    One(String),
}

/// glob pattern or path to files to split between shards (entries starting with `!` are excluded)
#[derive(JsonSchema)]
pub struct TaskShardPattern(pub String);

/// local artifact cache for declared task outputs
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(
    transform = crate::schema::unevaluated,
    transform = crate::experimental::TASK_CACHE.labels()
)]
pub struct TaskCacheDecl {
    /// store and restore task outputs from the local mise cache
    #[schemars(extend("default" = false))]
    pub enabled: Option<bool>,
    /// report project files read or written outside declared cache sources and outputs. Needs Linux and strace: elsewhere mise warns and runs the task without auditing. A task that is raw or interactive, or that receives secrets, is not audited either
    #[schemars(extend("default" = false))]
    pub audit: Option<bool>,
    /// run the task in a sandbox that allows reading its sources and writing its outputs, and blocks the network and undeclared environment variables (enforced on Linux)
    #[schemars(extend("default" = false))]
    pub sandbox: Option<bool>,
    /// ambient environment variable names whose values affect the cache key
    pub env: Option<Vec<String>>,
    /// commands whose stdout and stderr affect the cache key
    pub command_inputs: Option<Vec<String>>,
}

/// default local artifact cache configuration for eligible tasks with sources and explicit outputs
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(
    transform = crate::schema::unevaluated,
    transform = crate::experimental::TASK_CACHE.labels()
)]
pub struct TaskConfigCacheDecl {
    /// store and restore eligible task outputs from the local mise cache
    #[schemars(extend("default" = false))]
    pub enabled: Option<bool>,
    /// report project files read or written outside declared cache sources and outputs. Needs Linux and strace: elsewhere mise warns and runs the task without auditing. A task that is raw or interactive, or that receives secrets, is not audited either
    #[schemars(extend("default" = false))]
    pub audit: Option<bool>,
    /// run eligible tasks in a sandbox that allows reading their sources and writing their outputs, and blocks the network and undeclared environment variables (enforced on Linux)
    #[schemars(extend("default" = false))]
    pub sandbox: Option<bool>,
    /// ambient environment variable names whose values affect eligible task cache keys
    pub env: Option<Vec<String>>,
    /// commands whose stdout and stderr affect eligible task cache keys
    pub command_inputs: Option<Vec<String>>,
}

/// source patterns in this group, relative to the config root; may reference other groups with @group:<name>
#[derive(JsonSchema)]
pub struct TaskInputGroup(pub Vec<String>);

/// deprecated no-op; use mbx for Rust action caching instead: https://mr-boxington.jdx.dev/getting-started
#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of, extend("deprecated" = true))]
pub enum RustCacheDecl {
    Enabled(bool),
    Table(RustCacheTable),
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = crate::schema::unevaluated)]
pub struct RustCacheTable {
    /// deprecated no-op
    #[schemars(extend("default" = true, "deprecated" = true))]
    pub enabled: Option<bool>,
    /// deprecated no-op
    #[schemars(extend("default" = false, "deprecated" = true))]
    pub verify: Option<bool>,
}

/// output style for this task (prefix, interleave, keep-order, replacing, summary, timed, quiet, silent). Independent of the quiet/silent verbosity fields.
#[derive(JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum TaskOutputDecl {
    Prefix,
    Interleave,
    KeepOrder,
    Replacing,
    Summary,
    Timed,
    Quiet,
    Silent,
}

/// suppress all output for this task
#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum SilentDecl {
    All(bool),
    Stream(SilentStream),
}

#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SilentStream {
    Stdout,
    Stderr,
}

// `run` and `run_windows`: one entry or a list of them.
#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum TaskRunDecl {
    One(#[schemars(schema_with = "refs::task_run_entry")] ()),
    Many(#[schemars(schema_with = "run_entries")] ()),
}

fn run_entries(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type": "array", "items": {"$ref": "#/$defs/task_run_entry"}})
}

#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum TaskRunEntry {
    /// script to run
    Script(String),
    Task(TaskRunSingle),
    Group(TaskRunGroup),
    Parallel(TaskRunParallel),
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = crate::schema::unevaluated)]
pub struct TaskRunSingle {
    /// single task name to run
    pub task: String,
    /// arguments to pass to the task
    pub args: Option<Vec<String>>,
    /// environment variables to set for the task
    pub env: Option<BTreeMap<String, EnvVarValue>>,
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = crate::schema::unevaluated)]
pub struct TaskRunGroup {
    /// parallel task group to run
    pub tasks: Vec<TaskNameAndArgs>,
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = crate::schema::unevaluated)]
pub struct TaskRunParallel {
    /// scripts to run in parallel, each in the task's own environment
    pub parallel: Vec<String>,
}

/// task name and args
#[derive(JsonSchema)]
pub struct TaskNameAndArgs(pub String);

/// Secret keys this task receives when it starts, e.g. ["DEPLOY_KEY"]. Dependencies do not inherit them. See `mise secrets ls`.
#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(
    transform = crate::schema::one_of,
    transform = crate::experimental::SECRETS.labels()
)]
pub enum TaskSecretsDecl {
    One(#[schemars(regex(pattern = r"^[A-Za-z_][A-Za-z0-9_]*$"))] String),
    Many(Vec<TaskSecretKey>),
}

#[derive(JsonSchema)]
pub struct TaskSecretKey(#[schemars(regex(pattern = r"^[A-Za-z_][A-Za-z0-9_]*$"))] pub String);

/// options used by `mise watch` for this task
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = crate::schema::unevaluated)]
pub struct TaskWatchDecl {
    /// do not load VCS ignore files such as `.gitignore` when watching this task
    #[schemars(extend("default" = false))]
    pub no_vcs_ignore: Option<bool>,
}

/// files/directories to include searching for tasks. Can be local paths, git repository URLs using git:: prefix (e.g., git::https://github.com/org/repo.git//path?ref=branch), OCI artifacts using oci:: prefix (e.g., oci::ghcr.io/org/tasks:1.0.0), or zip archives using zip:: prefix (e.g., zip::https://example.com/tasks.zip)
#[derive(JsonSchema)]
pub struct TaskIncludes(pub Vec<TaskInclude>);

/// file/directory root to include in task execution. Supports local paths, git URLs (git::https://github.com/org/repo.git//path?ref=branch), OCI artifacts (oci::ghcr.io/org/tasks:1.0.0), and zip archives (zip::https://example.com/tasks.zip)
#[derive(JsonSchema)]
pub struct TaskInclude(pub String);
