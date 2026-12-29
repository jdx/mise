use super::matcher::lexical_normalize;
use super::outputs::{
    hash_output_files, output_entries, output_entries_are_read, output_entries_hash,
};
use super::{
    collect_source_metadatas, dependencies_hash_path, partial_run_path, source_existing_hash,
    task_cache_inputs, task_cwd, task_state_key,
};
use crate::config::{Config, Settings};
use crate::task::Task;
use crate::task::deps::{TaskKey, task_key};
use crate::task::task_sources::TaskOutputs;
use crate::task::workspace::uv;
use itertools::Itertools;
use jdx_err::Result;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where a dependency's own state is kept. `None` for a dependency that `task.skip` skips and
/// whose directory cannot be resolved: it never runs, so there is no state to follow, and its
/// settings must not fail the tasks that depend on it.
async fn dependency_root(dep: &Task, config: &Arc<Config>) -> Result<Option<PathBuf>> {
    match task_cwd(dep, config).await {
        Ok(root) => Ok(Some(root)),
        Err(_) if dep.skipped_by_setting() => Ok(None),
        Err(err) => Err(err),
    }
}

/// The snapshot of a task whose dependency state could not be read. It is not a state to
/// compare against: the task is never fresh with it, and what is saved in its place never
/// equals a snapshot.
pub(super) const UNREADABLE_SNAPSHOT: &str = "unreadable";

/// What `dependency` last recorded about its own dependencies. `Ok(None)` only when it has
/// recorded nothing, so a record that exists but cannot be read is never taken for one.
fn recorded_dependency_state(dependency: &Task, root: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(dependencies_hash_path(dependency, root)) {
        Ok(recorded) => Ok(Some(recorded)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// One line per dependency with `sources`: the baseline its own freshness check compares
/// against, and a digest of the dependency state it recorded, so a change further up a chain
/// reaches this task even when the dependency's own sources did not change. A dependency with
/// no baseline yet counts as its own state, so the task is not judged fresh against a
/// dependency that never finished.
///
/// A dependency in `covered` (see [`dependencies_covered_by_sources`]) is recorded by the hash
/// of its outputs instead: the task reads those as sources, so only a change to them counts,
/// including one another invocation makes while the task runs.
async fn dependency_entries(
    source_dependencies: &[Task],
    covered: &HashMap<TaskKey, String>,
    config: &Arc<Config>,
) -> Result<Vec<String>> {
    let use_content_hash = Settings::get().task.source_freshness_hash_contents;
    let mut entries = Vec::new();
    for dep in source_dependencies {
        if dep.sources.is_empty() {
            continue;
        }
        let Some(root) = dependency_root(dep, config).await? else {
            continue;
        };
        if let Some(outputs) = covered.get(&task_key(dep)) {
            entries.push(format!(
                "{}\toutputs\t{outputs}",
                task_state_key(dep, &root)
            ));
            continue;
        }
        let mut state = source_existing_hash(dep, &root, use_content_hash);
        // A dependency that last ran one shard changed its outputs without recording it in
        // its source state, so the snapshot carries that run too.
        if let Ok(partial) = fs::read_to_string(partial_run_path(dep, &root)) {
            state = Some(format!(
                "{}+partial:{partial}",
                state.as_deref().unwrap_or("none")
            ));
        }
        // An unreadable record invalidates the whole snapshot, see `UNREADABLE_SNAPSHOT`.
        let upstream = match recorded_dependency_state(dep, &root) {
            Ok(recorded) => {
                recorded.map(|recorded| blake3::hash(recorded.as_bytes()).to_hex().to_string())
            }
            Err(_) => return Ok(vec![UNREADABLE_SNAPSHOT.to_string()]),
        };
        entries.push(format!(
            "{}\t{}\t{}",
            task_state_key(dep, &root),
            state.as_deref().unwrap_or("none"),
            upstream.as_deref().unwrap_or("none")
        ));
    }
    entries.sort();
    entries.dedup();
    Ok(entries)
}

/// What a task records about its dependencies with `sources`, taken when it starts. `None`
/// when it has none.
pub(crate) async fn dependency_snapshot(
    source_dependencies: &[Task],
    covered: &HashMap<TaskKey, String>,
    config: &Arc<Config>,
) -> Result<Option<String>> {
    let entries = dependency_entries(source_dependencies, covered, config).await?;
    Ok((!entries.is_empty()).then(|| entries.join("\n")))
}

/// The dependencies whose every output file is one of `task`'s own source files, so the task's
/// source hash already sees what they produced. Only with
/// `task.source_freshness_hash_contents`: there a dependency that rewrites its outputs with the
/// same bytes leaves the task fresh, while mtime freshness reruns it on the new timestamps
/// anyway.
///
/// A dependency counts only when it declares file `outputs` and they currently select at least
/// one file, every directory among them holds one of those files, and nothing else is selected.
/// An automatic output is a marker with no content, so a task cannot read what such a dependency
/// produced from it. A source that is hashed by the part one uv workspace member reads, rather
/// than whole, does not count as reading the output.
///
/// Each dependency maps to the hash of its outputs now, which the task records in its place.
pub(crate) async fn dependencies_covered_by_sources(
    task: &Task,
    config: &Arc<Config>,
    source_dependencies: &[Task],
) -> HashMap<TaskKey, String> {
    let mut covered = HashMap::new();
    if task.sources.is_empty() || !Settings::get().task.source_freshness_hash_contents {
        return covered;
    }
    let candidates = source_dependencies
        .iter()
        .filter(|dep| matches!(&dep.outputs, TaskOutputs::Files(files) if !files.is_empty()))
        .collect_vec();
    if candidates.is_empty() {
        return covered;
    }
    let identity = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path));
    // A task whose sources cannot be listed is not fresh either, so it reruns as before.
    let (task_root, sources) = match collect_source_metadatas(task, config).await {
        Ok(sources) => {
            let files: HashMap<PathBuf, PathBuf> = sources
                .files
                .iter()
                .map(|(path, _)| (identity(path), path.clone()))
                .collect();
            (sources.root, files)
        }
        Err(err) => {
            debug!("sources of {} could not be listed: {err}", task.name);
            return covered;
        }
    };
    let hashed_whole = |path: &Path| {
        sources
            .get(&identity(path))
            .is_some_and(|source| uv::scoped_content_hash(&task_root, source).is_none())
    };
    for dep in candidates {
        let Ok(root) = task_cwd(dep, config).await else {
            continue;
        };
        // Listed without reading, so outputs the task does not read cost no I/O beyond the walk.
        let mut entries = match output_entries(dep, &root, false) {
            Ok(Some(entries)) => entries,
            Ok(None) => continue,
            Err(err) => {
                debug!("outputs of {} could not be listed: {err}", dep.name);
                continue;
            }
        };
        if !output_entries_are_read(&entries, hashed_whole) {
            continue;
        }
        if let Err(err) = hash_output_files(&mut entries) {
            debug!("outputs of {} could not be hashed: {err}", dep.name);
            continue;
        }
        debug!(
            "task {} lists every output of {} in its sources",
            task.name, dep.name
        );
        covered.insert(task_key(dep), output_entries_hash(entries));
    }
    covered
}

/// The state of the dependencies that publish no artifact key, as extra inputs to a task's
/// artifact key. Without it, outputs stored under an unchanged key could be restored after
/// such a dependency changed and ran on its own, or after the task's own sources moved on and
/// came back.
///
/// A dependency is identified by its name, arguments, environment and the content of its
/// sources, none of which depend on the checkout. What it recorded about its own dependencies
/// joins in only for a chain of such tasks, where its sources alone cannot show a change
/// further up. That record is local to the checkout, so a task behind such a chain only shares
/// cached results between runs that have the same record.
///
/// `None` when a dependency's state cannot be read, or the dependency is skipped and so
/// never produced the outputs this task reads. The key would then lack it, so the task must
/// not use the artifact cache at all.
pub(crate) async fn unkeyed_dependency_inputs(
    config: &Arc<Config>,
    dependencies: &[Task],
    persist_content_hash_cache: bool,
) -> Option<Vec<String>> {
    let mut inputs = Vec::new();
    for dep in dependencies {
        if dep.sources.is_empty() {
            continue;
        }
        if dep.skipped_by_setting() {
            // It does not run, so its sources say nothing about the outputs this task reads.
            debug!(
                "dependency {} is skipped; a task that depends on it will not use the artifact cache",
                dep.name
            );
            return None;
        }
        let partial = task_cwd(dep, config)
            .await
            .is_ok_and(|root| partial_run_path(dep, &root).exists());
        if partial {
            // It last ran one shard, which changed its outputs without changing its sources, so
            // a result cached from before that run would not match what this task reads.
            debug!(
                "dependency {} last ran one shard; a task that depends on it will not use the artifact cache",
                dep.name
            );
            return None;
        }
        let state = async {
            let sources = task_cache_inputs(dep, config, persist_content_hash_cache)
                .await?
                .map(|inputs| inputs.source_hash);
            let root = task_cwd(dep, config).await?;
            let upstream = recorded_dependency_state(dep, &root)?
                .map(|recorded| blake3::hash(recorded.as_bytes()).to_hex().to_string());
            Ok::<_, jdx_err::Report>((sources, upstream))
        }
        .await;
        let (sources, upstream) = match state {
            Ok(state) => state,
            Err(err) => {
                warn!(
                    "sources of dependency {} could not be hashed; a task that depends on it will not use the artifact cache: {err}",
                    dep.name
                );
                return None;
            }
        };
        // Arguments and environment values may carry rendered secrets, and the key is
        // uploaded to remote caches, so only a digest of the entry goes in.
        let entry = format!(
            "{:?}\t{}\t{}",
            crate::task::deps::task_key(dep),
            sources.as_deref().unwrap_or("none"),
            upstream.as_deref().unwrap_or("none")
        );
        inputs.push(format!(
            "dependency-sources:blake3:{}",
            blake3::hash(entry.as_bytes()).to_hex()
        ));
    }
    inputs.sort();
    inputs.dedup();
    Some(inputs)
}
