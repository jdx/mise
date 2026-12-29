use crate::cmd::CmdLineRunner;
use crate::config::Config;
use crate::task::{Deps, Task};
use futures_util::stream::{FuturesUnordered, StreamExt};
use jdx_err::Result;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{Mutex, Semaphore, mpsc};
use tokio::task::JoinSet;

#[cfg(unix)]
use nix::sys::signal::SIGTERM;

pub struct SchedMsg {
    pub task: Task,
    pub deps: Arc<Mutex<Deps>>,
    pub allow_during_interruption: bool,
    /// Started by another task's run entry rather than by the dependency graph. It decides
    /// that tools are installed for it just before it starts, and that it receives no
    /// command-line secrets.
    pub injected: bool,
    /// Whether it runs under the `--jobs` slot and terminal of a locked task whose run entry
    /// started it.
    pub covered: Cover,
}

/// Whether a task runs under the `--jobs` slot and terminal of the locked task whose run
/// entry started it, instead of taking its own. A task that holds task locks keeps its slot
/// and terminal, with its locks, until it ends, so the tasks it starts use them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Cover {
    /// It takes its own slot and terminal.
    #[default]
    Own,
    /// The parent shares the terminal with other tasks, so this task may neither prompt nor
    /// take the terminal for itself.
    Shared,
    /// The parent holds the terminal for itself, so this task may use it.
    Exclusive,
}

impl Cover {
    pub fn is_covered(self) -> bool {
        self != Cover::Own
    }
}

impl SchedMsg {
    pub(crate) fn new(task: Task, deps: Arc<Mutex<Deps>>, allow_during_interruption: bool) -> Self {
        Self {
            task,
            deps,
            allow_during_interruption,
            injected: false,
            covered: Cover::Own,
        }
    }

    pub(crate) fn injected(
        task: Task,
        deps: Arc<Mutex<Deps>>,
        allow_during_interruption: bool,
        covered: Cover,
    ) -> Self {
        Self {
            injected: true,
            covered,
            ..Self::new(task, deps, allow_during_interruption)
        }
    }
}

/// Schedules and executes tasks with concurrency control
pub struct Scheduler {
    pub semaphore: Arc<Semaphore>,
    pub jset: Arc<Mutex<JoinSet<Result<()>>>>,
    pub sched_tx: Arc<mpsc::UnboundedSender<SchedMsg>>,
    pub sched_rx: Option<mpsc::UnboundedReceiver<SchedMsg>>,
    pub in_flight: Arc<AtomicUsize>,
}

/// What the scheduler needs from its caller to decide when to stop and what to
/// do with the work it drops.
///
/// These travel together rather than as loose parameters so that adding one
/// does not push `run_loop` over clippy's argument limit.
pub struct RunLoopHooks<S, I, D> {
    /// Whether the run is stopping, because a task failed or the user interrupted.
    pub should_stop: S,
    /// Whether the *user* interrupted, which is what overrides `continue_on_error`.
    pub was_interrupted: I,
    /// Called for every task the loop removes without ever spawning it. Nothing
    /// else reports those, since the completion path runs inside the job.
    pub on_task_dropped: D,
    pub continue_on_error: bool,
}

/// Remove a task the loop must not start now that the run is stopping.
///
/// Returns true when the task was dropped, so the caller must not spawn it.
/// Both receive paths go through this: they carried the same logic inline, and
/// the copy in the `select!` arm was missed when the drop callback was added.
async fn drop_while_stopping<Fut>(
    task: &Task,
    deps_for_remove: &Arc<Mutex<Deps>>,
    allow_during_interruption: bool,
    on_task_dropped: &mut impl FnMut(&Task),
    pending_jobs: &mut FuturesUnordered<Fut>,
) -> Result<bool>
where
    Fut: Future<Output = Result<()>>,
{
    let mut deps = lock_driving(deps_for_remove, pending_jobs).await?;
    // Post-dep (cleanup) tasks still run on failure, but only if their parent
    // actually started.
    if allow_during_interruption || deps.is_runnable_post_dep(task) {
        return Ok(false);
    }
    deps.remove(task);
    drop(deps);
    // Nothing else reports this task: the completion path runs inside the job,
    // which it never reaches.
    on_task_dropped(task);
    Ok(true)
}

/// Lock `mutex` while still polling `pending_jobs`.
///
/// A pending spawn future can already be queued on the same tokio mutex, and
/// tokio hands the lock to the oldest waiter. Awaiting the lock without polling
/// that future would wait forever.
async fn lock_driving<'a, T, Fut>(
    mutex: &'a Mutex<T>,
    pending_jobs: &mut FuturesUnordered<Fut>,
) -> Result<tokio::sync::MutexGuard<'a, T>>
where
    Fut: Future<Output = Result<()>>,
{
    let lock = mutex.lock();
    tokio::pin!(lock);
    loop {
        tokio::select! {
            guard = &mut lock => return Ok(guard),
            Some(result) = pending_jobs.next(), if !pending_jobs.is_empty() => result?,
        }
    }
}

impl Scheduler {
    pub fn new(jobs: usize) -> Self {
        let (sched_tx, sched_rx) = mpsc::unbounded_channel::<SchedMsg>();
        Self {
            semaphore: Arc::new(Semaphore::new(crate::jobs::normalize(jobs))),
            jset: Arc::new(Mutex::new(JoinSet::new())),
            sched_tx: Arc::new(sched_tx),
            sched_rx: Some(sched_rx),
            in_flight: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Take ownership of the receiver (can only be called once)
    pub(crate) fn take_receiver(&mut self) -> Option<mpsc::UnboundedReceiver<SchedMsg>> {
        self.sched_rx.take()
    }

    /// Wait for all spawned tasks to complete.
    ///
    /// When a task fails (or panics) and `continue_on_error` is false, send
    /// SIGTERM to every still-running task so siblings don't keep going for
    /// the duration of their natural runtime. We keep draining the JoinSet
    /// after sending the signal so the parent can exit cleanly once everyone
    /// has actually wrapped up.
    pub async fn join_all(&self, continue_on_error: bool) -> Result<()> {
        let mut killed = false;
        while let Some(result) = self.jset.lock().await.join_next().await {
            // result is Result<Result<()>, JoinError>: outer Err means the
            // task panicked, inner Err means the user's command returned
            // non-zero. Both should trigger sibling termination.
            let task_failed = match &result {
                Ok(Ok(())) => false,
                Ok(Err(_)) | Err(_) => true,
            };
            if task_failed && !continue_on_error && !killed {
                killed = true;
                #[cfg(unix)]
                CmdLineRunner::kill_unspared(SIGTERM);
                #[cfg(windows)]
                CmdLineRunner::kill_unspared();
            }
        }
        Ok(())
    }

    /// Create a spawn context
    pub fn spawn_context(&self, config: Arc<Config>) -> SpawnContext {
        SpawnContext {
            semaphore: self.semaphore.clone(),
            config,
            sched_tx: self.sched_tx.clone(),
            jset: self.jset.clone(),
            in_flight: self.in_flight.clone(),
        }
    }

    /// Get the in-flight task count
    pub(crate) fn in_flight_count(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    /// Pump dependency graph leaves into the scheduler
    ///
    /// Forwards initial leaves synchronously, then spawns an async task to forward
    /// remaining leaves as they become available. Returns a watch receiver that signals
    /// when all dependencies are complete.
    pub async fn pump_deps(&self, deps: Arc<Mutex<Deps>>) -> tokio::sync::watch::Receiver<bool> {
        let (main_done_tx, main_done_rx) = tokio::sync::watch::channel(false);
        let sched_tx = self.sched_tx.clone();
        let deps_clone = deps.clone();

        // Forward initial leaves synchronously
        {
            let mut rx = deps_clone.lock().await.subscribe();
            loop {
                match rx.try_recv() {
                    Ok(Some(task)) => {
                        trace!(
                            "main deps initial leaf: {} {}",
                            task.name,
                            task.args.join(" ")
                        );
                        let _ = sched_tx.send(SchedMsg::new(task, deps_clone.clone(), false));
                    }
                    Ok(None) => {
                        trace!("main deps initial done");
                        break;
                    }
                    Err(mpsc::error::TryRecvError::Empty) => {
                        break;
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        break;
                    }
                }
            }
        }

        // Forward remaining leaves asynchronously
        tokio::spawn(async move {
            let mut rx = deps_clone.lock().await.subscribe();
            while let Some(msg) = rx.recv().await {
                match msg {
                    Some(task) => {
                        trace!(
                            "main deps leaf scheduled: {} {}",
                            task.name,
                            task.args.join(" ")
                        );
                        let _ = sched_tx.send(SchedMsg::new(task, deps_clone.clone(), false));
                    }
                    None => {
                        trace!("main deps completed");
                        let _ = main_done_tx.send(true);
                        break;
                    }
                }
            }
        });

        main_done_rx
    }

    /// Run the scheduler loop, draining tasks and spawning them via the callback
    ///
    /// The loop continues until:
    /// - main_done signal is received AND
    /// - no tasks are in-flight AND
    /// - no tasks were recently drained
    ///
    /// Or if should_stop returns true (for early exit due to failures or interruption).
    /// An interruption always stops new work, even in continue-on-error mode.
    pub async fn run_loop<F, Fut, S, I, D>(
        &mut self,
        main_done_rx: &mut tokio::sync::watch::Receiver<bool>,
        main_deps: Arc<Mutex<Deps>>,
        hooks: RunLoopHooks<S, I, D>,
        mut spawn_job: F,
    ) -> Result<()>
    where
        F: FnMut(Task, Arc<Mutex<Deps>>, bool, bool, Cover) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
        S: Fn() -> bool,
        I: Fn() -> bool,
        D: FnMut(&Task),
    {
        let RunLoopHooks {
            should_stop,
            was_interrupted,
            mut on_task_dropped,
            continue_on_error,
        } = hooks;
        let mut sched_rx = self.take_receiver().expect("receiver already taken");
        let mut pending_jobs = FuturesUnordered::new();
        let mut stop_cleanup_done = false;
        // The sender is dropped once the main graph empties; a closed watch
        // would make `changed()` ready on every turn.
        let mut main_done_open = true;

        loop {
            // Drain ready tasks without awaiting
            let mut drained_any = false;
            loop {
                match sched_rx.try_recv() {
                    Ok(SchedMsg {
                        task,
                        deps: deps_for_remove,
                        allow_during_interruption,
                        injected,
                        covered,
                    }) => {
                        drained_any = true;
                        trace!("scheduler received: {} {}", task.name, task.args.join(" "));
                        if should_stop() && (!continue_on_error || was_interrupted()) {
                            let dropped = drop_while_stopping(
                                &task,
                                &deps_for_remove,
                                allow_during_interruption,
                                &mut on_task_dropped,
                                &mut pending_jobs,
                            )
                            .await?;
                            if dropped {
                                continue;
                            }
                        }
                        pending_jobs.push(spawn_job(
                            task,
                            deps_for_remove,
                            allow_during_interruption,
                            injected,
                            covered,
                        ));
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => break,
                }
            }

            // Check if we should stop early due to failure or interruption
            // (run cleanup only once).
            if should_stop() && (!continue_on_error || was_interrupted()) && !stop_cleanup_done {
                stop_cleanup_done = true;
                trace!("scheduler: stopping early, cleaning up non-post-dep tasks");
                // Drop the tasks that never started, except the cleanup chains
                // of tasks that did, at any depth. Use batch removal so
                // intermediate emit_leaves calls don't schedule post-deps of
                // never-started tasks.
                //
                // A task already executing stays until it ends and removes
                // itself, like any task. Removing it here would release its own
                // cleanup while it still runs: an orchestrator whose `run` entry
                // is still waiting on that entry's owed cleanup, say.
                let mut deps = lock_driving(&main_deps, &mut pending_jobs).await?;
                let never_started: Vec<Task> = deps
                    .all()
                    .filter(|t| !deps.has_executed(t) && !deps.is_owed_as_cleanup(t))
                    .cloned()
                    .collect();
                for task in &never_started {
                    on_task_dropped(task);
                }
                deps.remove_batch(&never_started);
                drop(deps);
                // Don't break, even when that emptied the graph: a task still
                // running, or the cleanup owed to it, ends through the loop.
                // The drain check below exits once nothing runs.
            }

            // Exit if main deps finished and nothing is running/queued
            if *main_done_rx.borrow()
                && self.in_flight_count() == 0
                && pending_jobs.is_empty()
                && !drained_any
            {
                trace!("scheduler drain complete; exiting loop");
                break;
            }

            // Await either new work or main_done change
            tokio::select! {
                result = pending_jobs.next(), if !pending_jobs.is_empty() => {
                    if let Some(result) = result {
                        result?;
                    }
                }
                m = sched_rx.recv() => {
                    if let Some(SchedMsg {
                        task,
                        deps: deps_for_remove,
                        allow_during_interruption,
                        injected,
                        covered,
                    }) = m {
                        trace!("scheduler received: {} {}", task.name, task.args.join(" "));
                        if should_stop() && (!continue_on_error || was_interrupted()) {
                            let dropped = drop_while_stopping(
                                &task,
                                &deps_for_remove,
                                allow_during_interruption,
                                &mut on_task_dropped,
                            &mut pending_jobs,
                            )
                            .await?;
                            if dropped {
                                continue;
                            }
                        }
                        pending_jobs.push(spawn_job(
                            task,
                            deps_for_remove,
                            allow_during_interruption,
                            injected,
                            covered,
                        ));
                    } else {
                        // channel closed; rely on main_done/in_flight to exit soon
                    }
                }
                changed = main_done_rx.changed(), if main_done_open => {
                    main_done_open = changed.is_ok();
                    trace!("main_done changed: {}", *main_done_rx.borrow());
                }
                // Nothing announces the last in-flight task's end, so check the
                // drain condition again on a short tick once the graph is done.
                _ = tokio::time::sleep(std::time::Duration::from_millis(10)), if !main_done_open => {}
            }
        }

        Ok(())
    }
}

/// Context passed to spawned tasks
#[derive(Clone)]
pub struct SpawnContext {
    pub semaphore: Arc<Semaphore>,
    pub config: Arc<Config>,
    pub sched_tx: Arc<mpsc::UnboundedSender<SchedMsg>>,
    pub jset: Arc<Mutex<JoinSet<Result<()>>>>,
    pub in_flight: Arc<AtomicUsize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scheduler_new() {
        let scheduler = Scheduler::new(4);
        // Verify basic initialization
        assert_eq!(
            scheduler.in_flight_count(),
            0,
            "in_flight should start at 0"
        );
    }

    /// A pending job already queued on the mutex gets the lock first (tokio's
    /// mutex is fair), so the loop body must keep polling it while it waits.
    #[tokio::test]
    async fn test_lock_driving_polls_queued_job() {
        use futures_util::FutureExt;
        let mutex = Arc::new(Mutex::new(()));
        let held = mutex.lock().await;
        let mut pending_jobs = FuturesUnordered::new();
        let job_mutex = mutex.clone();
        pending_jobs.push(async move {
            drop(job_mutex.lock().await);
            Ok::<(), jdx_err::Report>(())
        });
        // Poll once so the job is queued on the mutex ahead of the loop body.
        assert!(pending_jobs.next().now_or_never().is_none());
        drop(held);
        let guard = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lock_driving(&mutex, &mut pending_jobs),
        )
        .await
        .expect("lock_driving deadlocked")
        .unwrap();
        drop(guard);
    }

    #[tokio::test]
    async fn test_spawn_context_clone() {
        let scheduler = Scheduler::new(4);
        let config = Config::get().await.unwrap();
        let ctx = scheduler.spawn_context(config.clone());
        let ctx2 = ctx.clone();
        // Verify cloning works
        assert!(Arc::ptr_eq(&ctx.config, &ctx2.config));
    }

    #[tokio::test]
    async fn test_scheduler_receiver_take() {
        let mut scheduler = Scheduler::new(4);
        let rx = scheduler.take_receiver();
        assert!(rx.is_some(), "should be able to take receiver once");
        let rx2 = scheduler.take_receiver();
        assert!(rx2.is_none(), "should not be able to take receiver twice");
    }
}
