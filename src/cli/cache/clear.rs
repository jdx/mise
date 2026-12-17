use crate::cache;
use crate::dirs::CACHE;
use crate::file::{display_path, remove_all_with_retry};
use crate::toolset::env_cache::CachedEnv;
use eyre::Result;
use itertools::Itertools;
use walkdir::WalkDir;

/// Delete cached data
///
/// With no arguments, deletes the whole cache directory, the cached environment,
/// and every task's cached artifacts. With TOOL arguments, deletes only the cached
/// data of those tools, such as their version lists. With --task, deletes only that
/// task's cached artifacts. Installed tools are not removed; mise downloads or
/// rebuilds what it needs again.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    visible_alias = "c",
    alias = "clean",
    example("mise cache clear", help = "Clear the whole cache"),
    example("mise cache clear node", help = "Refresh node's version list"),
    example(
        "mise cache clear --task build",
        help = "[experimental] Forget the build task's cached artifacts"
    )
)]
pub(super) struct CacheClear {
    /// Only clear the cache of these tools, such as `node`
    tool: Option<Vec<String>>,

    /// Mark all cache files as old
    #[usage(long, hide = true)]
    outdate: bool,

    /// [experimental] Clear task artifact cache entries for a task name or pattern
    #[usage(long, conflicts = ["tool", "outdate"])]
    task: Option<String>,
}

impl CacheClear {
    pub(super) async fn run(self) -> Result<()> {
        if let Some(task_name) = &self.task {
            let (config, tasks) = super::task::resolve_tasks(task_name).await?;
            let mut roots = Vec::new();
            for task in &tasks {
                roots.push(crate::task::task_source_checker::task_cwd(task, &config).await?);
            }
            let requested = tasks
                .iter()
                .zip(&roots)
                .map(|(task, root)| (task, root.as_path()))
                .collect_vec();
            let result = crate::task::task_cache::clear_task_caches(&requested)?;
            let (entries, size_bytes) = (result.entries, result.size_bytes);
            info!(
                "task cache cleared for {}: {} entries, {}",
                tasks.iter().map(|task| &task.display_name).join(", "),
                entries,
                bytesize::ByteSize::b(size_bytes).display().iec()
            );
            return Ok(());
        }
        let cache_dirs = match &self.tool {
            Some(tools) => tools
                .iter()
                .filter_map(|p| {
                    let kebab = crate::backend::tool_directory_name(p);
                    if kebab.is_empty() {
                        warn!("invalid tool name: {p}");
                        None
                    } else {
                        Some(CACHE.join(kebab))
                    }
                })
                .collect(),
            None => cache::cache_dirs()?,
        };
        if self.outdate {
            for p in cache_dirs {
                if p.exists() {
                    debug!("outdating cache from {}", display_path(&p));
                    let files = WalkDir::new(&p)
                        .into_iter()
                        .filter_map(|e| e.ok())
                        .filter(|e| e.file_type().is_file() || e.file_type().is_dir());
                    for e in files {
                        let epoch = Some(std::time::UNIX_EPOCH);
                        crate::file::set_times(e.path(), epoch, epoch)?;
                    }
                }
            }
        } else {
            for p in cache_dirs {
                if p.exists() {
                    debug!("clearing cache from {}", display_path(&p));
                    clear_directory(&p, || remove_all_with_retry(&p))?;
                }
            }
            // Also clear env cache when clearing all caches
            if self.tool.is_none() {
                clear_directory(&CachedEnv::cache_dir(), CachedEnv::clear)?;
                let task_cache_state = crate::dirs::STATE.join("task-artifacts");
                clear_directory(&task_cache_state, || {
                    remove_all_with_retry(&task_cache_state)
                })?;
            }
            match &self.tool {
                Some(tools) => info!("cache cleared for {}", tools.join(", ")),
                None => info!("cache cleared"),
            }
        }
        Ok(())
    }
}

fn clear_directory(path: &std::path::Path, remove: impl FnOnce() -> Result<()>) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let (_tree, mounted) = crate::backend::NixStoreRemoval::protect_cache(path)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if mounted {
        return handle_remove_result(path, crate::backend::NixStoreRemoval::clear_contents(path));
    }
    handle_remove_result(path, remove())
}

fn handle_remove_result(path: &std::path::Path, result: Result<()>) -> Result<()> {
    match result {
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|err| err.kind() == std::io::ErrorKind::DirectoryNotEmpty) =>
        {
            debug!(
                "cache was recreated while being cleared: {}",
                display_path(path)
            );
            Ok(())
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use eyre::Context;

    use super::*;

    #[test]
    fn test_handle_remove_result_tolerates_directory_not_empty() {
        let err = Err::<(), _>(std::io::Error::from(std::io::ErrorKind::DirectoryNotEmpty))
            .wrap_err("failed rm -rf")
            .unwrap_err();
        handle_remove_result(std::path::Path::new("cache"), Err(err)).unwrap();
    }

    #[test]
    fn test_handle_remove_result_propagates_other_errors() {
        let err = std::io::Error::from(std::io::ErrorKind::PermissionDenied).into();
        let err = handle_remove_result(std::path::Path::new("cache"), Err(err)).unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().map(|err| err.kind()),
            Some(std::io::ErrorKind::PermissionDenied)
        );
    }
}
