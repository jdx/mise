//! Register changed definitions and emit non-blocking pitchfork session commands.
use super::DaemonSet;
use super::glue::DaemonSetExt;
use super::runtime::{self, Runtime};
use crate::config::{Config, Settings, SettingsExt};
use crate::env_diff::EnvMap;
use crate::shell::Shell;
use crate::toolset::Toolset;
use eyre::Result;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const SESSION_ENV: &str = "__MISE_DAEMON_SESSIONS";

/// Shell-local bookkeeping travels with the existing activation environment.
/// Pitchfork owns process liveness, sessions, readiness, and autostop.
#[derive(Default, Serialize, Deserialize)]
struct Sessions {
    pid: u32,
    roots: BTreeMap<PathBuf, PathBuf>,
}

pub async fn emit(
    config: &Arc<Config>,
    ts: &Toolset,
    env: &EnvMap,
    pid: Option<u32>,
    shell: &dyn Shell,
    force: bool,
) -> Result<String> {
    if Settings::no_hooks()
        || Settings::safe_mode()
        || !Settings::get().experimental_enabled(&mise_config::experimental::DAEMONS)
    {
        return Ok(String::new());
    }
    let set = config.daemons()?;
    let Some(pid) = pid.filter(|p| *p > 0) else {
        if set.auto() {
            hint!(
                "daemons-activation",
                "[daemons] auto lifecycle requires updated shell activation",
                "restart your shell or evaluate mise activate again"
            );
        }
        return Ok(String::new());
    };
    let previous: Sessions = crate::env::var(SESSION_ENV)
        .ok()
        .and_then(|s| crate::hook_env::deserialize(s).ok())
        .filter(|s: &Sessions| s.pid == pid)
        .unwrap_or_default();
    let mut next = Sessions {
        pid,
        // Retain visited roots so a failed departure can be retried on the next
        // directory/config change or forced hook, without disabling the prompt fast path.
        roots: previous.roots.clone(),
    };
    let mut output = String::new();
    let roots: Vec<_> = set
        .roots()
        .into_iter()
        .filter(|root| {
            let scoped = set.for_root(root);
            // Preparing a root rewrites its generated pitchfork file whole, and
            // this project only knows the daemons it imported from another one.
            // Registering that here would deregister the sibling's own daemons,
            // so automatic lifecycle stops at this project's boundary.
            scoped.auto() && !scoped.daemons.values().any(|daemon| daemon.imported)
        })
        .collect();
    // Main checkouts whose daemons this worktree shares with `main_checkout`.
    // They go first: a daemon of this worktree may depend on one, so it has to
    // be registered before this worktree's session starts anything.
    let mut joined: BTreeSet<PathBuf> = roots.iter().cloned().collect();
    for (root, wanted) in shared_roots(set) {
        if roots.contains(&root) {
            continue;
        }
        match share(config, &root, &wanted, force).await {
            Ok(Shared::Join(bin, ids)) => {
                output.push_str(&enter_command(&bin, &root, pid, &ids));
                joined.insert(root.clone());
                next.roots.insert(root, bin);
            }
            Ok(Shared::Start(bin, ids)) => {
                if !ids.is_empty() {
                    output.push_str(&background(&[start_step(&bin, &root, &ids)]));
                }
                // A shell that came from the main checkout keeps that session.
                // Leaving it now would autostop what this has just started.
                if previous.roots.contains_key(&root) {
                    joined.insert(root);
                }
            }
            Err(err) => {
                hint_failed(&err);
                if previous.roots.contains_key(&root) {
                    joined.insert(root);
                }
            }
        }
    }
    for (root, bin) in &previous.roots {
        if !joined.contains(root) {
            output.push_str(&background(&[session_step(bin, root, pid, false)]));
        }
    }
    for root in roots {
        let result = async {
            let scoped_set = set.for_root(&root);
            let previous_state = runtime::read_state(&root)?;
            let search_path = std::env::join_paths(
                env.get(&*crate::env::PATH_KEY)
                    .into_iter()
                    .flat_map(std::env::split_paths)
                    .filter(|path| path != &crate::dirs::shims()),
            )?;
            let bin = which::which_in("pitchfork", Some(search_path), &root)
                .ok()
                .or_else(|| previous_state.bin.is_file().then_some(previous_state.bin))
                .ok_or_else(|| {
                    eyre::eyre!("auto lifecycle requires pitchfork; run mise use pitchfork")
                })?;
            let runtime = Runtime {
                bin,
                env: env.clone(),
            };
            super::glue::validate_tools(&scoped_set, config, ts).await?;
            // Task references belong to the declaring project's task list, the
            // same scope the other two callers validate against. Loading that
            // scope costs a config hierarchy read, so only do it when a daemon
            // actually names a task; this runs on every prompt.
            if scoped_set.daemons.values().any(|d| d.task.is_some()) {
                let scoped_config = super::glue::config_for_root(config, &root).await?;
                scoped_set.validate_tasks(&scoped_config).await?;
            }
            // Pitchfork starts the `auto = ["start"]` daemons as soon as this
            // session joins, so the same check the other two registration paths
            // make belongs here: a daemon whose dependency was dropped with an
            // unreadable import would otherwise start without what it declared.
            let auto_starting = scoped_set.auto_starting();
            super::ensure_not_blocked(&scoped_set, &auto_starting, Some(&root))?;
            // The daemons this hook starts, dependencies included: pitchfork
            // brings those up too, so their ports are about to be bound and
            // belong in the conflict check.
            let auto_start: Vec<String> = auto_starting
                .daemons
                .values()
                .map(|daemon| daemon.name.clone())
                .collect();
            // Only this project's own roots reach here, so it owns the profile.
            let (state, _lock) = runtime
                .prepare(&root, &scoped_set, force, true, &auto_start)
                .await?;
            let ids = unjoined_ids(&scoped_set, &state);
            Ok::<_, eyre::Report>((runtime.bin, ids))
        }
        .await;
        match result {
            Ok((bin, ids)) => {
                output.push_str(&enter_command(&bin, &root, pid, &ids));
                next.roots.insert(root, bin);
            }
            Err(err) => {
                hint_failed(&err);
                // Preserve ownership so departure can still release an existing session.
                if let Some(bin) = previous.roots.get(&root) {
                    next.roots.insert(root, bin.clone());
                }
            }
        }
    }
    if !next.roots.is_empty() || !previous.roots.is_empty() {
        output.push_str(&shell.set_env(SESSION_ENV, &crate::hook_env::serialize(&next)?));
    }
    Ok(output)
}

fn hint_failed(err: &eyre::Report) {
    hint!(
        "daemons-auto",
        "daemon auto lifecycle: {err:#}; inspect with",
        "mise daemons status"
    );
}

/// The `main_checkout` daemons with an `auto` lifecycle, or needed by a daemon
/// that starts with the shell, by the main checkout that runs them.
fn shared_roots(set: &DaemonSet) -> BTreeMap<PathBuf, BTreeSet<String>> {
    let starting = set.auto_starting();
    let mut roots: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
    for daemon in set.daemons.values() {
        let auto = daemon
            .table
            .get("auto")
            .and_then(toml::Value::as_array)
            .is_some_and(|auto| !auto.is_empty());
        // A worktree nested in its main checkout also inherits daemons it does
        // not redeclare; its shell starts those as it did before. A `project`
        // reference to one of the main checkout's daemons never starts with it.
        let here = set.is_shared(daemon) || !daemon.imported;
        if here && set.runs_shared(&daemon.root) && (auto || starting.contains(daemon)) {
            roots
                .entry(daemon.root.clone())
                .or_default()
                .insert(daemon.name.clone());
        }
    }
    roots
}

/// How a worktree's shell takes part in its main checkout's daemons.
enum Shared {
    /// As a shell in the main checkout does.
    /// The IDs are those pitchfork does not start on joining, which mise does.
    Join(PathBuf, Vec<String>),
    /// Joining would also start daemons the worktree does not share, so only
    /// these IDs are started.
    Start(PathBuf, Vec<String>),
}

async fn share(
    config: &Arc<Config>,
    root: &Path,
    wanted: &BTreeSet<String>,
    force: bool,
) -> Result<Shared> {
    let scoped = super::glue::config_for_root(config, root).await?;
    // A shared daemon can depend on a `project` reference of the main checkout,
    // and so on. Pitchfork starts them all with it, so each has to be registered.
    let mut reached = IndexMap::from([(root.to_path_buf(), wanted.iter().cloned().collect())]);
    for other in super::tasks::expand_wanted(config, &mut reached).await? {
        let needed: Vec<String> = reached[&other].iter().cloned().collect();
        let scoped = super::glue::config_for_root(config, &other).await?;
        register(&scoped, &other, &needed, &needed, force).await?;
    }
    let set = scoped.daemons()?.for_root(root);
    // Dependencies do not count: they come up with the daemon that needs them
    // however this shell takes part.
    let join = set
        .daemons
        .values()
        .filter(|daemon| daemon.auto_starts())
        .all(|daemon| wanted.contains(&daemon.name));
    // Likewise: a shared daemon that only an unshared one depends on is not
    // started for the worktree.
    let start: Vec<String> = set
        .daemons
        .values()
        .filter(|daemon| daemon.auto_starts() && wanted.contains(&daemon.name))
        .map(|daemon| daemon.name.clone())
        .collect();
    // What comes up here can lead back to this root through another project, so
    // check everything reached and prepare everything these starts bring up.
    let needed: Vec<String> = reached[root].iter().cloned().collect();
    let mut up = IndexMap::from([(root.to_path_buf(), start.iter().cloned().collect())]);
    super::tasks::expand_wanted(config, &mut up).await?;
    let up: Vec<String> = up[root].iter().cloned().collect();
    let (bin, state) = register(&scoped, root, &needed, &up, force).await?;
    let namespace = &state.namespace;
    Ok(if join {
        Shared::Join(bin, unjoined_ids(&set, &state))
    } else {
        let ids = start
            .iter()
            .map(|name| format!("{namespace}/{name}"))
            .collect();
        Shared::Start(bin, ids)
    })
}

/// Register another root's daemons with pitchfork, checking the ones `needed`
/// here. Returns the pitchfork to use and the registration's state.
async fn register(
    scoped: &Arc<Config>,
    root: &Path,
    needed: &[String],
    start: &[String],
    force: bool,
) -> Result<(PathBuf, runtime::State)> {
    // The root's whole set: its generated configuration is rewritten whole, so
    // registering only what is needed would drop its other daemons.
    let set = scoped.daemons()?.for_root(root);
    let previous = runtime::read_state(root)?;
    let (scoped, ts) = super::glue::toolset(scoped, None).await?;
    let runtime = super::glue::runtime_from_toolset(&scoped, &ts, Some(&previous.bin)).await?;
    let checked = set.with_dependencies(needed);
    super::glue::validate_tools(&checked, &scoped, &ts).await?;
    if checked.daemons.values().any(|d| d.task.is_some()) {
        checked.validate_tasks(&scoped).await?;
    }
    super::ensure_not_blocked(&set, &checked, Some(root))?;
    // Pitchfork starts dependencies too, so their ports are checked with the
    // rest. Never pass nothing: that prepares every provider of the root.
    let starting: Vec<String> = if start.is_empty() {
        checked
    } else {
        set.with_dependencies(start)
    }
    .daemons
    .values()
    .map(|daemon| daemon.name.clone())
    .collect();
    let (state, _lock) = runtime.prepare(root, &set, force, false, &starting).await?;
    Ok((runtime.bin, state))
}

/// The auto-start daemons of a root registered at an ancestor directory, whose
/// generated configuration leaves starting them to mise.
fn unjoined_ids(set: &crate::daemons::DaemonSet, state: &runtime::State) -> Vec<String> {
    if state.dir.as_os_str().is_empty() {
        return Vec::new();
    }
    set.daemons
        .values()
        .filter(|daemon| daemon.auto_starts())
        .map(|daemon| format!("{}/{}", state.namespace, daemon.name))
        .collect()
}

/// Joins the root's session, then starts the daemons pitchfork leaves to mise.
/// One background shell, so the start cannot run ahead of the session.
fn enter_command(bin: &Path, root: &Path, pid: u32, ids: &[String]) -> String {
    let mut steps = vec![session_step(bin, root, pid, true)];
    if !ids.is_empty() {
        steps.push(start_step(bin, root, ids));
    }
    background(&steps)
}

/// A shell command and what to print when it fails.
type Step = (String, String);

fn start_step(bin: &Path, root: &Path, ids: &[String]) -> Step {
    let ids: Vec<String> = ids.iter().map(super::presets::quote).collect();
    (
        format!(
            // Entering a directory leaves a completed oneshot alone; a plain
            // `start` would run it again. Older pitchfork lacks the flag.
            "cd {root} && unset PITCHFORK_CONFIG; flag=; {bin} usage 2>/dev/null | grep -q on-directory-enter && flag=--on-directory-enter; {bin} start $flag {ids} >/dev/null 2>&1",
            root = super::presets::quote(root.to_string_lossy()),
            bin = super::presets::quote(bin.to_string_lossy()),
            ids = ids.join(" "),
        ),
        "mise: starting daemons failed; inspect mise daemons logs".into(),
    )
}

// Background inside a non-interactive sh, not the interactive activation
// shell, so it does not add a job or print job-control notifications.
fn background(steps: &[Step]) -> String {
    let command = steps
        .iter()
        .map(|(command, failure)| {
            format!(
                "{command} || printf '%s\\n' {} >&2",
                super::presets::quote(failure)
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "command sh -c {}\n",
        super::presets::quote(format!("({command}) </dev/null >/dev/null &"))
    )
}

fn session_step(bin: &Path, root: &Path, pid: u32, enter: bool) -> Step {
    let action = if enter { "enter" } else { "leave" };
    (
        format!(
            "unset PITCHFORK_CONFIG; {} project {action} --pid {pid} --directory {} >/dev/null 2>&1",
            super::presets::quote(bin.to_string_lossy()),
            super::presets::quote(root.to_string_lossy()),
        ),
        format!(
            "mise: daemon session {action} failed; change directories or re-evaluate mise hook-env --force to retry; inspect mise daemons logs"
        ),
    )
}
