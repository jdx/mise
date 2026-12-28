//! The project's own tools, for the planners that need a package manager to
//! resolve a lockfile.
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};

use eyre::{Result, WrapErr};

use super::ci::actions::tool_paths;
use super::publishing_token_vars;
use crate::config::Config;
use crate::toolset::ToolsetBuilder;

/// The environment of the project, and where its tools are.
pub(super) struct Tools {
    env: BTreeMap<String, String>,
    remove: BTreeSet<String>,
    paths: Vec<PathBuf>,
}

impl Tools {
    /// A pull request run keeps the token that publishes it from the tools.
    pub(super) async fn load(pr: bool) -> Result<Self> {
        let config = Config::get().await?;
        let tools = ToolsetBuilder::new().build(&config).await?;
        let (env, remove, paths) = tools.env_with_path_removals_and_paths(&config).await?;
        let mut env: BTreeMap<_, _> = env.into_iter().collect();
        let mut remove: BTreeSet<_> = remove.into_iter().collect();
        if pr {
            for key in publishing_token_vars() {
                env.remove(&key);
                remove.insert(key);
            }
        }
        // They would have a tool that asks Git about the project look elsewhere.
        remove.extend(
            [
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_INDEX_FILE",
                "GIT_COMMON_DIR",
            ]
            .map(String::from),
        );
        Ok(Self {
            env,
            remove,
            paths: tool_paths(paths),
        })
    }

    /// The variable `name`, as the tools have it.
    pub(super) fn var(&self, name: &str) -> Option<String> {
        // Windows ignores case in the names of variables.
        let same = |known: &str| match cfg!(windows) {
            true => known.eq_ignore_ascii_case(name),
            false => known == name,
        };
        if self.remove.iter().any(|known| same(known)) {
            return None;
        }
        let mut own = self.env.iter();
        let own = own
            .find(|(known, _)| same(known))
            .map(|(_, value)| value.clone());
        own.or_else(|| std::env::var(name).ok())
    }

    /// Where the program `name` is.
    pub(super) fn program(&self, name: &str) -> Option<PathBuf> {
        crate::file::which_spawnable_in(name, &self.paths)
    }

    /// The program `name`, run in `dir`, or None when the project and PATH both
    /// lack it.
    pub(super) fn command(&self, name: &str, dir: &Path) -> Option<Command> {
        let program = self.program(name)?;
        let mut cmd = Command::new(program);
        cmd.envs(&self.env).current_dir(dir).stdin(Stdio::null());
        for key in &self.remove {
            cmd.env_remove(key);
        }
        Some(cmd)
    }
}

/// A tool that ran and failed.
#[derive(Debug, thiserror::Error)]
#[error("{what} failed with {status}\n{said}")]
pub(super) struct Failed {
    what: String,
    pub status: ExitStatus,
    pub said: String,
}

/// Runs `cmd` and returns what it printed. A failure is a [`Failed`].
pub(super) fn run(cmd: &mut Command, what: &str) -> Result<Output> {
    // Not `cmd` itself, which would show its environment, with logins in it.
    let args = cmd.get_args().map(|arg| arg.to_string_lossy());
    let args = args.collect::<Vec<_>>().join(" ");
    debug!("$ {} {args}", cmd.get_program().to_string_lossy());
    let output = cmd.output().wrap_err_with(|| format!("running {what}"))?;
    if !output.status.success() {
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
        // Some tools report a failure on stdout.
        let said = [text(&output.stderr), text(&output.stdout)].join("\n");
        eyre::bail!(Failed {
            what: what.to_string(),
            status: output.status,
            said: said.trim().to_string(),
        });
    }
    Ok(output)
}

/// Whether there is anything at `path`. An error when that cannot be told, which is
/// no reason to go on as if there were nothing.
pub(super) fn is_there(path: &Path) -> Result<bool> {
    match std::fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(false)
        }
        Err(err) => Err(err).wrap_err_with(|| format!("looking for {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_cannot_be_looked_for_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        std::fs::write(&file, "").unwrap();
        assert!(is_there(&file).unwrap());
        assert!(!is_there(&file.join("b")).unwrap());
        assert!(!is_there(&dir.path().join("b")).unwrap());
        assert!(is_there(Path::new("a\0b")).is_err());
    }
}
