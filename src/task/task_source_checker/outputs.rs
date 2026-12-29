use super::glob::{
    expand_enumeration_patterns, glob_has_entries, glob_walk_pruned, is_glob_pattern,
    prune_symlink_walk_error,
};
use super::matcher::{build_output_matcher, is_output, output_glob_patterns};
use super::pruner::DirPruner;
use super::{resolve_task_path, task_state_key};
use crate::dirs;
use crate::file;
use crate::hash;
use crate::task::Task;
use crate::task::task_sources::TaskOutputsExt;
use ignore::overrides::Override;
use itertools::Itertools;
use jdx_err::Result;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Read and hash the files among `entries` that were listed without their contents.
pub(super) fn hash_output_files(entries: &mut [(PathBuf, OutputEntry)]) -> Result<()> {
    for (path, entry) in entries {
        if let OutputEntry::File(hash @ None) = entry {
            *hash = Some(hash::file_hash_blake3(path, None)?);
        }
    }
    Ok(())
}

/// Whether `entries` hold at least one file, `read` accepts every file, every directory has a
/// file below it, and there is nothing else. A source hash sees only files, so an empty
/// directory or a FIFO among the outputs could change without it noticing.
pub(super) fn output_entries_are_read(
    entries: &[(PathBuf, OutputEntry)],
    read: impl Fn(&Path) -> bool,
) -> bool {
    let mut dirs_with_files = HashSet::new();
    let mut files = 0usize;
    for (path, entry) in entries {
        match entry {
            OutputEntry::File(_) => {
                if !read(path) {
                    return false;
                }
                files += 1;
                for dir in path.ancestors().skip(1) {
                    if !dirs_with_files.insert(dir.to_path_buf()) {
                        break;
                    }
                }
            }
            OutputEntry::Dir => {}
            OutputEntry::EmptyDir | OutputEntry::Other => return false,
        }
    }
    files > 0
        && entries.iter().all(|(path, entry)| {
            !matches!(entry, OutputEntry::Dir) || dirs_with_files.contains(path)
        })
}

/// Path to the stored output hash for a task.
pub(super) fn outputs_hash_path(task: &Task, root: &Path) -> PathBuf {
    dirs::STATE
        .join("task-sources")
        .join(format!("{}-outputs", task_state_key(task, root)))
}

/// Read the previously stored output hash, if any.
pub(super) fn output_existing_hash(task: &Task, root: &Path) -> Option<String> {
    let path = outputs_hash_path(task, root);
    if path.exists() {
        Some(file::read_to_string(&path).unwrap_or_default())
    } else {
        None
    }
}

/// Compute a content-integrity hash for all current output files.
///
/// Returns `None` when any statically-named output is missing (incomplete
/// outputs), when a glob pattern expands to zero matching filesystem objects,
/// or when the task declares no outputs. A `Some` value encodes the sorted
/// `(path, blake3_content_hash)` of every resolved output file — two identical
/// sets of fully-present, content-identical outputs produce the same hash.
///
/// Content hashing (blake3) catches same-size modifications inside directory
/// outputs that `(path, size)` or `(path, size, mtime)` would miss.
/// Directory outputs (static or glob-matched) are walked recursively.
pub(super) fn compute_output_hash(task: &Task, root: &Path) -> Result<Option<String>> {
    Ok(output_entries(task, root, true)?.map(output_entries_hash))
}

/// The hash [`compute_output_hash`] reports for `entries`, whose files must be hashed.
pub(super) fn output_entries_hash(entries: Vec<(PathBuf, OutputEntry)>) -> String {
    let entries = entries
        .into_iter()
        .map(|(path, entry)| {
            let value = match entry {
                OutputEntry::File(hash) => hash.unwrap_or_default(),
                OutputEntry::Dir => "dir".to_string(),
                OutputEntry::EmptyDir => "empty-dir".to_string(),
                OutputEntry::Other => "other".to_string(),
            };
            (path, value)
        })
        .collect::<Vec<_>>();
    hash::hash_to_str(&entries)
}

/// One filesystem object a task's `outputs` select.
pub(super) enum OutputEntry {
    /// A file, with its blake3 content hash once it has been read.
    File(Option<String>),
    /// A directory with descendants.
    Dir,
    /// A directory with nothing in it.
    EmptyDir,
    /// Something other than a file or a directory, such as a socket.
    Other,
}

/// Every filesystem object a task's `outputs` select, sorted by path. `None` under the same
/// conditions as [`compute_output_hash`]. Files are read and hashed only with `hash_files`.
pub(super) fn output_entries(
    task: &Task,
    root: &Path,
    hash_files: bool,
) -> Result<Option<Vec<(PathBuf, OutputEntry)>>> {
    let raw_patterns = task.outputs.paths(task, root);
    let matcher = build_output_matcher(root, &raw_patterns)?;
    let pruner = DirPruner::for_outputs(root, &raw_patterns);
    let patterns_or_paths = output_glob_patterns(&raw_patterns);
    if patterns_or_paths.is_empty() {
        return Ok(None);
    }

    let (glob_pats, static_paths): (Vec<&String>, Vec<&String>) =
        patterns_or_paths.iter().partition(|p| is_glob_pattern(p));

    let mut entries: Vec<(PathBuf, OutputEntry)> = Vec::new();

    fn file_entry(path: &Path, hash_files: bool) -> Result<(PathBuf, OutputEntry)> {
        let hash = if hash_files {
            Some(hash::file_hash_blake3(path, None)?)
        } else {
            None
        };
        Ok((path.to_path_buf(), OutputEntry::File(hash)))
    }

    /// Walk a directory and push entries for all descendants.
    /// Files get their blake3 content hash; subdirectories get a "dir" sentinel
    /// so that additions/deletions of empty nested directories are detected, and
    /// anything else an "other" sentinel.
    /// Symlinked directories are followed so content changes inside them are
    /// caught. Returns `true` when at least one entry was found.
    fn push_dir_entries(
        dir: &Path,
        entries: &mut Vec<(PathBuf, OutputEntry)>,
        matcher: &Override,
        pruner: &DirPruner,
        hash_files: bool,
    ) -> Result<bool> {
        let mut found_any = false;
        for entry in pruner.walk_dir(dir, true) {
            let Some(entry) = prune_symlink_walk_error(entry)? else {
                continue;
            };
            let path = entry.path();
            if path == dir {
                continue; // skip the root directory itself
            }
            if !is_output(matcher, path, entry.file_type().is_dir()) {
                continue;
            }
            if entry.file_type().is_file() {
                entries.push(file_entry(path, hash_files)?);
                found_any = true;
            } else if entry.file_type().is_dir() {
                entries.push((path.to_path_buf(), OutputEntry::Dir));
                found_any = true;
            } else {
                // A FIFO, socket or device: its presence is part of the output, as it is
                // for one a pattern names directly.
                entries.push((path.to_path_buf(), OutputEntry::Other));
                found_any = true;
            }
        }
        Ok(found_any)
    }

    for path_str in static_paths {
        let path = {
            let p = Path::new(path_str.as_str());
            if p.is_relative() {
                root.join(p)
            } else {
                p.to_path_buf()
            }
        };
        match path.metadata() {
            Ok(m) if m.is_file() => {
                if is_output(&matcher, &path, false) {
                    entries.push(file_entry(&path, hash_files)?);
                } else {
                    continue;
                }
            }
            Ok(m) if m.is_dir() => {
                if !push_dir_entries(&path, &mut entries, &matcher, &pruner, hash_files)?
                    && is_output(&matcher, &path, true)
                {
                    // Empty directory — sentinel so its deletion is detected.
                    entries.push((path, OutputEntry::EmptyDir));
                }
            }
            Ok(_) => {
                if is_output(&matcher, &path, false) {
                    entries.push((path, OutputEntry::Other));
                }
            }
            Err(_) => {
                if is_output(&matcher, &path, false) || is_output(&matcher, &path, true) {
                    return Ok(None); // selected and missing → outputs incomplete
                }
            }
        }
    }

    for pattern_str in glob_pats {
        let mut glob_matched = false;
        for expanded in expand_enumeration_patterns(pattern_str)? {
            let full = resolve_task_path(root, expanded);
            let mut walker = glob_walk_pruned(&full, false, &pruner)?;
            for entry in walker.by_ref() {
                // Propagate glob resolution errors (OS errors during directory
                // reads) rather than silently skipping them — a partial result
                // could produce the same hash as a complete one.
                let Some(entry) = prune_symlink_walk_error(entry)? else {
                    continue;
                };
                let path = entry.into_path();
                glob_matched = true;
                let metadata = match path.metadata() {
                    Ok(metadata) => metadata,
                    Err(_) => {
                        if !is_output(&matcher, &path, false) && !is_output(&matcher, &path, true) {
                            continue;
                        }
                        return Ok(None); // selected and unreadable → outputs incomplete
                    }
                };
                if !is_output(&matcher, &path, metadata.is_dir()) {
                    continue;
                }
                match metadata {
                    m if m.is_file() => {
                        entries.push(file_entry(&path, hash_files)?);
                    }
                    m if m.is_dir() => {
                        let found =
                            push_dir_entries(&path, &mut entries, &matcher, &pruner, hash_files)?;
                        if !found {
                            entries.push((path, OutputEntry::EmptyDir));
                        }
                    }
                    _ => {
                        entries.push((path, OutputEntry::Other));
                    }
                }
            }
            if !glob_matched && walker.pruned() {
                // Everything it matched may sit in a directory the walk skipped.
                glob_matched = glob_has_entries(&full, false);
            }
        }
        // A glob that matches nothing means expected outputs are missing.
        if !glob_matched {
            return Ok(None);
        }
    }

    entries.sort_by(|(a, _), (b, _)| a.cmp(b));
    Ok(Some(entries))
}

/// Get the last modified time from selected task outputs.
pub(super) fn get_last_modified(
    root: &Path,
    patterns_or_paths: &[String],
) -> Result<Option<SystemTime>> {
    if patterns_or_paths.is_empty() {
        return Ok(None);
    }
    let matcher = build_output_matcher(root, patterns_or_paths)?;
    let pruner = DirPruner::for_outputs(root, patterns_or_paths);
    let mut file_modified = Vec::new();
    let mut directory_modified = Vec::new();
    for pattern in output_glob_patterns(patterns_or_paths) {
        let is_glob = is_glob_pattern(&pattern);
        let mut pruned_matches = false;
        let candidates = if is_glob {
            let mut candidates = Vec::new();
            for expanded in expand_enumeration_patterns(&pattern)? {
                let expanded = resolve_task_path(root, expanded);
                let mut walker = glob_walk_pruned(&expanded, false, &pruner)?;
                let before = candidates.len();
                for entry in walker.by_ref() {
                    if let Some(entry) = prune_symlink_walk_error(entry)? {
                        candidates.push(entry.into_path());
                    }
                }
                // Matches that sit in a skipped directory still count as found.
                if candidates.len() == before
                    && walker.pruned()
                    && glob_has_entries(&expanded, false)
                {
                    pruned_matches = true;
                }
            }
            candidates
        } else {
            vec![resolve_task_path(root, &pattern)]
        };
        let mut found_candidate = pruned_matches;
        for candidate in candidates {
            if fs::symlink_metadata(&candidate).is_err() {
                continue;
            }
            found_candidate = true;
            for entry in pruner.walk_dir(&candidate, true) {
                let Some(entry) = prune_symlink_walk_error(entry)? else {
                    continue;
                };
                let metadata = entry.metadata()?;
                if is_output(&matcher, entry.path(), metadata.is_dir()) {
                    if metadata.is_dir() {
                        directory_modified.push(metadata.modified()?);
                    } else {
                        file_modified.push(metadata.modified()?);
                    }
                }
            }
        }
        // Every positive output pattern represents a required artifact root.
        // Excluded static paths are the exception; the ordered matcher makes
        // those optional even though they remain in the enumeration list.
        if !found_candidate
            && (is_glob || {
                let path = resolve_task_path(root, &pattern);
                is_output(&matcher, &path, false) || is_output(&matcher, &path, true)
            })
        {
            return Ok(None);
        }
    }
    let last_mod = file_modified.into_iter().chain(directory_modified).max();

    trace!(
        "last_modified of {}: {last_mod:?}",
        patterns_or_paths.iter().join(" ")
    );
    Ok(last_mod)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir_output_entries(root: &Path) -> Vec<(PathBuf, OutputEntry)> {
        let task = Task {
            outputs: crate::task::task_sources::TaskOutputs::Files(vec!["dist".to_string()]),
            ..Default::default()
        };
        output_entries(&task, root, true).unwrap().unwrap()
    }

    #[test]
    fn outputs_are_read_when_every_file_is_read() {
        let root = tempfile::tempdir().unwrap();
        let dist = root.path().join("dist");
        fs::create_dir_all(dist.join("lib")).unwrap();
        fs::write(dist.join("lib/value.txt"), "value").unwrap();
        fs::write(dist.join("other.txt"), "other").unwrap();
        let entries = dir_output_entries(root.path());

        assert!(output_entries_are_read(&entries, |_| true));
        assert!(!output_entries_are_read(&entries, |path| path.ends_with("other.txt")));
    }

    #[test]
    fn outputs_hashed_after_listing_match_the_output_hash() {
        let root = tempfile::tempdir().unwrap();
        let dist = root.path().join("dist");
        fs::create_dir_all(dist.join("lib")).unwrap();
        fs::write(dist.join("lib/value.txt"), "value").unwrap();
        let task = Task {
            outputs: crate::task::task_sources::TaskOutputs::Files(vec!["dist".to_string()]),
            ..Default::default()
        };
        let mut entries = output_entries(&task, root.path(), false).unwrap().unwrap();
        assert!(
            entries
                .iter()
                .all(|(_, entry)| !matches!(entry, OutputEntry::File(Some(_))))
        );
        hash_output_files(&mut entries).unwrap();

        assert_eq!(
            Some(output_entries_hash(entries)),
            compute_output_hash(&task, root.path()).unwrap()
        );
    }

    #[test]
    fn outputs_with_an_empty_nested_directory_are_not_read() {
        let root = tempfile::tempdir().unwrap();
        let dist = root.path().join("dist");
        fs::create_dir_all(dist.join("ready")).unwrap();
        fs::write(dist.join("value.txt"), "value").unwrap();
        let entries = dir_output_entries(root.path());

        assert!(!output_entries_are_read(&entries, |_| true));
    }

    #[test]
    fn outputs_without_files_are_not_read() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("dist/empty")).unwrap();
        let entries = dir_output_entries(root.path());

        assert!(!output_entries_are_read(&entries, |_| true));
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_inside_a_directory_output_is_an_output() {
        let root = tempfile::tempdir().unwrap();
        let dist = root.path().join("dist");
        fs::create_dir(&dist).unwrap();
        fs::write(dist.join("value.txt"), "value").unwrap();
        let without = dir_output_entries(root.path());
        let status = std::process::Command::new("mkfifo")
            .arg(dist.join("channel"))
            .status()
            .unwrap();
        assert!(status.success());
        let with = dir_output_entries(root.path());

        assert!(
            with.iter()
                .any(|(path, entry)| path.ends_with("channel")
                    && matches!(entry, OutputEntry::Other))
        );
        assert!(!output_entries_are_read(&with, |_| true));
        assert_ne!(output_entries_hash(without), output_entries_hash(with));
    }

    #[test]
    fn output_hash_supports_brace_globs() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.out"), "a").unwrap();
        fs::write(root.path().join("b.out"), "b").unwrap();
        let task = Task {
            outputs: crate::task::task_sources::TaskOutputs::Files(vec!["{a,b}.out".to_string()]),
            ..Default::default()
        };

        assert!(compute_output_hash(&task, root.path()).unwrap().is_some());
    }

    #[test]
    fn output_mtime_includes_selected_directories() {
        let root = tempfile::tempdir().unwrap();
        let dist = root.path().join("dist");
        let output = dist.join("result.txt");
        fs::create_dir(&dist).unwrap();
        fs::write(&output, "result").unwrap();
        let file_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(100);
        let directory_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(200);
        crate::file::set_times(&output, None, Some(file_mtime)).unwrap();
        crate::file::set_times(&dist, None, Some(directory_mtime)).unwrap();

        let modified = get_last_modified(root.path(), &["dist".to_string()])
            .unwrap()
            .unwrap();

        assert_eq!(modified, directory_mtime);
    }

    #[test]
    fn output_mtime_requires_all_selected_static_paths() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("present.txt"), "present").unwrap();

        let modified = get_last_modified(
            root.path(),
            &["present.txt".to_string(), "missing.txt".to_string()],
        )
        .unwrap();

        assert!(modified.is_none());
    }

    #[test]
    fn output_mtime_requires_each_positive_glob_to_match() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("present.txt"), "present").unwrap();

        let modified = get_last_modified(
            root.path(),
            &["present.txt".to_string(), "*.generated".to_string()],
        )
        .unwrap();

        assert!(modified.is_none());
    }

    #[test]
    fn output_mtime_allows_missing_excluded_static_paths() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("present.txt"), "present").unwrap();

        let modified = get_last_modified(
            root.path(),
            &[
                "present.txt".to_string(),
                "missing.txt".to_string(),
                "!missing.txt".to_string(),
            ],
        )
        .unwrap();

        assert!(modified.is_some());
    }

    #[test]
    fn output_mtime_brace_alternatives_require_any_match() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.out"), "a").unwrap();

        let modified = get_last_modified(root.path(), &["{a,b}.out".to_string()]).unwrap();

        assert!(modified.is_some());
    }

    #[test]
    fn output_mtime_allows_glob_matches_that_are_all_excluded() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("present.txt"), "present").unwrap();
        fs::create_dir(root.path().join("dist")).unwrap();
        fs::write(root.path().join("dist/vendor.js"), "vendor").unwrap();

        let modified = get_last_modified(
            root.path(),
            &[
                "present.txt".to_string(),
                "dist/*.js".to_string(),
                "!dist/vendor.js".to_string(),
            ],
        )
        .unwrap();

        assert!(modified.is_some());
    }

    #[test]
    fn output_hash_allows_missing_excluded_static_paths() {
        let root = tempfile::tempdir().unwrap();
        let task = Task {
            outputs: crate::task::task_sources::TaskOutputs::Files(vec![
                "missing.txt".to_string(),
                "!missing.txt".to_string(),
            ]),
            ..Default::default()
        };

        assert!(compute_output_hash(&task, root.path()).unwrap().is_some());
    }

    #[test]
    fn output_hash_allows_glob_matches_that_are_all_excluded() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("dist")).unwrap();
        fs::write(root.path().join("dist/vendor.js"), "vendor").unwrap();
        let task = Task {
            outputs: crate::task::task_sources::TaskOutputs::Files(vec![
                "dist/*.js".to_string(),
                "!dist/vendor.js".to_string(),
            ]),
            ..Default::default()
        };

        assert!(compute_output_hash(&task, root.path()).unwrap().is_some());
    }
}
