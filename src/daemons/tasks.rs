//! Starting the daemons a task or a command wrapper declares with `daemons = [...]`.
//!
//! This replaces hand-written prerequisite tasks that start a background
//! process and then poll it: pitchfork owns both the process and the readiness
//! check, so `pitchfork start` returns only once every requested daemon reports
//! ready.

use super::glue::DaemonSetExt;
use super::{DaemonSet, runtime};
use crate::config::{Config, Settings, SettingsExt};
use crate::task::{Task, TaskDaemons};
use crate::ui::ctrlc;
use indexmap::{IndexMap, IndexSet};
use jdx_err::{Result, bail};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Whether a task asks for any daemon. `false` and an empty list ask for none,
/// so such a task never touches daemon configuration and must not be judged
/// against it.
pub fn declares_daemons(task: &Task) -> bool {
    task.daemons.as_ref().is_some_and(asks_for_daemons)
}

fn asks_for_daemons(daemons: &TaskDaemons) -> bool {
    match daemons {
        TaskDaemons::All(all) => *all,
        TaskDaemons::Names(names) => !names.is_empty(),
        TaskDaemons::One(_) => true,
    }
}

/// The daemons a task or a command wrapper requires.
pub(crate) struct Requirement {
    /// What requires them, for messages: `task dev`.
    by: String,
    daemons: TaskDaemons,
}

impl Requirement {
    fn of_task(task: &Task) -> Option<Self> {
        Some(Self {
            by: format!("task {}", task.display_name),
            daemons: task.daemons.clone()?,
        })
    }
}

/// For a task declared by a project whose daemons this nested worktree left out,
/// that project's root and the directory the task runs in. Its daemons are the
/// ones reachable from that directory: the main checkout's own when it runs
/// there, and only the worktree's when it runs in the worktree.
pub(crate) async fn left_out_for(
    config: &Arc<Config>,
    task: &Task,
) -> Result<Option<(PathBuf, PathBuf)>> {
    let Some(root) = task.config_root.clone() else {
        return Ok(None);
    };
    if !leaves_out(config, &root)? {
        return Ok(None);
    }
    Ok(task.dir(config).await?.map(|dir| (root, dir)))
}

/// Whether `root` is a project whose daemons this nested worktree left out.
fn leaves_out(config: &Config, root: &Path) -> Result<bool> {
    let skipped = &config.daemons()?.skipped;
    // The worktree is inside the main checkout, so its own tasks are under that root too.
    Ok(skipped.iter().any(|(left, _)| root.starts_with(left))
        && !mise_util::git::in_linked_worktree(root))
}

fn project_for_task(project_root: Option<&Path>, task: &Task) -> Result<Option<PathBuf>> {
    if !declares_daemons(task) {
        return Ok(None);
    }
    task.config_root
        .clone()
        .or_else(|| project_root.map(Path::to_path_buf))
        .map(Some)
        .ok_or_else(|| {
            jdx_err::err!(
                "task {} requires daemons but has no project root",
                task.display_name
            )
        })
}

/// The key under which `set` holds the daemon a task asked for.
///
/// A daemon imported from another project is keyed by its qualified ID, and the
/// name this project gave it lives in the alias table, so a bare local name has
/// to be resolved before it can be looked up.
fn key_for(set: &DaemonSet, name: &str) -> Option<String> {
    if set.daemons.contains_key(name) {
        return Some(name.to_string());
    }
    let resolved = set.resolve_alias(name);
    set.daemons.contains_key(&resolved).then_some(resolved)
}

/// Add every daemon that `wanted`, names by owning root, depends on, and return
/// the roots this adds. Only a root's own configuration says what its `depends`
/// entries reach through its `project` references, so each is loaded in turn.
pub(super) async fn expand_wanted(
    config: &Arc<Config>,
    wanted: &mut IndexMap<PathBuf, IndexSet<String>>,
) -> Result<Vec<PathBuf>> {
    let mut added = vec![];
    let mut queue: Vec<PathBuf> = wanted.keys().cloned().collect();
    // Names only accumulate, so a dependency cycle runs out of new ones.
    while let Some(root) = queue.pop() {
        let scoped = super::glue::config_for_root(config, &root).await?;
        let names: Vec<String> = wanted[&root].iter().cloned().collect();
        let reached = scoped.daemons()?.with_dependencies(&names);
        for daemon in reached.daemons.values() {
            if !wanted.contains_key(&daemon.root) {
                added.push(daemon.root.clone());
            }
            if wanted
                .entry(daemon.root.clone())
                .or_default()
                .insert(daemon.name.clone())
            {
                queue.push(daemon.root.clone());
            }
        }
    }
    Ok(added)
}

/// Drop from `stopping` whatever a daemon that stays up depends on. Everything
/// in `wanted` that is not to be stopped stays up, whether a task named it or it
/// only came along as a dependency.
async fn spare_dependencies(
    config: &Arc<Config>,
    wanted: &IndexMap<PathBuf, IndexSet<String>>,
    stopping: &mut IndexMap<PathBuf, IndexSet<String>>,
) -> Result<()> {
    if stopping.values().all(IndexSet::is_empty) {
        return Ok(());
    }
    let mut staying = wanted.clone();
    for (root, names) in &mut staying {
        if let Some(stopped) = stopping.get(root) {
            names.retain(|name| !stopped.contains(name));
        }
    }
    expand_wanted(config, &mut staying).await?;
    for (root, names) in stopping {
        if let Some(staying) = staying.get(root) {
            names.retain(|name| !staying.contains(name));
        }
    }
    Ok(())
}

/// One shared file lock per run, scoped to the owning project and pitchfork
/// id. The project lock serializes joining and leaving, including the status
/// check and the actual stop. Only the shared lock lives across task execution.
/// No live lock means no ownership, even if a killed run left the file behind.
struct Lease {
    id: String,
    file: File,
}

impl Lease {
    fn path(dir: &Path, id: &str) -> PathBuf {
        let key = mise_util::hash::hash_to_str(&id);
        dir.join(format!("stop-after-{key}.lock"))
    }

    fn exclusive(file: &File) -> Result<bool> {
        match file.try_lock() {
            Ok(()) => Ok(true),
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(err)) => Err(err.into()),
        }
    }

    // Keep the cleanup marker separate: on Windows a shared lock can prevent
    // another process from writing the locked file. The project lock guards
    // the marker, and only a live lease gives it meaning.
    fn managed(dir: &Path, id: &str) -> Result<bool> {
        let path = Self::path(dir, id);
        if !path.with_extension("after").try_exists()? {
            return Ok(false);
        }
        let file = File::options().read(true).write(true).open(path)?;
        Ok(!Self::exclusive(&file)?)
    }

    fn keep(dir: &Path, id: &str) -> Result<()> {
        let marker = Self::path(dir, id).with_extension("after");
        if marker.try_exists()? {
            std::fs::remove_file(marker)?;
        }
        Ok(())
    }

    fn acquire(dir: &Path, id: String) -> Result<Self> {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(Self::path(dir, &id))?;
        if Self::exclusive(&file)? {
            File::create(Self::path(dir, &id).with_extension("after"))?;
            file.unlock()?;
        }
        file.lock_shared()?;
        Ok(Self { id, file })
    }

    fn last(self, dir: &Path) -> Result<Option<String>> {
        self.file.unlock()?;
        if !Self::exclusive(&self.file)? {
            return Ok(None);
        }
        let marker = Self::path(dir, &self.id).with_extension("after");
        if !marker.try_exists()? {
            return Ok(None);
        }
        std::fs::remove_file(marker)?;
        Ok(Some(self.id))
    }
}

/// The run holds these leases so they outlive cancellation by `--timeout`.
#[derive(Default)]
pub struct StopAfter(Mutex<Vec<Started>>);

struct Started {
    rt: Arc<runtime::Runtime>,
    root: PathBuf,
    state_dir: PathBuf,
    leases: Vec<Lease>,
    quiet: bool,
}

impl StopAfter {
    pub fn is_empty(&self) -> bool {
        self.0.lock().unwrap().is_empty()
    }

    /// Stop them, last started first. A failure is a warning: the run already
    /// has its own result.
    pub async fn stop(&self) {
        let started = std::mem::take(&mut *self.0.lock().unwrap());
        for Started {
            rt,
            root,
            state_dir,
            leases,
            quiet,
        } in started.into_iter().rev()
        {
            let _lock = match super::ProjectLock::acquire_for_state_dir(&state_dir) {
                Ok(lock) => lock,
                Err(err) => {
                    warn!("cannot lock {} for daemon cleanup: {err}", root.display());
                    continue;
                }
            };
            let mut ids = vec![];
            for lease in leases {
                match lease.last(&state_dir) {
                    Ok(Some(id)) => ids.push(id),
                    Ok(None) => {}
                    Err(err) => warn!("cannot check daemon lease: {err}"),
                }
            }
            if ids.is_empty() {
                continue;
            }
            match rt.stop(&root, &ids).await {
                Ok(()) if !quiet => info!("stopped daemon {}", ids.join(", ")),
                Ok(()) => {}
                Err(err) => {
                    // A daemon that never came up is reported as an error
                    // by some versions, and leaves nothing to clean up.
                    let mut left = vec![];
                    for id in &ids {
                        if rt.is_up(&root, id).await != Some(false) {
                            left.push(id.as_str());
                        }
                    }
                    if !left.is_empty() {
                        warn!("failed to stop daemon {}: {err}", left.join(", "));
                    }
                }
            }
        }
    }
}

/// Daemons required by `requirements`, in declaration order, as keys into `set`,
/// and whether to stop each after the run. One requirement that does not ask for
/// that keeps the daemon running.
pub(crate) fn required(
    requirements: &[Requirement],
    set: &DaemonSet,
) -> Result<IndexMap<String, bool>> {
    let mut names = IndexMap::new();
    for Requirement { by, daemons } in requirements {
        let requested: Vec<(String, bool)> = match daemons {
            TaskDaemons::All(false) => continue,
            // "every daemon" means the ones this project declares. A daemon
            // imported from elsewhere belongs to that project, and starting it
            // because a local task said `true` would reach further than asked.
            TaskDaemons::All(true) => {
                // A `main_checkout` daemon that could not be read is one this
                // project declares, so running without it would be silent.
                if let Some(failed) = set.shared_errors.iter().next()
                    && let Some(err) = set.import_errors.get(failed)
                {
                    bail!(
                        "{by} requires every daemon, but {:?} is unavailable: {err}",
                        failed.1
                    );
                }
                set.daemons
                    .iter()
                    .filter(|(_, d)| !d.imported || set.is_shared(d))
                    .map(|(key, _)| (key.clone(), false))
                    .collect()
            }
            TaskDaemons::One(_) | TaskDaemons::Names(_) => daemons
                .entries()
                .iter()
                .map(|entry| (entry.name().to_string(), entry.stops_after()))
                .collect(),
        };
        for (name, stop) in requested {
            let Some(key) = key_for(set, &name) else {
                let hint = if set.skipped.iter().any(|(_, skipped)| *skipped == name) {
                    "; the main checkout declares it, and this worktree inherits it only with main_checkout = true"
                } else {
                    ""
                };
                bail!("{by} requires daemon {name:?}, which is not defined in [daemons]{hint}");
            };
            *names.entry(key).or_insert(true) &= stop;
        }
    }
    Ok(names)
}

/// Whether this run has to start daemons at all, erroring when a task declares
/// them without `experimental`. The flag is a parameter because unit tests force
/// `experimental` on, and the gate is the behavior worth pinning: a run whose
/// tasks declare no daemons is never held to the requirement.
pub(crate) fn gate(experimental: bool, tasks: &[Task]) -> Result<bool> {
    let declared = tasks.iter().any(declares_daemons);
    if declared && !experimental {
        bail!("{}", super::EXPERIMENTAL);
    }
    Ok(declared)
}

/// Start every daemon the given tasks require and wait until pitchfork reports
/// them ready. Already-running daemons are left alone, so this is cheap to
/// repeat.
///
/// A dry run still applies the experimental gate, resolves every name, and
/// validates task-backed daemons, so configuration errors fail there as they
/// would on a real run; it just stops before pitchfork.
///
/// Returns whether the tasks have daemons that it started or found running.
///
/// Names are resolved per project, not against one merged set. In a monorepo a
/// dependency task can live in a different subproject, and two subprojects may
/// each declare a daemon of the same name; each task's names are therefore
/// looked up in its own configuration hierarchy.
pub async fn start(
    config: &Arc<Config>,
    tasks: &[Task],
    dry_run: bool,
    install_tools: bool,
    quiet: bool,
    stop_after: &StopAfter,
) -> Result<bool> {
    // This run is the body of a task-backed daemon. Starting daemons again from
    // here is what would recurse, so stop at this one point and leave the rest
    // of the run, including the task's own `depends`, untouched.
    if crate::env::var_is_true(super::DAEMON_TASK_MARKER) {
        return Ok(false);
    }
    let experimental = Settings::get().experimental_enabled(&mise_config::experimental::DAEMONS);
    if !gate(experimental, tasks)? {
        return Ok(false);
    }
    Settings::ensure_not_safe("starting task daemons")?;
    let mut by_project: IndexMap<PathBuf, Vec<Requirement>> = IndexMap::new();
    for task in tasks {
        let Some(mut project) = project_for_task(config.project_root.as_deref(), task)? else {
            continue;
        };
        if let Some((_, dir)) = left_out_for(config, task).await?
            && mise_util::git::in_linked_worktree(&dir)
        {
            project = dir;
        }
        by_project
            .entry(project)
            .or_default()
            .extend(Requirement::of_task(task));
    }
    start_required(
        config,
        by_project,
        dry_run,
        install_tools,
        quiet,
        false,
        stop_after,
    )
    .await
}

/// Start the daemons the command wrapper for `name` requires for this call, and wait
/// until they are ready. `source` is the file that declares the wrapper, whose project
/// the names are looked up in, as a task's are.
///
/// Nothing stops them again: a wrapper hands its process over to the command, so no
/// mise is left to do it.
pub async fn start_for_wrapper(
    config: &Arc<Config>,
    name: &str,
    daemons: TaskDaemons,
    source: Option<&Path>,
) -> Result<()> {
    // Pitchfork sets this for a daemon and for its probes. The start that is waiting for
    // that daemon holds the project lock, so a wrapped command in `run` or `ready_cmd`
    // would wait for the start that waits for it.
    if !asks_for_daemons(&daemons)
        || std::env::var_os("PITCHFORK_DAEMON_ID").is_some()
        || crate::env::var_is_true(super::DAEMON_TASK_MARKER)
    {
        return Ok(());
    }
    if !Settings::get().experimental_enabled(&mise_config::experimental::DAEMONS) {
        bail!("{}", super::EXPERIMENTAL);
    }
    Settings::ensure_not_safe("starting a command wrapper's daemons")?;
    // Global config declares no daemons of its own, only what every project's are made
    // from, so a wrapper there means those of the project it is called in.
    let declared_in = source
        .filter(|path| !crate::config::is_global_config(path))
        .map(crate::config::config_file::config_root::config_root);
    let cwd = crate::dirs::CWD.clone();
    let project = match declared_in {
        Some(root) => match cwd {
            Some(cwd) if leaves_out(config, &root)? && mise_util::git::in_linked_worktree(&cwd) => {
                cwd
            }
            _ => root,
        },
        None => match config.project_root.clone().or(cwd) {
            Some(root) => root,
            None => bail!("command wrapper for {name} requires daemons but has no project root"),
        },
    };
    let requirement = Requirement {
        by: format!("command wrapper for {name}"),
        daemons,
    };
    start_required(
        config,
        [(project, vec![requirement])].into(),
        false,
        Settings::get().not_found_auto_install,
        false,
        true,
        &StopAfter::default(),
    )
    .await?;
    Ok(())
}

/// With `skip_running`, pitchfork is not asked to start daemons that all run already. It
/// would only say so, `--quiet` or not, and a wrapped command is called over and over by a
/// user who did not ask about daemons.
async fn start_required(
    config: &Arc<Config>,
    by_project: IndexMap<PathBuf, Vec<Requirement>>,
    dry_run: bool,
    install_tools: bool,
    quiet: bool,
    skip_running: bool,
    stop_after: &StopAfter,
) -> Result<bool> {
    // A daemon root can be shared by several projects, so collect the whole
    // request before touching pitchfork. Only the names travel: each root's
    // configuration is loaded from the invoking config below, not from the
    // config of whichever task happened to name the daemon first.
    // Names travel as the daemon is known inside the project that owns it, which
    // is not the key this project holds it under when it was imported.
    let mut wanted: IndexMap<PathBuf, IndexSet<String>> = IndexMap::new();
    // Roots reached only because a task named a daemon imported from them. Such
    // a root belongs to another project, which owns its profile and the rest of
    // its daemons.
    let mut foreign: IndexSet<PathBuf> = IndexSet::new();
    let mut owned: IndexSet<PathBuf> = IndexSet::new();
    // What every requirement of agrees to have stopped after the run.
    let mut stopping: IndexMap<PathBuf, IndexSet<String>> = IndexMap::new();
    let mut kept: IndexMap<PathBuf, IndexSet<String>> = IndexMap::new();
    for (project, requirements) in by_project {
        let scoped = super::glue::config_for_root(config, &project).await?;
        let set = scoped.daemons()?;
        let keys = required(&requirements, set)?;
        // Pitchfork starts a daemon's dependencies with it, so this covers what
        // comes along and not only what the task named.
        let starting = set.with_dependencies(&keys.keys().cloned().collect::<Vec<_>>());
        super::ensure_not_blocked(set, &starting, None)?;
        for (key, stop) in &keys {
            if let Some(daemon) = set.daemons.get(key) {
                let into = if *stop { &mut stopping } else { &mut kept };
                into.entry(daemon.root.clone())
                    .or_default()
                    .insert(daemon.name.clone());
            }
        }
        // Take the closure, not only the names the task gave. A dependency can
        // live in a project reached by `project =`, and that project has to be
        // registered and started or the daemon comes up without it.
        for daemon in starting.daemons.values() {
            if daemon.imported {
                foreign.insert(daemon.root.clone());
            } else {
                owned.insert(daemon.root.clone());
            }
            wanted
                .entry(daemon.root.clone())
                .or_default()
                .insert(daemon.name.clone());
        }
    }
    // A root reached only this way is another project's, like an import.
    foreign.extend(expand_wanted(config, &mut wanted).await?);
    // Reaching a root through one project's own daemon settles it, whether or
    // not something else reached the same root through an import.
    foreign.retain(|root| !owned.contains(root));
    for (root, names) in &kept {
        if let Some(stopped) = stopping.get_mut(root) {
            stopped.retain(|name| !names.contains(name));
        }
    }
    spare_dependencies(config, &wanted, &mut stopping).await?;
    if dry_run {
        for (root, names) in &wanted {
            let scoped = super::glue::config_for_root(config, root).await?;
            let set = scoped.daemons()?.for_root(root);
            let starting = set.with_dependencies(&names.iter().cloned().collect::<Vec<_>>());
            // Narrowed for another project's root exactly as the real run
            // narrows it, so an unrelated daemon of theirs cannot fail a
            // dry run that the run itself would have completed.
            if foreign.contains(root) {
                starting.validate_tasks(&scoped).await?;
            } else {
                set.validate_tasks(&scoped).await?;
            }
            super::ensure_not_blocked(&set, &starting, Some(root))?;
            for name in names {
                info!("[dry-run] would start daemon {name} in {}", root.display());
            }
            for name in stopping.get(root).into_iter().flatten() {
                info!(
                    "[dry-run] would stop daemon {name} after the run, unless it, or a daemon in this run that depends on it, is already running"
                );
            }
        }
        return Ok(false);
    }
    // Pitchfork starts a daemon's dependencies with it, and a dependency can
    // live in another project's root. Register every root first and start only
    // once they all exist, so a local daemon listed before an imported one
    // cannot start while that dependency is still unregistered.
    //
    // Holding several project locks at once means the order they are taken in
    // matters: `mise daemons start` sorts its roots, so this takes them in the
    // same order rather than in whatever order the configuration produced, and
    // the two cannot deadlock against each other.
    wanted.sort_keys();
    let mut pending = Vec::new();
    for (root, names) in &wanted {
        let root = root.clone();
        let scoped = super::glue::config_for_root(config, &root).await?;
        // The generated pitchfork configuration describes every daemon in the
        // project, not only the ones this run starts.
        let set = scoped.daemons()?.for_root(&root);
        if set.daemons.is_empty() {
            continue;
        }
        let will_start = set.with_dependencies(&names.iter().cloned().collect::<Vec<_>>());
        super::presets::ensure_set_runnable_as_user(&will_start)?;
        let previous = runtime::read_state(&root)?;
        let owned = !foreign.contains(&root);
        // Another project's root is registered whole but only checked for what
        // this run starts, so an unrelated daemon of theirs cannot fail a
        // `mise run` here.
        let starting = if owned {
            set.clone()
        } else {
            set.with_dependencies(&names.iter().cloned().collect::<Vec<_>>())
        };
        // The set that is validated below is also the set whose tools are installed.
        let (scoped, ts) = if install_tools {
            super::glue::toolset(&scoped, Some(&starting)).await?
        } else {
            // Keeps the install path out of this future entirely, so callers
            // inside a spawned task can await it.
            let ts = super::glue::toolset_resolved(&scoped).await?;
            (scoped, ts)
        };
        let rt = super::glue::runtime_from_toolset(&scoped, &ts, Some(&previous.bin)).await?;
        super::glue::validate_tools(&starting, &scoped, &ts).await?;
        starting.validate_tasks(&scoped).await?;
        // `will_start` comes from this root's own configuration, which is the
        // only view that knows about imports the referenced project declares.
        if install_tools {
            super::providers::install_set(&will_start).await?;
        }
        super::ensure_not_blocked(&set, &will_start, Some(&root))?;
        // Let the configuration hash short-circuit re-registration. Forcing it
        // would re-probe `pitchfork usage` and re-run `config add` on every
        // `mise run` of a task that requires daemons, even when nothing about
        // the daemons changed and they are already running.
        // The closure, not the names the task gave: pitchfork starts a
        // daemon's dependencies with it, so their ports are about to be bound
        // and belong in the conflict check too.
        let required: Vec<String> = will_start
            .daemons
            .values()
            .map(|daemon| daemon.name.clone())
            .collect();
        // The profile belongs to the project that owns the root, so a task that
        // reached another project's daemon does not impose its own.
        let (state, _project_lock) = rt.prepare(&root, &set, false, owned, &required).await?;
        let ids: Vec<String> = state
            .ids
            .iter()
            .filter(|id| {
                // `names` holds daemons as the owning project names them, and
                // this root's own set is keyed the same way.
                let name = id.rsplit('/').next().unwrap_or(id);
                names.contains(name) && set.find(name).is_some()
            })
            .cloned()
            .collect();
        if ids.is_empty() {
            continue;
        }
        // The project lock rides along so every root stays held until the last
        // one has started.
        // Pitchfork also starts the closure's other members, which this root's
        // own configuration may add beyond `names`. Their ports are as likely to
        // be taken, so they are checked after a failed start without being
        // started by name.
        let checked: Vec<String> = state
            .ids
            .iter()
            .filter(|id| {
                let name = id.rsplit('/').next().unwrap_or(id);
                required.iter().any(|r| r == name)
            })
            .cloned()
            .collect();
        // A running daemon is ours only if another run still holds it.
        let mut ours = vec![];
        if let Some(names) = stopping.get(&root) {
            for id in &ids {
                let name = id.rsplit('/').next().unwrap_or(id);
                if !names.contains(name) {
                    continue;
                }
                match rt.is_up(&root, id).await {
                    Some(false) => ours.push(id.clone()),
                    Some(true) if Lease::managed(&super::state_dir(&root), id)? => {
                        ours.push(id.clone())
                    }
                    Some(true) => {}
                    None => warn!(
                        "cannot tell whether daemon {id} is already running, so it will not be stopped after the run"
                    ),
                }
            }
        }
        pending.push((
            Arc::new(rt),
            root,
            ids,
            checked,
            state.ports,
            ours,
            _project_lock,
        ));
    }
    // A daemon found running stays up, so what it depends on has to as well.
    stopping = pending
        .iter()
        .map(|(_, root, .., ours, _)| {
            let names = ours
                .iter()
                .map(|id| id.rsplit('/').next().unwrap_or(id).to_string());
            (root.clone(), names.collect())
        })
        .collect();
    spare_dependencies(config, &wanted, &mut stopping).await?;
    for (_, root, .., ours, _) in &mut pending {
        ours.retain(|id| {
            let name = id.rsplit('/').next().unwrap_or(id);
            stopping.get(root).is_some_and(|names| names.contains(name))
        });
    }
    // `--quiet` and `--silent` hide mise's own messages; the supervisor's
    // startup log lines belong with them.
    let settings = Settings::get();
    let hush = quiet
        || settings.quiet
        || settings.silent
        || settings.task.quiet
        || settings
            .task
            .output
            .is_some_and(|o| o.is_quiet() || o.is_silent());
    // What each root's start can bring up: its daemons and their closure, which
    // pitchfork starts with them, in whatever root that lives.
    let mut reach = vec![];
    let stops_any = pending.iter().any(|(.., ours, _)| !ours.is_empty());
    for (_, root, ids, ..) in pending.iter().filter(|_| stops_any) {
        let names = ids
            .iter()
            .map(|id| id.rsplit('/').next().unwrap_or(id).to_string());
        let mut closure = IndexMap::from([(root.clone(), names.collect())]);
        expand_wanted(config, &mut closure).await?;
        reach.push(closure);
    }
    let mut unrecorded: Vec<_> = pending
        .iter()
        .map(|(rt, root, .., ours, _)| (rt.clone(), root.clone(), ours.clone()))
        .collect();
    // Ctrl-C now has to reach the cleanup instead of exiting at once.
    if stops_any {
        ctrlc::exit_on_ctrl_c(false);
    }
    let mut reach = reach.into_iter();
    for (rt, root, ids, checked, ports, ours, _project_lock) in pending {
        let reach = reach.next().unwrap_or_default();
        // Recorded just before the start that can bring them up, so that one
        // which fails or is interrupted still has its daemons stopped, and a
        // daemon it never got to is left to whoever else starts it.
        for (rt, root, ours) in &mut unrecorded {
            let (now, later): (Vec<_>, Vec<_>) = std::mem::take(ours).into_iter().partition(|id| {
                let name = id.rsplit('/').next().unwrap_or(id);
                reach.get(root).is_some_and(|names| names.contains(name))
            });
            *ours = later;
            if !now.is_empty() {
                // Remember both paths before tasks can move a worktree or
                // retarget a symlink to a different project.
                let root = root.canonicalize().unwrap_or_else(|_| root.clone());
                let state_dir = super::state_dir(&root);
                stop_after.0.lock().unwrap().push(Started {
                    rt: rt.clone(),
                    root,
                    leases: now
                        .into_iter()
                        .map(|id| Lease::acquire(&state_dir, id))
                        .collect::<Result<_>>()?,
                    state_dir,
                    quiet: hush,
                });
            }
        }
        let mut args = vec!["start".to_string()];
        if hush {
            args.push("--quiet".into());
        }
        // With the dependencies too, which a start would bring back.
        let mut running = skip_running;
        for id in &checked {
            running = running && rt.is_running(&root, id).await;
        }
        if !running {
            rt.start(&root, [args, ids].concat(), &checked, &ports)
                .await?;
        }
        // Only a successful start can cancel another run's cleanup. The
        // project lock still excludes that run's stop until this is done.
        for id in checked {
            if !ours.contains(&id) {
                Lease::keep(&super::state_dir(&root), &id)?;
            }
        }
    }
    if !stop_after.is_empty() && ctrlc::is_cancelled() {
        return Err(crate::request_exit(130));
    }
    Ok(!wanted.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemons::Daemon;
    use mise_config::task::{TaskDaemon, TaskDaemonOptions, TaskDaemonStop};

    #[test]
    fn persistent_requirement_cancels_shared_cleanup() -> Result<()> {
        let project = tempfile::tempdir()?;
        let dir = project.path();
        let acquire = || Lease::acquire(dir, "api".into());
        let first = acquire()?;
        let second = acquire()?;
        assert!(Lease::managed(dir, "api")?);
        Lease::keep(dir, "api")?;
        assert!(!Lease::managed(dir, "api")?);
        assert_eq!(first.last(dir)?, None);
        assert_eq!(second.last(dir)?, None);

        // An abandoned marker alone never claims a running daemon.
        drop(acquire()?);
        assert!(!Lease::managed(dir, "api")?);
        assert_eq!(acquire()?.last(dir)?.as_deref(), Some("api"));
        Ok(())
    }

    fn task(name: &str, daemons: Option<TaskDaemons>) -> Task {
        Task {
            name: name.to_string(),
            display_name: name.to_string(),
            daemons,
            ..Default::default()
        }
    }

    fn required(tasks: &[Task], set: &DaemonSet) -> Result<IndexMap<String, bool>> {
        let requirements: Vec<_> = tasks.iter().filter_map(Requirement::of_task).collect();
        super::required(&requirements, set)
    }

    /// A set holding one local daemon and one imported from another project,
    /// the way `load` keys them: the import by qualified ID, with the name this
    /// project gave it in the alias table.
    fn set_with_import() -> DaemonSet {
        let mut set = set(&["api"]);
        let mut worker = set.daemons["api"].clone();
        worker.name = "worker".into();
        worker.root = PathBuf::from("/mirror");
        worker.imported = true;
        set.daemons.insert("mirror/worker".into(), worker);
        set.aliases.insert(
            (PathBuf::from("/project"), "pipeline".into()),
            "mirror/worker".into(),
        );
        set.namespaces
            .insert(PathBuf::from("/mirror"), "mirror".into());
        set.namespaces
            .insert(PathBuf::from("/project"), "project".into());
        set
    }

    #[test]
    fn a_task_can_require_a_daemon_imported_from_another_project() {
        let set = set_with_import();
        // The name this project gave the import resolves to its qualified ID.
        let by_alias = [task("dev", Some(TaskDaemons::One("pipeline".into())))];
        assert_eq!(
            required(&by_alias, &set)
                .unwrap()
                .into_keys()
                .collect::<Vec<_>>(),
            ["mirror/worker"]
        );
        // So does the qualified ID itself.
        let by_id = [task("dev", Some(TaskDaemons::One("mirror/worker".into())))];
        assert_eq!(
            required(&by_id, &set)
                .unwrap()
                .into_keys()
                .collect::<Vec<_>>(),
            ["mirror/worker"]
        );
        // `true` means this project's own daemons; another project's daemon is
        // not started because a local task asked for everything.
        let all = [task("dev", Some(TaskDaemons::All(true)))];
        assert_eq!(
            required(&all, &set)
                .unwrap()
                .into_keys()
                .collect::<Vec<_>>(),
            ["api"]
        );
        // A name that is neither is still rejected.
        let unknown = [task("dev", Some(TaskDaemons::One("nope".into())))];
        assert!(
            required(&unknown, &set)
                .unwrap_err()
                .to_string()
                .contains("not defined in [daemons]")
        );
    }

    fn set(names: &[&str]) -> DaemonSet {
        DaemonSet {
            daemons: names
                .iter()
                .map(|name| {
                    (
                        (*name).to_string(),
                        Daemon {
                            name: (*name).to_string(),
                            source: PathBuf::from("/project/mise.toml"),
                            root: PathBuf::from("/project"),
                            table: toml::Table::new(),
                            preset: None,
                            data_dir: None,
                            task: None,
                            tool: None,
                            provider: None,
                            exports: Default::default(),
                            imported: false,
                            port: None,
                            named_ports: Default::default(),
                            host: None,
                        },
                    )
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn required_daemons_are_deduplicated_and_checked() {
        let set = set(&["postgres", "nats"]);
        let tasks = [
            task("dev", Some(TaskDaemons::Names(vec!["postgres".into()]))),
            task("api", Some(TaskDaemons::One("nats".into()))),
            task("web", Some(TaskDaemons::Names(vec!["postgres".into()]))),
            task("test", None),
        ];
        assert_eq!(
            required(&tasks, &set)
                .unwrap()
                .into_keys()
                .collect::<Vec<_>>(),
            ["postgres", "nats"]
        );
        // `true` requires everything the project declares.
        let all = [task("dev", Some(TaskDaemons::All(true)))];
        assert_eq!(required(&all, &set).unwrap().len(), 2);
        // `false` is the same as not declaring any.
        let none = [task("dev", Some(TaskDaemons::All(false)))];
        assert!(required(&none, &set).unwrap().is_empty());
        let unknown = [task("dev", Some(TaskDaemons::One("redis".into())))];
        let err = required(&unknown, &set).unwrap_err().to_string();
        assert!(err.contains("task dev requires daemon \"redis\""), "{err}");
    }

    #[test]
    fn a_daemon_is_stopped_only_when_every_requirement_asks_for_it() {
        let set = set(&["postgres", "api"]);
        let stop = |name: &str| {
            TaskDaemon::Options(TaskDaemonOptions {
                name: name.into(),
                stop: Some(TaskDaemonStop::After),
            })
        };
        let tasks = [
            task(
                "test",
                Some(TaskDaemons::Names(vec![stop("api"), stop("postgres")])),
            ),
            task("dev", Some(TaskDaemons::One("postgres".into()))),
        ];
        assert_eq!(
            required(&tasks, &set)
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            [("api".to_string(), true), ("postgres".to_string(), false)]
        );
    }

    #[test]
    fn tasks_requiring_daemons_fail_without_experimental() {
        let dev = [task("dev", Some(TaskDaemons::All(true)))];
        let err = gate(false, &dev).unwrap_err().to_string();
        assert_eq!(err, super::super::EXPERIMENTAL);
        assert!(gate(true, &dev).unwrap());
        // A run that requires no daemons is never held to the requirement.
        assert!(!gate(false, &[task("test", None)]).unwrap());
        assert!(!gate(false, &[task("test", Some(TaskDaemons::All(false)))]).unwrap());
        assert!(!gate(false, &[task("test", Some(TaskDaemons::Names(vec![])))]).unwrap());
    }

    #[test]
    fn daemon_requirement_without_project_root_errors() {
        let task = task("server", Some(TaskDaemons::One("postgres".into())));
        let err = project_for_task(None, &task).unwrap_err();
        assert_eq!(
            err.to_string(),
            "task server requires daemons but has no project root"
        );
    }
}
