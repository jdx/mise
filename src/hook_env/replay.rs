//! Printing an agent's last environment again without loading the config.
//!
//! An agent runs each command in a new shell, so `__MISE_SESSION` never reaches the next
//! `hook-env` and its fast path has nothing to compare with. `--session-dir` names a directory
//! where the session is kept instead, next to the output it belongs to. The checks that let an
//! activated shell's prompt exit early decide whether it is current, so what is kept is as fresh
//! as that prompt. The new shell also has to start from the same environment.
//!
//! The plugins for OpenCode and Pi run `mise env --json --require-trust` for each command instead,
//! because they set the variables themselves. mise keeps the result of exactly that command line
//! the same way, in its own state directory.
//!
//! The files hold the values of `[env]`, so the caller does not save one with values that the
//! environment cache would not store either. A value the shell had before mise is not written:
//! only its name is, and a replay takes the value from the environment it was given, which it
//! has checked is the same one.

use super::{
    HookEnvSession, WatchFilePattern, build_env_commands, build_session, clear_old_env_patches,
    mtime_to_millis, session_paths,
};
use crate::config::env_directive::venv::VenvState;
use crate::config::{Config, Settings, SettingsExt};
use crate::env::PATH_KEY;
use crate::env_diff::{EnvDiff, EnvDiffOperation, EnvDiffPatches, EnvMap};
use crate::hash::hash_to_str;
use crate::shell::{ShellType, get_shell};
use crate::toolset::SplitEnv;
use crate::toolset::env_cache::CachedEnv;
use crate::{dirs, env, tool_update};
use jdx_err::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

/// Bumped when an entry written by this code must not be read by code that differs from it.
const ENTRY_VERSION: u32 = 2;
const ENV_ONLY_ENV: &str = "__MISE_HOOK_ENV_ONLY";
const SESSION_DIR_ENV: &str = "__MISE_HOOK_ENV_SESSION_DIR";

/// The arguments the agent plugins look an environment up with.
const AGENT_ENV_ARGS: [&str; 3] = ["env", "--json", "--require-trust"];
/// Names the format in [`entry_path`], where the others are shells.
const JSON: &str = "json";

const DIFF_ENV: &str = "__MISE_DIFF";
const DIRENV_DIFF_ENV: &str = "DIRENV_DIFF";

/// Why [`discard`] is called for an environment that is not [`SplitEnv::cacheable`].
pub const NOT_CACHEABLE: &str =
    "a tool failed, or it has decrypted or redacted values or a directive that is not cacheable";

/// Variables that differ between two shells, which would leave nothing to reuse. A config that
/// reads one gets the value of the run that was kept.
const IGNORED_ENV: [&str; 5] = ["_", "SHLVL", "OLDPWD", "TRACEPARENT", "TRACESTATE"];

/// What this process started from, before it read a config.
static START: OnceLock<Start> = OnceLock::new();

struct Start {
    at: SystemTime,
    /// [`env_fingerprint`] before mise changed any of it.
    env: String,
}

impl Start {
    fn now() -> Self {
        Self {
            at: SystemTime::now(),
            env: env_fingerprint(env::vars_safe()),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    v: u32,
    /// The mise version that wrote the entry.
    mise: String,
    /// [`Start::env`] of the run that wrote it.
    env: String,
    /// When to stop using it, in milliseconds since the epoch.
    expires: u128,
    session: HookEnvSession,
    /// A prompt misses a new virtualenv until something else changes, but an agent that ran
    /// `uv sync` needs it in its next command.
    venvs: VenvState,
    patches: Vec<Patch>,
}

/// An [`EnvDiffOperation`] without the values the shell had before mise.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum Patch {
    Set(String, String),
    /// Set the variable to the value it has in the pristine environment.
    Caller(String),
    Remove(String),
    /// Set `__MISE_DIFF`, whose `old` values are the pristine ones.
    Diff {
        v: u32,
        old: Vec<String>,
        new: Vec<(String, String)>,
        #[serde(with = "session_paths")]
        path: Vec<PathBuf>,
    },
}

impl Patch {
    /// `None` when the patch holds an earlier value that `pristine` does not.
    fn new(op: &EnvDiffOperation, pristine: &EnvMap) -> Option<Self> {
        Some(match op {
            EnvDiffOperation::Remove(key) => Self::Remove(key.clone()),
            EnvDiffOperation::Add(key, value) | EnvDiffOperation::Change(key, value) => {
                if key == DIFF_ENV {
                    let diff = EnvDiff::deserialize(value).ok()?;
                    if diff.old.iter().any(|(k, v)| pristine.get(k) != Some(v)) {
                        return None;
                    }
                    Self::Diff {
                        v: diff.v,
                        old: diff.old.into_keys().collect(),
                        new: diff.new.into_iter().collect(),
                        path: diff.path,
                    }
                } else if key == DIRENV_DIFF_ENV {
                    // It holds what direnv set and what the shell had before that.
                    return None;
                } else if key != PATH_KEY.as_str() && pristine.get(key) == Some(value) {
                    Self::Caller(key.clone())
                } else {
                    Self::Set(key.clone(), value.clone())
                }
            }
        })
    }

    fn into_op(self, pristine: &EnvMap) -> Option<EnvDiffOperation> {
        let caller = |key: String| {
            let value = pristine.get(&key)?.clone();
            Some((key, value))
        };
        Some(match self {
            Self::Set(key, value) => EnvDiffOperation::Add(key, value),
            Self::Caller(key) => {
                let (key, value) = caller(key)?;
                EnvDiffOperation::Add(key, value)
            }
            Self::Remove(key) => EnvDiffOperation::Remove(key),
            Self::Diff { v, old, new, path } => {
                // Its `new` values are digests already, which `EnvDiff::serialize` would hash.
                let diff = EnvDiff {
                    v,
                    old: old.into_iter().map(caller).collect::<Option<_>>()?,
                    new: new.into_iter().collect(),
                    path,
                };
                EnvDiffOperation::Add(DIFF_ENV.into(), super::serialize(&diff).ok()?)
            }
        })
    }
}

impl Entry {
    /// Whether a run that starts from the environment `inherited` would print this entry's output.
    fn is_current(&self, inherited: &str) -> bool {
        self.v == ENTRY_VERSION
            && self.mise == env!("CARGO_PKG_VERSION")
            && self.env == inherited
            && mtime_to_millis(SystemTime::now()) < self.expires
            // Beside variables this covers which certificates and fonts there are on macOS.
            && self.session.env_var_hash == super::get_mise_env_vars_hashed()
            && !super::session_files_changed(&self.session, drop)
            && !super::deps_sources_changed(&self.session)
            && !super::flake_changed(&self.session)
            && !super::deps_reminder_due(&self.session)
            && !self.venvs.changed()
    }
}

/// The options of a `hook-env` command line that decide whether it can be replayed.
#[derive(Debug, Default, PartialEq)]
struct Request {
    shell: Option<ShellType>,
    session_dir: Option<PathBuf>,
    env_only: bool,
}

impl Request {
    /// Reads `args`, the arguments after `hook-env`, before the command line can be parsed in
    /// full. `None` when they hold anything but the options a replay knows how to honor.
    fn parse(args: &[String], var: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let mut request = Request {
            shell: None,
            session_dir: var(SESSION_DIR_ENV)
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from),
            env_only: var(ENV_ONLY_ENV).is_some_and(|value| is_truthy(&value)),
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let (name, value) = match arg.split_once('=') {
                Some((name, value)) if name.starts_with("--") => (name, Some(value.to_string())),
                _ => (arg.as_str(), None),
            };
            match name {
                "--env-only" if value.is_none() => request.env_only = true,
                "-s" | "--shell" => {
                    let name = value.or_else(|| args.next().cloned())?;
                    // `parse` also takes a path or `sh`, which the option refuses.
                    let shell: ShellType = name.parse().ok()?;
                    if name != shell.to_string() && name != "powershell" {
                        return None;
                    }
                    request.shell = Some(shell);
                }
                "--session-dir" => {
                    request.session_dir =
                        Some(PathBuf::from(value.or_else(|| args.next().cloned())?));
                }
                _ => return None,
            }
        }
        Some(request)
    }
}

/// Whether this is a `hook-env` that sets up aliases and hooks too. Read from the arguments
/// because the early exit comes before they are parsed.
pub(super) fn sets_up_whole_shell() -> bool {
    let args = env::ARGS.read().unwrap();
    args.iter().any(|arg| arg == "hook-env")
        && !args.iter().any(|arg| arg == "--env-only")
        && !env::var(ENV_ONLY_ENV).is_ok_and(|value| is_truthy(&value))
}

fn is_truthy(value: &str) -> bool {
    value == "1" || value == "true"
}

fn env_fingerprint(vars: impl Iterator<Item = (String, String)>) -> String {
    let mut vars: Vec<_> = vars
        .filter(|(key, _)| !IGNORED_ENV.contains(&key.as_str()))
        .collect();
    vars.sort();
    // `.miserc.toml` decides which config files load, and is not one of the session's files.
    let miserc = format!("{:?}", crate::config::miserc::get());
    // The session compares these with its newest file, so a config dated in the future would hide
    // that trust was taken back.
    let trust = [&*dirs::TRUSTED_CONFIGS, &*dirs::IGNORED_CONFIGS]
        .map(|dir| dir.metadata().and_then(|dir| dir.modified()).ok());
    hash_to_str(&(vars, &*env::MISE_ENV, miserc, trust))
}

/// The file in `dir` for the current directory and `format`, a shell or [`JSON`].
fn entry_path(dir: &Path, format: &str) -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    let name = hash_to_str(&(&cwd, format));
    Some(cwd.join(dir).join(name))
}

/// Answers `hook-env --env-only --session-dir` with what it printed last time, when nothing
/// that depends on has changed. Returns whether it did.
pub fn try_replay(args: &[String]) -> bool {
    let Some(request) = args
        .get(2..)
        .and_then(|args| Request::parse(args, |key| env::var(key).ok()))
    else {
        return false;
    };
    let (Some(dir), true) = (request.session_dir, request.env_only) else {
        return false;
    };
    // Without `--shell` a full run takes it from the environment, and so does this.
    let Some(shell) = get_shell(request.shell) else {
        return false;
    };
    let Some(patches) = kept(&dir, &shell.to_string()) else {
        return false;
    };
    // An opted-in tool's update check is due: the full run starts it.
    if tool_update::prompt_check_due() {
        return false;
    }
    let undo = clear_old_env_patches(&*shell);
    // A failed write means nobody reads the output, and a full run would only print it again.
    let _ = print(&format!(
        "{}{}",
        build_env_commands(&*shell, &undo),
        build_env_commands(&*shell, &patches)
    ));
    true
}

/// Answers an agent plugin's `mise env --json --require-trust` the same way. Returns whether it
/// did.
pub fn try_replay_env(args: &[String]) -> bool {
    if !is_agent_env(args) {
        return false;
    }
    let Some(patches) = kept(&agent_env_dir(), JSON) else {
        return false;
    };
    let Ok(json) = serde_json::to_string_pretty(&into_env(patches)) else {
        return false;
    };
    let _ = print(&format!("{json}\n"));
    true
}

/// Whether `args` is the lookup of an agent plugin, whose result is kept.
pub fn is_agent_env(args: &[String]) -> bool {
    args.get(1..).is_some_and(|args| args == AGENT_ENV_ARGS)
}

/// `mise cache clear` and `mise cache prune` delete what is in the environment cache's directory.
fn agent_env_dir() -> PathBuf {
    CachedEnv::cache_dir().join("agent")
}

fn into_env(patches: EnvDiffPatches) -> EnvMap {
    patches
        .into_iter()
        .filter_map(|patch| match patch {
            EnvDiffOperation::Add(key, value) | EnvDiffOperation::Change(key, value) => {
                Some((key, value))
            }
            EnvDiffOperation::Remove(_) => None,
        })
        .collect()
}

/// What an earlier run in this directory kept in `dir` for `format`, if it is still current.
fn kept(dir: &Path, format: &str) -> Option<EnvDiffPatches> {
    // mise changes to that directory only once it loads settings.
    if std::env::var_os("MISE_CD").is_some_and(|cd| !cd.is_empty()) {
        return None;
    }
    let start = START.get_or_init(Start::now);
    let raw = std::fs::read_to_string(entry_path(dir, format)?).ok()?;
    let entry: Entry = super::deserialize(raw).ok()?;
    if !entry.is_current(&start.env) {
        return None;
    }
    restore(entry.patches, &env::PRISTINE_ENV)
}

fn restore(patches: Vec<Patch>, pristine: &EnvMap) -> Option<EnvDiffPatches> {
    patches
        .into_iter()
        .map(|patch| patch.into_op(pristine))
        .collect()
}

fn print(output: &str) -> std::io::Result<()> {
    miseprint!("{output}")
}

/// Keeps what an agent plugin's lookup printed for the next one. Failing to is not an error.
pub async fn save_env(config: &Arc<Config>, split: &SplitEnv) {
    let dir = agent_env_dir();
    if !split.cacheable {
        return discard(&dir, JSON, NOT_CACHEABLE);
    }
    if crate::flake::selection(config).is_some() {
        // `mise env` does not record the files a flake shell depends on.
        return discard(&dir, JSON, "it uses a flake shell");
    }
    let session = async {
        let watch_files = config
            .watch_files()
            .await?
            .into_iter()
            .chain(split.watch_files.iter().map(|p| p.as_path().into()))
            .collect::<BTreeSet<WatchFilePattern>>();
        // The other arguments are for a shell's next prompt.
        build_session(
            config,
            Default::default(),
            Default::default(),
            Default::default(),
            watch_files,
            Default::default(),
            Default::default(),
        )
        .await
    };
    match session.await {
        Ok(session) => {
            let patches = split
                .env
                .iter()
                .map(|(key, value)| EnvDiffOperation::Add(key.clone(), value.clone()))
                .collect();
            save(config, &dir, JSON, session, &patches);
        }
        Err(err) => discard(&dir, JSON, &format!("{err:#}")),
    }
}

/// Keeps `patches`, what this run set, in `dir` for the next shell that starts like this one.
/// Failing to is not an error: a sandboxed agent may not be allowed to write there.
pub fn save(
    config: &Config,
    dir: &Path,
    format: &str,
    session: HookEnvSession,
    patches: &EnvDiffPatches,
) {
    let github = &Settings::get().github;
    if !github.oauth_export_env.trim().is_empty() && !github.oauth_client_id.trim().is_empty() {
        return discard(dir, format, "it can hold a GitHub token");
    }
    // `env_cache_redacted` makes these cacheable, but that cache is encrypted and this is not.
    if crate::config::has_config_redactions() {
        return discard(dir, format, "it has redacted values");
    }
    let Some(patches) = patches
        .iter()
        .map(|op| Patch::new(op, &env::PRISTINE_ENV))
        .collect::<Option<Vec<_>>>()
    else {
        return discard(dir, format, "it has values from before mise");
    };
    // Not set when the command line has options a replay does not know.
    let (Some(start), Some(path)) = (START.get(), entry_path(dir, format)) else {
        return;
    };
    if super::session_files_changed_during_run(&session, start.at) {
        return discard(dir, format, "a file it depends on was just written");
    }
    let entry = Entry {
        v: ENTRY_VERSION,
        mise: env!("CARGO_PKG_VERSION").to_string(),
        env: start.env.clone(),
        expires: mtime_to_millis(SystemTime::now())
            .saturating_add(Settings::get().env_cache_ttl().as_millis()),
        session,
        venvs: VenvState::new(config),
        patches,
    };
    match write(&path, &entry) {
        Ok(()) => debug!("kept the environment in {}", path.display()),
        Err(err) => debug!("could not keep the environment: {err:#}"),
    }
}

/// Removes what an earlier run kept, which this one replaces but must not write: it can hold a
/// value that has been marked `redact = true` since.
pub fn discard(dir: &Path, format: &str, reason: &str) {
    debug!("not keeping the environment: {reason}");
    if let Some(path) = entry_path(dir, format) {
        let _ = std::fs::remove_file(path);
    }
}

fn write(path: &Path, entry: &Entry) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    // Only its owner can read a temporary file, and it is renamed into place so a shell that
    // starts meanwhile reads a whole entry or none.
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(super::serialize(entry)?.as_bytes())?;
    tmp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn parse(args: &[&str], vars: &[(&str, &str)]) -> Option<Request> {
        let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        Request::parse(&args, |key| {
            vars.iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn reads_options_from_flags_and_variables() {
        let expected = Request {
            shell: Some(ShellType::Zsh),
            session_dir: Some("a=b".into()),
            env_only: true,
        };
        for args in [
            &["-s", "zsh", "--env-only", "--session-dir", "a=b"][..],
            &["--shell=zsh", "--session-dir=a=b", "--env-only"],
        ] {
            assert_eq!(parse(args, &[]).as_ref(), Some(&expected));
        }
        let vars = [(ENV_ONLY_ENV, "1"), (SESSION_DIR_ENV, "a=b")];
        assert_eq!(parse(&["-s", "zsh"], &vars), Some(expected));
    }

    #[test]
    fn leaves_other_command_lines_to_a_full_run() {
        for args in [
            &["-s", "zsh", "--force"][..],
            &["-s", "zsh", "-C", "dir"],
            &["-s"],
            &["-szsh"],
            &["-s", "sh"],
            &["--session-dir"],
        ] {
            assert_eq!(parse(args, &[]), None, "{args:?}");
        }
    }

    #[test]
    fn fingerprint_covers_all_but_the_ignored_variables() {
        let print = |vars: &[(&str, &str)]| env_fingerprint(map(vars).into_iter());
        let base = print(&[("A", "1"), ("B", "2")]);
        assert_eq!(
            print(&[("B", "2"), ("SHLVL", "3"), ("_", "x"), ("A", "1")]),
            base
        );
        assert_ne!(print(&[("A", "1"), ("B", "3")]), base);
        assert_ne!(print(&[("A", "1")]), base);
    }

    #[test]
    fn keeps_only_the_lookup_of_the_agent_plugins() {
        let is_agent_env = |args: &[&str]| {
            is_agent_env(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
        };
        assert!(is_agent_env(&["mise", "env", "--json", "--require-trust"]));
        for args in [
            &["mise", "env", "--json"][..],
            &["mise", "env", "--json", "--require-trust", "node@24"],
            &["mise", "-q", "env", "--json", "--require-trust"],
            &["mise"],
            &[],
        ] {
            assert!(!is_agent_env(args), "{args:?}");
        }
    }

    fn map(vars: &[(&str, &str)]) -> EnvMap {
        vars.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn patches_hold_no_value_the_shell_had_before() {
        let pristine = map(&[("TOKEN", "caller-secret"), ("KEPT", "caller-kept")]);
        let diff = EnvDiff::new(&pristine, map(&[("TOKEN", "project"), ("NEW", "1")]));
        let ops = vec![
            EnvDiffOperation::Change("TOKEN".into(), "project".into()),
            EnvDiffOperation::Add("KEPT".into(), "caller-kept".into()),
            EnvDiffOperation::Remove("GONE".into()),
            EnvDiffOperation::Add(DIFF_ENV.into(), diff.serialize().unwrap()),
        ];
        let patches: Vec<Patch> = ops
            .iter()
            .map(|op| Patch::new(op, &pristine).unwrap())
            .collect();
        let stored = format!("{patches:?}");
        assert!(stored.contains("project"));
        assert!(!stored.contains("caller-"), "{stored}");

        // A replay gives the shell exactly what the full run did.
        let shell = ShellType::Bash.as_shell();
        let restored = restore(patches, &pristine).unwrap();
        assert_eq!(
            build_env_commands(&*shell, &restored),
            build_env_commands(&*shell, &ops)
        );
        // An earlier value that is not the caller's has no other source.
        assert!(Patch::new(&ops[3], &map(&[("TOKEN", "other")])).is_none());
        // Nor is what direnv holds.
        let direnv = EnvDiffOperation::Change(DIRENV_DIFF_ENV.into(), "x".into());
        assert!(Patch::new(&direnv, &pristine).is_none());
    }
}
