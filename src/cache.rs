use std::path::{Path, PathBuf};

use jdx_err::Result;
use path_absolutize::Absolutize;

use crate::build_time::built_info;
use crate::config::{Settings, SettingsExt};
use crate::dirs;
use crate::toolset::env_cache::CachedEnv;

pub use mise_util::cache::*;

/// Register this build's identity as the base of every cache key. Runs in
/// `main` and in the test harness before anything opens a cache.
pub(crate) fn register_base_cache_keys() {
    set_base_cache_keys(
        [
            built_info::FEATURES_STR,
            built_info::PKG_VERSION,
            built_info::PROFILE,
            built_info::TARGET,
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect(),
    );
}

/// Returns every cache root maintained by whole-cache clear and prune operations.
pub fn cache_dirs() -> Result<Vec<PathBuf>> {
    cache_dirs_with_task_cache(crate::task::task_cache::task_cache_dir())
}

/// Prunes one of the roots [`cache_dirs`] returns.
///
/// The task artifact cache is pruned an entry at a time by its last use, so the
/// sweep of a root that holds it leaves it to [`prune_task_cache`] rather than
/// aging its files one by one.
///
/// [`prune_task_cache`]: crate::task::task_cache::prune_task_cache
pub fn prune_cache_root(root: &Path, opts: &PruneOptions) -> Result<PruneResults> {
    prune_cache_root_with(
        root,
        &crate::task::task_cache::task_cache_dir(),
        &claimed_scratch_roots(),
        opts,
    )
}

/// The cache folders whose subfolders processes claim through a lock and later claims
/// sweep once their process is gone: HTTP download staging and `mise lock`'s scratch.
fn claimed_scratch_roots() -> Vec<PathBuf> {
    vec![
        crate::http::invocation_downloads_root(),
        crate::backend::lock_scratch::root(),
    ]
}

fn prune_cache_root_with(
    root: &Path,
    task_cache_dir: &Path,
    claimed_roots: &[PathBuf],
    opts: &PruneOptions,
) -> Result<PruneResults> {
    let walk_root = root.absolutize()?.to_path_buf();
    // A claimed folder is in use for as long as the process that claimed it holds its
    // lock, which no file time shows, and later claims delete what dead processes left
    // (see `http::claimed_scratch`). So those roots are never pruned: not as part of a
    // wider walk, and not when the walk starts in one (`mise cache prune lock-provenance`).
    let mut opts = opts.clone();
    for claimed_root in claimed_roots {
        if walk_root.starts_with(claimed_root.absolutize()?) {
            return Ok(PruneResults::default());
        }
        if let Some(paths) = paths_reaching(&walk_root, claimed_root)? {
            if paths.contains(&walk_root) {
                return Ok(PruneResults::default());
            }
            opts.exclude.extend(paths);
        }
    }
    let opts = &opts;
    let Some(task_cache_paths) = paths_reaching(&walk_root, task_cache_dir)? else {
        return prune(&walk_root, opts);
    };
    let mut results = PruneResults::default();
    if !task_cache_paths.contains(&walk_root) {
        let mut opts = opts.clone();
        opts.exclude.extend(task_cache_paths);
        results += prune(&walk_root, &opts)?;
    }
    // Pruned by the path task runs lock it by, whatever the root's spelling.
    results += crate::task::task_cache::prune_task_cache(task_cache_dir, opts)?;
    Ok(results)
}

/// The paths a walk of `root` meets `dir` (the task cache, the lock scratch) at, or
/// `None` when `dir` is not stored under `root`.
///
/// A root or a `dir` reached through a link is the same folder under either
/// spelling, so both the written path and the resolved one count.
fn paths_reaching(root: &Path, dir: &Path) -> Result<Option<Vec<PathBuf>>> {
    let resolve = |path: &Path| {
        path.canonicalize()
            .or_else(|_| path.absolutize().map(|p| p.to_path_buf()))
    };
    let mut found = vec![];
    let written = dir.absolutize()?.to_path_buf();
    if written.starts_with(root) {
        // A link on the way would be aged by its own access time and removed,
        // taking `dir` out of reach, so it is left alone too.
        found.extend(
            written
                .ancestors()
                .skip(1)
                .take_while(|ancestor| *ancestor != root)
                .filter(|ancestor| {
                    ancestor
                        .symlink_metadata()
                        .is_ok_and(|metadata| metadata.is_symlink())
                })
                .map(Path::to_path_buf),
        );
        found.push(written);
    }
    let (resolved_root, resolved_dir) = (resolve(root)?, resolve(dir)?);
    if let Ok(relative) = resolved_dir.strip_prefix(&resolved_root) {
        let through_root = root.join(relative);
        if !found.contains(&through_root) {
            found.push(through_root);
        }
    }
    Ok((!found.is_empty()).then_some(found))
}

/// Adds an external task cache to the global cache roots without double-scanning
/// task caches already stored beneath `MISE_CACHE_DIR`.
///
/// Clearing works from this list, so it goes by the paths as written: a root
/// that only reaches the task cache through a link must still list it.
fn cache_dirs_with_task_cache(task_cache_dir: PathBuf) -> Result<Vec<PathBuf>> {
    let cache_root = dirs::CACHE.absolutize()?.to_path_buf();
    let task_cache_dir = task_cache_dir.absolutize()?.to_path_buf();
    let mut cache_dirs = vec![cache_root.clone()];
    if !task_cache_dir.starts_with(cache_root) {
        cache_dirs.push(task_cache_dir);
    }
    Ok(cache_dirs)
}

/// The roots [`prune_cache_root`] is called on: [`cache_dirs`] without a task
/// cache that a root already holds, by link or not, so it is pruned once.
pub fn prune_dirs() -> Result<Vec<PathBuf>> {
    prune_dirs_with_task_cache(cache_dirs()?, &crate::task::task_cache::task_cache_dir())
}

fn prune_dirs_with_task_cache(
    mut dirs: Vec<PathBuf>,
    task_cache_dir: &Path,
) -> Result<Vec<PathBuf>> {
    if dirs.len() > 1 && paths_reaching(&dirs[0], task_cache_dir)?.is_some() {
        dirs.truncate(1);
    }
    Ok(dirs)
}

/// Opportunistically removes stale files from each active cache root.
///
/// Each external root keeps its own marker so one project's task cache cannot
/// suppress automatic pruning for another project that shares `MISE_CACHE_DIR`.
pub fn auto_prune() -> Result<()> {
    if !rand::random::<u8>().is_multiple_of(100) {
        return Ok(()); // only prune 1% of the time
    }
    let settings = Settings::get();
    let age = match settings.cache_prune_age_duration() {
        Some(age) => age,
        None => {
            return Ok(());
        }
    };
    let cache_dirs = prune_dirs()?;
    let opts = PruneOptions {
        dry_run: false,
        verbose: false,
        age,
        exclude: vec![],
    };
    let mut prune_env_cache = false;
    for (index, cache_dir) in cache_dirs.into_iter().enumerate() {
        if prepare_auto_prune_root(&cache_dir, age)? {
            debug!(
                "pruning old cache files, this behavior can be modified with the MISE_CACHE_PRUNE_AGE setting"
            );
            prune_cache_root(&cache_dir, &opts)?;
            if index == 0 {
                prune_env_cache = true;
            }
        }
    }
    // Also prune env cache using env_cache_ttl
    let env_cache_dir = CachedEnv::cache_dir();
    if prune_env_cache && env_cache_dir.exists() {
        let env_opts = PruneOptions {
            dry_run: false,
            verbose: false,
            age: settings.env_cache_ttl(),
            exclude: vec![],
        };
        prune(&env_cache_dir, &env_opts)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::file;
    use pretty_assertions::assert_eq;
    use std::fs;
    use std::time::Duration;

    #[tokio::test]
    async fn test_cache() {
        let _config = Config::get().await.unwrap();
        let mut cache = CacheManagerBuilder::new(dirs::CACHE.join("test-cache")).build();
        cache.clear().unwrap();
        let val = cache.get_or_try_init(|| Ok(1)).unwrap();
        assert_eq!(val, &1);
        let val = cache.get_or_try_init(|| Ok(2)).unwrap();
        assert_eq!(val, &1);
    }

    #[tokio::test]
    async fn test_refresh_ignores_memory_and_file_cache() {
        let _config = Config::get().await.unwrap();
        let mut cache: CacheManager<i32> =
            CacheManagerBuilder::new(dirs::CACHE.join("test-cache-refresh")).build();
        cache.clear().unwrap();
        let val = cache
            .get_or_try_init_async(|| async { Ok(1) })
            .await
            .unwrap();
        assert_eq!(val, &1);

        let val = cache.refresh_async(|| async { Ok(2) }).await.unwrap();

        assert_eq!(val, 2);

        // After refresh, the in-memory cells must observe the fresh value too.
        let val = cache
            .get_or_try_init_async(|| async { Ok(3) })
            .await
            .unwrap();
        assert_eq!(val, &2);
        let val = cache.get_or_try_init(|| Ok(4)).unwrap();
        assert_eq!(val, &2);
    }

    #[tokio::test]
    async fn test_get_or_try_init_async_if_does_not_cache_rejected_values() {
        let _config = Config::get().await.unwrap();
        let mut cache: CacheManager<i32> =
            CacheManagerBuilder::new(dirs::CACHE.join("test-cache-if")).build();
        cache.clear().unwrap();

        let val = cache
            .get_or_try_init_async_if(|| async { Ok(1) }, |v| *v > 1)
            .await
            .unwrap();
        assert_eq!(val, 1);

        let val = cache
            .get_or_try_init_async_if(|| async { Ok(2) }, |v| *v > 1)
            .await
            .unwrap();
        assert_eq!(val, 2);

        let val = cache
            .get_or_try_init_async_if(|| async { Ok(3) }, |v| *v > 1)
            .await
            .unwrap();
        assert_eq!(val, 2);
    }

    #[test]
    fn prune_cache_root_ages_a_nested_task_cache_by_entry() {
        let root = tempfile::tempdir().unwrap();
        let task_cache_dir = root.path().join("task-artifacts").join("v2");
        fs::create_dir_all(&task_cache_dir).unwrap();
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(60 * 24 * 60 * 60);
        let write = |path: PathBuf, modified| {
            fs::write(&path, "x").unwrap();
            file::set_times(&path, Some(long_ago), Some(modified)).unwrap();
            path
        };
        let archive = write(
            task_cache_dir.join("entry.tar.zst"),
            std::time::SystemTime::now(),
        );
        let manifest = write(
            task_cache_dir.join("entry.json"),
            std::time::SystemTime::now(),
        );
        let other = write(root.path().join("other"), long_ago);
        let opts = PruneOptions {
            dry_run: false,
            verbose: false,
            age: Duration::from_secs(24 * 60 * 60),
            exclude: vec![],
        };

        let results = prune_cache_root_with(root.path(), &task_cache_dir, &[], &opts).unwrap();

        assert_eq!(results.count, 1);
        assert!(!other.exists());
        assert!(archive.exists(), "prune split a task cache entry in use");
        assert!(manifest.exists());
    }

    #[test]
    fn prune_cache_root_leaves_claimed_scratch_alone() {
        let root = tempfile::tempdir().unwrap();
        let claimed_roots = [
            root.path().join("invocation-downloads"),
            root.path().join(crate::backend::lock_scratch::ROOT_NAME),
        ];
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(60 * 24 * 60 * 60);
        let stalled: Vec<PathBuf> = claimed_roots
            .iter()
            .map(|claimed_root| {
                let dir = claimed_root.join("p123/.tmpabc");
                fs::create_dir_all(&dir).unwrap();
                let artifact = dir.join("artifact.tar.gz");
                fs::write(&artifact, "stalled").unwrap();
                file::set_times(&artifact, Some(long_ago), Some(long_ago)).unwrap();
                artifact
            })
            .collect();
        let other = root.path().join("other");
        fs::write(&other, "x").unwrap();
        file::set_times(&other, Some(long_ago), Some(long_ago)).unwrap();
        let opts = PruneOptions {
            dry_run: false,
            verbose: false,
            age: Duration::from_secs(24 * 60 * 60),
            exclude: vec![],
        };
        let no_task_cache = root.path().join("no-task-cache");

        // From inside each root, as `mise cache prune lock-provenance` walks it.
        for claimed_root in &claimed_roots {
            for walk_root in [claimed_root.clone(), claimed_root.join("p123")] {
                prune_cache_root_with(&walk_root, &no_task_cache, &claimed_roots, &opts).unwrap();
            }
        }
        prune_cache_root_with(root.path(), &no_task_cache, &claimed_roots, &opts).unwrap();

        assert!(!other.exists());
        for artifact in &stalled {
            assert!(artifact.exists(), "prune deleted {}", artifact.display());
        }
    }

    #[test]
    fn the_claimed_scratch_roots_are_the_ones_mise_claims_in() {
        assert_eq!(
            claimed_scratch_roots(),
            [
                dirs::CACHE.join("invocation-downloads"),
                dirs::CACHE.join("lock-provenance"),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn prune_cache_root_protects_a_task_cache_reached_through_a_link() {
        let real = tempfile::tempdir().unwrap();
        let task_cache_dir = real.path().join("task-artifacts").join("v2");
        fs::create_dir_all(&task_cache_dir).unwrap();
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(60 * 24 * 60 * 60);
        let archive = task_cache_dir.join("entry.tar.zst");
        fs::write(&archive, "x").unwrap();
        file::set_times(&archive, Some(long_ago), Some(std::time::SystemTime::now())).unwrap();
        let links = tempfile::tempdir().unwrap();
        let alias = links.path().join("alias");
        std::os::unix::fs::symlink(real.path(), &alias).unwrap();
        let opts = PruneOptions {
            dry_run: false,
            verbose: false,
            age: Duration::from_secs(24 * 60 * 60),
            exclude: vec![],
        };

        prune_cache_root_with(&alias, &task_cache_dir, &[], &opts).unwrap();

        assert!(archive.exists());
    }

    #[cfg(unix)]
    #[test]
    fn prune_cache_root_prunes_a_task_cache_linked_from_the_root() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("task-artifacts")).unwrap();
        let task_cache_dir = root.path().join("task-artifacts").join("v2");
        std::os::unix::fs::symlink(elsewhere.path(), &task_cache_dir).unwrap();
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(60 * 24 * 60 * 60);
        let used = elsewhere.path().join("used.json");
        let unused = elsewhere.path().join("unused.json");
        for (path, modified) in [(&used, std::time::SystemTime::now()), (&unused, long_ago)] {
            fs::write(path, "x").unwrap();
            file::set_times(path, Some(long_ago), Some(modified)).unwrap();
        }
        let opts = PruneOptions {
            dry_run: false,
            verbose: false,
            age: Duration::from_secs(24 * 60 * 60),
            exclude: vec![],
        };

        assert!(
            paths_reaching(root.path(), &task_cache_dir)
                .unwrap()
                .is_some()
        );
        prune_cache_root_with(root.path(), &task_cache_dir, &[], &opts).unwrap();

        assert!(used.exists());
        assert!(!unused.exists());
    }

    #[test]
    fn prune_dirs_drop_a_task_cache_a_root_reaches_through_a_link() {
        let real = tempfile::tempdir().unwrap();
        let task_cache_dir = real.path().join("task-artifacts").join("v2");
        fs::create_dir_all(&task_cache_dir).unwrap();
        #[cfg(unix)]
        let links = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let link = {
            let link = links.path().join("alias");
            std::os::unix::fs::symlink(real.path(), &link).unwrap();
            link
        };
        #[cfg(not(unix))]
        let link = real.path().to_path_buf();
        let both = vec![link.clone(), task_cache_dir.clone()];

        assert_eq!(
            prune_dirs_with_task_cache(both, &task_cache_dir).unwrap(),
            vec![link]
        );
        let elsewhere = tempfile::tempdir().unwrap();
        let both = vec![real.path().to_path_buf(), elsewhere.path().to_path_buf()];
        assert_eq!(
            prune_dirs_with_task_cache(both.clone(), elsewhere.path()).unwrap(),
            both
        );
    }

    #[cfg(unix)]
    #[test]
    fn prune_cache_root_keeps_a_link_on_the_way_to_the_task_cache() {
        let root = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let link = root.path().join("task-artifacts");
        std::os::unix::fs::symlink(external.path(), &link).unwrap();
        let task_cache_dir = link.join("v2");
        fs::create_dir_all(&task_cache_dir).unwrap();
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(60 * 24 * 60 * 60);
        let manifest = task_cache_dir.join("entry.json");
        fs::write(&manifest, "x").unwrap();
        file::set_times(
            &manifest,
            Some(long_ago),
            Some(std::time::SystemTime::now()),
        )
        .unwrap();
        file::set_symlink_times(&link, Some(long_ago), Some(long_ago)).unwrap();
        let opts = PruneOptions {
            dry_run: false,
            verbose: false,
            age: Duration::from_secs(24 * 60 * 60),
            exclude: vec![],
        };

        prune_cache_root_with(root.path(), &task_cache_dir, &[], &opts).unwrap();

        assert!(link.symlink_metadata().is_ok(), "prune removed the link");
        assert!(manifest.exists());
    }

    #[test]
    fn cache_dirs_adds_only_external_task_cache() {
        let external = tempfile::tempdir().unwrap();
        assert_eq!(
            cache_dirs_with_task_cache(external.path().to_path_buf()).unwrap(),
            vec![dirs::CACHE.to_path_buf(), external.path().to_path_buf()]
        );

        let nested = dirs::CACHE.join("task-artifacts").join("v2");
        assert_eq!(
            cache_dirs_with_task_cache(nested).unwrap(),
            vec![dirs::CACHE.to_path_buf()]
        );

        let external = dirs::CACHE
            .parent()
            .unwrap()
            .join("external-task-cache")
            .join("v2");
        let escaping = dirs::CACHE
            .join("..")
            .join("external-task-cache")
            .join("v2");
        assert_eq!(
            cache_dirs_with_task_cache(escaping).unwrap(),
            vec![dirs::CACHE.to_path_buf(), external]
        );
    }
}
