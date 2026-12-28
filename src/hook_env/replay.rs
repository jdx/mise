//! Printing the last `hook-env --env-only` output again without loading the config.
//!
//! An agent runs each command in a new shell, so `__MISE_SESSION` never reaches the next
//! `hook-env` and its fast path has nothing to compare with. `--session-dir` names a directory
//! where the session is kept instead, next to the output it belongs to. While the session is
//! current and the new shell starts from the same environment, that output is what a full run
//! would print.
//!
//! The output holds the values of `[env]`, so the caller does not save one with values that the
//! environment cache would not store either.

use super::HookEnvSession;
use crate::config::{Settings, SettingsExt};
use crate::hash::hash_to_str;
use crate::{dirs, env, tool_update};
use eyre::Result;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Bumped when an entry written by this code must not be read by code that differs from it.
const ENTRY_VERSION: u32 = 1;
const ENV_ONLY_ENV: &str = "__MISE_HOOK_ENV_ONLY";
const SESSION_DIR_ENV: &str = "__MISE_HOOK_ENV_SESSION_DIR";

/// Variables that differ between two shells without changing what mise builds for them.
const IGNORED_ENV: [&str; 5] = ["_", "SHLVL", "OLDPWD", "TRACEPARENT", "TRACESTATE"];

/// What this process was started with, before mise changed any of it.
struct Inherited {
    cwd: PathBuf,
    env: String,
    at: SystemTime,
}

static INHERITED: OnceLock<Inherited> = OnceLock::new();

#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    v: u32,
    /// The mise version that wrote the entry.
    mise: String,
    shell: String,
    /// [`Inherited::env`] of the run that wrote it.
    env: String,
    /// When to stop using it, in milliseconds since the epoch.
    expires: u128,
    /// [`HookEnvSession::file_signatures`] of `session`.
    files: String,
    session: HookEnvSession,
    output: String,
}

impl Entry {
    /// Whether a run that starts like `inherited` would print this entry's output.
    fn is_current(&self, inherited: &Inherited, shell: &str) -> bool {
        self.v == ENTRY_VERSION
            && self.mise == env!("CARGO_PKG_VERSION")
            && self.shell == shell
            && self.env == inherited.env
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
    shell: Option<String>,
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
            env_only: var(ENV_ONLY_ENV).is_some_and(|value| value == "1" || value == "true"),
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let (name, value) = match arg.split_once('=') {
                Some((name, value)) if name.starts_with("--") => (name, Some(value.to_string())),
                _ => (arg.as_str(), None),
            };
            match name {
                "--env-only" if value.is_none() => request.env_only = true,
                "-s" | "--shell" => request.shell = Some(value.or_else(|| args.next().cloned())?),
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

fn env_fingerprint(vars: impl Iterator<Item = (String, String)>) -> String {
    let mut vars: Vec<_> = vars
        .filter(|(key, _)| !IGNORED_ENV.contains(&key.as_str()))
        .collect();
    vars.sort();
    // `.miserc.toml` can choose the environments too, and is not one of the session's files.
    hash_to_str(&(vars, &*env::MISE_ENV))
}

fn entry_path(dir: &Path, cwd: &Path, shell: &str) -> PathBuf {
    dir.join(hash_to_str(&(cwd, shell)))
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
    let (Some(dir), Some(shell), true) = (request.session_dir, request.shell, request.env_only)
    else {
        return false;
    };
    let Some(cwd) = dirs::CWD.clone() else {
        return false;
    };
    let inherited = INHERITED.get_or_init(|| Inherited {
        cwd,
        env: env_fingerprint(env::vars_safe()),
        at: SystemTime::now(),
    });
    let Some(entry) = std::fs::read_to_string(entry_path(&dir, &inherited.cwd, &shell))
        .ok()
        .and_then(|raw| super::deserialize::<Entry>(raw).ok())
    else {
        return false;
    };
    // An opted-in tool's update check is due: the full run starts it.
    if !entry.is_current(inherited, &shell) || tool_update::prompt_check_due() {
        return false;
    }
    // A failed write means nobody reads the output, and a full run would only print it again.
    let _ = print(&entry.output);
    true
}

fn print(output: &str) -> std::io::Result<()> {
    miseprint!("{output}")
}

/// Keeps `output` in `dir` for the next shell that starts like this one. Failing to is not an
/// error: a sandboxed agent may not be allowed to write there.
pub fn save(dir: &Path, shell: &str, session: HookEnvSession, output: String) {
    let Some(inherited) = INHERITED.get() else {
        return;
    };
    if let Some(reason) = not_replayable(inherited, &session) {
        debug!("hook-env: not keeping the environment: {reason}");
        return;
    }
    let entry = Entry {
        v: ENTRY_VERSION,
        mise: env!("CARGO_PKG_VERSION").to_string(),
        shell: shell.to_string(),
        env: inherited.env.clone(),
        expires: super::mtime_to_millis(inherited.at)
            .saturating_add(Settings::get().env_cache_ttl().as_millis()),
        files: session.file_signatures(),
        session,
        output,
    };
    let path = entry_path(dir, &inherited.cwd, shell);
    match write(&path, &entry) {
        Ok(()) => debug!("hook-env: kept the environment in {}", path.display()),
        Err(err) => debug!("hook-env: could not keep the environment: {err:#}"),
    }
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
    // A file edited while this run read it can carry the time of the edit it missed. The
    // second before allows for file systems with coarse times.
    let started = inherited
        .at
        .checked_sub(Duration::from_secs(1))
        .unwrap_or(UNIX_EPOCH);
    if session.latest_update >= super::mtime_to_millis(started) {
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
            shell: Some("zsh".into()),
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
            &["--session-dir"],
        ] {
            assert_eq!(parse(args, &[]), None, "{args:?}");
        }
    }

    #[test]
    fn fingerprint_covers_all_but_the_ignored_variables() {
        let print = |vars: &[(&str, &str)]| {
            env_fingerprint(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())))
        };
        let base = print(&[("A", "1"), ("B", "2")]);
        assert_eq!(print(&[("B", "2"), ("SHLVL", "3"), ("A", "1")]), base);
        assert_ne!(print(&[("A", "1"), ("B", "3")]), base);
        assert_ne!(print(&[("A", "1")]), base);
    }
}
