use super::glob::{
    expand_source_braces, expand_trailing_globstar, glob_walk_many, has_escaped_bracket,
    is_filesystem_loop_error, is_glob_pattern, prune_symlink_walk_error,
};
use super::matcher::{SourceMatcher, is_source};
use super::pruner::DirPruner;
use super::{resolve_task_path, task_state_key};
use crate::dirs;
use crate::file::{self, display_path};
use crate::hash;
use crate::rand::random_string;
use crate::task::Task;
use crate::task::workspace::uv;
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use itertools::Itertools;
use jdx_err::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Get file metadata for a list of include-side patterns or paths, retaining
/// only files that `matcher` selects as a source.
/// What a walk does with a directory it cannot read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WalkErrors {
    /// Leave its files out.
    Skip,
    /// Fail, except for a symlink that loops or points at nothing.
    Fail,
}

#[cfg(test)]
pub(super) fn get_file_metadatas(
    root: &Path,
    patterns_or_paths: &[String],
    matcher: &SourceMatcher,
    pruner: &DirPruner,
) -> Result<Vec<(PathBuf, fs::Metadata)>> {
    file_metadatas(root, patterns_or_paths, matcher, pruner, WalkErrors::Skip)
}

pub(super) fn file_metadatas(
    root: &Path,
    patterns_or_paths: &[String],
    matcher: &SourceMatcher,
    pruner: &DirPruner,
    walk_errors: WalkErrors,
) -> Result<Vec<(PathBuf, fs::Metadata)>> {
    if patterns_or_paths.is_empty() {
        return Ok(vec![]);
    }
    // A directory name that `^` expansion escaped, such as `lib[[]1[]]`, is no literal path.
    let (mut patterns, paths): (Vec<&String>, Vec<&String>) = patterns_or_paths
        .iter()
        .partition(|p| is_glob_pattern(p) || has_escaped_bracket(p));
    // `?` and `[` are glob syntax to the matcher but can also be part of a file's name, so an
    // entry with no other glob syntax is looked up both ways. A verbatim Windows path names one
    // file, so it is only looked up as that.
    patterns.extend(
        paths
            .iter()
            .filter(|path| !is_verbatim(path) && path.contains(['?', '[']))
            .filter(|path| globset::Glob::new(path).is_ok()),
    );

    let mut metadatas = BTreeMap::new();
    let mut expanded_patterns = vec![];
    for pattern in patterns {
        for expanded in expand_source_braces(root, pattern)? {
            expanded_patterns.push(PathBuf::from(expand_trailing_globstar(&expanded)));
        }
    }
    // Patterns that start from the same directory share one walk of it.
    for files in glob_walk_many(root, &expanded_patterns, false, pruner)? {
        for entry in files {
            let entry = match walk_errors {
                WalkErrors::Skip => entry.ok(),
                // A file a `!` entry excludes is never read, so an error on it does not
                // fail the walk. A directory is not skipped that way: excluding it leaves
                // the files below it selected, and the pruner already keeps the walk out
                // of one whose whole subtree is excluded.
                WalkErrors::Fail => match entry {
                    Err(err)
                        if err.path().is_some_and(|path| {
                            fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_dir())
                                && matcher.excluded(path, false)
                        }) =>
                    {
                        None
                    }
                    entry => prune_symlink_walk_error(entry)?,
                },
            };
            let Some(file) = entry.map(|entry| entry.into_path()) else {
                continue;
            };
            // An excluded file is never read, so one that cannot be read does not fail.
            if !is_source(matcher, &file) {
                continue;
            }
            if let Some(metadata) = listed_metadata(&file, walk_errors)? {
                metadatas.insert(file, metadata);
            }
        }
    }

    for path in paths {
        // No file on Windows has a `?` in its name, and looking one up is an error there.
        if cfg!(windows) && !is_verbatim(path) && path.contains('?') {
            continue;
        }
        let file = resolve_task_path(root, path);
        if !is_source(matcher, &file) {
            continue;
        }
        if let Some(metadata) = listed_metadata(&file, walk_errors)? {
            metadatas.insert(file, metadata);
        }
    }

    let metadatas = metadatas
        .into_iter()
        .filter(|(_, m)| m.is_file())
        .filter(|(p, _)| is_source(matcher, p))
        .collect_vec();

    Ok(metadatas)
}

/// Whether `path` is a verbatim Windows path (`\\?\C:\dir`), as `canonicalize` returns there.
fn is_verbatim(path: &str) -> bool {
    matches!(
        Path::new(path).components().next(),
        Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim()
    )
}

/// The metadata of a file a walk or a literal path listed. A file that is not there, or a
/// symlink that loops or points at nothing, is left out either way; with
/// [`WalkErrors::Fail`] any other error, such as a directory on the way that cannot be
/// searched, fails rather than leaving the file out.
fn listed_metadata(file: &Path, walk_errors: WalkErrors) -> Result<Option<fs::Metadata>> {
    match file.metadata() {
        Ok(metadata) => Ok(Some(metadata)),
        Err(_) if walk_errors == WalkErrors::Skip => Ok(None),
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound || is_filesystem_loop_error(&err) =>
        {
            Ok(None)
        }
        Err(err) => Err(jdx_err::err!("cannot read {}: {err}", display_path(file))),
    }
}

/// Convert file metadata to a hash string for comparison
///
/// Includes path, file size and mtime. Without the mtime, a change that keeps the file size — a
/// version bump from `1.2.3` to `1.2.4`, say — and lands an mtime no newer than the output falls
/// through to the mtime comparison below, which then reports the task as fresh and leaves a stale
/// output in place. That is what tar, unzip, `rsync -a` and `cp -p` do when they restore an older
/// tree; `git checkout` is unaffected because it always writes with the current time.
///
/// The [`SystemTime`] is hashed as it is rather than as a duration since the epoch: converting
/// would fold every pre-epoch mtime into the same value as "this filesystem reports no mtime",
/// making two distinct timestamps indistinguishable. `None` therefore means only that the mtime is
/// unavailable.
pub(super) fn file_metadatas_to_hash(metadatas: &[(PathBuf, fs::Metadata)]) -> String {
    let stat_info: Vec<_> = metadatas
        .iter()
        .map(|(p, m)| (p, m.len(), m.modified().ok()))
        .collect();
    hash::hash_to_str(&stat_info)
}

/// Per-file content hash cache entry. The `(size, mtime_secs, mtime_nanos)`
/// tuple is the cache key (in the git-style "stat-info" sense): when those
/// three match, we reuse `hash` without re-reading the file.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct CachedFileHash {
    mtime_secs: i64,
    mtime_nanos: u32,
    size: u64,
    /// Inode change time. Unlike mtime it cannot be set from userspace, so an edit that restores
    /// the old size and mtime (`rsync -a`, `cp -p`, `touch -r`) still invalidates the entry.
    /// Entries written before this field existed deserialize as 0 and are rehashed once.
    #[serde(default)]
    ctime_secs: i64,
    #[serde(default)]
    ctime_nanos: i64,
    pub(super) hash: String,
}

#[cfg(unix)]
fn metadata_ctime(metadata: &fs::Metadata) -> (i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.ctime(), metadata.ctime_nsec())
}

#[cfg(not(unix))]
fn metadata_ctime(_metadata: &fs::Metadata) -> (i64, i64) {
    (0, 0)
}

pub(super) type ContentHashCache = BTreeMap<PathBuf, CachedFileHash>;

/// Path to the per-task content-hash cache file. Shares `task_state_key`
/// with `sources_hash_path` so changes to the task definition invalidate
/// both in lock-step.
pub(super) fn content_hash_cache_path(task: &Task, root: &Path) -> PathBuf {
    dirs::STATE
        .join("task-sources")
        .join(format!("{}-content-cache", task_state_key(task, root)))
}

pub(super) fn load_content_hash_cache(path: &Path) -> ContentHashCache {
    (|| -> Result<ContentHashCache> {
        let mut zlib = ZlibDecoder::new(File::open(path)?);
        let mut bytes = Vec::new();
        zlib.read_to_end(&mut bytes)?;
        Ok(rmp_serde::from_slice(&bytes)?)
    })()
    .unwrap_or_default()
}

pub(super) fn save_content_hash_cache(path: &Path, cache: &ContentHashCache) -> Result<()> {
    if let Some(parent) = path.parent() {
        file::create_dir_all(parent)?;
    }
    let partial = path.with_extension(format!("part-{}", random_string(8)));
    {
        let mut zlib = ZlibEncoder::new(File::create(&partial)?, Compression::fast());
        zlib.write_all(&rmp_serde::to_vec_named(cache)?)?;
        // Propagate finalization errors explicitly — ZlibEncoder's Drop impl
        // would silently discard them, leaving a truncated partial file that
        // we'd then rename into place as a poisoned cache.
        zlib.finish()?;
    }
    file::rename(&partial, path)?;
    Ok(())
}

pub(super) fn cached_entry_matches(entry: &CachedFileHash, metadata: &fs::Metadata) -> bool {
    let Ok(mtime) = metadata.modified() else {
        return false;
    };
    let Ok(dur) = mtime.duration_since(UNIX_EPOCH) else {
        return false;
    };
    let (ctime_secs, ctime_nanos) = metadata_ctime(metadata);
    entry.size == metadata.len()
        && entry.ctime_secs == ctime_secs
        && entry.ctime_nanos == ctime_nanos
        && entry.mtime_secs == dur.as_secs() as i64
        && entry.mtime_nanos == dur.subsec_nanos()
}

pub(super) fn make_cache_entry(metadata: &fs::Metadata, hash: String) -> CachedFileHash {
    let dur = metadata
        .modified()
        .ok()
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok());
    let (ctime_secs, ctime_nanos) = metadata_ctime(metadata);
    CachedFileHash {
        ctime_secs,
        ctime_nanos,
        mtime_secs: dur.map(|d| d.as_secs() as i64).unwrap_or(0),
        mtime_nanos: dur.map(|d| d.subsec_nanos()).unwrap_or(0),
        size: metadata.len(),
        hash,
    }
}

/// Convert file contents to a hash string for comparison using blake3.
///
/// More accurate than metadata hashing but slower since it reads all file
/// contents. `cache` is consulted first: if a file's `(size, mtime_secs,
/// mtime_nanos)` match the cached entry, the stored hash is reused and the
/// file is not re-read. On return, `cache` is rebuilt from scratch with one
/// entry per current source file — entries for files no longer in `sources`
/// are pruned so the cache file size stays bounded.
///
/// A uv lockfile or workspace manifest is hashed by what can change the environment of the
/// uv project `root` is in (see `uv::scoped_content_hash`). Such an entry stays out of `cache`,
/// which is keyed by the file's metadata alone.
pub(super) fn file_contents_to_hash(
    root: &Path,
    metadatas: &[(PathBuf, fs::Metadata)],
    cache: &mut ContentHashCache,
) -> Result<String> {
    let mut content_hashes: Vec<(&PathBuf, String)> = Vec::new();
    let mut next: ContentHashCache = BTreeMap::new();
    for (path, metadata) in metadatas {
        if let Some(hash) = uv::scoped_content_hash(root, path) {
            content_hashes.push((path, hash));
            continue;
        }
        let hash = match cache.get(path) {
            Some(entry) if cached_entry_matches(entry, metadata) => entry.hash.clone(),
            _ => hash::file_hash_blake3(path, None)?,
        };
        next.insert(path.clone(), make_cache_entry(metadata, hash.clone()));
        content_hashes.push((path, hash));
    }
    *cache = next;
    Ok(hash::hash_to_str(&content_hashes))
}

/// Get the last modified time from file metadata
pub(super) fn get_last_modified_from_metadatas(
    metadatas: &[(PathBuf, fs::Metadata)],
) -> Option<SystemTime> {
    metadatas.iter().flat_map(|(_, m)| m.modified()).max()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::task_source_checker::{
        build_source_matcher, glob_walk_pruned, source_glob_patterns,
    };

    #[test]
    fn exclusions_apply_to_files_outside_the_root() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("root");
        let shared = temp.path().join("shared");
        fs::create_dir_all(&root)?;
        fs::create_dir_all(&shared)?;
        for name in ["command1.ts", "command2.ts"] {
            fs::write(shared.join(name), "")?;
        }
        for include in ["../shared/command?.ts", "../shared/*.ts"] {
            let selected = |exclude: &str| -> Result<Vec<String>> {
                let sources = [include.to_string(), exclude.to_string()];
                let matcher = build_source_matcher(&root, &root, &sources);
                let patterns = source_glob_patterns(&sources);
                let pruner = DirPruner::for_sources(&matcher, &root, &sources);
                Ok(get_file_metadatas(&root, &patterns, &matcher, &pruner)?
                    .iter()
                    .map(|(path, _)| path.file_name().unwrap().to_string_lossy().into_owned())
                    .collect())
            };
            assert_eq!(selected("!../shared/command2.ts")?, ["command1.ts"]);
            assert!(selected("!../shared/**")?.is_empty());
            // An entry for the root says nothing about files outside it.
            assert_eq!(selected("!command2.ts")?, ["command1.ts", "command2.ts"]);
            // Nor does one that names a file in a directory above them.
            for exclude in ["!../command2.ts", "!../*.ts"] {
                assert_eq!(
                    selected(exclude)?,
                    ["command1.ts", "command2.ts"],
                    "{exclude}"
                );
            }
        }
        fs::write(temp.path().join("gen.ts"), "")?;
        fs::write(temp.path().join("kept.ts"), "")?;
        let sources = ["../*.ts".to_string(), "!../gen.ts".to_string()];
        let matcher = build_source_matcher(&root, &root, &sources);
        let patterns = source_glob_patterns(&sources);
        let pruner = DirPruner::for_sources(&matcher, &root, &sources);
        let files = get_file_metadatas(&root, &patterns, &matcher, &pruner)?;
        assert_eq!(files.len(), 1);
        assert!(files[0].0.ends_with("kept.ts"));
        Ok(())
    }

    #[test]
    fn glob_syntax_in_the_name_of_the_root_is_literal() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("project[1]");
        fs::create_dir_all(root.join("src"))?;
        // What the root's name would match if it were a pattern.
        fs::create_dir_all(temp.path().join("project1/src"))?;
        fs::write(temp.path().join("project1/src/command1.ts"), "")?;
        let file = root.join("src/command1.ts");
        fs::write(&file, "")?;
        let absolute = root.join("src/*.ts").to_string_lossy().into_owned();
        for source in [
            "src/command?.ts",
            "./src/command[12].ts",
            "src/*.ts",
            "src/**",
            &absolute,
        ] {
            let sources = [source.to_string()];
            let matcher = build_source_matcher(&root, &root, &sources);
            let patterns = source_glob_patterns(&sources);
            let pruner = DirPruner::for_sources(&matcher, &root, &sources);
            let files = get_file_metadatas(&root, &patterns, &matcher, &pruner)?;
            let paths = files.iter().map(|(path, _)| path.clone()).collect_vec();
            assert_eq!(paths, std::slice::from_ref(&file), "{source}");
        }
        // The same for a task that runs in a subdirectory of the project.
        let cwd = root.join("sub");
        fs::create_dir_all(&cwd)?;
        for source in [absolute.as_str(), "../src/*.ts"] {
            let sources = [source.to_string()];
            let matcher = build_source_matcher(&root, &cwd, &sources);
            let patterns = source_glob_patterns(&sources);
            let pruner = DirPruner::for_sources(&matcher, &cwd, &sources);
            let files = get_file_metadatas(&cwd, &patterns, &matcher, &pruner)?;
            assert_eq!(files.len(), 1, "{source}");
            assert_eq!(files[0].0.canonicalize()?, file.canonicalize()?, "{source}");
        }
        Ok(())
    }

    #[test]
    fn glob_syntax_in_the_name_of_the_task_directory_is_literal() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path();
        let selected = |match_root: &Path, cwd: &Path, sources: &[&str]| -> Result<Vec<PathBuf>> {
            let sources = sources.iter().map(|s| s.to_string()).collect_vec();
            let matcher = build_source_matcher(match_root, cwd, &sources);
            let patterns = source_glob_patterns(&sources);
            let pruner = DirPruner::for_sources(&matcher, cwd, &sources);
            get_file_metadatas(cwd, &patterns, &matcher, &pruner)?
                .iter()
                .map(|(path, _)| Ok(path.canonicalize()?))
                .collect()
        };
        let sibling = workspace.join("project1");
        fs::create_dir_all(&sibling)?;
        fs::write(sibling.join("a.ts"), "")?;
        let sibling_file = sibling.join("a.ts").canonicalize()?;
        for name in ["project[1]", "project{1,2}"] {
            let cwd = workspace.join(name);
            fs::create_dir_all(&cwd)?;
            fs::write(cwd.join("a.ts"), "")?;
            fs::write(cwd.join("b.ts"), "")?;
            // Its own files are selected and excluded where the workspace is the root.
            assert_eq!(
                selected(workspace, &cwd, &["*.ts", "!b.ts"])?,
                [cwd.join("a.ts").canonicalize()?],
                "{name}"
            );
            // An absolute entry selects the same files, whichever directory is the root.
            let absolute = |pattern: &str| format!("{}/{pattern}", cwd.display());
            for match_root in [workspace, &cwd] {
                for pattern in ["*.ts", "?.ts", "{a,b}.ts", "**"] {
                    assert_eq!(
                        selected(
                            match_root,
                            &cwd,
                            &[&absolute(pattern), &format!("!{}", absolute("b.ts"))]
                        )?,
                        [cwd.join("a.ts").canonicalize()?],
                        "{name} {pattern}"
                    );
                }
                // The same path with the other separator Windows has.
                assert_eq!(
                    selected(match_root, &cwd, &[&absolute("a.*").replace('\\', "/")])?,
                    [cwd.join("a.ts").canonicalize()?],
                    "{name}"
                );
                // A `..` after the directory's name leaves the directory, not a glob.
                assert_eq!(
                    selected(match_root, &cwd, &[&absolute("../project1/*.ts")])?,
                    std::slice::from_ref(&sibling_file),
                    "{name}"
                );
            }
            // Its exclusions do not reach a sibling that its name would match.
            for match_root in [workspace, &cwd] {
                assert_eq!(
                    selected(match_root, &cwd, &["../project1/*.ts", "!a.ts"])?,
                    std::slice::from_ref(&sibling_file),
                    "{name}"
                );
            }
        }
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn a_verbatim_path_names_its_file() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        // The names `b[1].ts` and `c[1]` would match as patterns.
        fs::create_dir_all(root.join("c1"))?;
        fs::create_dir_all(root.join("c[1]"))?;
        for sibling in ["b1.ts", "c1/d.ts"] {
            fs::write(root.join(sibling), "")?;
        }
        for name in ["a.ts", "b[1].ts", "c[1]/d.ts"] {
            fs::write(root.join(name), "")?;
            let file = root.join(name).canonicalize()?;
            let source = file.to_string_lossy().into_owned();
            assert!(source.starts_with(r"\\?\"), "{source}");
            let sources = [source];
            let matcher = build_source_matcher(root, root, &sources);
            let patterns = source_glob_patterns(&sources);
            let pruner = DirPruner::for_sources(&matcher, root, &sources);
            for walk_errors in [WalkErrors::Skip, WalkErrors::Fail] {
                let files = file_metadatas(root, &patterns, &matcher, &pruner, walk_errors)?;
                let paths = files.iter().map(|(path, _)| path.clone()).collect_vec();
                assert_eq!(paths, std::slice::from_ref(&file));
            }
        }
        // One with a wildcard is still a pattern.
        let pattern = root
            .canonicalize()?
            .join("*1.ts")
            .to_string_lossy()
            .into_owned();
        let sources = [pattern];
        let matcher = build_source_matcher(root, root, &sources);
        let pruner = DirPruner::for_sources(&matcher, root, &sources);
        let files = file_metadatas(root, &sources, &matcher, &pruner, WalkErrors::Fail)?;
        let paths = files.iter().map(|(path, _)| path.clone()).collect_vec();
        assert_eq!(paths, [root.join("b1.ts").canonicalize()?]);
        // A `?` in a name is a pattern, and is not looked up as a file.
        let sources = ["?.ts".to_string()];
        let matcher = build_source_matcher(root, root, &sources);
        let pruner = DirPruner::for_sources(&matcher, root, &sources);
        let files = file_metadatas(root, &sources, &matcher, &pruner, WalkErrors::Fail)?;
        assert_eq!(files.len(), 1);
        Ok(())
    }

    #[test]
    fn question_marks_and_character_classes_select_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("root");
        fs::create_dir_all(&root)?;
        for name in ["command1.ts", "command2.ts", "command3.ts", "other.ts"] {
            fs::write(root.join(name), "")?;
        }
        fs::write(temp.path().join("[id].ts"), "")?;
        let selected = |source: &str| -> Result<Vec<String>> {
            let sources = [source.to_string()];
            let matcher = build_source_matcher(&root, &root, &sources);
            let patterns = source_glob_patterns(&sources);
            let pruner = DirPruner::for_sources(&matcher, &root, &sources);
            Ok(get_file_metadatas(&root, &patterns, &matcher, &pruner)?
                .iter()
                .map(|(path, _)| path.file_name().unwrap().to_string_lossy().into_owned())
                .collect())
        };
        let all = ["command1.ts", "command2.ts", "command3.ts"];
        assert_eq!(selected("command*.ts")?, all);
        assert_eq!(selected("command?.ts")?, all);
        assert_eq!(selected("command[12].ts")?, all[..2]);
        // A file outside the root is still found by its literal name, and an unclosed class
        // is no pattern.
        assert_eq!(selected("../[id].ts")?, ["[id].ts"]);
        assert!(selected("command[1.ts")?.is_empty());
        Ok(())
    }

    /// A directory that is both out of reach of every pattern and excluded must be skipped
    /// once; skipping it twice would also drop the siblings sorted after it.
    #[test]
    fn a_directory_skipped_for_two_reasons_keeps_its_later_siblings() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::create_dir_all(root.join("target"))?;
        fs::write(root.join("a.toml"), "")?;
        fs::write(root.join("z.toml"), "")?;
        let sources = ["*.toml".to_string(), "!target/**".to_string()];
        let matcher = build_source_matcher(root, root, &sources);
        let patterns = source_glob_patterns(&sources);
        let pruner = DirPruner::for_sources(&matcher, root, &sources);
        let files = get_file_metadatas(root, &patterns, &matcher, &pruner)?;
        let names = files.iter().map(|(path, _)| path.clone()).collect_vec();
        assert_eq!(names, [root.join("a.toml"), root.join("z.toml")]);
        Ok(())
    }

    #[test]
    fn get_file_metadatas_selects_the_same_files_without_entering_excluded_directories()
    -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::create_dir_all(root.join("src"))?;
        fs::create_dir_all(root.join("node_modules/dep"))?;
        fs::write(root.join("src/a.ts"), "")?;
        fs::write(root.join("node_modules/dep/b.ts"), "")?;
        let sources = ["**/*.ts".to_string(), "!**/node_modules/**".to_string()];
        let matcher = build_source_matcher(root, root, &sources);
        let patterns = source_glob_patterns(&sources);

        let plain = get_file_metadatas(root, &patterns, &matcher, &DirPruner::none())?;
        let pruner = DirPruner::for_sources(&matcher, root, &sources);
        let pruned = get_file_metadatas(root, &patterns, &matcher, &pruner)?;
        let names = |files: &[(PathBuf, fs::Metadata)]| {
            files.iter().map(|(path, _)| path.clone()).collect_vec()
        };
        assert_eq!(names(&plain), [root.join("src/a.ts")]);
        assert_eq!(names(&pruned), names(&plain));

        let mut walker = glob_walk_pruned(&root.join("**/*.ts"), false, &pruner)?;
        let walked = walker
            .by_ref()
            .map(|entry| entry.map(|entry| entry.into_path()))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(walked, [root.join("src/a.ts")]);
        assert!(walker.pruned());
        Ok(())
    }

    #[test]
    fn metadata_hash_notices_a_same_size_change_with_an_older_mtime() {
        // https://github.com/jdx/mise/discussions/4209 — restoring an older tree with tar,
        // `rsync -a` or `cp -p` keeps the recorded mtime, so a same-size edit is invisible to a
        // hash built from the path and size alone and the mtime comparison then calls it fresh.
        let root = tempfile::tempdir().unwrap();
        let p = root.path().join("pin.txt");
        fs::write(&p, "1.2.3").unwrap();
        let before = file_metadatas_to_hash(&[(p.clone(), fs::metadata(&p).unwrap())]);

        fs::write(&p, "1.2.4").unwrap();
        let restored = Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000));
        crate::file::set_times(&p, restored, restored).unwrap();
        let after = file_metadatas_to_hash(&[(p.clone(), fs::metadata(&p).unwrap())]);

        assert_eq!(
            fs::metadata(&p).unwrap().len(),
            5,
            "the fixture only exercises the bug while both versions are the same size"
        );
        assert_ne!(before, after, "the mtime change should be part of the hash");
    }

    #[test]
    fn metadata_hash_separates_pre_epoch_mtimes() {
        // mtimes from before 1970 must stay distinct from each other, and from "the filesystem
        // reports no mtime" — folding them together would hide a change the same way the missing
        // mtime did.
        let root = tempfile::tempdir().unwrap();
        let p = root.path().join("ancient.txt");
        fs::write(&p, "x").unwrap();

        let stamp = |secs: i64| {
            let offset = std::time::Duration::from_secs(secs.unsigned_abs());
            let t = Some(if secs < 0 {
                std::time::UNIX_EPOCH - offset
            } else {
                std::time::UNIX_EPOCH + offset
            });
            // a filesystem that cannot store a pre-epoch timestamp is not what this pins down
            crate::file::set_times(&p, t, t).ok()?;
            let metadata = fs::metadata(&p).unwrap();
            let mtime = metadata.modified().ok()?;
            Some((mtime, file_metadatas_to_hash(&[(p.clone(), metadata)])))
        };
        let (Some((first_mtime, first)), Some((second_mtime, second))) =
            (stamp(-2_000_000), stamp(-1_000_000))
        else {
            return;
        };
        if first_mtime == second_mtime {
            return;
        }

        assert_ne!(
            first, second,
            "two different pre-epoch mtimes should hash differently"
        );
    }

    #[test]
    fn absolute_source_patterns_are_enumerated_from_a_subproject() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path();
        let task_cwd = workspace.join("packages/app");
        let source = task_cwd.join("src/input.txt");
        let global = workspace.join("workspace.txt");
        fs::create_dir_all(source.parent().unwrap())?;
        fs::write(&source, "source")?;
        fs::write(&global, "global")?;

        let sources = vec![
            format!("{}/packages/app/src/**/*", workspace.display()),
            global.to_string_lossy().to_string(),
        ];
        let matcher = build_source_matcher(workspace, &task_cwd, &sources);
        let metadatas = get_file_metadatas(
            &task_cwd,
            &source_glob_patterns(&sources),
            &matcher,
            &DirPruner::none(),
        )?;
        let paths = metadatas
            .into_iter()
            .map(|(path, _)| path)
            .collect::<Vec<_>>();

        assert!(paths.contains(&source), "{paths:?}");
        assert!(paths.contains(&global), "{paths:?}");
        Ok(())
    }

    #[test]
    fn content_hash_cache_reuses_unchanged_files() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.txt");
        let b = tmp.path().join("b.txt");
        std::fs::write(&a, "hello").unwrap();
        std::fs::write(&b, "world").unwrap();
        let metadatas = vec![
            (a.clone(), a.metadata().unwrap()),
            (b.clone(), b.metadata().unwrap()),
        ];

        let mut cache = ContentHashCache::new();
        let first = file_contents_to_hash(tmp.path(), &metadatas, &mut cache).unwrap();
        assert_eq!(cache.len(), 2);
        let a_hash_v1 = cache.get(&a).unwrap().hash.clone();

        // Re-run with same files: hashes should be reused, aggregate unchanged.
        let second = file_contents_to_hash(tmp.path(), &metadatas, &mut cache).unwrap();
        assert_eq!(first, second);
        assert_eq!(cache.get(&a).unwrap().hash, a_hash_v1);

        // Mutate `a` so size differs; aggregate hash must change.
        std::fs::write(&a, "hello world").unwrap();
        let metadatas = vec![
            (a.clone(), a.metadata().unwrap()),
            (b.clone(), b.metadata().unwrap()),
        ];
        let third = file_contents_to_hash(tmp.path(), &metadatas, &mut cache).unwrap();
        assert_ne!(second, third);
        assert_ne!(cache.get(&a).unwrap().hash, a_hash_v1);
    }

    #[cfg(unix)]
    #[test]
    fn content_hash_cache_notices_same_size_edit_with_restored_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.txt");
        std::fs::write(&a, "good\n").unwrap();
        let before = a.metadata().unwrap();
        let mut cache = ContentHashCache::new();
        let first =
            file_contents_to_hash(tmp.path(), &[(a.clone(), before.clone())], &mut cache).unwrap();

        // Same size, mtime restored: only ctime betrays the edit. Retry until the filesystem's
        // ctime clock has ticked so a coarse timestamp can't make the edit invisible.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let after = loop {
            std::fs::write(&a, "fail\n").unwrap();
            crate::file::set_times(&a, None, Some(before.modified().unwrap())).unwrap();
            let after = a.metadata().unwrap();
            if metadata_ctime(&after) != metadata_ctime(&before) {
                break after;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "ctime did not advance within 10s; this filesystem's ctime resolution is too coarse for the test"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert_eq!(before.len(), after.len());
        let second = file_contents_to_hash(tmp.path(), &[(a.clone(), after)], &mut cache).unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn content_hash_cache_prunes_dropped_files() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.txt");
        let b = tmp.path().join("b.txt");
        std::fs::write(&a, "hello").unwrap();
        std::fs::write(&b, "world").unwrap();

        let mut cache = ContentHashCache::new();
        let metadatas = vec![
            (a.clone(), a.metadata().unwrap()),
            (b.clone(), b.metadata().unwrap()),
        ];
        file_contents_to_hash(tmp.path(), &metadatas, &mut cache).unwrap();
        assert_eq!(cache.len(), 2);

        // Only `a` is a source this run — `b` should drop out of the cache.
        let metadatas = vec![(a.clone(), a.metadata().unwrap())];
        file_contents_to_hash(tmp.path(), &metadatas, &mut cache).unwrap();
        assert_eq!(cache.len(), 1);
        assert!(cache.contains_key(&a));
        assert!(!cache.contains_key(&b));
    }

    #[test]
    fn content_hash_cache_round_trips_through_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.txt");
        std::fs::write(&a, "hello").unwrap();

        let mut cache = ContentHashCache::new();
        let metadatas = vec![(a.clone(), a.metadata().unwrap())];
        file_contents_to_hash(tmp.path(), &metadatas, &mut cache).unwrap();

        let cache_path = tmp.path().join("cache.bin");
        save_content_hash_cache(&cache_path, &cache).unwrap();
        let loaded = load_content_hash_cache(&cache_path);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get(&a).unwrap().hash, cache.get(&a).unwrap().hash,);

        // Corrupt the file: loader must silently fall back to empty.
        std::fs::write(&cache_path, b"not a valid msgpack stream").unwrap();
        let loaded = load_content_hash_cache(&cache_path);
        assert!(loaded.is_empty());
    }
}
