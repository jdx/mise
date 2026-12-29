use crate::config::Config;
use crate::file::replace_path;
use crate::sandbox::SandboxConfig;
use crate::task::Task;
use crate::task::task_cache_sandbox::{self, SandboxUse};
use jdx_err::Result;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::TaskExecutor;

fn resolve_task_sandbox_path(p: &Path, task_base: Option<&Path>) -> PathBuf {
    if p.as_os_str().is_empty() {
        return PathBuf::new();
    }
    let p = replace_path(p);
    if p.is_absolute() {
        p
    } else if let Some(base) = task_base {
        base.join(p)
    } else {
        p
    }
}

impl TaskExecutor {
    /// Build a SandboxConfig for a task by merging task-level config with CLI overrides.
    ///
    /// Task-level relative `allow_read`/`allow_write` paths are resolved against the task's
    /// effective working directory (`task.dir(config)`, which itself falls back to `config_root`)
    /// so that `allow_read = ["."]` means "the directory the task runs in", matching how `dir`
    /// resolves. CLI-supplied paths are left as-is and resolved against cwd by `resolve_paths()`.
    pub(super) async fn build_sandbox_for_task(
        &self,
        task: &Task,
        config: &Arc<Config>,
        sandbox_use: SandboxUse,
    ) -> Result<SandboxConfig> {
        // Boxed, like the other calls of it and of `task_cache_sandbox::key`:
        // every caller would otherwise hold this future in its own frame, and
        // a `run` entry that names tasks loads them from inside those frames,
        // which in a debug build is close to the size of a worker's stack.
        Ok(
            Box::pin(self.build_sandbox_and_output_dirs(task, config, sandbox_use))
                .await?
                .0,
        )
    }

    /// The task's sandbox, and the output directories `cache.sandbox` makes
    /// writable, which the caller creates before it starts the task.
    pub(super) async fn build_sandbox_and_output_dirs(
        &self,
        task: &Task,
        config: &Arc<Config>,
        sandbox_use: SandboxUse,
    ) -> Result<(SandboxConfig, Vec<PathBuf>)> {
        let task_base = task.dir(config).await?;
        let resolve_task_path =
            |p: &PathBuf| -> PathBuf { resolve_task_sandbox_path(p, task_base.as_deref()) };
        // `cache.sandbox` denies everything the task's cache key does not
        // cover; the paths it allows are added below.
        let derived = task_cache_sandbox::enforced(task);
        if task_cache_sandbox::requested(task) && !derived {
            warn_once!(
                "cache.sandbox is only enforced on Linux; cached tasks run outside the sandbox here"
            );
        }
        let mut sandbox = SandboxConfig {
            deny_read: derived || task.deny_all || task.deny_read || self.sandbox.deny_read,
            deny_write: derived || task.deny_all || task.deny_write || self.sandbox.deny_write,
            deny_net: derived || task.deny_all || task.deny_net || self.sandbox.deny_net,
            deny_env: derived || task.deny_all || task.deny_env || self.sandbox.deny_env,
            deny_unix: task.deny_unix || self.sandbox.deny_unix,
            deny_process: false,
            // The task gets a temp directory of its own instead; see `exec_program`.
            deny_temp_write: derived,
            deny_temp_read: derived,
            allow_read: task
                .allow_read
                .iter()
                .map(&resolve_task_path)
                .chain(self.sandbox.allow_read.iter().cloned())
                .collect(),
            allow_write: task
                .allow_write
                .iter()
                .map(&resolve_task_path)
                .chain(self.sandbox.allow_write.iter().cloned())
                .collect(),
            allow_list_dirs: vec![],
            allow_net: task
                .allow_net
                .iter()
                .chain(self.sandbox.allow_net.iter())
                .cloned()
                .collect(),
            allow_connect_port: vec![],
            allow_unix: task
                .allow_unix
                .iter()
                .map(&resolve_task_path)
                .chain(self.sandbox.allow_unix.iter().cloned())
                .collect(),
            allow_env: task
                .allow_env
                .iter()
                .chain(self.sandbox.allow_env.iter())
                .cloned()
                .collect(),
            pass_through_env: task
                .pass_through_env
                .iter()
                .chain(self.sandbox.pass_through_env.iter())
                .cloned()
                .collect(),
            cache_env: task
                .cache
                .iter()
                .filter(|cache| cache.enabled)
                .flat_map(|cache| &cache.env)
                .chain(self.sandbox.cache_env.iter())
                .cloned()
                .chain(task_cache_sandbox::declared_env_keys(task))
                .collect(),
            // Filled in by `resolve_paths` below.
            symlinked_allow_paths: vec![],
        };
        // The task's directory, its config root and the project root hold what
        // the task may have written, so a symlink there must not lead an
        // allowed path out of them.
        let project_roots: Vec<&Path> = [
            task_base.as_deref(),
            task.config_root.as_deref(),
            config.project_root.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect();
        // Resolve what the task and the command line allow before deriving the
        // rest: `derive` has to compare an output directory with the path a
        // rule is bound to, however that path was written.
        sandbox.resolve_paths(&project_roots)?;
        let mut output_dirs = Vec::new();
        if derived && sandbox_use != SandboxUse::EnvOnly {
            let paths =
                task_cache_sandbox::derive(task, config, &sandbox.allow_write, sandbox_use).await?;
            sandbox.allow_read.extend(paths.read);
            sandbox.allow_write.extend(paths.write.iter().cloned());
            sandbox.allow_list_dirs = paths.list;
            output_dirs = paths.write;
            // Resolving the derived paths records their replaced spellings
            // afresh, so keep the ones from the first pass.
            let mut symlinked = std::mem::take(&mut sandbox.symlinked_allow_paths);
            sandbox.resolve_paths(&project_roots)?;
            symlinked.append(&mut sandbox.symlinked_allow_paths);
            sandbox.symlinked_allow_paths = symlinked;
        }
        Ok((sandbox, output_dirs))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_task_sandbox_path_expands_home_before_task_base() {
        let resolved =
            resolve_task_sandbox_path(Path::new("~/sandbox-path"), Some(Path::new("/task/base")));

        assert_eq!(resolved, crate::dirs::HOME.join("sandbox-path"));
    }

    #[test]
    fn test_resolve_task_sandbox_path_uses_task_base_for_relative_paths() {
        let resolved =
            resolve_task_sandbox_path(Path::new("sandbox-path"), Some(Path::new("/task/base")));

        assert_eq!(resolved, PathBuf::from("/task/base/sandbox-path"));
    }

    #[test]
    fn test_resolve_task_sandbox_path_preserves_empty_paths_for_filtering() {
        let resolved = resolve_task_sandbox_path(Path::new(""), Some(Path::new("/task/base")));

        assert_eq!(resolved, PathBuf::new());
    }
}
