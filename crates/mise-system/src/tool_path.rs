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

use crate::host::{InstalledTools, installed_tools};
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
/// started with, the variables of `tools`, and those first on its `PATH`.
fn exec_env(tools: &InstalledTools) -> EnvMap {
    let mut env = env::PRISTINE_ENV.clone();
    env.extend(tools.env.clone());
    let path = prepend(&tools.paths, env.get(&*PATH_KEY).map(OsStr::new));
    env.insert(PATH_KEY.to_string(), path.to_string_lossy().into_owned());
    env
}

/// Names the installed tools for the cache of `exec()`, so output cached before
/// a tool was installed, upgraded or installed again is not used after it. The
/// variables are part of it, as one can select the version of a tool.
fn cache_scope(tools: &InstalledTools) -> String {
    let dirs = tools.paths.iter().map(|dir| {
        // a directory can be a link, such as `latest`, to the version
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        // and one that was installed again has the same name
        let identity = dir_identity(&dir);
        format!("\0{}\0{identity:?}", dir.display())
    });
    let vars = tools
        .env
        .iter()
        .map(|(name, value)| format!("\0{name}={value}"));
    dirs.chain(vars).collect()
}

/// What tells a directory from the one an install put in its place. Unpacking an
/// archive can restore the modification time, so there is a second part that
/// only the file system sets. On Windows that is not the creation time, which a
/// directory made again within seconds can take over.
fn dir_identity(dir: &Path) -> impl std::fmt::Debug + use<> {
    let meta = dir.metadata().ok();
    #[cfg(unix)]
    let system = {
        use std::os::unix::fs::MetadataExt;
        meta.as_ref().map(|meta| (meta.ctime(), meta.ctime_nsec()))
    };
    #[cfg(windows)]
    let system = file::windows_file_id(dir, true);
    (meta.and_then(|meta| meta.modified().ok()), system)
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
                let tools = installed_tools();
                tera_exec_scoped(dir.clone(), exec_env(&tools), cache_scope(&tools))(args, state)
            },
        ),
        TeraEngine::V1(tera) => tera.register_function(
            "exec",
            move |args: &std::collections::HashMap<String, serde_json::Value>| {
                // Tera 1's exec() caches nothing
                tera1_exec(dir.clone(), exec_env(&installed_tools()))(args)
            },
        ),
    }
    tera
}

/// A command for `program` from the installed tools, or else from the `PATH`
/// from before mise was activated. Safe mode leaves the tools out.
pub fn command(program: &str) -> Option<Command> {
    let path = env::path_before_activation();
    if mise_settings::Settings::get().safe {
        let path = without_mise(&path);
        let bin = which_skipping(program, &path, crate::host::leads_to_shim)?;
        return Some(with_path(Command::new(bin), &path, None));
    }
    let tools = installed_tools();
    let bin = file::which_spawnable_in(program, &tools.paths)
        .or_else(|| file::which_spawnable_in(program, &path))?;
    Some(with_tools(Command::new(bin), &tools))
}

/// A command for `program` that runs in `dir`, from the installed tools, or
/// else one that the system looks up by name when it starts, on the current
/// `PATH`. Safe mode leaves out the tools, also those that an activated shell
/// has on `PATH`, and is `None` when `program` is nowhere else.
pub(crate) fn command_in(program: &str, dir: &Path) -> Option<Command> {
    let mut command = if mise_settings::Settings::get().safe {
        let path = without_mise(&env::path_before_activation());
        // looked up here, as Windows goes on to the `PATH` of this process for
        // a name that is not on the one the command gets
        let bin = which_skipping(program, &path, crate::host::leads_to_shim)?;
        with_path(Command::new(bin), &path, None)
    } else {
        let tools = installed_tools();
        let bin = file::which_spawnable_in(program, &tools.paths).unwrap_or_else(|| program.into());
        with_tools(Command::new(bin), &tools)
    };
    command.current_dir(dir);
    Some(command)
}

/// `program` in `path`, passing over what `is_shim` picks out, as a shim can
/// also be in a shared directory that [`without_mise`] keeps. On Windows the
/// program can be next to it under another extension.
fn which_skipping(
    program: &str,
    path: &[PathBuf],
    is_shim: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let names = file::executable_names(program);
    path.iter()
        .flat_map(|dir| names.iter().map(|name| dir.join(name)))
        .find(|bin| file::is_spawnable(bin) && !is_shim(bin))
}

/// `path` for a command that handles secrets in safe mode. A project can still
/// select tools then, and it must not choose what handles the operator's
/// secrets, so the shims and command wrappers that lead to its tools are not on
/// it, and neither are entries relative to the directory the command runs in,
/// which can be the project's. `path` is the one from before mise was activated,
/// which has no tools.
fn without_mise(path: &[PathBuf]) -> Vec<PathBuf> {
    path.iter()
        .filter(|dir| dir.is_absolute() && !file::is_mise_dispatch_dir_here(dir))
        .cloned()
        .collect()
}

/// `command` with the variables of `tools`, and those first on its `PATH`.
fn with_tools(mut command: Command, tools: &InstalledTools) -> Command {
    command.envs(&tools.env);
    if !tools.paths.is_empty() {
        let live = env::var_os(&*PATH_KEY);
        return with_path(command, &tools.paths, live.as_deref());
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

    fn at(paths: &[PathBuf]) -> InstalledTools {
        InstalledTools {
            paths: paths.to_vec(),
            ..Default::default()
        }
    }

    #[test]
    fn a_variable_that_selects_a_version_changes_the_cache_scope() {
        let bin = [PathBuf::from("/rustup/bin")];
        let toolchain = |version: &str| InstalledTools {
            env: [("RUSTUP_TOOLCHAIN".to_string(), version.to_string())].into(),
            ..at(&bin)
        };
        assert_ne!(
            cache_scope(&toolchain("1.85.0")),
            cache_scope(&toolchain("1.86.0"))
        );
        assert_eq!(exec_env(&toolchain("1.85.0"))["RUSTUP_TOOLCHAIN"], "1.85.0");
    }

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

    #[test]
    fn safe_mode_looks_in_no_relative_directory() {
        let absolute = std::env::temp_dir();
        let path = ["", ".", "bin"].map(PathBuf::from);
        assert!(without_mise(&path).is_empty());
        assert_eq!(
            without_mise(&[path[1].clone(), absolute.clone()]),
            [absolute]
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_program_next_to_a_shim_is_found() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        for name in ["fnox.exe", "fnox.cmd"] {
            std::fs::write(dir.path().join(name), "@echo off\r\n")?;
        }
        let path = [dir.path().to_path_buf()];
        let is_exe = |bin: &Path| bin.extension().is_some_and(|ext| ext == "exe");
        assert_eq!(
            which_skipping("fnox", &path, is_exe),
            Some(dir.path().join("fnox.cmd"))
        );
        assert_eq!(which_skipping("fnox", &path, |_| true), None);
        Ok(())
    }

    #[test]
    fn a_tool_that_is_installed_again_has_another_cache_scope() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let bin = [dir.path().join("bin")];
        std::fs::create_dir(&bin[0])?;
        let before = cache_scope(&at(&bin));
        assert_eq!(cache_scope(&at(&bin)), before);
        std::fs::remove_dir(&bin[0])?;
        std::fs::create_dir(&bin[0])?;
        // set, as file times can be too coarse to tell the two apart
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(10);
        file::set_times(&bin[0], None, Some(later))?;
        assert_ne!(cache_scope(&at(&bin)), before);
        Ok(())
    }

    #[test]
    fn a_restored_modification_time_does_not_hide_an_install() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let bin = [dir.path().join("bin")];
        std::fs::create_dir(&bin[0])?;
        let modified = bin[0].metadata()?.modified()?;
        let before = cache_scope(&at(&bin));
        // the clock of the file system can be coarse
        for _ in 0..50 {
            std::fs::remove_dir(&bin[0])?;
            std::fs::create_dir(&bin[0])?;
            file::set_times(&bin[0], None, Some(modified))?;
            if cache_scope(&at(&bin)) != before {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the directory looks the same after an install");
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
