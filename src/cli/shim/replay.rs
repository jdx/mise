//! Running a command wrapper again without loading the config.
//!
//! A wrapper shim such as `cargo` -> `mbx` loads the config, resolves every tool and builds
//! the environment on each call, even in an activated shell whose prompt hook already did all
//! of that. When the shell's `__MISE_SESSION` still describes this directory, the first call
//! records what it ran, and later calls run the same thing before mise starts its runtime.
//!
//! What is recorded is the difference between the environment the shim was given and the one
//! its command got, so a replay gives the command the same environment. A dispatch is only
//! recorded when that difference is the wrapper's own: its `env`, the active-wrapper marker,
//! `PATH` and mise's bookkeeping. Every variable the config sets must already hold its value
//! in the shell, so no value from `[env]` is written to the plan, and the plan is not used once
//! one of them differs from what it was when the plan was written.

use crate::cli::exec::child_env_diff;
use crate::config::{CommandWrapper, Config, Settings, load_command_wrappers};
use crate::flake::{FlakeLayer, Inputs};
use crate::hash::hash_to_str;
use crate::shims::{
    ACTIVE_WRAPPERS_ENV, TASK_TOOL_ARGS_ENV, command_name_without_exe_suffix, same_command_name,
};
use crate::toolset::Toolset;
use crate::{dirs, env, file, hook_env, tool_update};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Bumped when a plan written by this code must not be read by code that differs from it.
const PLAN_VERSION: u32 = 3;
const DIFF_ENV: &str = "__MISE_DIFF";
const SESSION_ENV: &str = "__MISE_SESSION";
const SHIM_ENV: &str = "__MISE_SHIM";

type EnvMap = BTreeMap<String, String>;

/// What this process was started with, before mise changed any of it.
struct Inherited {
    env: EnvMap,
    cwd: PathBuf,
    /// Hash of `__MISE_SESSION`, which changes whenever the prompt hook rebuilds the environment.
    session: String,
    /// [`session_file_signatures`], taken before this process read any of those files.
    files: String,
}

static INHERITED: OnceLock<Inherited> = OnceLock::new();

/// The wrapper dispatch this process is making, when it may be recorded.
struct Recording {
    shim: String,
    /// The wrapper's own arguments, which go before the user's.
    args: Vec<String>,
    /// Variables whose values may be written to the plan.
    literal: BTreeSet<String>,
    /// Variables the dispatch sets or removes, whether or not that changes them.
    managed: BTreeSet<String>,
    diff: Option<DiffInputs>,
    flake: Option<Inputs>,
}

static RECORDING: Mutex<Option<Recording>> = Mutex::new(None);

/// What the dispatch built its `__MISE_DIFF` from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct DiffInputs {
    keys: Vec<String>,
    remove: BTreeSet<String>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Plan {
    v: u32,
    /// The mise version that wrote the plan.
    mise: String,
    session: String,
    cwd: PathBuf,
    shim: String,
    program: PathBuf,
    args: Vec<String>,
    set: EnvMap,
    remove: BTreeSet<String>,
    /// Set when the dispatch gave its command a `__MISE_DIFF`, which is built again on replay:
    /// it holds values the shell had before activation, so it is not written here.
    diff: Option<DiffInputs>,
    /// What the command uses of its flake shell, which has to stay in place while it runs.
    flake: Option<Inputs>,
    /// Variables whose inherited values `fingerprint` covers.
    watched: Vec<String>,
    fingerprint: String,
    /// [`session_file_signatures`] as the dispatch found them.
    files: String,
}

/// The changes a plan makes to the environment a shim was given.
#[derive(Debug, PartialEq)]
struct ChildEnv {
    set: EnvMap,
    remove: BTreeSet<String>,
}

impl ChildEnv {
    fn applied_to(&self, env: &EnvMap) -> EnvMap {
        let mut env = env.clone();
        for key in &self.remove {
            env.remove(key);
        }
        env.extend(self.set.clone());
        env
    }
}

fn fingerprint(env: &EnvMap, keys: &[String]) -> String {
    hash_to_str(
        &keys
            .iter()
            .map(|key| (key, env.get(key)))
            .collect::<Vec<_>>(),
    )
}

/// The identity of each file the shell's session was built from, as it is now.
///
/// The session check knows an edited file by a modification time later than the session's.
/// A file put in place with an earlier one (`cp -p`, a restored backup, an unpacked archive)
/// passes that check, and the prompt would not load it either, but a full dispatch does. A plan
/// is therefore tied to the files it was made from. The change time is included because
/// writing a file always moves it, whatever the modification time is set to afterwards.
fn session_file_signatures() -> String {
    use std::os::unix::fs::MetadataExt;
    hash_to_str(
        &hook_env::session_files(&hook_env::PREV_SESSION)
            .map(|path| {
                let stat = path.metadata().ok().map(|stat| {
                    (
                        stat.ino(),
                        stat.size(),
                        (stat.mtime(), stat.mtime_nsec()),
                        (stat.ctime(), stat.ctime_nsec()),
                    )
                });
                (path, stat)
            })
            .collect::<Vec<_>>(),
    )
}

/// Gives SIGINT its default action and returns what it was.
///
/// A shell starts `cargo build &` in a script with SIGINT ignored. The full dispatch runs
/// under mise's own SIGINT handler, and a signal with a handler is back to its default action
/// in the program that process execs, so its command never starts with SIGINT ignored. A
/// replay hands its command the same.
fn default_sigint() -> Option<nix::sys::signal::SigHandler> {
    use nix::sys::signal::{SigHandler, Signal, signal};
    // SAFETY: the default action runs no code in this process.
    unsafe { signal(Signal::SIGINT, SigHandler::SigDfl) }.ok()
}

fn restore_sigint(previous: Option<nix::sys::signal::SigHandler>) {
    if let Some(previous) = previous {
        // SAFETY: this puts back the action the process had, which mise did not install.
        let _ = unsafe { nix::sys::signal::signal(nix::sys::signal::Signal::SIGINT, previous) };
    }
}

fn plan_path(cwd: &Path, shim: &str) -> PathBuf {
    dirs::CACHE
        .join("wrapper-plans")
        .join(format!("{}.json", hash_to_str(&(cwd, shim))))
}

impl Plan {
    fn read(path: &Path) -> Option<Self> {
        let raw = std::fs::read(path).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    fn write(&self, path: &Path) -> jdx_err::Result<()> {
        if let Some(dir) = path.parent() {
            file::create_dir_all(dir)?;
        }
        // Renamed into place so a shim that starts meanwhile reads a whole plan or none.
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Whether the plan was written for what this process inherited: the same shell session,
    /// directory and command, and the same values in every variable the dispatch depended on.
    fn matches(&self, inherited: &Inherited, shim: &str) -> bool {
        self.v == PLAN_VERSION
            && self.mise == env!("CARGO_PKG_VERSION")
            && self.session == inherited.session
            && self.cwd == inherited.cwd
            && self.shim == shim
            && self.files == inherited.files
            && self.fingerprint == fingerprint(&inherited.env, &self.watched)
    }

    /// The environment changes the recorded dispatch made, given what this process inherited.
    fn child_env(&self, inherited: &EnvMap, pristine: &EnvMap) -> Option<ChildEnv> {
        let mut set = self.set.clone();
        if let Some(diff) = &self.diff {
            let env = diff
                .keys
                .iter()
                .map(|key| {
                    let value = set.get(key).or_else(|| inherited.get(key))?;
                    Some((key.clone(), value.clone()))
                })
                .collect::<Option<EnvMap>>()?;
            set.insert(
                DIFF_ENV.to_string(),
                child_env_diff(pristine, &diff.remove, &env).ok()?,
            );
        }
        Some(ChildEnv {
            set,
            remove: self.remove.clone(),
        })
    }
}

/// Runs the command a wrapper shim ran last time, when nothing it depended on has changed.
/// Returns to let mise handle the shim in full; does not return when the command starts.
pub(crate) fn try_exec(args: &[String]) {
    let Some(bin_name) = args
        .first()
        .and_then(|argv0| Path::new(argv0).file_name())
        .and_then(OsStr::to_str)
    else {
        return;
    };
    if env::is_mise_binary(bin_name) {
        return;
    }
    let Ok(session) = std::env::var(SESSION_ENV) else {
        return;
    };
    // Each of these makes the dispatch depend on more than the session and the environment:
    // a task's tools, a daemon command to render, a shim that is not this binary, secrets a
    // parent mise handed down, which the dispatch withholds from the command.
    let dispatch_differs = [
        TASK_TOOL_ARGS_ENV,
        crate::toolset::PROJECT_TOOLS_ONLY_ENV,
        crate::cli::exec::PITCHFORK_TEMPLATE_CONTEXT_ENV,
        env::MISE_SHIM_PATH_ENV,
        env::SECRET_KEYS_MARKER,
    ]
    .iter()
    .any(|key| std::env::var_os(key).is_some());
    // `cli::run` takes a second argument of `tool-stub` for mise's own command.
    if dispatch_differs || args.get(1).is_some_and(|arg| arg == "tool-stub") {
        return;
    }
    *env::ARGS.write().unwrap() = args.to_vec();
    if crate::cli::init_miserc(&[]).is_err() {
        return;
    }
    let Some(cwd) = dirs::CWD.clone() else {
        return;
    };
    let inherited = INHERITED.get_or_init(|| Inherited {
        env: env::vars_safe().collect(),
        cwd,
        session: hash_to_str(&session),
        files: session_file_signatures(),
    });
    let shim = command_name_without_exe_suffix(bin_name);
    let Some(plan) = Plan::read(&plan_path(&inherited.cwd, shim)) else {
        return;
    };
    if !plan.matches(inherited, shim) || !hook_env::session_is_current() {
        return;
    }
    let Some(child) = plan.child_env(&inherited.env, &env::PRISTINE_ENV) else {
        return;
    };
    // As in the full dispatch, the command inherits the lock on its flake shell's files.
    let _held = match &plan.flake {
        Some(inputs) => match inputs.share_with_children() {
            Some(held) => Some(held),
            None => return,
        },
        None => None,
    };
    let touched: Vec<(&String, Option<OsString>)> = child
        .set
        .keys()
        .chain(&child.remove)
        .map(|key| (key, std::env::var_os(key)))
        .collect();
    for key in &child.remove {
        env::remove_var(key);
    }
    for (key, value) in &child.set {
        env::set_var(key, value);
    }
    let argv: Vec<OsString> = plan
        .args
        .iter()
        .map(OsString::from)
        .chain(std::env::args_os().skip(1))
        .collect();
    let sigint = default_sigint();
    // Returns only when the command could not start, such as after its tool was uninstalled.
    // Give mise the environment it was started with and let it report what is wrong.
    let _ = exec::Command::new(&plan.program).args(&argv).exec();
    restore_sigint(sigint);
    for (key, value) in touched {
        match value {
            Some(value) => env::set_var(key, value),
            None => env::remove_var(key),
        }
    }
}

/// Why another call of the wrapper `shim` runs can need more than its command: a template can
/// render differently for other arguments or another environment, and a daemon can have stopped.
fn differs_per_call(config: &Config, ts: &Toolset, shim: &str) -> Option<&'static str> {
    let Ok(wrappers) = load_command_wrappers(
        &config.config_files,
        ts.versions.values().flat_map(|versions| &versions.requests),
    ) else {
        return Some("the wrappers could not be read");
    };
    wrappers
        .iter()
        .filter(|(name, _)| same_command_name(name, shim))
        .find_map(|(_, wrapper)| {
            if wrapper.daemons().is_some() {
                return Some("the wrapper has daemons");
            }
            std::iter::once(wrapper.command())
                .chain(wrapper.args().iter().map(String::as_str))
                .chain(wrapper.env().values().map(String::as_str))
                .any(crate::tera::contains_template_syntax)
                .then_some("the wrapper is a template")
        })
}

/// Marks the wrapper dispatch this process is about to make as one to record, when its result
/// can stand for the next call's. `wrapper` is the rendered wrapper `shim` runs.
pub(crate) fn arm(
    config: &Config,
    ts: &Toolset,
    shim: &str,
    wrapper: &CommandWrapper,
    layer: Option<&FlakeLayer>,
    completing: bool,
) {
    let Some(inherited) = INHERITED.get() else {
        return;
    };
    if !Settings::get().shims.wrapper_cache {
        let _ = std::fs::remove_file(plan_path(&inherited.cwd, shim));
        return;
    }
    let reason = if completing {
        // Completion resolves tools offline, which is not what a normal call does.
        Some("completing a word")
    } else if !env::INHERITED_SECRET_KEYS.is_empty() {
        Some("a parent mise handed this process secrets")
    } else if tool_update::any_opted_in(ts) {
        // The dispatch checks for an update when one is due.
        Some("a tool opted in to auto_update")
    } else if let Some(reason) = differs_per_call(config, ts, shim) {
        Some(reason)
    } else if Path::new(wrapper.command()).file_name() == Some(OsStr::new("fish")) {
        // `mise x` passes fish its environment in arguments it builds per run.
        Some("the wrapper runs fish")
    } else if !hook_env::session_is_current() {
        Some("the shell's session is out of date")
    } else {
        None
    };
    if let Some(reason) = reason {
        trace!("shim[{shim}] not recording the wrapper dispatch: {reason}");
        return;
    }
    let literal = wrapper
        .env()
        .keys()
        .cloned()
        .chain(
            env::mise_env_for_child()
                .into_iter()
                .map(|(key, _)| key.to_string()),
        )
        .chain([ACTIVE_WRAPPERS_ENV, SHIM_ENV, env::PATH_KEY.as_str()].map(String::from))
        .collect();
    *RECORDING.lock().unwrap() = Some(Recording {
        shim: shim.to_string(),
        args: wrapper.args().to_vec(),
        literal,
        managed: BTreeSet::new(),
        diff: None,
        flake: layer.map(FlakeLayer::inputs),
    });
}

/// Gives up recording this dispatch, because of something a replay would not repeat.
pub(crate) fn disarm(reason: &str) {
    if RECORDING.lock().unwrap().take().is_some() {
        trace!("not recording the wrapper dispatch: {reason}");
    }
}

/// Notes the variables the dispatch sets and removes, and what it builds `__MISE_DIFF` from.
pub(crate) fn note_child_env(env: &EnvMap, env_remove: &BTreeSet<String>) {
    if let Some(recording) = RECORDING.lock().unwrap().as_mut() {
        recording.managed = env.keys().chain(env_remove).cloned().collect();
        recording.diff = Some(DiffInputs {
            keys: env.keys().cloned().collect(),
            remove: env_remove.clone(),
        });
    }
}

/// Writes the plan for the dispatch that is about to run `program`. Called once the process
/// holds the environment the command gets.
#[cfg(not(test))]
pub(crate) fn save(program: &OsStr) {
    let Some(recording) = RECORDING.lock().unwrap().take() else {
        return;
    };
    let Some(inherited) = INHERITED.get() else {
        return;
    };
    let shim = recording.shim.clone();
    let now = env::vars_safe().collect();
    match plan_for(recording, inherited, &env::PRISTINE_ENV, program, &now) {
        Ok(plan) => match plan.write(&plan_path(&plan.cwd, &plan.shim)) {
            Ok(()) => trace!("shim[{shim}] recorded the wrapper dispatch"),
            Err(err) => trace!("shim[{shim}] could not record the wrapper dispatch: {err:#}"),
        },
        Err(reason) => trace!("shim[{shim}] not recording the wrapper dispatch: {reason}"),
    }
}

/// The plan that turns the `inherited` environment into `now`, the one `program` is about to
/// get, or why this dispatch cannot be replayed. `pristine` is the environment without what
/// an enclosing mise added.
fn plan_for(
    recording: Recording,
    inherited: &Inherited,
    pristine: &EnvMap,
    program: &OsStr,
    now: &EnvMap,
) -> Result<Plan, String> {
    // A `cd` setting moves the command to another directory, which a replay would not.
    if std::env::current_dir().ok().as_ref() != Some(&inherited.cwd) {
        return Err("the working directory changed".into());
    }
    let mut set: EnvMap = now
        .iter()
        .filter(|(key, value)| inherited.env.get(*key) != Some(*value))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    // Every variable the config unsets is removed again, not only those the shell held when
    // this was recorded. One whose value is not UTF-8 is in neither map here, so a later call
    // that holds such a value looks the same as this one and still has to lose it.
    let unset = recording.diff.iter().flat_map(|diff| &diff.remove);
    let remove: BTreeSet<String> = inherited
        .env
        .keys()
        .chain(unset)
        .filter(|key| !now.contains_key(*key))
        .cloned()
        .collect();
    let diff = match set.remove(DIFF_ENV) {
        Some(_) => Some(
            recording
                .diff
                .ok_or("its __MISE_DIFF has no known source")?,
        ),
        None => None,
    };
    // Anything else the dispatch changed is a value the shell does not hold, such as an
    // `[env]` variable changed since the prompt. Replaying it would mean storing it.
    if let Some(key) = set.keys().find(|key| !recording.literal.contains(*key)) {
        return Err(format!("{key} differs from the shell's value"));
    }
    let watched: BTreeSet<String> = recording
        .managed
        .into_iter()
        .chain(set.keys().cloned())
        .chain(remove.iter().cloned())
        .chain([DIFF_ENV.to_string(), env::PATH_KEY.to_string()])
        .collect();
    let watched: Vec<String> = watched.into_iter().collect();
    let plan = Plan {
        v: PLAN_VERSION,
        mise: env!("CARGO_PKG_VERSION").to_string(),
        session: inherited.session.clone(),
        cwd: inherited.cwd.clone(),
        shim: recording.shim,
        program: PathBuf::from(program),
        args: recording.args,
        set,
        remove,
        diff,
        flake: recording.flake,
        fingerprint: fingerprint(&inherited.env, &watched),
        watched,
        files: inherited.files.clone(),
    };
    // The plan is only good if replaying it gives the command exactly this environment.
    let replayed = plan
        .child_env(&inherited.env, pristine)
        .map(|child| child.applied_to(&inherited.env));
    if replayed.as_ref() != Some(now) {
        return Err("a replay would not reproduce its environment".into());
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn env(pairs: &[(&str, &str)]) -> EnvMap {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    fn inherited(pairs: &[(&str, &str)]) -> Inherited {
        Inherited {
            env: env(pairs),
            cwd: std::env::current_dir().unwrap(),
            session: "session".into(),
            files: "files".into(),
        }
    }

    fn recording(literal: &[&str], managed: &[&str]) -> Recording {
        Recording {
            shim: "cargo".into(),
            args: vec!["--wrapped".into()],
            literal: literal.iter().map(|key| key.to_string()).collect(),
            managed: managed.iter().map(|key| key.to_string()).collect(),
            diff: None,
            flake: None,
        }
    }

    const SHELL: &[(&str, &str)] = &[("PATH", "/tools:/usr/bin"), ("FOO", "from-config")];

    #[test]
    fn a_plan_replays_the_wrappers_own_changes() {
        let inherited = inherited(SHELL);
        let mut now = inherited.env.clone();
        now.insert("MBX_CARGO_SHIM_MODE".into(), "1".into());
        now.insert(ACTIVE_WRAPPERS_ENV.into(), r#"["cargo"]"#.into());
        let plan = plan_for(
            recording(
                &["MBX_CARGO_SHIM_MODE", ACTIVE_WRAPPERS_ENV],
                &["FOO", "PATH"],
            ),
            &inherited,
            &EnvMap::new(),
            OsStr::new("/tools/mbx"),
            &now,
        )
        .unwrap();
        assert_eq!(plan.program, PathBuf::from("/tools/mbx"));
        assert_eq!(plan.args, vec!["--wrapped".to_string()]);
        assert_eq!(
            plan.set,
            env(&[
                ("MBX_CARGO_SHIM_MODE", "1"),
                (ACTIVE_WRAPPERS_ENV, r#"["cargo"]"#)
            ])
        );
        assert!(plan.matches(&inherited, "cargo"));
        let child = plan.child_env(&inherited.env, &EnvMap::new()).unwrap();
        assert_eq!(child.applied_to(&inherited.env), now);
    }

    #[test]
    fn a_value_the_shell_does_not_hold_is_not_recorded() {
        let inherited = inherited(SHELL);
        let mut now = inherited.env.clone();
        now.insert("FOO".into(), "changed-since-the-prompt".into());
        let err = plan_for(
            recording(&["MBX_CARGO_SHIM_MODE"], &["FOO"]),
            &inherited,
            &EnvMap::new(),
            OsStr::new("/tools/mbx"),
            &now,
        )
        .unwrap_err();
        assert_eq!(err, "FOO differs from the shell's value");
    }

    #[test]
    fn a_plan_is_not_used_once_a_managed_variable_changes() {
        let before = inherited(SHELL);
        let mut now = before.env.clone();
        now.insert("MBX_CARGO_SHIM_MODE".into(), "1".into());
        let plan = plan_for(
            recording(&["MBX_CARGO_SHIM_MODE"], &["FOO"]),
            &before,
            &EnvMap::new(),
            OsStr::new("/tools/mbx"),
            &now,
        )
        .unwrap();
        // `FOO` is not something the plan sets, but the dispatch would set it back.
        let after = inherited(&[("PATH", "/tools:/usr/bin"), ("FOO", "set-by-hand")]);
        assert!(!plan.matches(&after, "cargo"));
        // PATH and `__MISE_DIFF` decide what the dispatch builds, so they always count.
        let after = inherited(&[("PATH", "/mine:/tools:/usr/bin"), ("FOO", "from-config")]);
        assert!(!plan.matches(&after, "cargo"));
        let mut after = inherited(SHELL);
        after.env.insert(DIFF_ENV.into(), "another".into());
        assert!(!plan.matches(&after, "cargo"));
    }

    #[test]
    fn a_plan_is_for_one_session_command_and_version() {
        let inherited = inherited(SHELL);
        let mut now = inherited.env.clone();
        now.insert("MBX_CARGO_SHIM_MODE".into(), "1".into());
        let plan = || {
            plan_for(
                recording(&["MBX_CARGO_SHIM_MODE"], &[]),
                &inherited,
                &EnvMap::new(),
                OsStr::new("/tools/mbx"),
                &now,
            )
            .unwrap()
        };
        assert!(plan().matches(&inherited, "cargo"));
        assert!(!plan().matches(&inherited, "rustc"));
        let other_session = Inherited {
            session: "later".into(),
            ..self::inherited(SHELL)
        };
        assert!(!plan().matches(&other_session, "cargo"));
        let mut older = plan();
        older.mise = "2020.1.0".into();
        assert!(!older.matches(&inherited, "cargo"));
        let mut newer_format = plan();
        newer_format.v += 1;
        assert!(!newer_format.matches(&inherited, "cargo"));
        // A config put back in place with an earlier modification time.
        let replaced_file = Inherited {
            files: "other files".into(),
            ..self::inherited(SHELL)
        };
        assert!(!plan().matches(&replaced_file, "cargo"));
    }

    #[test]
    fn mise_diff_is_rebuilt_from_the_inherited_values() {
        let pristine = env(&[("PATH", "/usr/bin")]);
        let inherited = inherited(SHELL);
        let keys = vec!["FOO".to_string(), "MBX_CARGO_SHIM_MODE".to_string()];
        let child = env(&[("FOO", "from-config"), ("MBX_CARGO_SHIM_MODE", "1")]);
        let diff = child_env_diff(&pristine, &BTreeSet::new(), &child).unwrap();
        let plan = Plan {
            v: PLAN_VERSION,
            mise: env!("CARGO_PKG_VERSION").into(),
            session: "session".into(),
            cwd: inherited.cwd.clone(),
            shim: "cargo".into(),
            program: "/tools/mbx".into(),
            args: vec![],
            set: env(&[("MBX_CARGO_SHIM_MODE", "1")]),
            remove: BTreeSet::new(),
            diff: Some(DiffInputs {
                keys,
                remove: BTreeSet::new(),
            }),
            flake: None,
            watched: vec![],
            fingerprint: String::new(),
            files: String::new(),
        };
        let replayed = plan.child_env(&inherited.env, &pristine).unwrap();
        assert_eq!(replayed.set.get(DIFF_ENV), Some(&diff));
        // The plan itself holds no value from the config.
        assert!(
            !serde_json::to_string(&plan)
                .unwrap()
                .contains("from-config")
        );
        // A variable the diff was built from is gone: the plan cannot stand for this call.
        let without_foo = env(&[("PATH", "/tools:/usr/bin")]);
        assert_eq!(plan.child_env(&without_foo, &pristine), None);
    }

    #[test]
    fn a_plan_reads_back_as_written() {
        let inherited = inherited(SHELL);
        let mut now = inherited.env.clone();
        now.insert("MBX_CARGO_SHIM_MODE".into(), "1".into());
        let plan = plan_for(
            recording(&["MBX_CARGO_SHIM_MODE"], &["FOO"]),
            &inherited,
            &EnvMap::new(),
            OsStr::new("/tools/mbx"),
            &now,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plans").join("cargo.json");
        assert_eq!(Plan::read(&path), None);
        plan.write(&path).unwrap();
        assert_eq!(Plan::read(&path), Some(plan));
        // Nothing but the plan is left behind, and a damaged one is no plan.
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
        std::fs::write(&path, "{").unwrap();
        assert_eq!(Plan::read(&path), None);
    }

    #[test]
    fn a_removed_variable_is_removed_again() {
        let inherited = inherited(&[("PATH", "/usr/bin"), ("__MISE_SHIM_FALLBACK_CHAIN", "{}")]);
        let now = env(&[("PATH", "/usr/bin")]);
        let plan = plan_for(
            recording(&[], &[]),
            &inherited,
            &EnvMap::new(),
            OsStr::new("/tools/mbx"),
            &now,
        )
        .unwrap();
        assert_eq!(
            plan.remove,
            BTreeSet::from(["__MISE_SHIM_FALLBACK_CHAIN".to_string()])
        );
        let child = plan.child_env(&inherited.env, &EnvMap::new()).unwrap();
        assert_eq!(child.applied_to(&inherited.env), now);
    }

    #[test]
    fn a_variable_the_config_unsets_is_removed_whatever_the_shell_holds() {
        // `[env] FOO = false`, recorded in a shell that has no FOO, or one whose value is not
        // UTF-8 and so is not in the map.
        let inherited = inherited(&[("PATH", "/usr/bin")]);
        let now = inherited.env.clone();
        let mut recording = recording(&[], &["FOO"]);
        recording.diff = Some(DiffInputs {
            keys: vec![],
            remove: BTreeSet::from(["FOO".to_string()]),
        });
        let plan = plan_for(
            recording,
            &inherited,
            &EnvMap::new(),
            OsStr::new("/tools/mbx"),
            &now,
        )
        .unwrap();
        assert_eq!(plan.remove, BTreeSet::from(["FOO".to_string()]));
        assert!(plan.matches(&inherited, "cargo"));
        assert!(plan.watched.iter().any(|i| i == "FOO"));
    }
}
