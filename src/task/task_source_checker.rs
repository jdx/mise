use crate::config::{Config, Settings};
use crate::dirs;
use crate::file::{self, display_path};
use crate::hash;
use crate::task::Task;
use crate::task::task_sources::TaskOutputsExt;
use jdx_err::Result;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

mod dependencies;
mod glob;
mod hashing;
mod matcher;
mod outputs;
mod pruner;

use dependencies::UNREADABLE_SNAPSHOT;
pub(crate) use dependencies::{
    dependencies_covered_by_sources, dependency_snapshot, unkeyed_dependency_inputs,
};
pub(crate) use glob::{
    expand_enumeration_patterns, expand_glob_braces, expand_source_braces,
    expand_trailing_globstar, glob_has_entries, glob_walk, glob_walk_in, glob_walk_pruned,
    is_glob_pattern, source_glob_patterns, symlink_walk_error_path,
};
use hashing::{
    ContentHashCache, WalkErrors, cached_entry_matches, content_hash_cache_path,
    file_contents_to_hash, file_metadatas, file_metadatas_to_hash,
    get_last_modified_from_metadatas, load_content_hash_cache, make_cache_entry,
    save_content_hash_cache,
};
pub(crate) use matcher::{
    SourceMatcher, build_output_matcher, build_source_matcher, is_output, is_source,
    lexical_normalize, names_one_place, output_glob_patterns, parent_dir_pops_glob,
};
use outputs::{compute_output_hash, get_last_modified, output_existing_hash, outputs_hash_path};
pub(crate) use pruner::DirPruner;

/// Remove mise's automatic output before rerunning a task so an earlier
/// success cannot make a failed attempt look fresh.
pub(crate) async fn remove_auto_output(task: &Task, config: &Arc<Config>) -> Result<()> {
    if !task.outputs.is_auto() {
        return Ok(());
    }
    let root = task_cwd(task, config).await?;
    for output in task.outputs.paths(task, &root) {
        match fs::remove_file(&output) {
            Ok(()) => debug!("removed auto output file: {output}"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn resolve_task_path(root: &Path, path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

fn normalize_task_cwd(path: PathBuf) -> PathBuf {
    let mut normalized: PathBuf = path
        .components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect();
    if normalized.as_os_str().is_empty() && !path.as_os_str().is_empty() {
        normalized.push(".");
    }
    normalized
}

/// Get the working directory for a task
pub async fn task_cwd(task: &Task, config: &Arc<Config>) -> Result<PathBuf> {
    if let Some(d) = task.dir(config).await? {
        Ok(normalize_task_cwd(d))
    } else {
        Ok(config
            .project_root
            .clone()
            .or_else(|| dirs::CWD.clone())
            .unwrap_or_default())
    }
}

/// Return the outermost config root that contains the task working directory.
///
/// Source patterns are anchored here so workspace-rooted patterns and task-CWD
/// relative patterns use the same namespace.
pub(crate) fn task_source_match_root(root: &Path, config: &Config) -> PathBuf {
    config
        .config_files
        .values()
        .filter_map(|cf| cf.project_root())
        .filter(|pr| root.starts_with(pr) || *pr == root)
        .min_by_key(|p| p.components().count())
        .unwrap_or_else(|| root.to_path_buf())
}

/// Source file metadatas for a task, anchored at the correct workspace root.
struct SourceMetadatas {
    root: PathBuf,
    match_root: PathBuf,
    files: Vec<(PathBuf, fs::Metadata)>,
    /// Whether `sources` matched any file. The task's own config files are
    /// always added to `files`, so `files` is not empty when this is false.
    matched_sources: bool,
}

/// The files `sources` selects, without the files that define the task.
fn declared_source_metadatas(
    task: &Task,
    root: &Path,
    match_root: &Path,
    walk_errors: WalkErrors,
) -> Result<Vec<(PathBuf, fs::Metadata)>> {
    let matcher = build_source_matcher(match_root, root, &task.sources);
    let glob_patterns = source_glob_patterns(&task.sources);
    let pruner = DirPruner::for_sources(&matcher, root, &task.sources);
    file_metadatas(root, &glob_patterns, &matcher, &pruner, walk_errors)
}

/// A digest of the files that `sources` select below `root`: their paths, sizes and
/// modification times. `None` when they select no file. For patterns outside a task, which
/// match files as a task's do.
pub(crate) fn sources_fingerprint(root: &Path, sources: &[String]) -> Result<Option<String>> {
    let matcher = build_source_matcher(root, root, sources);
    let pruner = DirPruner::for_sources(&matcher, root, sources);
    let patterns = source_glob_patterns(sources);
    let files = file_metadatas(root, &patterns, &matcher, &pruner, WalkErrors::Skip)?;
    Ok((!files.is_empty()).then(|| file_metadatas_to_hash(&files)))
}

/// The files a task's `sources` select right now, relative to the task's directory where
/// they are inside it. Unlike [`task_source_paths`], the files that define the task (its
/// config files and its script) are not added.
pub(crate) async fn task_declared_source_paths(
    task: &Task,
    config: &Arc<Config>,
) -> Result<Vec<PathBuf>> {
    declared_source_paths(task, config, WalkErrors::Skip).await
}

/// [`task_declared_source_paths`], failing on a directory the walk cannot read rather than
/// leaving its files out: `mise run --shard` would otherwise hand them to no shard.
pub(crate) async fn task_declared_source_paths_complete(
    task: &Task,
    config: &Arc<Config>,
) -> Result<Vec<PathBuf>> {
    declared_source_paths(task, config, WalkErrors::Fail).await
}

async fn declared_source_paths(
    task: &Task,
    config: &Arc<Config>,
    walk_errors: WalkErrors,
) -> Result<Vec<PathBuf>> {
    let root = task_cwd(task, config).await?;
    let match_root = task_source_match_root(&root, config);
    Ok(
        declared_source_metadatas(task, &root, &match_root, walk_errors)?
            .into_iter()
            .map(|(path, _)| path.strip_prefix(&root).unwrap_or(&path).to_path_buf())
            .collect(),
    )
}

/// Collect source file metadatas for a task, anchored at the correct workspace root.
async fn collect_source_metadatas(task: &Task, config: &Arc<Config>) -> Result<SourceMetadatas> {
    let root = task_cwd(task, config).await?;
    // Anchor the Override matcher at the outermost config root that is an
    // ancestor of the task CWD (i.e. the workspace root). This allows
    // workspace-rooted patterns like `{{ config_root }}/lib/**/*` to be
    // correctly relativized so that files inside a subproject directory are
    // not silently dropped.
    //
    // config.project_root cannot be used directly: BTreeMap iterates by
    // lexicographic path order, so a subproject config may be returned
    // before the workspace root config (mise.toml) even though
    // the workspace root has a shorter path.
    let match_root_owned = task_source_match_root(&root, config);
    let mut source_metadatas =
        declared_source_metadatas(task, &root, &match_root_owned, WalkErrors::Skip)?;
    let matched_sources = !source_metadatas.is_empty();
    // Always include every file that contributed to the task definition,
    // regardless of excludes — a stray `!mise.toml` must not silently
    // disable invalidation.
    for config_source in task.config_sources() {
        let config_path = if config_source.is_absolute() {
            config_source.to_path_buf()
        } else {
            root.join(config_source)
        };
        if let Ok(meta) = config_path.metadata()
            && meta.is_file()
            && !source_metadatas.iter().any(|(p, _)| p == &config_path)
        {
            source_metadatas.push((config_path, meta));
        }
    }
    // The script a TOML task's `file` names defines it too. A file task's script is already
    // its config source; a remote one has no local file and is skipped. It is not a config
    // source, which would also make trust checks read it. A `file` that fails to render
    // leaves the task to fail when it runs.
    if let Ok(Some(script)) = task.file_path(config).await
        && let Ok(meta) = script.metadata()
        && meta.is_file()
        && !source_metadatas.iter().any(|(p, _)| p == &script)
    {
        source_metadatas.push((script, meta));
    }
    Ok(SourceMetadatas {
        root,
        match_root: match_root_owned,
        files: source_metadatas,
        matched_sources,
    })
}

/// Compute the current source hash for a task. Returns `(hash, hash_file_path)`
/// or `None` if the task has no sources or no matching files were found.
async fn compute_source_hash(
    task: &Task,
    config: &Arc<Config>,
) -> Result<Option<(String, PathBuf)>> {
    if task.sources.is_empty() {
        return Ok(None);
    }
    let use_content_hash = Settings::get().task.source_freshness_hash_contents;
    let SourceMetadatas {
        root,
        files: source_metadatas,
        ..
    } = collect_source_metadatas(task, config).await?;
    if source_metadatas.is_empty() {
        return Ok(None);
    }
    let source_hash = if use_content_hash {
        let cache_path = content_hash_cache_path(task, &root);
        let mut cache = load_content_hash_cache(&cache_path);
        let h = file_contents_to_hash(&root, &source_metadatas, &mut cache)?;
        if let Err(e) = save_content_hash_cache(&cache_path, &cache) {
            trace!("failed to save content hash cache: {e}");
        }
        h
    } else {
        file_metadatas_to_hash(&source_metadatas)
    };
    let source_hash_path = sources_hash_path(task, &root, use_content_hash);
    Ok(Some((source_hash, source_hash_path)))
}

pub(crate) struct TaskCacheInputs {
    pub source_hash: String,
    pub source_paths: Vec<PathBuf>,
    /// The content hash of each file in `source_paths`, in the same order.
    pub content_hashes: Vec<String>,
    pub root_identity: PathBuf,
}

/// Compute stable paths and content hashes for artifact-cache inputs in one source scan.
pub(crate) async fn task_cache_inputs(
    task: &Task,
    config: &Arc<Config>,
    persist_content_hash_cache: bool,
) -> Result<Option<TaskCacheInputs>> {
    if task.sources.is_empty() {
        return Ok(None);
    }
    let SourceMetadatas {
        root,
        match_root,
        files: mut source_metadatas,
        ..
    } = collect_source_metadatas(task, config).await?;
    if source_metadatas.is_empty() {
        return Ok(None);
    }
    source_metadatas.sort_by(|(a, _), (b, _)| a.cmp(b));
    let cache_path = content_hash_cache_path(task, &root);
    let mut cache = load_content_hash_cache(&cache_path);
    let mut next = ContentHashCache::new();
    let mut hasher = blake3::Hasher::new();
    let mut source_paths = Vec::with_capacity(source_metadatas.len());
    let mut content_hashes = Vec::with_capacity(source_metadatas.len());
    for (path, metadata) in source_metadatas {
        let identity = match path.strip_prefix(&match_root) {
            Ok(relative) => format!("workspace\0{}", relative.to_string_lossy()),
            // Retaining the absolute path deliberately disables cross-checkout reuse for
            // sources outside the workspace instead of allowing ambiguous identities.
            Err(_) => format!("external\0{}", path.to_string_lossy()),
        };
        hasher.update(&(identity.len() as u64).to_le_bytes());
        hasher.update(identity.as_bytes());
        let contents = match cache.get(&path) {
            Some(entry) if cached_entry_matches(entry, &metadata) => entry.hash.clone(),
            _ => hash::file_hash_blake3(&path, None)?,
        };
        hasher.update(contents.as_bytes());
        content_hashes.push(contents.clone());
        next.insert(path.clone(), make_cache_entry(&metadata, contents));
        source_paths.push(path.strip_prefix(&root).unwrap_or(&path).to_path_buf());
    }
    cache = next;
    if persist_content_hash_cache && let Err(e) = save_content_hash_cache(&cache_path, &cache) {
        trace!("failed to save content hash cache: {e}");
    }
    let root_identity = root
        .strip_prefix(&match_root)
        .unwrap_or(&root)
        .to_path_buf();
    Ok(Some(TaskCacheInputs {
        source_hash: hasher.finalize().to_hex().to_string(),
        source_paths,
        content_hashes,
        root_identity,
    }))
}

/// The files a task's `sources` select right now, relative to the task's root, without
/// hashing them. Used to notice files that started matching while a task ran.
pub(crate) async fn task_source_paths(task: &Task, config: &Arc<Config>) -> Result<Vec<PathBuf>> {
    let SourceMetadatas { root, files, .. } = collect_source_metadatas(task, config).await?;
    Ok(files
        .into_iter()
        .map(|(path, _)| path.strip_prefix(&root).unwrap_or(&path).to_path_buf())
        .collect())
}

/// Check if task sources are up to date (fresher than outputs)
/// `dependency_snapshot` is [`dependency_snapshot`] of the task's dependencies. The state they
/// last completed with is recorded alongside the task's own, so a dependency that ran in an
/// earlier invocation still makes the task stale, as it does when both run together.
pub(crate) async fn sources_are_fresh(
    task: &Task,
    config: &Arc<Config>,
    dependency_snapshot: Option<&str>,
) -> Result<bool> {
    if task.sources.is_empty() {
        return Ok(false);
    }
    let settings = Settings::get();
    let use_content_hash = settings.task.source_freshness_hash_contents;
    let equal_mtime_is_fresh = settings.task.source_freshness_equal_mtime_is_fresh;

    let run = async || -> Result<bool> {
        let SourceMetadatas {
            root,
            files: source_metadatas,
            matched_sources,
            ..
        } = collect_source_metadatas(task, config).await?;

        // Check if sources resolved to no files (likely a config mistake).
        // The task's own config file is still a source, so freshness is
        // decided as before.
        if !matched_sources {
            warn!(
                "task {} has sources defined but no matching files found",
                task.name
            );
        }
        if source_metadatas.is_empty() {
            return Ok(false);
        }
        if partial_run_path(task, &root).exists() {
            debug!("task {} last ran only one shard of its files", task.name);
            return Ok(false);
        }

        if let Some(current) = dependency_snapshot {
            let deps_hash_path = dependencies_hash_path(task, &root);
            if current == UNREADABLE_SNAPSHOT
                || file::read_to_string(&deps_hash_path).ok().as_deref() != Some(current)
            {
                debug!(
                    "dependency source state differs from {}",
                    deps_hash_path.display()
                );
                return Ok(false);
            }
        }

        // Check for epoch timestamps (files extracted from tarballs without preserved timestamps)
        // These are considered stale since we can't trust the mtime.
        // Skipped in hash mode — content is the authority there, not timestamps.
        if !use_content_hash {
            for (path, metadata) in &source_metadatas {
                if let Ok(mtime) = metadata.modified()
                    && mtime == UNIX_EPOCH
                {
                    debug!(
                        "source file {} has epoch timestamp, treating as stale",
                        display_path(path)
                    );
                    return Ok(false);
                }
            }
        }

        let source_hash = if use_content_hash {
            let cache_path = content_hash_cache_path(task, &root);
            let mut cache = load_content_hash_cache(&cache_path);
            let h = file_contents_to_hash(&root, &source_metadatas, &mut cache)?;
            if let Err(e) = save_content_hash_cache(&cache_path, &cache) {
                trace!("failed to save content hash cache: {e}");
            }
            h
        } else {
            file_metadatas_to_hash(&source_metadatas)
        };
        let source_hash_path = sources_hash_path(task, &root, use_content_hash);
        if let Some(dir) = source_hash_path.parent() {
            file::create_dir_all(dir)?;
        }
        let existing_hash = source_existing_hash(task, &root, use_content_hash);
        // The baseline covers the files `^glob` entries selected, so a project that joins or
        // leaves the upstream ones with a file they select no longer matches it. Without a
        // baseline, files that joined can be older than the outputs, so timestamps alone
        // must not make the task fresh.
        if existing_hash.is_none() && task.tracks_upstream_sources() {
            debug!("no stored source hash in {}", source_hash_path.display());
            return Ok(false);
        }
        if existing_hash.as_deref().is_some_and(|h| h != source_hash) {
            debug!(
                "source {} hash mismatch in {}",
                if use_content_hash {
                    "content"
                } else {
                    "metadata"
                },
                source_hash_path.display()
            );
            // Do not write the hash here — the task is about to run. If it
            // fails, the baseline must stay at the previous value so the next
            // invocation still detects the mismatch. save_checksum writes the
            // hash after a successful run.
            return Ok(false);
        }
        if use_content_hash {
            // In hash mode, content alone determines freshness — no mtime check.
            // With no stored baseline there is nothing to compare the content
            // against, so the task is stale. Falling through to the mtime
            // comparison here would let an edit whose mtime is older than the
            // output masquerade as fresh — exactly what hash mode exists to
            // prevent — on the first run after the setting is enabled.
            if existing_hash.is_none() {
                debug!("no stored content hash in {}", source_hash_path.display());
                return Ok(false);
            }
            // Compare against the stored output hash to catch partial/missing outputs.
            let current_output_hash = compute_output_hash(task, &root)?;
            let stored_output_hash = output_existing_hash(task, &root);
            let fresh = current_output_hash.is_some()
                && current_output_hash.as_deref() == stored_output_hash.as_deref();
            // Only when there is nothing to do. The hash mismatch above has
            // already returned, so `source_hash` equals what is stored and the
            // write moves nothing but the file's mtime — which is the baseline
            // `task_source_files(only_changed=true)` measures against. Advancing
            // it on the way into a run that has to repair a missing or modified
            // output told that run nothing was outstanding, and it rendered an
            // empty file list. Same reason the mismatch branch does not write:
            // the task is about to run, and `save_checksum` records the baseline
            // once it succeeds.
            return Ok(fresh && refresh_baseline(task, &root, use_content_hash, &source_hash)?);
        }
        let sources = get_last_modified_from_metadatas(&source_metadatas);
        let outputs = get_last_modified(&root, &task.outputs.paths(task, &root))?;
        trace!("sources: {sources:?}, outputs: {outputs:?}");
        let fresh = match (sources, outputs) {
            (Some(sources), Some(outputs)) => {
                if equal_mtime_is_fresh {
                    sources <= outputs
                } else {
                    sources < outputs
                }
            }
            _ => false,
        };
        // Write a snapshot of the current hash so future checks can detect
        // source changes even when mtime would appear fresh (e.g. after a
        // touch or a cache restore).
        Ok(fresh && refresh_baseline(task, &root, use_content_hash, &source_hash)?)
    };
    Ok(run().await.unwrap_or_else(|err| {
        warn!("sources_are_fresh: {err:?}");
        false
    }))
}

/// Save a checksum file after a task completes successfully
pub(crate) async fn save_checksum(
    task: &Task,
    config: &Arc<Config>,
    dependency_snapshot: Option<&str>,
) -> Result<()> {
    if task.sources.is_empty() {
        remove_superseded_baseline(task, config).await?;
        return Ok(());
    }
    let root = task_cwd(task, config).await?;
    if task.outputs.is_auto() {
        for p in task.outputs.paths(task, &root) {
            debug!("touching auto output file: {p}");
            file::touch_file(&PathBuf::from(&p))?;
        }
    } else {
        // Warn if any explicitly declared output was not generated.
        for output in output_glob_patterns(&task.outputs.paths(task, &root)) {
            let output_exists = if is_glob_pattern(&output) {
                expand_enumeration_patterns(&output)
                    .map(|patterns| {
                        patterns.into_iter().any(|pattern| {
                            let pattern = resolve_task_path(&root, pattern);
                            glob_walk(&pattern, false)
                                .map(|mut paths| {
                                    paths.any(|entry| match entry {
                                        Ok(_) => true,
                                        Err(err) => symlink_walk_error_path(&err).is_some(),
                                    })
                                })
                                .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false)
            } else {
                let path = Path::new(&output);
                let full_path = if path.is_relative() {
                    root.join(path)
                } else {
                    path.to_path_buf()
                };
                fs::symlink_metadata(full_path).is_ok()
            };
            if !output_exists {
                warn!(
                    "task {} did not generate expected output: {}",
                    task.name, output
                );
            }
        }
    }
    // Persist the source hash now that the task has succeeded. Doing this here
    // rather than in sources_are_fresh ensures a failed run never advances the
    // baseline — the next invocation will detect a mismatch and re-run.
    if let Some((hash, path)) = compute_source_hash(task, config).await? {
        if let Some(dir) = path.parent() {
            file::create_dir_all(dir)?;
        }
        // Replaced whole: writing in place could leave the end of an overlapping run's longer
        // list of upstream projects behind this one's hash.
        let content_hash = Settings::get().task.source_freshness_hash_contents;
        file::write_atomic_unsynced(&path, baseline_contents(task, content_hash, &hash))?;
    }
    // This run did all of the task's work.
    let _ = std::fs::remove_file(partial_run_path(task, &root));
    // Persist the state each dependency with sources had when this task started, so a later
    // invocation notices a dependency that ran on its own since, including one that finished
    // while this task was running.
    let deps_hash_path = dependencies_hash_path(task, &root);
    match dependency_snapshot {
        Some(snapshot) => {
            if let Some(dir) = deps_hash_path.parent() {
                file::create_dir_all(dir)?;
            }
            if snapshot == UNREADABLE_SNAPSHOT {
                // The record could not be trusted, so this run's dependents cannot either.
                // The marker differs on every run and never equals a snapshot, so this task
                // is never fresh against it and tasks that depend on it rerun too.
                file::write(&deps_hash_path, format!("{snapshot}-{}", unique_suffix()))?;
            } else {
                file::write(&deps_hash_path, snapshot)?;
            }
        }
        None => {
            let _ = std::fs::remove_file(&deps_hash_path);
        }
    }
    // Persist the output hash so the next freshness check can detect missing
    // or incomplete outputs even when the source hash still matches.
    // Traversal errors (broken symlinks, unreadable files) are warned but not
    // propagated — the task itself succeeded; failing here would be misleading.
    // Without a stored output hash the next freshness check will conservatively
    // treat the task as stale.
    if Settings::get().task.source_freshness_hash_contents {
        let out_path = outputs_hash_path(task, &root);
        match compute_output_hash(task, &root) {
            Ok(Some(h)) => {
                if let Some(dir) = out_path.parent() {
                    file::create_dir_all(dir)?;
                }
                file::write(&out_path, &h)?;
            }
            Ok(None) => {} // no outputs defined — nothing to save
            Err(e) => {
                // Remove the stale baseline so the next run is not skipped
                // against an obsolete output snapshot.
                let _ = std::fs::remove_file(&out_path);
                warn!(
                    "task {} output hashing failed; next run will not be skipped: {e}",
                    task.name
                );
            }
        }
    }
    Ok(())
}

/// Identity hash for a task in a given working directory. Used as the
/// filename stem for any per-task state we write under `STATE/task-sources/`,
/// so that changes to the task definition (sources, cmd, etc.), the config
/// file it came from, or the working directory all invalidate state in
/// lock-step. `^glob` entries count as written: which projects are upstream is not part of
/// the definition, and the files they add or take away show in the source hash.
fn task_state_key(task: &Task, root: &Path) -> String {
    let mut hasher = DefaultHasher::new();
    task.hash(&mut hasher);
    task.config_sources().hash(&mut hasher);
    root.hash(&mut hasher);
    task.run.hash(&mut hasher);
    task.declared_sources().hash(&mut hasher);
    task.outputs.patterns().hash(&mut hasher);
    format!("{:x}", hasher.finish())
}

/// What a baseline file holds: the source hash and, for a task with `^glob` entries, the
/// freshness mode it is for and the expanded `sources` it was taken with. All of it is in one
/// file, which the next complete run replaces whatever its mode or upstream projects, so no
/// interrupted or overlapping run leaves behind a baseline for outputs that are gone.
fn baseline_contents(task: &Task, content_hash: bool, source_hash: &str) -> String {
    if task.tracks_upstream_sources() {
        let mode = baseline_mode(content_hash);
        format!("{mode} {source_hash}\n{}", task.sources.join("\n"))
    } else {
        source_hash.to_string()
    }
}

fn baseline_mode(content_hash: bool) -> &'static str {
    if content_hash { "content" } else { "metadata" }
}

/// The source hash in the contents of a baseline file, see [`baseline_contents`]. `None` for
/// one that is for the other freshness mode.
fn hash_in_baseline<'a>(task: &Task, content_hash: bool, baseline: &'a str) -> Option<&'a str> {
    if !task.tracks_upstream_sources() {
        return Some(baseline);
    }
    let (mode, source_hash) = baseline.split('\n').next()?.split_once(' ')?;
    (mode == baseline_mode(content_hash)).then_some(source_hash)
}

/// Advances the baseline of a task whose check found nothing to do. Returns whether the task
/// is still fresh: with `^glob` sources, a run with other upstream projects shares the
/// baseline, and one that finished during the check replaced the outputs it looked at.
fn refresh_baseline(
    task: &Task,
    root: &Path,
    content_hash: bool,
    source_hash: &str,
) -> Result<bool> {
    let path = sources_hash_path(task, root, content_hash);
    if !task.tracks_upstream_sources() {
        file::write(&path, source_hash)?;
        return Ok(true);
    }
    let baseline = file::read_to_string(&path)?;
    if hash_in_baseline(task, content_hash, &baseline) != Some(source_hash) {
        debug!("another run replaced {}", path.display());
        return Ok(false);
    }
    // Never written here, which could undo the baseline of a run finishing now. One taken with
    // other upstream projects stays as it is, since its time tells what changed for those.
    if baseline == baseline_contents(task, content_hash, source_hash) {
        file::touch_file(&path)?;
    }
    Ok(true)
}

/// Removes the baseline of a task with `^glob` entries when it is for the other freshness mode,
/// or when the last upstream project left and took every source with it. Once that mode or
/// project is back it would match, although the outputs are from this run. Called before the
/// outputs change, by a run or by a restore from the artifact cache, so that one which is then
/// interrupted does not leave it behind.
pub(crate) async fn remove_superseded_baseline(task: &Task, config: &Arc<Config>) -> Result<()> {
    if !task.tracks_upstream_sources() {
        return Ok(());
    }
    let root = task_cwd(task, config).await?;
    let content_hash = Settings::get().task.source_freshness_hash_contents;
    if task.sources.is_empty() || source_existing_hash(task, &root, content_hash).is_none() {
        file::remove_file_if_exists(sources_hash_path(task, &root, content_hash))?;
    }
    Ok(())
}

/// Get the path to store source hashes for a task. Each freshness mode has its own, except
/// for a task with `^glob` entries, see [`baseline_contents`].
fn sources_hash_path(task: &Task, root: &Path, content_hash: bool) -> PathBuf {
    let suffix = if task.tracks_upstream_sources() {
        "-upstream"
    } else if content_hash {
        "-content"
    } else {
        ""
    };
    dirs::STATE
        .join("task-sources")
        .join(format!("{}{suffix}", task_state_key(task, root)))
}

/// When this task's work was last done, for `task_source_files(only_changed=true)`.
#[derive(Debug, Clone)]
pub(crate) enum SourceBaseline {
    /// The marker, whose mtime is read only if a template asks for it.
    Marker(PathBuf),
    /// The marker's mtime, read when the marker was checked. Another run can replace the
    /// marker before a template asks.
    Time(SystemTime),
}

impl SourceBaseline {
    /// `None` means mise has never seen the task up to date here, so there is no
    /// baseline to compare against and every source is outstanding work.
    pub(crate) fn time(&self) -> Option<SystemTime> {
        match self {
            Self::Marker(path) => modified_time(path),
            Self::Time(time) => Some(*time),
        }
    }
}

fn modified_time(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The marker recording that this task's work is done. Its mtime is
/// the baseline for "changed since mise last considered this task up to date":
/// `save_checksum` writes it after a successful run, and `sources_are_fresh`
/// writes it when a freshness check finds there is nothing to do. A *failed*
/// run advances neither, so its sources stay outstanding until it passes.
///
/// Callers outside this module cannot build the path themselves, because
/// `task_state_key` hashes the working directory — it is only correct when
/// the root comes from `task_cwd`.
///
/// `None` when the upstream projects of `^glob` sources differ from the ones the marker was
/// written for: files of a project that joined can be older than the marker, which would
/// report them as unchanged.
pub(crate) async fn source_baseline(
    task: &Task,
    config: &Arc<Config>,
) -> Result<Option<SourceBaseline>> {
    let root = task_cwd(task, config).await?;
    let content_hash = Settings::get().task.source_freshness_hash_contents;
    let path = sources_hash_path(task, &root, content_hash);
    if !task.tracks_upstream_sources() {
        return Ok(Some(SourceBaseline::Marker(path)));
    }
    let Some((time, baseline)) = read_with_time(&path) else {
        return Ok(None);
    };
    let covers_these_projects = hash_in_baseline(task, content_hash, &baseline)
        .is_some_and(|hash| baseline == baseline_contents(task, content_hash, hash));
    Ok(covers_these_projects.then_some(SourceBaseline::Time(time)))
}

/// A file's modification time and contents, through one handle so that both are from the same
/// file when another run replaces it meanwhile.
fn read_with_time(path: &Path) -> Option<(SystemTime, String)> {
    let mut file = fs::File::open(path).ok()?;
    let time = file.metadata().and_then(|m| m.modified()).ok()?;
    let mut contents = String::new();
    file.read_to_string(&mut contents).ok()?;
    Some((time, contents))
}

/// Get the existing source hash for a task, if it exists
fn source_existing_hash(task: &Task, root: &Path, content_hash: bool) -> Option<String> {
    let path = sources_hash_path(task, root, content_hash);
    if path.exists() {
        let baseline = file::read_to_string(&path).unwrap_or_default();
        hash_in_baseline(task, content_hash, &baseline).map(str::to_string)
    } else {
        None
    }
}

/// Records that a run changed the task's outputs without doing all of its work (one slice
/// under `mise run --shard`), so the next check finds the sources stale whatever the
/// outputs' timestamps say. The next full run's `save_checksum` removes it.
///
/// A file of its own: the source hash file is also the baseline `only_changed` measures
/// from, which must stay at the last complete run.
pub(crate) async fn mark_sources_stale(task: &Task, config: &Arc<Config>) -> Result<()> {
    if task.sources.is_empty() {
        return Ok(());
    }
    let path = partial_run_path(task, &task_cwd(task, config).await?);
    if let Some(dir) = path.parent() {
        file::create_dir_all(dir)?;
    }
    // Different on every partial run, so the tasks that depend on this one see each.
    file::write(&path, unique_suffix())?;
    Ok(())
}

/// The marker [`mark_sources_stale`] writes.
fn partial_run_path(task: &Task, root: &Path) -> PathBuf {
    dirs::STATE
        .join("task-sources")
        .join(format!("{}-partial", task_state_key(task, root)))
}

/// Path to the stored fingerprint of the dependencies a task last completed against.
fn dependencies_hash_path(task: &Task, root: &Path) -> PathBuf {
    dirs::STATE
        .join("task-sources")
        .join(format!("{}-dependencies", task_state_key(task, root)))
}

fn unique_suffix() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{nanos}-{count}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::task_source_checker::hashing::get_file_metadatas;
    use itertools::Itertools;

    #[test]
    fn task_state_key_includes_all_definition_sources() {
        let root = Path::new("/project");
        let mut task = Task {
            name: "build".to_string(),
            config_source: PathBuf::from(".mise/tasks/build"),
            ..Default::default()
        };
        let primary_key = task_state_key(&task, root);

        task.additional_config_sources
            .push(PathBuf::from("mise.toml"));

        assert_ne!(primary_key, task_state_key(&task, root));
    }

    #[test]
    fn task_state_key_changes_when_run_changes() {
        use crate::task::RunEntry;
        let root = Path::new("/project");
        let mut task = Task {
            name: "build".to_string(),
            config_source: PathBuf::from("mise.toml"),
            run: vec![RunEntry::Script("echo v1".to_string())],
            ..Default::default()
        };
        let key_v1 = task_state_key(&task, root);
        task.run = vec![RunEntry::Script("echo v2".to_string())];
        assert_ne!(key_v1, task_state_key(&task, root));
    }

    #[test]
    fn task_state_key_changes_when_sources_change() {
        let root = Path::new("/project");
        let mut task = Task {
            name: "build".to_string(),
            config_source: PathBuf::from("mise.toml"),
            sources: vec!["src.txt".to_string()],
            ..Default::default()
        };
        let key_v1 = task_state_key(&task, root);
        task.sources = vec!["other.txt".to_string()];
        assert_ne!(key_v1, task_state_key(&task, root));
    }

    #[test]
    fn relative_sources_match_when_task_dir_starts_with_dot() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path();
        let task_cwd = normalize_task_cwd(workspace.join("./sub"));
        let source = workspace.join("sub/input.txt");
        fs::create_dir_all(source.parent().unwrap())?;
        fs::write(&source, "source")?;

        let sources = vec!["input.txt".to_string()];
        let matcher = build_source_matcher(workspace, &task_cwd, &sources);
        let metadatas = get_file_metadatas(&task_cwd, &sources, &matcher, &DirPruner::none())?;

        assert_eq!(
            metadatas.into_iter().map(|(path, _)| path).collect_vec(),
            [source]
        );
        Ok(())
    }
}
