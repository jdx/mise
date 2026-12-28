//! Printing the last `hook-env --env-only` output again without loading the config.
//!
//! An agent runs each command in a new shell, so `__MISE_SESSION` never reaches the next
//! `hook-env` and its fast path has nothing to compare with. `--session-dir` names a directory
//! where the session is kept instead, next to the output it belongs to. While the session is
//! current and the new shell starts from the same environment, that output is what a full run
//! would print.
//!
//! The files hold the values of `[env]`, so the caller does not save one with values that the
//! environment cache would not store either. A value the shell had before mise is not written:
//! only its name is, and a replay takes the value from the environment it was given, which it
//! has checked is the same one.

use super::{HookEnvSession, build_env_commands, clear_old_env_patches, session_paths};
use crate::config::{Settings, SettingsExt};
use crate::direnv::DirenvDiff;
use crate::env::PATH_KEY;
use crate::env_diff::{EnvDiff, EnvDiffOperation, EnvDiffPatches, EnvMap};
use crate::hash::hash_to_str;
use crate::shell::{Shell, ShellType, get_shell};
use crate::toolset::env_cache::made_at;
use crate::{env, tool_update};
use eyre::Result;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Bumped when an entry written by this code must not be read by code that differs from it.
const ENTRY_VERSION: u32 = 1;
const ENV_ONLY_ENV: &str = "__MISE_HOOK_ENV_ONLY";
const SESSION_DIR_ENV: &str = "__MISE_HOOK_ENV_SESSION_DIR";

const DIFF_ENV: &str = "__MISE_DIFF";
const DIRENV_DIFF_ENV: &str = "DIRENV_DIFF";

/// Set anew by the shell for each command it runs.
const LAST_COMMAND_ENV: &str = "_";
/// Variables that differ between two shells, and matter only to a config that names one.
const VOLATILE_ENV: [&str; 4] = ["SHLVL", "OLDPWD", "TRACEPARENT", "TRACESTATE"];

/// What this process was started with, before mise changed any of it.
struct Inherited {
    cwd: PathBuf,
    env: String,
    /// The same for [`VOLATILE_ENV`].
    volatile: String,
    /// [`super::discovered_configs`]
    configs: String,
    at: SystemTime,
}

static INHERITED: OnceLock<Inherited> = OnceLock::new();

/// The directory the process started in, before `--cd` or a setting moves it.
static STARTED_IN: OnceLock<PathBuf> = OnceLock::new();

pub fn record_start_dir() {
    if let Ok(cwd) = std::env::current_dir() {
        let _ = STARTED_IN.set(cwd);
    }
}

/// Set once the command line is parsed and is a `hook-env` that sets up aliases and hooks too.
static WHOLE_SHELL: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    v: u32,
    /// The mise version that wrote the entry.
    mise: String,
    shell: String,
    /// [`Inherited::env`] of the run that wrote it.
    env: String,
    /// [`Inherited::volatile`], when one of the session's files names such a variable.
    volatile: Option<String>,
    /// [`Inherited::configs`]
    configs: String,
    /// When to stop using it, in milliseconds since the epoch.
    expires: u128,
    /// [`HookEnvSession::file_signatures`] of `session`.
    files: String,
    session: HookEnvSession,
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
    /// Set `DIRENV_DIFF` to the pristine one with these values of `PATH`. The rest of it is
    /// what direnv set and what the shell had before that.
    Direnv {
        old_path: Option<String>,
        new_path: Option<String>,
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
                    let mut diff = DirenvDiff::parse(value).ok()?;
                    let mut caller = DirenvDiff::parse(pristine.get(key)?).ok()?;
                    let path = PATH_KEY.as_str();
                    let (old_path, new_path) = (diff.old.remove(path), diff.new.remove(path));
                    caller.old.remove(path);
                    caller.new.remove(path);
                    if (diff.old, diff.new) != (caller.old, caller.new) {
                        return None;
                    }
                    Self::Direnv { old_path, new_path }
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
            Self::Direnv { old_path, new_path } => {
                let mut diff = DirenvDiff::parse(pristine.get(DIRENV_DIFF_ENV)?).ok()?;
                let path = PATH_KEY.to_string();
                diff.old.extend(old_path.map(|value| (path.clone(), value)));
                diff.new.extend(new_path.map(|value| (path, value)));
                EnvDiffOperation::Add(DIRENV_DIFF_ENV.into(), diff.dump().ok()?)
            }
        })
    }
}

impl Entry {
    /// Whether a run that starts like `inherited` would print this entry's output.
    fn is_current(&self, inherited: &Inherited, shell: &str) -> bool {
        self.v == ENTRY_VERSION
            && self.mise == env!("CARGO_PKG_VERSION")
            && self.shell == shell
            && self.env == inherited.env
            && self.configs == inherited.configs
            && self
                .volatile
                .as_ref()
                .is_none_or(|volatile| *volatile == inherited.volatile)
            && self.session.dir.as_ref() == Some(&inherited.cwd)
            && super::mtime_to_millis(inherited.at) < self.expires
            && self.session.file_signatures() == self.files
            && !self.session.files_changed(drop)
            && !self.session.deps_sources_changed()
            && !self.session.flake_changed()
            && !self.session.deps_reminder_due()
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

/// Says that this run is a `hook-env` without `--env-only`.
pub(super) fn set_up_whole_shell() {
    WHOLE_SHELL.store(true, Ordering::Relaxed);
}

/// Whether this `hook-env` run was asked for tools and `[env]` alone. True for other commands,
/// which set nothing up in the shell.
pub(super) fn env_only_requested() -> bool {
    if WHOLE_SHELL.load(Ordering::Relaxed) {
        return false;
    }
    // The early exits come before parsing, and only for `hook-env` as the first argument.
    let args = env::ARGS.read().unwrap();
    args.get(1).is_none_or(|arg| arg != "hook-env")
        || args.iter().any(|arg| arg == "--env-only")
        || env::var(ENV_ONLY_ENV).is_ok_and(|value| is_truthy(&value))
}

fn is_truthy(value: &str) -> bool {
    value == "1" || value == "true"
}

/// Fingerprints of `vars`: of all but the volatile ones, and of those.
fn env_fingerprints(vars: impl Iterator<Item = (String, String)>) -> (String, String) {
    let mut vars: Vec<_> = vars.filter(|(key, _)| key != LAST_COMMAND_ENV).collect();
    vars.sort();
    let (volatile, vars): (Vec<_>, Vec<_>) = vars
        .into_iter()
        .partition(|(key, _)| VOLATILE_ENV.contains(&key.as_str()));
    // `.miserc.toml` decides which config files load, and is not one of the session's files.
    // Its settings rather than its times are compared, because it can hold templates.
    let miserc = format!("{:?}", crate::config::miserc::get());
    (
        hash_to_str(&(vars, &*env::MISE_ENV, miserc)),
        hash_to_str(&volatile),
    )
}

/// The file in `dir` for a shell in `cwd`, which a relative `dir` is relative to.
fn entry_path(dir: &Path, cwd: &Path, shell: &str) -> PathBuf {
    cwd.join(dir).join(hash_to_str(&(cwd, shell)))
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
    let shell_name = shell.to_string();
    let Some(cwd) = STARTED_IN.get().cloned() else {
        return false;
    };
    let inherited = INHERITED.get_or_init(|| {
        let (env, volatile) = env_fingerprints(env::vars_safe());
        Inherited {
            cwd,
            env,
            volatile,
            configs: super::discovered_configs(),
            at: SystemTime::now(),
        }
    });
    let Some(entry) = std::fs::read_to_string(entry_path(&dir, &inherited.cwd, &shell_name))
        .ok()
        .and_then(|raw| super::deserialize::<Entry>(raw).ok())
    else {
        return false;
    };
    // An opted-in tool's update check is due: the full run starts it.
    if !entry.is_current(inherited, &shell_name) || tool_update::prompt_check_due() {
        return false;
    }
    let Some(patches) = restore(entry.patches, &env::PRISTINE_ENV) else {
        return false;
    };
    let undo = clear_old_env_patches(&*shell);
    // A failed write means nobody reads the output, and a full run would only print it again.
    let _ = print(&format!(
        "{}{}",
        build_env_commands(&*shell, &undo),
        build_env_commands(&*shell, &patches)
    ));
    true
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

/// Keeps `patches`, what this run set, in `dir` for the next shell that starts like this one.
/// Failing to is not an error: a sandboxed agent may not be allowed to write there.
pub fn save(dir: &Path, shell: &dyn Shell, session: HookEnvSession, patches: &EnvDiffPatches) {
    let Some(inherited) = INHERITED.get() else {
        return;
    };
    let shell = shell.to_string();
    // Before the check for a recent change, so that one after this is not taken for the file the
    // output was made from.
    let files = session.file_signatures();
    if let Some(reason) = not_replayable(inherited, &session) {
        return discard(dir, &shell, reason);
    }
    let Some(patches) = patches
        .iter()
        .map(|op| Patch::new(op, &env::PRISTINE_ENV))
        .collect::<Option<Vec<_>>>()
    else {
        return discard(dir, &shell, "it has earlier values the shell does not hold");
    };
    let path = entry_path(dir, &inherited.cwd, &shell);
    let entry = Entry {
        v: ENTRY_VERSION,
        mise: env!("CARGO_PKG_VERSION").to_string(),
        shell,
        env: inherited.env.clone(),
        volatile: names_volatile_env(&session).then(|| inherited.volatile.clone()),
        configs: inherited.configs.clone(),
        expires: super::mtime_to_millis(made_at(inherited.at))
            .saturating_add(Settings::get().env_cache_ttl().as_millis()),
        files,
        session,
        patches,
    };
    match write(&path, &entry) {
        Ok(()) => debug!("hook-env: kept the environment in {}", path.display()),
        Err(err) => debug!("hook-env: could not keep the environment: {err:#}"),
    }
}

/// Removes what an earlier run kept, which this one replaces but must not write: it can hold a
/// value that has been marked `redact = true` since.
pub fn discard(dir: &Path, shell: &str, reason: &str) {
    debug!("hook-env: not keeping the environment: {reason}");
    if let Some(cwd) = STARTED_IN.get() {
        let _ = std::fs::remove_file(entry_path(dir, cwd, shell));
    }
}

/// Whether a file the session was built from mentions one of [`VOLATILE_ENV`], can build a
/// variable's name in a template, or cannot be searched for one. A template that dumps the whole environment, or a program that reads a
/// variable unasked, is not noticed.
fn names_volatile_env(session: &HookEnvSession) -> bool {
    session
        .files()
        .filter(|path| !session.moved_to_share(path) && path.is_file())
        .any(|path| may_name_volatile_env(path))
}

fn may_name_volatile_env(path: &Path) -> bool {
    const MAX_READ: u64 = 1024 * 1024;
    if path.metadata().is_ok_and(|stat| stat.len() > MAX_READ) {
        return true;
    }
    let Ok(content) = std::fs::read(path) else {
        return true;
    };
    let content = String::from_utf8_lossy(&content);
    VOLATILE_ENV
        .iter()
        .chain(&["get_env", "env["])
        .any(|name| content.contains(name))
}

/// Why a later run would not print what this one did, although the session looks the same.
fn not_replayable(inherited: &Inherited, session: &HookEnvSession) -> Option<&'static str> {
    let github = &Settings::get().github;
    if !github.oauth_export_env.trim().is_empty() && !github.oauth_client_id.trim().is_empty() {
        return Some("it can hold a GitHub token");
    }
    // `env_cache_redacted` makes these cacheable, but that cache is encrypted and this is not.
    if crate::config::has_config_redactions() {
        return Some("it has redacted values");
    }
    // `--cd` or a setting moved this run to a directory the next one does not start in.
    if session.dir.as_ref() != Some(&inherited.cwd)
        || std::env::current_dir().ok().as_ref() != Some(&inherited.cwd)
    {
        return Some("the working directory changed");
    }
    // A file changed while this run read it may not be what the output was made from, and the
    // entry would record it as it is now. The second before allows for coarse file times.
    let started = inherited
        .at
        .checked_sub(Duration::from_secs(1))
        .unwrap_or(UNIX_EPOCH);
    if session.last_change() >= super::mtime_to_millis(started) {
        return Some("a file it depends on just changed");
    }
    None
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
        let print = |vars: &[(&str, &str)]| env_fingerprints(map(vars).into_iter());
        let (base, volatile) = print(&[("A", "1"), ("B", "2")]);
        let other = print(&[("B", "2"), ("SHLVL", "3"), ("_", "x"), ("A", "1")]);
        assert_eq!(other.0, base);
        assert_ne!(other.1, volatile);
        assert_ne!(print(&[("A", "1"), ("B", "3")]).0, base);
        assert_ne!(print(&[("A", "1")]).0, base);
    }

    fn map(vars: &[(&str, &str)]) -> EnvMap {
        vars.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_direnv_diff_keeps_only_its_paths() {
        let diff = |old: &[(&str, &str)], new: &[(&str, &str)]| DirenvDiff {
            old: map(old).into_iter().collect(),
            new: map(new).into_iter().collect(),
        };
        let path = PATH_KEY.as_str();
        let direnv = diff(
            &[(path, "/bin"), ("TOKEN", "old-secret")],
            &[(path, "/direnv:/bin"), ("TOKEN", "new-secret")],
        );
        let updated = diff(
            &[(path, "/tool:/bin"), ("TOKEN", "old-secret")],
            &[(path, "/tool:/direnv:/bin"), ("TOKEN", "new-secret")],
        );
        let pristine = map(&[(DIRENV_DIFF_ENV, &direnv.dump().unwrap())]);
        let op = EnvDiffOperation::Change(DIRENV_DIFF_ENV.into(), updated.dump().unwrap());
        let patch = Patch::new(&op, &pristine).unwrap();
        assert_eq!(
            patch,
            Patch::Direnv {
                old_path: Some("/tool:/bin".into()),
                new_path: Some("/tool:/direnv:/bin".into()),
            }
        );
        let Some(EnvDiffOperation::Add(_, value)) = patch.into_op(&pristine) else {
            panic!("DIRENV_DIFF is not set");
        };
        let restored = DirenvDiff::parse(&value).unwrap();
        assert_eq!(restored.old, updated.old);
        assert_eq!(restored.new, updated.new);
        // Nothing to take the other values from.
        assert!(Patch::new(&op, &EnvMap::new()).is_none());
    }

    #[test]
    fn a_file_too_large_to_search_may_name_a_volatile_variable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mise.toml");
        for (content, expected) in [
            ("[env]\nA = '1'".to_string(), false),
            ("[env]\nA = '{{ env.TRACEPARENT }}'".to_string(), true),
            (
                "[env]\nA = \"{{ get_env(name='TRACE' ~ 'PARENT') }}\"".to_string(),
                true,
            ),
            ("#".repeat(1024 * 1024 + 1), true),
        ] {
            std::fs::write(&path, content).unwrap();
            assert_eq!(may_name_volatile_env(&path), expected);
        }
        assert!(may_name_volatile_env(&dir.path().join("missing")));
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
    }
}
