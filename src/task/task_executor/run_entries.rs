use crate::config::Config;
use crate::config::env_directive::{EnvDirective, Rendered};
use crate::task::RunEntryExt;
use crate::task::TaskCompletionState;
use crate::task::TaskRunPhase;
use crate::task::task_cache_sandbox::{self, SandboxUse};
use crate::task::task_helpers::task_gets_keep_order_slot;
use crate::task::task_list::split_task_spec;
use crate::task::task_lock;
use crate::task::task_output::TaskOutput;
use crate::task::task_scheduler::{Cover, SchedMsg};
use crate::task::task_sources::TaskOutputsExt;
use crate::task::{Deps, GetMatchingExt, Task};
use indexmap::IndexMap;
use jdx_err::{Result, ensure, err};
use std::collections::{BTreeMap, HashSet};
use std::iter::once;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::sync::{mpsc, oneshot};

use super::shard::shard_slice_from_env;
use super::{TaskExecutor, TaskRunEntriesContext, acquire_runtime_lock};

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

impl TaskExecutor {
    pub(super) async fn exec_task_run_entries(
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
                        // A later entry may start a task that reads what this one wrote.
                        self.context_builder.note_env_change();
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
                        crate::task::task_source_checker::source_baseline(task, config)
                            .await
                            .ok()
                            .flatten()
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
        // Boxed to keep it out of the future of every task run: this is where the stack of a
        // nested run is deepest.
        let sub_deps = Box::pin(Deps::new_pruned(config, to_run, completion_state)).await?;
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
        // These can run at the same time, as the tasks of the run's own graph.
        #[cfg(nix_store)]
        if sub_deps.all().nth(1).is_some() {
            crate::backend::nix_flake::share_terminal();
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
            let activity_parent = mise_ui::activity::current_id();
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
                                activity_parent.clone(),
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
                                activity_parent.clone(),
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
                    return Err(err!(e));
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
}
