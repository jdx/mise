//! What one `mise run` invocation would do, worked out without running a task: the task calls
//! with their arguments, what links them, and the files each one declares.
//!
//! `mise tasks plan` prints it. The graph comes from the code `mise run` builds its own with,
//! so a call here is a call the run would make.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use eyre::Result;
use serde::Serialize;

use crate::config::Config;
use crate::config::env_directive::{EnvDirective, Rendered};
use crate::task::task_executor::{apply_run_entry_env, resolve_injected_tasks};
use crate::task::task_source_checker::{task_cwd, task_declared_source_paths};
use crate::task::{
    Deps, RunEntry, RunEntryExt, Task, TaskEdgeKind, TaskKey, TaskOutputs, TaskRunPhase,
    dep_has_usage_ref, parse_usage_values_for_inspection, resolve_task_pattern, task_key,
};
use crate::tera::{contains_template_syntax, get_tera_without_exec};

/// The version of the JSON `mise tasks plan --json` prints. It goes up when a field changes
/// meaning or goes away; new fields do not change it.
pub const VERSION: u32 = 1;

/// The resolved calls of an invocation and what links them.
#[derive(Debug, Serialize)]
pub struct TaskPlan {
    pub version: u32,
    /// Every config file mise loaded for the invocation.
    pub config_files: Vec<PathBuf>,
    /// The `id` of each task named on the command line.
    pub roots: Vec<usize>,
    pub tasks: Vec<PlannedTask>,
    pub edges: Vec<PlannedEdge>,
}

/// One call of a task: the task with the arguments and env this invocation gives it. A task
/// called with different arguments appears once per call.
#[derive(Debug, Serialize)]
pub struct PlannedTask {
    /// The position of the call in `tasks`, which `roots` and `edges` refer to.
    pub id: usize,
    pub name: String,
    pub args: Vec<String>,
    /// The env the call's `depends` or `run` entry sets, not the task's whole environment.
    pub env: BTreeMap<String, String>,
    pub phase: TaskRunPhase,
    /// The `task.skip` setting names the task: the run does not run it or start the tasks of
    /// its `run`, but still runs what it depends on.
    pub skipped: bool,
    pub config_source: PathBuf,
    /// The directory the task runs in, which its `sources` and `outputs` are relative to.
    pub dir: PathBuf,
    pub sources: PlannedSources,
    pub outputs: PlannedOutputs,
    /// Declarations whose value is not known before the task runs. What they would add to
    /// the plan is missing from it.
    pub unresolved: Vec<Unresolved>,
}

#[derive(Debug, Default, Serialize)]
pub struct PlannedSources {
    /// The `sources` of the task with their templates rendered.
    pub patterns: Vec<String>,
    /// The files the patterns select now, relative to `dir` where they are inside it.
    pub files: Vec<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct PlannedOutputs {
    pub kind: OutputsKind,
    /// The `outputs` of the task with their templates rendered, whether or not anything
    /// matches them yet.
    pub patterns: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputsKind {
    /// `outputs` lists files, or is not set.
    Files,
    /// `outputs = { auto = true }`: a file mise keeps in its state directory.
    Auto,
    /// The task declares that it writes no files.
    None,
}

#[derive(Debug, Serialize)]
pub struct Unresolved {
    /// The task field: `depends`, `depends_post`, `wait_for`, `sources`, `outputs` or `run`.
    pub field: &'static str,
    /// The declaration as it stands, with the templates mise could not render.
    pub value: String,
    pub reason: String,
}

/// `from` declares `to`: as a dependency, or as a task its `run` starts.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct PlannedEdge {
    pub from: usize,
    pub to: usize,
    pub kind: TaskEdgeKind,
    /// For `run`, the position of the entry in the task's `run`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<usize>,
}

/// Why a template's `exec()` fails while a plan is built.
pub const NO_COMMANDS: &str = "exec() runs a command, and `mise tasks plan` runs none";

impl TaskPlan {
    /// Plans a run of `roots`, which carry the arguments the command line gave them. With
    /// `skip_deps` (the `task.skip_depends` setting), the tasks a `run` entry names start
    /// without their dependencies, as the roots the caller resolved already do.
    pub async fn build(config: &Arc<Config>, roots: Vec<Task>, skip_deps: bool) -> Result<Self> {
        let mut plan = Self {
            version: VERSION,
            config_files: config.config_files.keys().cloned().collect(),
            roots: vec![],
            tasks: vec![],
            edges: vec![],
        };
        let mut ids: HashMap<TaskKey, usize> = HashMap::new();
        // The env each call inherited and the task it is a call of, by its id.
        let mut inherited_env: Vec<Vec<EnvDirective>> = vec![];
        let mut planned_tasks: Vec<Task> = vec![];
        // The calls reached again with another inherited env.
        let mut other_env: Vec<usize> = vec![];
        // Each graph to add: the tasks it is built for and, for the tasks of a `run` entry,
        // the call and the entry that start them, and the env of that call, which every task
        // of the graph inherits.
        let mut graphs = VecDeque::from([(roots, None, vec![])]);
        while let Some((tasks, parent, inherited)) = graphs.pop_front() {
            let deps = Deps::new_for_inspection(config, tasks).await?;
            for task in deps.all_in_creation_order() {
                let key = task_key(task);
                if let Some(&id) = ids.get(&key) {
                    if inherited_env[id] != inherited {
                        other_env.push(id);
                    }
                    continue;
                }
                let id = plan.tasks.len();
                ids.insert(key, id);
                inherited_env.push(inherited.clone());
                planned_tasks.push(task.clone());
                let task = task.derive_env(&inherited);
                let mut planned = planned_task(config, id, &task).await?;
                // A task `task.skip` names does not run, so its `run` starts nothing.
                if !planned.skipped {
                    let env: Vec<EnvDirective> = task
                        .render_env_directives()
                        .into_iter()
                        .map(|(directive, _)| directive)
                        .collect();
                    let entries =
                        run_entry_tasks(config, &task, skip_deps, &mut planned.unresolved).await?;
                    for (step, tasks) in entries {
                        graphs.push_back((tasks, Some((id, step)), env.clone()));
                    }
                }
                plan.tasks.push(planned);
            }
            for (from, to, kind) in deps.declared_edges() {
                plan.add_edge(PlannedEdge {
                    from: ids[from],
                    to: ids[to],
                    kind: *kind,
                    step: None,
                });
            }
            for root in deps.roots() {
                match parent {
                    Some((from, step)) => plan.add_edge(PlannedEdge {
                        from,
                        to: ids[root],
                        kind: TaskEdgeKind::Run,
                        step: Some(step),
                    }),
                    None => plan.roots.push(ids[root]),
                }
            }
        }
        plan.note_other_env(&planned_tasks, other_env);
        Ok(plan)
    }

    /// Marks what a second inherited env leaves uncertain. The run starts a call once, with
    /// the env of whichever task reaches it first, which the plan cannot tell, so the
    /// templated `run` entries of each call in `reached_again` were rendered with one env of
    /// several. So were those of every task its `run` starts, and of what they depend on and
    /// start in turn, since they inherit that env.
    fn note_other_env(&mut self, tasks: &[Task], reached_again: Vec<usize>) {
        // A call and whether it is below one reached again, where every edge passes the env on.
        let mut todo: Vec<(usize, bool)> =
            reached_again.into_iter().map(|id| (id, false)).collect();
        let mut seen = HashSet::new();
        while let Some((id, below)) = todo.pop() {
            if !seen.insert((id, below)) {
                continue;
            }
            note_other_env(&mut self.tasks[id], &tasks[id]);
            for edge in self.edges.iter().filter(|edge| edge.from == id) {
                let inherits = match edge.kind {
                    TaskEdgeKind::Run => true,
                    TaskEdgeKind::Depends | TaskEdgeKind::DependsPost => below,
                    TaskEdgeKind::WaitFor => false,
                };
                if inherits {
                    todo.push((edge.to, true));
                }
            }
        }
    }

    fn add_edge(&mut self, edge: PlannedEdge) {
        if !self.edges.contains(&edge) {
            self.edges.push(edge);
        }
    }
}

async fn planned_task(config: &Arc<Config>, id: usize, task: &Task) -> Result<PlannedTask> {
    let (name, args, _, phase) = task_key(task);
    let mut unresolved = vec![];
    // The graph leaves out a dependency whose `{{usage.*}}` it could not render.
    for (field, deps) in [
        ("depends", &task.depends),
        ("depends_post", &task.depends_post),
        ("wait_for", &task.wait_for),
    ] {
        for dep in deps.iter().filter(|dep| dep_has_usage_ref(dep)) {
            let value = dep.to_string();
            unresolved.push(Unresolved {
                field,
                reason: unrendered_reason(task, &value),
                value,
            });
        }
    }
    let sources = if task.sources.iter().any(|s| contains_template_syntax(s)) {
        unresolved.extend(unrendered(task, "sources", &task.sources));
        PlannedSources {
            patterns: task.sources.clone(),
            files: vec![],
        }
    } else {
        PlannedSources {
            patterns: task.sources.clone(),
            files: task_declared_source_paths(task, config).await?,
        }
    };
    let outputs = PlannedOutputs {
        kind: match &task.outputs {
            TaskOutputs::Files(_) => OutputsKind::Files,
            TaskOutputs::Auto => OutputsKind::Auto,
            TaskOutputs::NoFiles => OutputsKind::None,
        },
        patterns: task.outputs.patterns(),
    };
    unresolved.extend(unrendered(task, "outputs", &outputs.patterns));
    Ok(PlannedTask {
        id,
        name,
        args,
        env: entry_env(task),
        phase,
        skipped: task.skipped_by_setting(),
        config_source: task.config_source.clone(),
        dir: task_cwd(task, config).await?,
        sources,
        outputs,
        unresolved,
    })
}

fn unrendered(task: &Task, field: &'static str, patterns: &[String]) -> Vec<Unresolved> {
    patterns
        .iter()
        .filter(|pattern| contains_template_syntax(pattern))
        .map(|pattern| Unresolved {
            field,
            value: pattern.clone(),
            reason: unrendered_reason(task, pattern),
        })
        .collect()
}

/// Why a declaration deferred until the arguments are known is still a template: it calls
/// `exec()`, which is refused while planning, it reads `vars` or `env` of a task whose own
/// need evaluating, or it needs an argument the call does not set.
fn unrendered_reason(task: &Task, template: &str) -> String {
    let reads_task_values = template.contains("vars") || template.contains("env");
    if template.contains("exec(") {
        EXEC_REASON
    } else if reads_task_values && (!vars_are_literal(task) || literal_env(task).is_none()) {
        "it is rendered with the task's `vars` or `env`, which are resolved when the task runs"
    } else {
        "it uses an argument this call does not set"
    }
    .to_string()
}

const EXEC_REASON: &str = "it calls `exec()`, which runs a command; planning runs none";

/// Records that `task`, already planned as `planned`, is also started with another env.
fn note_other_env(planned: &mut PlannedTask, task: &Task) {
    const REASON: &str = "more than one task starts this one, each with a different environment, \
                          and the entry is rendered with that of whichever starts it first";
    if planned.skipped || task.file.is_some() {
        return;
    }
    for entry in task.run().iter().filter(|entry| entry.has_tera_template()) {
        let value = entry_text(entry);
        let noted = planned
            .unresolved
            .iter()
            .any(|u| u.field == "run" && u.value == value);
        if !noted {
            planned.unresolved.push(Unresolved {
                field: "run",
                value,
                reason: REASON.to_string(),
            });
        }
    }
}

/// The env a `depends`, `depends_post` or `run` entry set for the call. mise marks those
/// values as rendered by the declaring task, which tells them from the task's own `env`.
fn entry_env(task: &Task) -> BTreeMap<String, String> {
    task.env
        .0
        .iter()
        .filter_map(|directive| match directive {
            EnvDirective::Val(key, value, options) if options.rendered == Rendered::Templates => {
                Some((key.clone(), value.clone()))
            }
            _ => None,
        })
        .collect()
}

/// The values of `directives`, when they can be read off the declarations: each is a plain
/// `KEY = "text"`. `None` for anything mise has to evaluate (a template, a `$VAR`, a file, a
/// script), which can run commands.
fn literal_values(
    directives: impl IntoIterator<Item = EnvDirective>,
) -> Option<Vec<(String, String)>> {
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

/// The values the task's `env` adds to its environment, when no evaluation is needed.
fn literal_env(task: &Task) -> Option<Vec<(String, String)>> {
    literal_values(task.render_env_directives().into_iter().map(|(d, _)| d))
}

/// Whether the task's own `vars` are plain text. Building the template context evaluates
/// them, so it is built only when they are.
fn vars_are_literal(task: &Task) -> bool {
    let vars = task.vars.0.iter().cloned();
    let overlay = task.overlay_vars.iter().map(|(d, _)| d.clone());
    literal_values(vars.chain(overlay)).is_some()
}

/// The tasks each `{ task = "..." }` and `{ tasks = [...] }` entry of the task's `run` starts,
/// with the position of the entry. An entry whose templates cannot be rendered yet goes to
/// `unresolved` instead.
async fn run_entry_tasks(
    config: &Arc<Config>,
    task: &Task,
    skip_deps: bool,
    unresolved: &mut Vec<Unresolved>,
) -> Result<Vec<(usize, Vec<Task>)>> {
    let mut tera = None;
    let mut out = vec![];
    // A task with a `file` runs the file, not its `run`.
    if task.file.is_some() {
        return Ok(out);
    }
    for (step, raw) in task.run().iter().enumerate() {
        let rendered;
        let entry = if raw.has_tera_template() {
            // The run renders these with the task's environment. Its `env`, and the env of
            // the task whose `run` started it, are applied here only where that takes no
            // evaluation, which can run commands.
            let Some(env) = literal_env(task) else {
                unresolved.push(Unresolved {
                    field: "run",
                    value: entry_text(raw),
                    reason: "it is rendered with the task's `env`, which is resolved when the \
                             task runs"
                        .to_string(),
                });
                continue;
            };
            if !vars_are_literal(task) {
                unresolved.push(Unresolved {
                    field: "run",
                    value: entry_text(raw),
                    reason: "it is rendered with the task's `vars`, which are resolved when the \
                             task runs"
                        .to_string(),
                });
                continue;
            }
            if tera.is_none() {
                let mut ctx = task.tera_ctx_for_usage(config).await?;
                let usage = parse_usage_values_for_inspection(config, task).await?;
                if !usage.is_empty() {
                    ctx.insert("usage", &usage);
                }
                if !env.is_empty() {
                    let mut all: BTreeMap<String, String> = ctx
                        .get("env")
                        .and_then(|env| serde::Deserialize::deserialize(env.clone()).ok())
                        .unwrap_or_default();
                    all.extend(env);
                    ctx.insert("env", &all);
                }
                // Without `exec()`: planning runs no command, so an entry that calls it is
                // unresolved.
                tera = Some((get_tera_without_exec(task.config_root.as_deref()), ctx));
            }
            let (tera, ctx) = tera.as_mut().expect("set above");
            match raw.render(tera, ctx) {
                Ok(entry) => {
                    rendered = entry;
                    &rendered
                }
                Err(err) => {
                    // The engine's own message is about where else `exec()` is refused.
                    let reason = match format!("{err:#}") {
                        reason
                            if reason.contains("exec() is not available")
                                || reason.contains(NO_COMMANDS) =>
                        {
                            EXEC_REASON.to_string()
                        }
                        reason => reason,
                    };
                    unresolved.push(Unresolved {
                        field: "run",
                        value: entry_text(raw),
                        reason,
                    });
                    continue;
                }
            }
        } else {
            raw
        };
        let tasks = match entry {
            RunEntry::Script(_) | RunEntry::Parallel { .. } => continue,
            RunEntry::SingleTask {
                task: spec,
                args,
                env,
            } => {
                let spec = resolve_task_pattern(spec, Some(task));
                let args = (!args.is_empty()).then_some(args.as_slice());
                let tasks = resolve_injected_tasks(config, &[spec], args, skip_deps).await?;
                let env: Vec<_> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                apply_run_entry_env(tasks, (!env.is_empty()).then_some(env.as_slice()))?
            }
            RunEntry::TaskGroup { tasks } => {
                let specs: Vec<String> = tasks
                    .iter()
                    .map(|spec| resolve_task_pattern(spec, Some(task)))
                    .collect();
                resolve_injected_tasks(config, &specs, None, skip_deps).await?
            }
        };
        out.push((step, tasks));
    }
    Ok(out)
}

fn entry_text(entry: &RunEntry) -> String {
    match entry {
        RunEntry::SingleTask { task, args, .. } => std::iter::once(task)
            .chain(args)
            .cloned()
            .collect::<Vec<_>>()
            .join(" "),
        RunEntry::TaskGroup { tasks } => tasks.join(", "),
        RunEntry::Script(script) => script.clone(),
        RunEntry::Parallel { parallel } => parallel.join(", "),
    }
}
