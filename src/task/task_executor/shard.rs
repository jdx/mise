use crate::config::Config;
use crate::task::Task;
use eyre::{Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::TaskExecutor;

/// The task that runs `script`, the `n`th script of `parent`'s `parallel` run entries.
///
/// It is `parent` reduced to that one script: the same directory, env, tools, shell, usage,
/// arguments and secrets, so the script runs as a script entry of `parent` would, but without
/// anything `parent` has already done before its run entries start (dependencies,
/// confirmation, skip check, locks, daemons). It keeps `parent`'s `cache`, `sources` and
/// `outputs` so that a cache sandbox restricts it as it restricts `parent`; its
/// [`TaskRunPhase::Script`] phase keeps it out of the cache and the sources check, and keeps
/// it apart from a configured task with the same name, and from the arguments a task without
/// a `usage` spec appends to its last script.
/// Gives a sandbox-filtered environment the task's own `--shard` slice: without it a test
/// runner would run every file. `filter_env` can read an allowed name back from mise's own
/// environment, so a task with no slice drops what it found there, under any spelling where
/// names ignore case.
pub(super) fn keep_own_shard_env(
    env: &BTreeMap<String, String>,
    filtered: &mut BTreeMap<String, String>,
) {
    for key in [
        crate::task::task_shard::SHARD_ENV,
        crate::task::task_shard::SHARD_FILES_ENV,
    ] {
        filtered.retain(|name, _| {
            if cfg!(windows) {
                !name.eq_ignore_ascii_case(key)
            } else {
                name != key
            }
        });
        if let Some(value) = env.get(key) {
            filtered.insert(key.to_string(), value.clone());
        }
    }
}

/// The slice a task runs, read back from the shard variables mise set for it.
pub(super) fn shard_slice_from_env(
    env: &BTreeMap<String, String>,
) -> Option<Arc<(crate::task::task_shard::Shard, Vec<String>)>> {
    let shard = env.get(crate::task::task_shard::SHARD_ENV)?.parse().ok()?;
    let files = env.get(crate::task::task_shard::SHARD_FILES_ENV)?;
    Some(Arc::new((
        shard,
        files.lines().map(str::to_string).collect(),
    )))
}

/// A task that runs no slice gets no shard variables, not those of a sharded task whose
/// script started this `mise run`; one that runs a slice gets its own.
pub(super) fn set_shard_env(
    env: &mut BTreeMap<String, String>,
    env_remove: &mut BTreeSet<String>,
    shard_slice: Option<&(crate::task::task_shard::Shard, Vec<String>)>,
) {
    for key in [
        crate::task::task_shard::SHARD_ENV,
        crate::task::task_shard::SHARD_FILES_ENV,
    ] {
        env.remove(key);
        env_remove.insert(key.to_string());
    }
    if let Some((shard, files)) = shard_slice {
        for key in [
            crate::task::task_shard::SHARD_ENV,
            crate::task::task_shard::SHARD_FILES_ENV,
        ] {
            env_remove.remove(key);
        }
        env.insert(
            crate::task::task_shard::SHARD_ENV.to_string(),
            shard.to_string(),
        );
        env.insert(
            crate::task::task_shard::SHARD_FILES_ENV.to_string(),
            files.join("\n"),
        );
    }
}

impl TaskExecutor {
    /// `mise run --shard`: the slice of its `shard` files a task runs, `None` inside when it
    /// runs unsliced. The outer `None` means this shard has no files and the task skips.
    pub(super) async fn choose_shard_slice(
        &self,
        config: &Arc<Config>,
        task: &Task,
        prefix: &str,
        parallel_script: bool,
    ) -> Result<Option<Option<Arc<(crate::task::task_shard::Shard, Vec<String>)>>>> {
        let shard = match self.shard {
            _ if parallel_script => return Ok(Some(task.parallel_parent.shard_slice.clone())),
            Some(shard) if !task.shard.is_empty() => shard,
            _ => return Ok(Some(None)),
        };
        let files = crate::task::task_shard::shard_files(task, config).await?;
        let total = files.len();
        // Every shard would skip, and the whole CI matrix pass without running it.
        if total == 0 {
            bail!(
                "task {}: its `shard` patterns match no files, so --shard {shard} has nothing to run",
                task.name
            );
        }
        let slice = shard.slice(files);
        // An empty list could make a test runner run everything.
        if slice.is_empty() {
            if !self.quiet(Some(task)) {
                self.eprint(
                    task,
                    prefix,
                    &format!("no files in shard {shard} of {total} files, skipping"),
                );
            }
            return Ok(None);
        }
        if !self.quiet(Some(task)) {
            self.eprint(
                task,
                prefix,
                &format!("shard {shard}: {} of {total} files", slice.len()),
            );
        }
        Ok(Some(Some(Arc::new((shard, slice)))))
    }
}
