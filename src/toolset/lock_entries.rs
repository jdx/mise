//! Refuses to run a command without a tool that locked mode found no lock entry for.
//!
//! Resolving leaves such a tool out, which is right for `mise ls` or a prompt. A command that
//! starts without it would run another program of the same name on `PATH` instead.

use std::path::Path;
use std::sync::Arc;

use indexmap::IndexMap;
use itertools::Itertools;

use crate::args::BackendArg;
use crate::config::config_file::config_root::config_root;
use crate::config::{Config, environment_by_name, is_global_config};
use crate::env;
use crate::file::display_path;
use crate::lockfile::{self, Lockfile};
use crate::toolset::{ToolRequest, ToolSource, Toolset};

impl Toolset {
    /// Fails when a tool `needed` accepts has no entry in the lockfile it must come from, and
    /// warns about the others. Resolve with `ResolveOptions::without_lockfile_warnings` first,
    /// or the user reads the same problem twice.
    pub fn require_lock_entries(
        &self,
        config: &Arc<Config>,
        needed: impl Fn(&BackendArg) -> bool,
    ) -> jdx_err::Result<()> {
        let mut required = IndexMap::<_, Vec<_>>::new();
        let mut others = IndexMap::<_, Vec<_>>::new();
        for (ba, tvl) in &self.versions {
            let Some(request) = &tvl.not_in_lockfile else {
                continue;
            };
            let problems = if needed(ba) {
                &mut required
            } else {
                &mut others
            };
            problems
                .entry(why_and_hint(config, request))
                .or_default()
                .push(format!("{}@{}", ba.short, request.version()));
        }
        if !required.is_empty() {
            jdx_err::bail!(
                "{}\nlocked mode does not run a command without a tool it needs",
                describe(&required)
            );
        }
        if !others.is_empty() {
            warn_once!("{}", describe(&others));
        }
        Ok(())
    }

    /// Whether resolving left out a tool because the lockfile has no entry for it.
    pub fn lacks_lock_entries(&self) -> bool {
        self.versions
            .values()
            .any(|tvl| tvl.not_in_lockfile.is_some())
    }
}

/// One sentence per lockfile and hint, with all the tools it is about.
fn describe(problems: &IndexMap<(String, String), Vec<String>>) -> String {
    problems
        .iter()
        .map(|((lockfile, hint), tools)| {
            let are = if tools.len() == 1 { "is" } else { "are" };
            format!(
                "{} {are} not in the lockfile{lockfile}\nhint: {hint}",
                tools.join(", ")
            )
        })
        .join("\n")
}

/// The lockfile without an entry for `request`, and how to add one.
fn why_and_hint(config: &Arc<Config>, request: &ToolRequest) -> (String, String) {
    let source = request.lockfile_source();
    let path = source
        .and_then(|source| lockfile::lockfile_path_for_tool_source(config, source))
        .map(|(path, _)| path);
    if let Some(path) = &path
        && let Err(err) = Lockfile::read(path)
    {
        let path = display_path(path);
        // Reading it to resolve the tool has already printed the whole error.
        let err = format!("{err:#}");
        return (
            format!(
                ": {path} cannot be read: {}",
                err.lines().next().unwrap_or_default()
            ),
            format!("Repair {path} or restore it from version control"),
        );
    }
    (
        path.map(|path| format!(" {}", display_path(path)))
            .unwrap_or_default(),
        hint(request, &lock_command(config, source), ""),
    )
}

/// How `command`, with `options` after it, adds an entry for `request`.
fn hint(request: &ToolRequest, command: &LockCommand, options: &str) -> String {
    // A version from the command line or the environment, or one a task's `tools` name. The
    // lockfile holds only what a config asks for.
    let when = match request.source() {
        ToolSource::Argument | ToolSource::Environment(..) => {
            "If a config or task asks for this version, run"
        }
        _ => "Run",
    };
    let LockCommand { line, condition } = command;
    format!("{when} `{line}{options}`{condition} to add it")
}

/// The lockfile that lacks an entry of `request` for `platform`, `None` if no config owns the
/// request, and how to add one.
pub(crate) fn missing_platform(
    config: &Config,
    request: &ToolRequest,
    platform: &str,
) -> (Option<String>, String) {
    let source = request.lockfile_source();
    let path = source.and_then(|source| lockfile::lockfile_path_for_tool_source(config, source));
    let command = lock_command(config, source);
    (
        path.map(|(path, _)| display_path(path)),
        hint(request, &command, &format!(" --platform {platform}")),
    )
}

struct LockCommand {
    line: String,
    /// What the user has to select for `line`, as no `-E` that mise knows does it.
    condition: String,
}

/// The `mise lock` that covers the config at `source`, to run where the user started this mise.
/// It has the same environments active as the command that failed, since any of them can change
/// the version. Only for a config that these do not load, such as one that only a task loads, it
/// names the file's own. `-E` also repeats `MISE_ENV`, which may be set for one command only.
fn lock_command(config: &Config, source: Option<&ToolSource>) -> LockCommand {
    let path = source.and_then(ToolSource::path);
    let global = path.is_some_and(is_global_config);
    let root = path
        .map(config_root)
        .or_else(|| config.project_root.clone());
    // The project of a view is not the one the user is in.
    let elsewhere = config.is_dir_view()
        || config.project_root != root
        || env::original_cwd() != std::env::current_dir().ok();
    let dir = root.filter(|_| elsewhere && !global);
    let (selected, active, names) = match config.task_environments() {
        Some(task) => (Some(task.selected.clone()), &task.with_auto, &task.names),
        None => (
            env::explicit_environment(&env::ARGS.read().unwrap()),
            &*env::MISE_ENV_WITH_AUTO,
            &*env::MISE_ENV,
        ),
    };
    // That folder may have other environment sets, or another `.miserc.toml` that selects some.
    let runs_in = dir.clone().or_else(env::original_cwd).unwrap_or_default();
    let there = |envs: &[String]| {
        // Without names there is no `-E`.
        env::environments_in(&runs_in, Some(envs).filter(|envs| !envs.is_empty()))
    };
    let env_conf_d = if global {
        env::global_env_conf_d()
    } else {
        env::env_conf_d_in(&runs_in)
    };
    let own = path
        .and_then(|path| Some((path, environment_by_name(path, env_conf_d)?)))
        .filter(|(_, own)| !active.contains(own));
    let (envs, condition) = match own {
        None => match [selected.unwrap_or_default(), names.clone()]
            .into_iter()
            .find(|envs| there(envs) == *active)
        {
            Some(envs) => (envs, String::new()),
            None if active.is_empty() => (vec![], " with no environment active".to_string()),
            None => (
                vec![],
                format!(
                    " with only these environments active: {},",
                    active.join(", ")
                ),
            ),
        },
        // Naming a platform's environment would let it win over a more specific one.
        Some((_, own))
            if !env::platform_env_names().contains(&own)
                && there(std::slice::from_ref(&own)).contains(&own) =>
        {
            (vec![own], String::new())
        }
        Some((path, _)) => (
            vec![],
            format!(" with an environment that loads {}", display_path(path)),
        ),
    };
    LockCommand {
        line: render_lock_command(dir.as_deref(), &envs, global),
        condition,
    }
}

fn render_lock_command(dir: Option<&Path>, envs: &[String], global: bool) -> String {
    let mut command = "mise".to_string();
    if let Some(dir) = dir {
        // Not `display_path`: neither a quoted `~` nor `--cd` expands.
        command += &format!(" -C {}", shell_words::quote(&dir.to_string_lossy()));
    }
    if !envs.is_empty() {
        command += &format!(" -E {}", shell_words::quote(&envs.join(",")));
    }
    command += " lock";
    if global {
        command += " --global";
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_command_names_directory_and_environments() {
        let envs = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let dir = Some(Path::new("/a b/it's"));
        assert_eq!(render_lock_command(None, &[], false), "mise lock");
        assert_eq!(render_lock_command(None, &[], true), "mise lock --global");
        assert_eq!(
            render_lock_command(Some(Path::new("/project")), &envs(&["ci", "linux"]), false),
            "mise -C /project -E ci,linux lock"
        );
        assert_eq!(
            render_lock_command(None, &envs(&["ci"]), true),
            "mise -E ci lock --global"
        );
        let command = render_lock_command(dir, &envs(&["$(x) y"]), false);
        assert_eq!(
            shell_words::split(&command).unwrap(),
            ["mise", "-C", "/a b/it's", "-E", "$(x) y", "lock"]
        );
    }
}
