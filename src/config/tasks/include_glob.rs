use crate::file;
use crate::file::display_path;
use itertools::Itertools;
use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::path::{Component, Path, PathBuf};

use super::includes::{TASK_DIR_ENTRY_LIMIT, is_task_path_excluded_as_written};
use super::trust::{record_safe_mode_skip, skip_task_file_outside};
use crate::config::config_file::config_root::is_link;
use crate::config::discovery::{glob, glob_literal_parent, needs_glob_crate};
use crate::config::windows_share::{Visit, leads_to_network_share, walk_reaches_network_share};

/// Check if a pattern contains glob metacharacters
pub fn is_glob_pattern(pattern: &str) -> bool {
    // Check for unescaped glob metacharacters: *, ?, [, ], {, }
    // Note: This is a simple check that may have false positives with escaped chars,
    // but glob() will handle those correctly
    pattern.contains('*')
        || pattern.contains('?')
        || pattern.contains('[')
        || pattern.contains(']')
        || pattern.contains('{')
        || pattern.contains('}')
}

/// Expand a task include like `expand_task_include`, but when safe mode bounds it, skip a glob
/// whose fixed folder already resolves outside the project before walking that folder: a large
/// folder outside would otherwise be scanned only for every match to be dropped. Below that
/// folder the glob does not enter a link to a folder outside the project either (see
/// [`walk_task_include_glob`]). Callers still check each match, since a match can itself be
/// a link that leads outside. A folder that `excludes` covers as written gives no tasks either
/// way, as every match below it is excluded as written too (unless the glob climbs back out of
/// it with `..`, as `vendor/*/../../allowed/*.toml` does), so it is dropped without counting
/// as skipped by safe mode, which would stop `mise prune` and `mise lock` from cleaning up. A
/// folder excluded only once its links are followed is not dropped for that: a match below it
/// can be a link to a folder no exclude covers, so its matches are checked one by one like any
/// other.
pub(crate) fn expand_bounded_task_include(
    dir: &Path,
    pattern: &str,
    excludes: &[PathBuf],
    bounds: Option<&[PathBuf]>,
) -> Vec<PathBuf> {
    if let Some(bounds) = bounds {
        let replaced = file::replace_path(pattern);
        let replaced = replaced.to_string_lossy();
        if is_glob_pattern(&replaced) {
            // With no fixed folder, the glob starts in `dir` itself, which can be a linked
            // `conf.d` folder that resolves outside the project.
            let literal = glob_literal_parent(&replaced);
            let parent = if literal.as_os_str().is_empty() {
                dir.to_path_buf()
            } else {
                dir.join(&literal)
            };
            // A glob that climbs with `..` past its fixed folder can match outside the folder
            // it starts in, so an exclude covering that folder says nothing about its matches.
            let climbs = task_glob_climbs(&replaced, &literal);
            // Asked before anything looks at the folder.
            if (leads_to_network_share(&parent) || parent.is_dir())
                && ((!climbs && is_task_path_excluded_as_written(&parent, excludes))
                    || skip_task_file_outside(&parent, Some(bounds)))
            {
                return vec![];
            }
            if let Some(paths) = glob_task_include_within(dir, &replaced, excludes, bounds) {
                return paths;
            }
            // `glob` follows every link it comes to.
            if task_glob_reaches_network_share(dir, &replaced) {
                let include = format!("task include `{pattern}` in {}", display_path(dir));
                record_safe_mode_skip(|| {
                    format!("the {include}, which may lead to a network share")
                });
                warn_once!(
                    "ignoring the {include}: it may lead to a network share and safe mode (MISE_SAFE=1) is on"
                );
                return vec![];
            }
        } else {
            let path = literal_task_include(dir, &replaced);
            // Not looked at here: the caller judges it like any other path outside the project.
            if leads_to_network_share(&path) {
                return vec![path];
            }
        }
    }
    expand_task_include(dir, pattern)
}

/// Whether the glob `pattern` can match outside its fixed folder `literal`: with `..`, or with a
/// wildcard such as `.*`, for which `glob` tries `..` too.
fn task_glob_climbs(pattern: &str, literal: &Path) -> bool {
    Path::new(pattern)
        .components()
        .skip(literal.components().count())
        .any(|component| match component {
            Component::ParentDir => true,
            Component::Normal(name) => name.to_str().is_some_and(|name| {
                name.starts_with('.')
                    && glob::Pattern::new(name).is_ok_and(|pattern| pattern.matches(".."))
            }),
            _ => false,
        })
}

/// Whether expanding the glob `pattern` in `dir` with `glob` could reach a network share: it
/// starts on one, a link it goes through leads to one, or it climbs, so that what it goes
/// through is not known.
pub(crate) fn task_glob_reaches_network_share(dir: &Path, pattern: &str) -> bool {
    glob_reaches_network_share(dir, &file::replace_path(pattern).to_string_lossy())
}

/// [`task_glob_reaches_network_share`] for a pattern in which `~` is a name like any other.
pub(crate) fn glob_reaches_network_share(dir: &Path, pattern: &str) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let literal = glob_literal_parent(pattern);
    if task_glob_climbs(pattern, &literal) {
        return true;
    }
    let segments = task_glob_segments(pattern, &literal);
    // Whether every entry that is listed or matches is followed to find out what it is, and not
    // only a link to go on below.
    let looks = needs_glob_crate(pattern) || pattern.ends_with(std::path::is_separator);
    // No limit on the entries: `glob` goes through as many.
    let opens = |names: &[String]| {
        let segments = segments.as_deref().unwrap_or_default();
        let positions = task_glob_positions(names, segments);
        std::iter::zip(segments, positions)
            .enumerate()
            .filter_map(|(n, (segment, at))| match segment {
                TaskGlobSegment::Literal(name) if at && (looks || n + 1 < segments.len()) => {
                    Some(name.clone())
                }
                _ => None,
            })
            .collect()
    };
    walk_reaches_network_share(&dir.join(literal), usize::MAX, opens, |names| {
        let Some(segments) = &segments else {
            return Visit::Enter(vec![]);
        };
        let positions = task_glob_positions(names, segments);
        if positions[..segments.len()].contains(&true) {
            Visit::Enter(positions)
        } else if looks {
            Visit::Look
        } else {
            Visit::Skip
        }
    })
}

/// One component of a task include glob below its fixed folder.
enum TaskGlobSegment {
    /// `**`: the folder it is matched in and every folder below it.
    AnyFolders,
    /// A name with no wildcard, looked up rather than listed.
    Literal(String),
    Name(glob::Pattern),
}

/// The components of the task include glob `pattern` below its fixed folder `literal`. `None`
/// when it climbs with `..` or has a name that `glob` matches differently.
fn task_glob_segments(pattern: &str, literal: &Path) -> Option<Vec<TaskGlobSegment>> {
    Path::new(pattern)
        .components()
        .skip(literal.components().count())
        .map(|component| match component {
            Component::Normal(name) => {
                let name = name.to_str()?;
                if name == "**" {
                    Some(TaskGlobSegment::AnyFolders)
                } else if name.contains("**") || (name.starts_with('.') && is_glob_pattern(name)) {
                    None
                } else if name.contains(['*', '?', '[']) {
                    glob::Pattern::new(name).ok().map(TaskGlobSegment::Name)
                } else {
                    Some(TaskGlobSegment::Literal(name.to_string()))
                }
            }
            _ => None,
        })
        .collect()
}

/// What [`walk_task_include_glob`] found.
#[derive(Debug, PartialEq)]
struct TaskGlobWalk {
    paths: Vec<PathBuf>,
    /// A folder the glob reaches could not be listed, the walk listed its entry limit, or `**`
    /// cut off a link back to a folder whose excluded folders the longer path would enter, so
    /// `paths` can miss a match.
    incomplete: bool,
    /// The walk did not enter a link to a folder outside the bounds that could hold a match,
    /// and recorded that as skipped by safe mode.
    skipped_outside: bool,
}

/// The paths below `dir` that the task include glob `pattern` matches, as `glob` finds them,
/// for safe mode, which bounds the include by `bounds` (see [`expand_bounded_task_include`]).
/// When a folder the glob reaches cannot be listed in full, safe mode records the include as
/// skipped, so `mise prune` and `mise lock` do not clean up after tasks it may hide. `None`
/// when the glob is not one [`walk_task_include_glob`] can walk; the caller then expands it as
/// usual.
fn glob_task_include_within(
    dir: &Path,
    pattern: &str,
    excludes: &[PathBuf],
    bounds: &[PathBuf],
) -> Option<Vec<PathBuf>> {
    let walk = walk_task_include_glob(dir, pattern, excludes, bounds, TASK_DIR_ENTRY_LIMIT)?;
    if walk.incomplete {
        let include = format!("task include `{pattern}` in {}", display_path(dir));
        record_safe_mode_skip(|| format!("the {include}, which could not be listed in full"));
        warn_once!(
            "some folders the {include} reaches could not be listed, so its tasks may be missing"
        );
    }
    Some(walk.paths)
}

/// Walks the task include glob `pattern` below `dir` one component at a time, as `glob` does:
/// a name with no wildcard is looked up, and a folder is listed only for a component with
/// one. It follows links inside `bounds` as `glob` does, but does not enter a link to a folder
/// outside them: safe mode drops every match in such a folder, and listing it first can take
/// long on one that is not the project's. A link that is itself a match is still returned,
/// for the caller to judge, and a folder `excludes` covers as written is skipped without
/// counting as skipped by safe mode, as in [`expand_bounded_task_include`]. `**` does not
/// enter a link back to a folder it is already in, whose folders it has listed; `glob` goes
/// round such a loop, finding the same files again by longer paths. Those paths escape an
/// exclude written for the shorter one, so the walk counts as incomplete when it skipped a
/// folder below the loop for such an exclude. `limit` bounds the
/// entries listed. `None` when the glob climbs with `..` or `glob` matches it differently.
fn walk_task_include_glob(
    dir: &Path,
    pattern: &str,
    excludes: &[PathBuf],
    bounds: &[PathBuf],
    limit: usize,
) -> Option<TaskGlobWalk> {
    let literal = glob_literal_parent(pattern);
    let segments = task_glob_segments(pattern, &literal)?;
    // Left to `glob`, which matches differently there: a wildcard that starts with a dot (which
    // also matches `.` and `..`, above) and a `**` at the end (only folders, its own included).
    if matches!(segments.last(), Some(TaskGlobSegment::AnyFolders) | None) {
        return None;
    }
    let root = dir.join(&literal);
    let mut walker = TaskGlobWalker::new(&root, &segments, excludes, bounds, limit);
    let mut current = if root.is_dir() {
        vec![root.clone()]
    } else {
        vec![]
    };
    for (n, segment) in segments.iter().enumerate() {
        // Each path once: with several `**`, each reaches the same folders again.
        let mut next = vec![];
        let mut seen = HashSet::new();
        for base in &current {
            match segment {
                TaskGlobSegment::Literal(name) => {
                    let path = base.join(name);
                    match path.symlink_metadata() {
                        Ok(_) if seen.insert(path.clone()) => next.push(path),
                        Ok(_) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(_) => walker.incomplete = true,
                    }
                }
                TaskGlobSegment::Name(matcher) => {
                    for name in walker.list(base) {
                        // as `glob` does, skip a name that is not valid UTF-8
                        if name
                            .to_str()
                            .is_some_and(|n| matcher.matches_with(n, TASK_GLOB_OPTIONS))
                        {
                            let path = base.join(name);
                            if seen.insert(path.clone()) {
                                next.push(path);
                            }
                        }
                    }
                }
                TaskGlobSegment::AnyFolders => {
                    let Ok(canonical) = std::fs::canonicalize(base) else {
                        continue;
                    };
                    walker.any_folders(base, &mut vec![canonical], &mut seen, &mut next);
                }
            }
        }
        // `**` keeps only folders it can enter; the rest are entered by the next component.
        if n + 1 < segments.len() && !matches!(segment, TaskGlobSegment::AnyFolders) {
            next.retain(|path| walker.enters(path));
        }
        current = next;
    }
    // A trailing separator matches folders only, as with `glob`.
    if pattern.ends_with(std::path::is_separator) {
        // A link to a network share is left for the caller to judge.
        current.retain(|path| leads_to_network_share(path) || path.is_dir());
    }
    // `glob` returns the matches in this order.
    current.sort();
    // An exclude as written does not cover the longer path round a loop `**` cut off, so below
    // a folder the walk skipped for one, `glob` can find matches by that path (a link in it to
    // a file no exclude covers) that the walk never looked for.
    // Each skipped folder is looked up by its ancestors, so this takes the folders times
    // their depth, not the folders times the loops, and nothing when no loop was cut off.
    let loop_hides_excluded = !walker.loops.is_empty()
        && walker
            .excluded
            .iter()
            .any(|excluded| excluded.ancestors().any(|dir| walker.loops.contains(dir)));
    Some(TaskGlobWalk {
        paths: current,
        incomplete: walker.incomplete || loop_hides_excluded,
        skipped_outside: walker.skipped_outside,
    })
}

/// How `glob` matches one name of a path.
const TASK_GLOB_OPTIONS: glob::MatchOptions = glob::MatchOptions {
    case_sensitive: true,
    require_literal_separator: true,
    require_literal_leading_dot: false,
};

/// The state of [`walk_task_include_glob`].
struct TaskGlobWalker<'a> {
    /// The glob's fixed folder, and its components below that.
    root: &'a Path,
    segments: &'a [TaskGlobSegment],
    excludes: &'a [PathBuf],
    bounds: &'a [PathBuf],
    /// Entries the walk may still read from disk.
    budget: usize,
    /// Names the walk may still go through, listings it reuses included: a cap on its work.
    work: usize,
    /// The folders listed so far: a `**` lists each folder it enters, and the component after
    /// it lists them again.
    listed: HashMap<PathBuf, Vec<std::ffi::OsString>>,
    /// Where the links back to a folder `**` was already in lead, for those below which the
    /// glob could still match.
    loops: HashSet<PathBuf>,
    /// Where the folders the walk did not enter for an exclude as written lead.
    excluded: Vec<PathBuf>,
    incomplete: bool,
    skipped_outside: bool,
}

impl<'a> TaskGlobWalker<'a> {
    fn new(
        root: &'a Path,
        segments: &'a [TaskGlobSegment],
        excludes: &'a [PathBuf],
        bounds: &'a [PathBuf],
        limit: usize,
    ) -> Self {
        Self {
            root,
            segments,
            excludes,
            bounds,
            budget: limit,
            // Each component goes through each folder once (see `walk_task_include_glob`).
            work: limit.saturating_mul(segments.len().max(1)),
            listed: HashMap::new(),
            loops: HashSet::new(),
            excluded: vec![],
            incomplete: false,
            skipped_outside: false,
        }
    }

    /// The names in the folder `dir`, sorted, each folder read against the entry limit once.
    /// Nothing, with the walk marked incomplete, when it cannot be listed, would take the walk
    /// past its entry limit (where it stops reading), or past its cap on work.
    fn list(&mut self, dir: &Path) -> Vec<std::ffi::OsString> {
        let names = match self.listed.get(dir) {
            Some(names) => names.clone(),
            None => {
                let names = self.read(dir);
                self.listed.insert(dir.to_path_buf(), names.clone());
                names
            }
        };
        let Some(work) = self.work.checked_sub(names.len()) else {
            self.work = 0;
            self.incomplete = true;
            return vec![];
        };
        self.work = work;
        names
    }

    fn read(&mut self, dir: &Path) -> Vec<std::ffi::OsString> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) => {
                if err.kind() != std::io::ErrorKind::NotFound {
                    self.incomplete = true;
                }
                return vec![];
            }
        };
        let mut names = vec![];
        for entry in entries {
            let Some(budget) = self.budget.checked_sub(1) else {
                self.incomplete = true;
                return vec![];
            };
            self.budget = budget;
            match entry {
                Ok(entry) => names.push(entry.file_name()),
                Err(_) => self.incomplete = true,
            }
        }
        names.sort();
        names
    }

    /// Whether the walk looks inside `path`: a folder that no exclude covers as written (every
    /// match below it would be excluded as written too), and not through a link to one outside
    /// the bounds. Safe mode records such a link as skipped, unless it is a match of the glob
    /// that nothing below could also match: the caller then judges it like any other match (it
    /// may exclude it by where it resolves). Only a link leaves the folder it is in, and the
    /// walk is inside the bounds.
    fn enters(&mut self, path: &Path) -> bool {
        let is_link = is_link(path);
        // Asked before anything follows the link.
        let on_share = is_link && leads_to_network_share(path);
        if !on_share && !path.is_dir() {
            return false;
        }
        if is_task_path_excluded_as_written(path, self.excludes) {
            if !on_share && let Ok(canonical) = std::fs::canonicalize(path) {
                self.excluded.push(canonical);
            }
            return false;
        }
        if !is_link {
            return true;
        }
        if !on_share {
            let resolved = file::desymlink_path(path);
            if self.bounds.iter().any(|bound| resolved.starts_with(bound)) {
                return true;
            }
        }
        let names = self.names(path);
        if !task_glob_matches(&names, self.segments)
            || task_glob_matches_below(&names, self.segments)
        {
            skip_task_file_outside(path, Some(self.bounds));
            self.skipped_outside = true;
        }
        false
    }

    /// The names of `path` below the glob's fixed folder.
    fn names(&self, path: &Path) -> Vec<String> {
        path.strip_prefix(self.root)
            .unwrap_or(path)
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect_vec()
    }

    /// Pushes `dir` and every folder below it the walk enters onto `out`, before the folders
    /// below each, skipping those already `seen` by this component. `chain` holds the resolved
    /// folders from where `**` started down to `dir`.
    fn any_folders(
        &mut self,
        dir: &Path,
        chain: &mut Vec<PathBuf>,
        seen: &mut HashSet<PathBuf>,
        out: &mut Vec<PathBuf>,
    ) {
        // Another `**` start already went through this folder and everything below it.
        if !seen.insert(dir.to_path_buf()) {
            return;
        }
        out.push(dir.to_path_buf());
        for name in self.list(dir) {
            let child = dir.join(name);
            if !self.enters(&child) {
                continue;
            }
            let Ok(canonical) = std::fs::canonicalize(&child) else {
                continue;
            };
            if chain.contains(&canonical) {
                if task_glob_matches_below(&self.names(&child), self.segments) {
                    self.loops.insert(canonical);
                }
                continue;
            }
            chain.push(canonical);
            self.any_folders(&child, chain, seen, out);
            chain.pop();
        }
    }
}

/// Whether `segments` matches the path below a task include glob's fixed folder named by
/// `names`.
fn task_glob_matches(names: &[String], segments: &[TaskGlobSegment]) -> bool {
    task_glob_positions(names, segments)[segments.len()]
}

/// Whether `segments` can match a path below the one named by `names`, a path below a task
/// include glob's fixed folder.
fn task_glob_matches_below(names: &[String], segments: &[TaskGlobSegment]) -> bool {
    task_glob_positions(names, segments)[..segments.len()]
        .iter()
        .any(|&at| at)
}

/// The positions in `segments` the glob can be at once it has gone through `names`, as one
/// flag for each position (the last is the end of the pattern).
fn task_glob_positions(names: &[String], segments: &[TaskGlobSegment]) -> Vec<bool> {
    task_glob_positions_counted(names, segments).0
}

/// `task_glob_positions`, with the number of (name, position) pairs it went through. Each name
/// moves every position on at once, so that is at most the names times the segments, however
/// many `**` there are.
fn task_glob_positions_counted(
    names: &[String],
    segments: &[TaskGlobSegment],
) -> (Vec<bool>, usize) {
    // A `**` also matches no folder: it lets the position after it be reached too.
    let close = |at: &mut Vec<bool>| {
        for (n, segment) in segments.iter().enumerate() {
            if at[n] && matches!(segment, TaskGlobSegment::AnyFolders) {
                at[n + 1] = true;
            }
        }
    };
    let mut at = vec![false; segments.len() + 1];
    at[0] = true;
    close(&mut at);
    let mut steps = 0;
    for name in names {
        let mut next = vec![false; segments.len() + 1];
        for (n, segment) in segments.iter().enumerate() {
            if !at[n] {
                continue;
            }
            steps += 1;
            match segment {
                TaskGlobSegment::AnyFolders => next[n] = true,
                TaskGlobSegment::Literal(literal) => next[n + 1] |= name == literal,
                TaskGlobSegment::Name(pattern) => {
                    next[n + 1] |= pattern.matches_with(name, TASK_GLOB_OPTIONS)
                }
            }
        }
        close(&mut next);
        at = next;
    }
    (at, steps)
}

/// The path a task include with no wildcard names, with `~` already replaced.
fn literal_task_include(dir: &Path, path: &str) -> PathBuf {
    // `join` keeps an absolute path as it is
    dir.join(path)
}

/// Expand a task include pattern (which may be a glob) to a list of paths
pub(crate) fn expand_task_include(dir: &Path, pattern: &str) -> Vec<PathBuf> {
    let pattern = file::replace_path(pattern);
    let pattern = pattern.to_string_lossy();
    if is_glob_pattern(&pattern) {
        match glob(dir, &pattern) {
            Ok(paths) => paths,
            Err(err) => {
                warn!(
                    "failed to expand glob pattern '{}' in '{}': {}",
                    pattern,
                    display_path(dir),
                    err
                );
                vec![]
            }
        }
    } else {
        let resolved = literal_task_include(dir, &pattern);
        if resolved.exists() {
            vec![resolved]
        } else {
            vec![]
        }
    }
}

#[cfg(all(test, unix))]
mod tests;
