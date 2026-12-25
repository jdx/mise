//! The installed `[tools]` for the commands a dotfile runs: `exec()` in its
//! template, and fnox.
//!
//! mise takes its own changes to `PATH` back out of the environment it starts
//! from, so these commands would not find a tool even in a shell that
//! activated mise. Which versions the configuration selects is looked up only
//! when such a command runs.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

use mise_util::env::{self, PATH_KEY};
use mise_util::env_diff::EnvMap;
use mise_util::file;
use mise_util::tera::{TeraEngine, get_tera, tera_exec_scoped, tera1_exec};

/// `tools`, then the directories of `path`, as one `PATH` value. A directory
/// whose name `PATH` cannot hold is left out.
fn prepend(tools: &[PathBuf], path: Option<&OsStr>) -> OsString {
    let dirs = tools
        .iter()
        .cloned()
        .chain(path.into_iter().flat_map(env::split_paths))
        .filter(|dir| env::join_paths([dir]).is_ok());
    env::join_paths(dirs).unwrap_or_default()
}

/// The environment `exec()` runs with in a dotfile template: the one mise
/// started with, and `tools` first on its `PATH`.
fn exec_env(tools: &[PathBuf]) -> EnvMap {
    let mut env = env::PRISTINE_ENV.clone();
    let path = prepend(tools, env.get(&*PATH_KEY).map(OsStr::new));
    env.insert(PATH_KEY.to_string(), path.to_string_lossy().into_owned());
    env
}

/// Names the installed tools for the cache of `exec()`, so output cached before
/// a tool was installed or upgraded is not used after it.
fn cache_scope(tools: &[PathBuf]) -> String {
    tools
        .iter()
        .map(|dir| {
            // a directory can be a link, such as `latest`, to the version
            let dir = dir.canonicalize().unwrap_or_else(|_| dir.clone());
            format!("\0{}", dir.display())
        })
        .collect()
}

/// The template engine for a dotfile, whose `exec()` finds the installed tools.
pub(crate) fn dotfile_tera(dir: &Path) -> TeraEngine {
    let mut tera = get_tera(Some(dir));
    // safe mode has put a function that refuses in the place of `exec()`
    if mise_settings::Settings::get().safe {
        return tera;
    }
    let dir = Some(dir.to_path_buf());
    match &mut tera {
        TeraEngine::V2(tera) => tera.register_function(
            "exec",
            move |args: tera::Kwargs, state: &tera::State| -> tera::TeraResult<tera::Value> {
                let tools = crate::host::installed_tool_paths();
                tera_exec_scoped(dir.clone(), exec_env(&tools), cache_scope(&tools))(args, state)
            },
        ),
        TeraEngine::V1(tera) => tera.register_function(
            "exec",
            move |args: &std::collections::HashMap<String, serde_json::Value>| {
                // Tera 1's exec() caches nothing
                tera1_exec(dir.clone(), exec_env(&crate::host::installed_tool_paths()))(args)
            },
        ),
    }
    tera
}

/// A command for `program` from the installed tools, or else from `path`, the
/// `PATH` from before mise was activated. Safe mode leaves the tools out.
pub fn command(program: &str, path: &[PathBuf]) -> Option<Command> {
    if mise_settings::Settings::get().safe {
        let path = without_shims(path);
        let bin = file::which_spawnable_in(program, &path)?;
        return Some(with_path(Command::new(bin), &path, None));
    }
    let tools = crate::host::installed_tool_paths();
    let bin = file::which_spawnable_in(program, &tools)
        .or_else(|| file::which_spawnable_in(program, path))?;
    Some(with_tools(Command::new(bin), &tools))
}

/// A command for `program` from the installed tools, or else one that the
/// system looks up by name when it starts, on the current `PATH` and from the
/// directory the command runs in. Safe mode leaves out the tools, also those
/// that an activated shell has on `PATH`.
pub(crate) fn command_by_name(program: &str) -> Command {
    if mise_settings::Settings::get().safe {
        return with_path(Command::new(program), &without_shims(&env::PATH), None);
    }
    let tools = crate::host::installed_tool_paths();
    let bin = file::which_spawnable_in(program, &tools).unwrap_or_else(|| program.into());
    with_tools(Command::new(bin), &tools)
}

/// `path` for a command that handles secrets in safe mode. A project can still
/// select tools then, and it must not choose what handles the operator's
/// secrets, so neither the tools nor the shims that lead to them are on it.
/// `path` is the one from before mise was activated.
fn without_shims(path: &[PathBuf]) -> Vec<PathBuf> {
    let shims = file::ShimsDirs::current();
    path.iter()
        .filter(|dir| !shims.contains(dir))
        .cloned()
        .collect()
}

/// `command` with `tools` first on its `PATH`.
fn with_tools(command: Command, tools: &[PathBuf]) -> Command {
    if !tools.is_empty() {
        let live = env::var_os(&*PATH_KEY);
        return with_path(command, tools, live.as_deref());
    }
    command
}

fn with_path(mut command: Command, first: &[PathBuf], rest: Option<&OsStr>) -> Command {
    command.env(&*PATH_KEY, prepend(first, rest));
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_come_before_the_inherited_path() {
        let inherited = env::join_paths(["/usr/bin", "/bin"]).unwrap();
        let path = prepend(&[PathBuf::from("/tools/jq")], Some(&inherited));
        assert_eq!(
            env::split_paths(&path).collect::<Vec<_>>(),
            ["/tools/jq", "/usr/bin", "/bin"].map(PathBuf::from)
        );
        assert_eq!(prepend(&[PathBuf::from("/t")], None), OsString::from("/t"));
    }

    #[cfg(unix)]
    #[test]
    fn an_inherited_path_keeps_its_bytes() {
        use std::os::unix::ffi::OsStrExt;

        let inherited = OsStr::from_bytes(b"/opt/\xff:/bin");
        let path = prepend(&[PathBuf::from("/t")], Some(inherited));
        assert_eq!(path.as_bytes(), b"/t:/opt/\xff:/bin");
    }
}
