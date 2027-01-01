use super::settings::{Settings, SettingsExt};
use crate::file;
use crate::file::display_path;
use itertools::Itertools;
use jdx_err::{Context, Result, bail, err};
use mise_util::git::{has_dot_git, may_be_sparse_checkout, repository_is_off_limits};
use path_absolutize::Absolutize;
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use walkdir::WalkDir;

use super::ConfigMap;
use super::discovery::{
    UnlistedDir, config_dir_is_ignored, glob_off_shares_with_errors, load_config_glob,
};
use super::filenames::DEFAULT_CONFIG_FILENAMES;
use super::global_config::is_global_config;
use super::monorepo::find_monorepo_config;
use super::tasks::include_glob::{
    expand_task_include, is_glob_pattern, task_glob_reaches_network_share,
};
use super::tasks::includes::{
    TASK_DIR_ENTRY_LIMIT, default_task_includes, is_remote_task_include,
    task_include_patterns_for_dir, task_walk_skips_entry,
};
use super::tasks::trust::record_safe_mode_skip;
use super::windows_share::{
    avoids_network_shares, config_is_on_share, skip_config_on_share, tree_reaches_network_share,
};

pub(super) fn monorepo_config_root_dirs_for(
    config_files: &ConfigMap,
    filenames: Option<&[String]>,
) -> Result<Vec<PathBuf>> {
    let monorepo_config = find_monorepo_config(config_files)
        .ok_or_else(|| err!("no config file in scope sets monorepo_root = true"))?;
    let monorepo_root = monorepo_config.root;
    let patterns = monorepo_config
        .monorepo
        .config_roots
        .ok_or_else(|| err!("[monorepo].config_roots is required for monorepo operations"))?;
    if patterns.is_empty() {
        bail!("[monorepo].config_roots is required for monorepo operations");
    }
    let roots = match filenames {
        Some(filenames) => {
            expand_config_roots_with_filenames(&monorepo_root, &patterns, None, filenames)?
        }
        None => expand_config_root_dirs(&monorepo_root, &patterns, None)?,
    };
    if roots.is_empty() {
        bail!("[monorepo].config_roots did not match any config roots");
    }
    Ok(roots)
}

/// Fail on a directory of a `config_roots` pattern that is there and cannot be
/// read. One that is not there holds no project, and what discovery refuses,
/// a pattern or a match that leads out of the root, is none of its business.
pub(super) fn check_config_root_readable(root: &Path, pattern: &str) -> Result<()> {
    if escapes_config_root(pattern) || pattern.contains("**") {
        return Ok(());
    }
    let canonical_root = root.canonicalize()?;
    let readable = |dir: &Path| {
        if config_is_on_share(dir) {
            return Ok(());
        }
        let outside = match dir.canonicalize() {
            Ok(dir) => !dir.starts_with(&canonical_root),
            Err(_) => !follow_links(dir).starts_with(follow_links(root)),
        };
        if outside {
            return Ok(());
        }
        match std::fs::read_dir(dir) {
            Err(err)
                if !matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                Err(err).wrap_err_with(|| {
                    format!("[monorepo].config_roots: cannot read {}", dir.display())
                })
            }
            _ => Ok(()),
        }
    };
    let literal: PathBuf = Path::new(pattern)
        .components()
        .take_while(|part| !part.as_os_str().to_string_lossy().contains('*'))
        .collect();
    readable(&root.join(literal))?;
    if pattern.contains('*')
        && let Ok(entries) = glob_config_roots(root, pattern, avoids_network_shares())
    {
        for entry in entries {
            match entry {
                Ok(dir) => readable(&dir)?,
                Err(err) => readable(&err.dir)?,
            }
        }
    }
    Ok(())
}

/// What the `config_roots` glob `pattern` matches in `root`. With `avoid_shares`, as for project
/// config in safe mode, without what leads to a network share, such as a linked `.git`, which is
/// not looked at. A folder that cannot be listed is an error among the matches.
pub(super) fn glob_config_roots(
    root: &Path,
    pattern: &str,
    avoid_shares: bool,
) -> Result<Vec<Result<PathBuf, UnlistedDir>>> {
    if avoid_shares {
        return glob_off_shares_with_errors(root, pattern);
    }
    Ok(glob::glob(&root.join(pattern).to_string_lossy())?
        .map(|entry| entry.map_err(UnlistedDir::from))
        .collect())
}

/// Where `path` leads, following each link in turn for as long as they can be
/// read, so that a path that cannot be resolved still says where it is.
fn follow_links(path: &Path) -> PathBuf {
    // as many as Linux follows, so that a loop ends
    const MAX_LINKS: usize = 40;
    let parts = |path: &Path| {
        path.components()
            .map(|part| part.as_os_str().to_owned())
            .collect_vec()
    };
    let mut resolved = PathBuf::new();
    // the parts still to walk, the next one last
    let mut rest = parts(path);
    rest.reverse();
    let mut links = 0;
    while let Some(part) = rest.pop() {
        if part == "." {
            continue;
        }
        // what is resolved holds no link, so this is its parent
        if part == ".." {
            resolved.pop();
            continue;
        }
        let next = resolved.join(&part);
        match std::fs::read_link(&next) {
            Ok(target) if links < MAX_LINKS => {
                links += 1;
                // an absolute target starts over when its root is joined
                rest.extend(parts(&target).into_iter().rev());
            }
            _ => resolved = next,
        }
    }
    resolved
}

/// Expand [monorepo].config_roots patterns to actual directories.
/// Supports explicit paths and single-level globs (*).
/// Recursive globs (**) are not supported.
fn expand_config_roots(
    root: &Path,
    patterns: &[String],
    ctx: Option<&crate::task::TaskLoadContext>,
) -> Result<Vec<PathBuf>> {
    expand_config_roots_with_filenames(root, patterns, ctx, &DEFAULT_CONFIG_FILENAMES)
}

pub(super) fn expand_config_root_dirs(
    root: &Path,
    patterns: &[String],
    ctx: Option<&crate::task::TaskLoadContext>,
) -> Result<Vec<PathBuf>> {
    expand_config_roots_inner(root, patterns, ctx, None)
}

fn expand_config_roots_with_filenames(
    root: &Path,
    patterns: &[String],
    ctx: Option<&crate::task::TaskLoadContext>,
    filenames: &[String],
) -> Result<Vec<PathBuf>> {
    expand_config_roots_inner(root, patterns, ctx, Some(filenames))
}

fn expand_config_roots_inner(
    root: &Path,
    patterns: &[String],
    ctx: Option<&crate::task::TaskLoadContext>,
    filenames: Option<&[String]>,
) -> Result<Vec<PathBuf>> {
    expand_config_roots_inner_for("monorepo", root, patterns, ctx, filenames, false)
}

/// The files under `dir` that Git's sparse checkout left out, relative to it.
/// Empty outside a sparse checkout. Also empty when safe mode keeps git from looking: on Windows
/// it runs no git in a checkout, as the repository or its config can name a network share. In what
/// may be a sparse checkout that is recorded (see
/// [`super::safe_mode_skipped_source`]), since what was left out is then unknown.
pub(crate) fn sparse_checkout_skipped_files(dir: &Path) -> Vec<PathBuf> {
    if !dir.ancestors().any(has_dot_git) {
        return vec![];
    }
    let not_run = if repository_is_off_limits(dir) {
        Some("leads to a network share")
    } else if avoids_network_shares() {
        if !may_be_sparse_checkout(dir) {
            return vec![];
        }
        Some("may be a sparse checkout")
    } else {
        None
    };
    if let Some(why) = not_run {
        let what = format!("the git repository of {}, which {why}", display_path(dir));
        warn_once!("not running git: safe mode (MISE_SAFE=1) skipped {what}");
        record_safe_mode_skip(|| what);
        return vec![];
    }
    let git = |args: &[&str]| {
        let mut command = std::process::Command::new("git");
        command.arg("-C").arg(dir).args(args);
        mise_util::git::sanitize_git_command(&mut command);
        match command.output() {
            Ok(output) if output.status.success() => {
                Some(String::from_utf8_lossy(&output.stdout).into_owned())
            }
            Ok(_) => None,
            Err(err) => {
                debug!("failed to run git in {}: {err}", display_path(dir));
                None
            }
        }
    };
    // Listing a large index costs more than asking whether there is any point.
    if git(&["config", "--bool", "core.sparseCheckout"]).is_none_or(|v| v.trim() != "true") {
        return vec![];
    }
    git(&["ls-files", "-t", "-z"])
        .unwrap_or_default()
        .split_terminator('\0')
        .filter_map(|line| line.strip_prefix("S "))
        .map(PathBuf::from)
        // A file marked skip-worktree by hand can still be there to read.
        .filter(|path| !dir.join(path).exists())
        .collect()
}

/// The first directory, either the monorepo root (an empty path) or one matching
/// a `config_roots` pattern in `patterns`, that holds a `skipped` file named like
/// one of `filenames`. All paths are relative to the monorepo root.
pub(super) fn config_root_of_skipped_file(
    patterns: &[PathBuf],
    filenames: &[String],
    skipped: &[PathBuf],
) -> Option<PathBuf> {
    let options = glob::MatchOptions {
        require_literal_separator: true,
        ..Default::default()
    };
    let compile = |pattern: &str| glob::Pattern::new(pattern).ok();
    let patterns = patterns
        .iter()
        .filter_map(|pattern| compile(&pattern.to_string_lossy()))
        .collect_vec();
    let filenames = filenames.iter().filter_map(|f| compile(f)).collect_vec();
    skipped.iter().find_map(|path| {
        path.ancestors()
            .skip(1)
            .find(|root| {
                (root.as_os_str().is_empty()
                    || patterns.iter().any(|p| p.matches_path_with(root, options)))
                    && path.strip_prefix(root).is_ok_and(|file| {
                        filenames.iter().any(|f| f.matches_path_with(file, options))
                    })
            })
            .map(Path::to_path_buf)
    })
}

/// The first task include that holds a `skipped` file, of those one of the
/// `projects` loads or one of the `config_files` declares. The include and the
/// skipped files are relative to `monorepo_root`.
pub(super) fn skipped_task_include(
    monorepo_root: &Path,
    projects: &[PathBuf],
    config_files: &ConfigMap,
    skipped: &[PathBuf],
) -> Option<PathBuf> {
    let options = glob::MatchOptions {
        require_literal_separator: true,
        ..Default::default()
    };
    let loaded = projects.iter().filter_map(|project| {
        let (includes, resolve_dir, _, is_global) =
            task_include_patterns_for_dir(project, config_files).ok()?;
        Some((includes, resolve_dir, is_global))
    });
    // A `conf.d` folder or a directory above a project can declare its own,
    // which a project's include list does not repeat.
    let declared = config_files.values().filter_map(|cf| {
        let includes = cf.task_config_includes().ok()??;
        Some((includes, cf.config_root(), is_global_config(cf.get_path())))
    });
    let real_root = follow_links(monorepo_root);
    for (includes, resolve_dir, is_global) in loaded.chain(declared) {
        for include in includes.iter().filter(|i| !is_remote_task_include(i)) {
            let path = resolve_dir.join(file::replace_path(include));
            let Ok(path) = path.absolutize() else {
                continue;
            };
            let spelled = || path.strip_prefix(monorepo_root).unwrap_or(&path).into();
            // A glob loads from whatever it matches, and as a pattern also
            // matches what the checkout left out.
            let is_glob = is_glob_pattern(include);
            // Not looked through in safe mode, as that would contact the server. Global config
            // may name one, and its tasks load from there.
            if !is_global
                && Settings::safe_mode()
                && task_include_reaches_network_share(&resolve_dir, include, &path)
            {
                return Some(spelled());
            }
            let matches = if is_glob {
                expand_task_include(&resolve_dir, include)
            } else {
                vec![]
            };
            let bases = std::iter::once((path.as_ref(), is_glob))
                .chain(matches.iter().map(|found| (found.as_path(), false)));
            for (base, is_pattern) in bases {
                // What was not looked through may link to a skipped file.
                let Some(locations) = task_include_locations(base, TASK_DIR_ENTRY_LIMIT) else {
                    return Some(spelled());
                };
                for location in locations {
                    // Git lists the skipped files relative to the root.
                    let Ok(location) = location
                        .strip_prefix(monorepo_root)
                        .or_else(|_| location.strip_prefix(&real_root))
                    else {
                        continue;
                    };
                    let glob = is_pattern
                        .then(|| glob::Pattern::new(&location.to_string_lossy()).ok())
                        .flatten();
                    let holds = |file: &PathBuf| match &glob {
                        Some(glob) => file
                            .ancestors()
                            .any(|part| glob.matches_path_with(part, options)),
                        None => file.starts_with(location),
                    };
                    if skipped.iter().any(holds) {
                        return Some(spelled());
                    }
                }
            }
        }
    }
    None
}

/// Whether finding the [`task_include_locations`] of `include`, which is `path` when joined to
/// `dir`, would reach a network share: by expanding it, if it is a glob, or in a folder it names
/// or matches.
fn task_include_reaches_network_share(dir: &Path, include: &str, path: &Path) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let reaches = |path: &Path| tree_reaches_network_share(path, TASK_DIR_ENTRY_LIMIT);
    if !is_glob_pattern(include) {
        return reaches(path);
    }
    task_glob_reaches_network_share(dir, include)
        || expand_task_include(dir, include)
            .iter()
            .any(|found| reaches(found))
}

/// The places the task include at `path` reads from: `path` itself, where the
/// links in it lead, and where the links below it lead. `None` if there are
/// more than `limit` entries below it, too many to know.
fn task_include_locations(path: &Path, limit: usize) -> Option<Vec<PathBuf>> {
    let mut locations = vec![path.to_path_buf(), follow_links(path)];
    // Into linked directories too and past hidden entries, as task loading
    // goes: a `.git` alone could use up the limit.
    let walk = walkdir::WalkDir::new(path)
        .follow_links(true)
        .min_depth(1)
        .into_iter()
        .filter_entry(|entry| !task_walk_skips_entry(entry.path(), false, &[], None));
    for (visited, entry) in walk.enumerate() {
        if visited >= limit {
            return None;
        }
        let link = match entry {
            Ok(entry) => entry.path_is_symlink().then(|| entry.into_path()),
            // A link whose target is not there cannot be followed.
            Err(err) => err
                .path()
                .filter(|path| path.is_symlink())
                .map(Path::to_path_buf),
        };
        locations.extend(link.map(|link| follow_links(&link)));
    }
    Some(locations.into_iter().unique().collect())
}

/// Expands bootstrap root patterns using the normal mise config filenames.
pub(super) fn expand_bootstrap_config_roots(
    root: &Path,
    patterns: &[String],
) -> Result<Vec<PathBuf>> {
    expand_config_roots_inner_for(
        "bootstrap",
        root,
        patterns,
        None,
        Some(&DEFAULT_CONFIG_FILENAMES),
        true,
    )
}

pub(super) fn escapes_config_root(pattern: &str) -> bool {
    Path::new(pattern).components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    })
}

/// Expands safe, single-level config-root patterns for a named config section.
fn expand_config_roots_inner_for(
    section: &str,
    root: &Path,
    patterns: &[String],
    ctx: Option<&crate::task::TaskLoadContext>,
    filenames: Option<&[String]>,
    canonicalize_results: bool,
) -> Result<Vec<PathBuf>> {
    let mut subdirs = Vec::new();
    // Safe mode reads `[bootstrap]` from global config only.
    let avoid_shares = section == "monorepo" && avoids_network_shares();
    let canonical_root = match root.canonicalize() {
        Ok(root) => root,
        Err(err) => {
            warn!(
                "[{section}].config_roots: failed to resolve config root {}: {err}",
                root.display()
            );
            return Ok(subdirs);
        }
    };

    for pattern in patterns {
        // Reject absolute paths and parent directory escapes.
        if escapes_config_root(pattern) {
            warn!(
                "[{section}].config_roots: '{}' must be a relative path within the config root",
                pattern
            );
            continue;
        }

        // Reject recursive glob patterns (**)
        if pattern.contains("**") {
            warn!(
                "[{section}].config_roots: recursive glob '**' not supported in '{}', use single-level '*' instead",
                pattern
            );
            continue;
        }

        if pattern.contains('*') {
            // Single-level glob expansion
            match glob_config_roots(root, pattern, avoid_shares) {
                Ok(entries) => {
                    for entry in entries {
                        match entry {
                            Ok(path) => {
                                let canonical = match path.canonicalize() {
                                    Ok(path) => path,
                                    Err(err) => {
                                        warn!(
                                            "[{section}].config_roots: failed to resolve glob match {}: {err}",
                                            path.display()
                                        );
                                        continue;
                                    }
                                };
                                if !canonical.starts_with(&canonical_root) {
                                    warn!(
                                        "[{section}].config_roots: glob matched path outside config root: {}",
                                        path.display()
                                    );
                                    continue;
                                }
                                if canonical.is_dir()
                                    && filenames.is_none_or(|filenames| {
                                        has_mise_config_with_filenames(&path, filenames)
                                    })
                                {
                                    subdirs.push(if canonicalize_results {
                                        canonical
                                    } else {
                                        path
                                    });
                                }
                            }
                            Err(e) => {
                                warn!("[{section}].config_roots glob error: {e}");
                            }
                        }
                    }
                }
                Err(e) => {
                    warn!("[{section}].config_roots invalid glob pattern '{pattern}': {e}");
                }
            }
        } else {
            // Explicit path
            let path = root.join(pattern);
            if avoid_shares && skip_config_on_share(&path) {
                continue;
            }
            let canonical = match path.canonicalize() {
                Ok(path) => path,
                Err(_) => {
                    warn!("[{section}].config_roots: '{}' does not exist", pattern);
                    continue;
                }
            };
            if !canonical.starts_with(&canonical_root) {
                warn!(
                    "[{section}].config_roots: '{}' resolves outside config root",
                    pattern
                );
                continue;
            }
            if canonical.is_dir() {
                if filenames
                    .is_none_or(|filenames| has_mise_config_with_filenames(&path, filenames))
                {
                    subdirs.push(if canonicalize_results {
                        canonical
                    } else {
                        path
                    });
                } else {
                    warn!(
                        "[{section}].config_roots: '{}' has no mise config file",
                        pattern
                    );
                }
            } else {
                warn!("[{section}].config_roots: '{}' is not a directory", pattern);
            }
        }
    }

    // Apply TaskLoadContext filtering if provided
    if let Some(ctx) = ctx {
        subdirs.retain(|dir| {
            let rel_path = dir
                .strip_prefix(root)
                .ok()
                .and_then(|p| p.to_str())
                .unwrap_or("");
            ctx.should_load_subdir(rel_path, root.to_str().unwrap_or(""))
        });
    }

    Ok(subdirs)
}

/// The `dirs` that `[monorepo].config_roots` of `root` expanded to
/// ([`expand_config_root_dirs`]) in which a root task default can create its task. A config root
/// needs no config file for that, but a glob also matches directories that are not projects.
/// Without a config or tasks of its own, a match is left out when it is hidden or when it only
/// groups other config roots: `stacks/media` for `["stacks/*", "stacks/media/*"]`.
pub(super) fn config_roots_that_take_created_tasks(
    root: &Path,
    patterns: &[String],
    dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let listed = patterns
        .iter()
        .filter(|pattern| !pattern.contains('*'))
        .map(|pattern| root.join(pattern))
        .collect::<HashSet<_>>();
    let groups = dirs
        .iter()
        .flat_map(|dir| dir.ancestors().skip(1))
        .collect::<HashSet<_>>();
    let hidden = |dir: &Path| {
        dir.file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('.'))
    };
    dirs.iter()
        .filter(|dir| !config_dir_is_ignored(dir, false))
        .filter(|dir| {
            listed.contains(*dir)
                || (!hidden(dir) && !groups.contains(dir.as_path()))
                || has_mise_config(dir)
        })
        .cloned()
        .collect()
}

/// Whether `dir` has a mise config file or a task directory.
pub(super) fn has_mise_config(dir: &Path) -> bool {
    has_mise_config_with_filenames(dir, &DEFAULT_CONFIG_FILENAMES)
}

/// Whether `dir` has a config file named like one of `filenames`, or tasks. In safe mode, what
/// leads to a network share does not count and is not looked at.
pub(super) fn has_mise_config_with_filenames(dir: &Path, filenames: &[String]) -> bool {
    has_config_file_with_filenames(dir, filenames)
        || [".mise/tasks", "mise-tasks"].iter().any(|tasks| {
            let tasks = dir.join(tasks);
            !skip_config_on_share(&tasks) && tasks.is_dir()
        })
}

pub(super) fn has_config_file_with_filenames(dir: &Path, filenames: &[String]) -> bool {
    filenames.iter().any(|f| {
        if is_glob_pattern(f) {
            !load_config_glob(dir, f).is_empty()
        } else {
            let file = dir.join(f);
            !skip_config_on_share(&file) && file.is_file()
        }
    })
}

/// Which ignore files [`discover_monorepo_subdirs`] can respect: `.gitignore` and `.ignore`, and
/// `.git/info/exclude`. In safe mode not a kind of which one file leads to a network share.
/// `ignore` reads those of every folder it comes to, also of one it then leaves out, and of the
/// folders above `root`, and cannot be told to leave one out.
fn readable_ignore_files(root: &Path, max_depth: usize) -> (bool, bool) {
    if !avoids_network_shares() {
        return (true, true);
    }
    let is_hidden = |path: &Path| {
        path.file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('.'))
    };
    // Each folder the walk comes to: it does not go into links or below a hidden folder.
    let folders = WalkDir::new(root)
        .max_depth(max_depth)
        .into_iter()
        .filter_entry(|entry| {
            entry.file_type().is_dir()
                && (entry.depth() < 2 || !entry.path().parent().is_some_and(is_hidden))
        })
        .flatten()
        .map(walkdir::DirEntry::into_path);
    let (mut ignore, mut exclude) = (true, true);
    for dir in root
        .ancestors()
        .skip(1)
        .map(Path::to_path_buf)
        .chain(folders)
    {
        ignore &= ![".gitignore", ".ignore"]
            .iter()
            .any(|name| skip_config_on_share(&dir.join(name)));
        exclude &= !(skip_config_on_share(&dir.join(".git/info/exclude"))
            || has_dot_git(&dir) && repository_is_off_limits(&dir));
        if !ignore {
            break;
        }
    }
    (ignore, exclude)
}

pub(super) fn discover_monorepo_subdirs(
    root: &Path,
    config_roots: Option<&Vec<String>>,
    ctx: Option<&crate::task::TaskLoadContext>,
) -> Result<Vec<PathBuf>> {
    // If [monorepo].config_roots is defined, use explicit paths instead of walking
    if let Some(patterns) = config_roots
        && !patterns.is_empty()
    {
        return expand_config_roots(root, patterns, ctx);
    }

    // Fall back to filesystem walking (deprecated)
    deprecated!(
        "monorepo_auto_discovery",
        "Automatic monorepo discovery is deprecated. \
         Please define [monorepo].config_roots in your root mise.toml. \
         See https://mise.jdx.dev/tasks/monorepo.html#explicit-config-roots"
    );
    const DEFAULT_IGNORED_DIRS: &[&str] = &["node_modules", "target", "dist", "build"];
    let has_task_includes = |dir: &Path| {
        default_task_includes().into_iter().any(|include| {
            let include = dir.join(include);
            !skip_config_on_share(&include) && include.exists()
        })
    };

    let mut subdirs = Vec::new();
    let settings = Settings::get();
    let respect_gitignore = settings.task.monorepo_respect_gitignore;
    let max_depth = settings.task.monorepo_depth as usize;

    // Build the list of excluded directories
    // If user defined custom exclude dirs, use only those, otherwise use defaults
    let excluded_dirs: Vec<&str> = if settings.task.monorepo_exclude_dirs.is_empty() {
        DEFAULT_IGNORED_DIRS.to_vec()
    } else {
        settings
            .task
            .monorepo_exclude_dirs
            .iter()
            .map(|s| s.as_str())
            .collect()
    };

    let (read_ignore_files, read_git_exclude) = match respect_gitignore {
        true => readable_ignore_files(root, max_depth),
        false => (false, false),
    };
    if read_ignore_files {
        // Use the `ignore` crate which respects .gitignore files
        let walker = ignore::WalkBuilder::new(root)
            .max_depth(Some(max_depth))
            .hidden(true) // Skip hidden files/dirs
            .git_ignore(true) // Respect .gitignore
            .git_global(true) // Respect global .gitignore
            .git_exclude(read_git_exclude) // Respect .git/info/exclude
            .require_git(false) // Don't require a git repo
            .build();

        for entry in walker {
            let entry = entry?;
            if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                let dir = entry.path();

                // Skip if depth is 0 (root itself)
                if dir == root {
                    continue;
                }

                // Check against excluded directories
                let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if excluded_dirs.contains(&name) {
                    continue;
                }

                // Check if this directory has a mise config file
                let has_config = has_config_file_with_filenames(dir, &DEFAULT_CONFIG_FILENAMES);
                let has_task_includes = has_task_includes(dir);
                if has_config || has_task_includes {
                    // Apply context filtering if provided
                    if let Some(ctx) = ctx {
                        let rel_path = dir
                            .strip_prefix(root)
                            .ok()
                            .and_then(|p| p.to_str())
                            .unwrap_or("");
                        if ctx.should_load_subdir(rel_path, root.to_str().unwrap_or("")) {
                            subdirs.push(dir.to_path_buf());
                        }
                    } else {
                        subdirs.push(dir.to_path_buf());
                    }
                }
            }
        }
    } else {
        // Fall back to WalkDir for non-gitignore-aware walking
        for entry in WalkDir::new(root)
            .min_depth(1)
            .max_depth(max_depth)
            .into_iter()
            .filter_entry(|e| {
                // Skip hidden directories and excluded patterns
                let name = e.file_name().to_string_lossy();
                !name.starts_with('.') && !excluded_dirs.contains(&name.as_ref())
            })
        {
            let entry = entry?;
            if entry.file_type().is_dir() {
                let dir = entry.path();
                // Check if this directory has a mise config file
                let has_config = has_config_file_with_filenames(dir, &DEFAULT_CONFIG_FILENAMES);
                let has_task_includes = has_task_includes(dir);
                if has_config || has_task_includes {
                    // Apply context filtering if provided
                    if let Some(ctx) = ctx {
                        let rel_path = dir
                            .strip_prefix(root)
                            .ok()
                            .and_then(|p| p.to_str())
                            .unwrap_or("");
                        if ctx.should_load_subdir(rel_path, root.to_str().unwrap_or("")) {
                            subdirs.push(dir.to_path_buf());
                        }
                    } else {
                        subdirs.push(dir.to_path_buf());
                    }
                }
            }
        }
    }

    Ok(subdirs)
}

/// Deliberately not inside the `#[cfg(unix)]` module above: `first_config_file` only inspects
/// path components, so it behaves the same everywhere and is worth compiling on Windows too.
#[cfg(all(test, unix))]
mod follow_links_tests {
    use std::os::unix::fs::symlink;

    use super::follow_links;

    #[test]
    fn links_are_followed_from_where_they_really_are() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("repo/deep/er")).unwrap();
        // a chain that only leaves the repository on its second link
        symlink("../hop/inner", root.join("repo/deep/chain")).unwrap();
        symlink("../outside", root.join("repo/hop")).unwrap();
        assert_eq!(
            follow_links(&root.join("repo/deep/chain")),
            root.join("outside/inner")
        );
        // `..` is relative to where an earlier link lands, not to its name
        symlink("deep/er", root.join("repo/short")).unwrap();
        symlink("../../there", root.join("repo/deep/er/back")).unwrap();
        assert_eq!(
            follow_links(&root.join("repo/short/back")),
            root.join("repo/there")
        );
        symlink("loop", root.join("repo/loop")).unwrap();
        assert!(follow_links(&root.join("repo/loop/c")).starts_with(root.join("repo")));
    }
}

#[cfg(test)]
mod sparse_checkout_tests {
    use super::*;

    /// Git lists files with `/`, and the patterns are paths, which Windows
    /// writes with `\`.
    #[test]
    fn config_roots_match_the_paths_git_lists() {
        let patterns = [["apps", "web"], ["packages", "*"]].map(PathBuf::from_iter);
        let filenames = ["mise.toml", ".config/mise/config.toml"].map(String::from);
        for (skipped, root) in [
            ("apps/web/mise.toml", Some("apps/web")),
            ("packages/a/.config/mise/config.toml", Some("packages/a")),
            ("mise.toml", Some("")),
            ("apps/other/mise.toml", None),
            ("packages/a/src/mise.toml", None),
        ] {
            let skipped = [PathBuf::from(skipped)];
            assert_eq!(
                config_root_of_skipped_file(&patterns, &filenames, &skipped),
                root.map(PathBuf::from),
                "{skipped:?}"
            );
        }
    }
}

#[cfg(all(test, unix))]
mod task_include_location_tests {
    use super::*;

    #[test]
    fn a_walk_that_runs_out_is_not_a_complete_answer() {
        let dir = tempfile::tempdir().unwrap();
        let tasks = dir.path().join("tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        for name in ["a", "b", "c"] {
            std::fs::write(tasks.join(name), "").unwrap();
        }
        let target = dir.path().join("omitted");
        std::os::unix::fs::symlink(&target, tasks.join("link")).unwrap();
        // Task loading does not look here, so it does not count.
        std::fs::create_dir_all(tasks.join(".git/objects")).unwrap();

        assert_eq!(task_include_locations(&tasks, 3), None);
        assert!(
            task_include_locations(&tasks, 4)
                .unwrap()
                .contains(&follow_links(&target))
        );
    }
}

#[cfg(all(test, windows))]
mod task_include_share_tests {
    use super::*;
    use std::os::windows::fs::symlink_dir;

    #[test]
    fn a_link_to_a_share_in_a_folder_that_a_glob_matches_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for folder in ["custom/linked", "custom/local", "other/local"] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
            std::fs::write(dir.join(folder).join("a.toml"), "").unwrap();
        }
        let share = r"\\mise-test.invalid\share";
        if symlink_dir(share, dir.join("custom/linked/remote")).is_err() {
            return; // this account may not create symlinks
        }
        let reaches =
            |include: &str| task_include_reaches_network_share(dir, include, &dir.join(include));
        // The glob itself does not open the link; the walk of what it matches would.
        assert!(!task_glob_reaches_network_share(dir, "custom/*"));
        assert!(reaches("custom/*"));
        assert!(reaches("custom/linked"));
        assert!(!reaches("custom/lo*"));
        assert!(!reaches("other/*"));
        assert!(!reaches("other"));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_has_mise_config_with_glob_filenames() -> Result<()> {
        let tmp = TempDir::new()?;
        for pattern in [
            ".config/mise/conf.d/*.toml",
            ".mise/conf.d/*.toml",
            "mise/conf.d/*.toml",
        ] {
            let confd = tmp.path().join(pattern.trim_end_matches("/*.toml"));
            fs::create_dir_all(&confd)?;
            fs::write(confd.join("tools.toml"), "[tools]\n")?;

            assert!(has_mise_config_with_filenames(
                tmp.path(),
                &[pattern.to_string()]
            ));
        }

        Ok(())
    }
}

#[cfg(all(test, unix))]
mod created_task_root_tests {
    use super::*;

    #[test]
    fn a_glob_match_has_to_look_like_a_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for dir in [
            "s/web",
            "s/.git",
            "s/media/video",
            "s/shared/db",
            "listed/sub",
            // a folder of projects with tasks of its own is a project too
            "s/shared/mise-tasks",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let patterns = ["s/*/", "s/media/*", "s/shared/d*", "listed", "listed/*"].map(String::from);
        let dirs = expand_config_root_dirs(&root, &patterns, None).unwrap();
        let roots = config_roots_that_take_created_tasks(&root, &patterns, &dirs)
            .iter()
            .map(|dir| dir.strip_prefix(&root).unwrap().to_path_buf())
            .sorted()
            .collect_vec();
        assert_eq!(
            roots,
            [
                "listed",
                "listed/sub",
                "s/media/video",
                "s/shared",
                "s/shared/db",
                "s/web"
            ]
            .map(PathBuf::from)
        );
    }
}
