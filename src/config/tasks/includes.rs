use crate::config::config_file::ConfigFile;
use crate::config::config_file::config_root::is_link;
use crate::config::settings::{Settings, SettingsExt};
use crate::file::display_path;
use crate::remote_source::RemoteSource;
use crate::task::Task;
use crate::task::task_file_providers::{
    OCI_INCLUDE_PREFIX, TaskFileArtifact, TaskFileProvidersBuilder, ZIP_INCLUDE_PREFIX,
    validate_remote_git_path,
};
use crate::tera::{contains_template_syntax, render_str};
use crate::{dirs, env, file};
use dashmap::DashMap;
use indexmap::{IndexMap, IndexSet};
use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail, err};
use path_absolutize::Absolutize;
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::LazyLock as Lazy;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::OnceCell;
use walkdir::WalkDir;

use super::definitions::{
    ResolvedTaskConfig, TaskConfigEntries, TaskDefinitions, cascade_through_root,
    cascaded_task_config_for_dir, resolve_task_template,
};
use super::include_glob::{
    expand_bounded_task_include, expand_task_include, is_glob_pattern,
    task_glob_reaches_network_share,
};
use super::trust::{
    note_remote_include_skipped, path_is_spelled_in_dir, record_safe_mode_skip,
    safe_mode_task_include_bounds, skip_task_file_outside, task_include_needs_trust,
    trust_check_task_include,
};
use super::{RenderedTaskCache, TaskFileLoad, load_task_file, rendered_task_cache_key};
use crate::config::discovery::is_conf_d_folder_file;
use crate::config::filenames::TOML_CONFIG_MATCHERS;
use crate::config::global_config::{
    global_config_files, is_global_config, override_config_files, system_config_files,
};
use crate::config::trust::{skip_untrusted_path_because, untrusted_reason};
use crate::config::windows_share::{contacts_no_other_share, leads_to_network_share};
use crate::config::{Config, ConfigMap, configs_at_root};

type RemoteTaskIncludeKey = (String, Option<String>);

type RemoteTaskIncludeArtifacts = DashMap<RemoteTaskIncludeKey, Arc<OnceCell<TaskFileArtifact>>>;

static REMOTE_TASK_INCLUDE_ARTIFACTS: Lazy<RemoteTaskIncludeArtifacts> = Lazy::new(DashMap::new);

pub(crate) fn take_remote_task_include_artifacts() -> Vec<Arc<OnceCell<TaskFileArtifact>>> {
    let keys = REMOTE_TASK_INCLUDE_ARTIFACTS
        .iter()
        .map(|entry| entry.key().clone())
        .collect_vec();
    keys.into_iter()
        .filter_map(|key| {
            REMOTE_TASK_INCLUDE_ARTIFACTS
                .remove(&key)
                .map(|(_, artifact)| artifact)
        })
        .collect()
}

pub(crate) fn default_task_includes() -> Vec<String> {
    vec![
        "mise-tasks".to_string(),
        ".mise-tasks".to_string(),
        ".mise/tasks".to_string(),
        ".config/mise/tasks".to_string(),
        "mise/tasks".to_string(),
    ]
}

/// The default task directories of the user-global scope.
///
/// With a global config file, these are the default task directories at
/// `MISE_GLOBAL_CONFIG_ROOT` plus `$MISE_CONFIG_DIR/tasks`, which
/// `.config/mise/tasks` covers only when the config directory is the default
/// `~/.config/mise`. Without one, only `$MISE_CONFIG_DIR/tasks` is global: the
/// other directories at that root belong to the local walk, which applies the
/// `task_config` of a config there such as `~/mise.toml`.
pub(super) fn user_global_task_includes(has_config: bool) -> Vec<String> {
    user_global_task_includes_in(
        has_config,
        env::MISE_GLOBAL_CONFIG_ROOT.as_path(),
        &dirs::CONFIG.join("tasks"),
    )
}

fn user_global_task_includes_in(
    has_config: bool,
    global_root: &Path,
    global_tasks: &Path,
) -> Vec<String> {
    // The path is a literal directory, so escape any glob metacharacters in it.
    let global_include = glob::Pattern::escape(&global_tasks.to_string_lossy());
    if !has_config {
        return vec![global_include];
    }
    let mut includes = default_task_includes();
    if global_tasks != global_root.join(".config/mise/tasks") {
        includes.push(global_include);
    }
    includes
}

/// Whether `task_dir` is one of the default task directories at `MISE_GLOBAL_CONFIG_ROOT` that the
/// user-global scope loads its tasks from, by the rule of [`user_global_task_includes`]: with a
/// global config file, `~/mise-tasks` and the rest hold global tasks.
pub(super) fn is_user_global_task_dir(task_dir: &Path) -> bool {
    let has_config = global_config_files().iter().any(|path| path.is_file());
    user_global_task_includes(has_config)
        .iter()
        .map(Path::new)
        .filter(|include| include.is_relative())
        .any(|include| {
            path_is_spelled_in_dir(task_dir, &env::MISE_GLOBAL_CONFIG_ROOT.join(include))
        })
}

pub(super) struct LoadTaskIncludesOptions<'a> {
    pub(super) monorepo_cf: Option<&'a Arc<dyn ConfigFile>>,
    pub(super) require_trust: bool,
    pub(super) rendered_file_tasks: Option<&'a mut RenderedTaskCache>,
    pub(super) excludes: &'a [PathBuf],
    /// See [`safe_mode_task_include_bounds`].
    pub(super) bounds: Option<&'a [PathBuf]>,
    /// Whether the user's own config reached these files: global or system config's
    /// includes, or a global task directory. Set before the tasks render, so they render as
    /// the user's own tasks (see `Task::is_operators`).
    pub(super) global: bool,
}

/// Whether task discovery skips `path`: it is under `excludes` or the `task.disable_paths` setting.
/// `bounds` are those of the include that reached it (see [`safe_mode_task_include_bounds`]).
pub fn is_task_path_excluded(
    path: &Path,
    excludes: &[PathBuf],
    bounds: Option<&[PathBuf]>,
) -> bool {
    Settings::get()
        .task
        .disable_paths
        .iter()
        .chain(excludes)
        .any(|exclude| task_path_is_below(path, exclude, bounds))
}

/// Whether `path` is `exclude` or below it, as written or with links followed. In safe mode they
/// are compared only as written where following one would contact a network share: `path` when
/// a project's include reached it, and `exclude` unless it is on the share that `path` is on.
fn task_path_is_below(path: &Path, exclude: &Path, bounds: Option<&[PathBuf]>) -> bool {
    if file::path_stays_within(path, exclude) {
        return true;
    }
    (!Settings::safe_mode() || may_follow_to_compare(path, exclude, bounds))
        && file::path_starts_with_resolved(path, exclude)
}

pub(super) fn may_follow_to_compare(
    path: &Path,
    exclude: &Path,
    bounds: Option<&[PathBuf]>,
) -> bool {
    !(bounds.is_some() && leads_to_network_share(path)) && contacts_no_other_share(exclude, path)
}

/// [`is_task_path_excluded`] by the paths as written, without following links, so that whatever
/// is below such a path is excluded as well. A `..` behind the exclude can lead out of it, as in
/// `vendor/../shared`, and such a path is not below it.
pub(super) fn is_task_path_excluded_as_written(path: &Path, excludes: &[PathBuf]) -> bool {
    Settings::get()
        .task
        .disable_paths
        .iter()
        .chain(excludes)
        .any(|exclude| file::path_stays_within(path, exclude))
}

/// Most entries one task directory walk may visit. Links are followed, and links
/// that keep leading forward into the same directories (or one into `/sys`)
/// give a small checkout an exponential number of paths, which walkdir's loop
/// check never sees because no link leads back to its own parent.
pub(crate) const TASK_DIR_ENTRY_LIMIT: usize = 100_000;

pub(super) fn collect_task_files(root: &Path, excludes: &[PathBuf]) -> Result<Vec<PathBuf>> {
    collect_task_files_within(root, excludes, None)
}

/// [`collect_task_files`] that does not follow a link below `root` to a directory outside
/// `bounds` (see [`safe_mode_task_include_bounds`]): safe mode would skip every file in it, and
/// walking it first can take long or fail on a folder that is not the project's. The caller
/// checks `root` itself.
pub(crate) fn collect_task_files_within(
    root: &Path,
    excludes: &[PathBuf],
    bounds: Option<&[PathBuf]>,
) -> Result<Vec<PathBuf>> {
    collect_task_files_with_limit(root, excludes, bounds, TASK_DIR_ENTRY_LIMIT)
}

/// Whether the task directory walk leaves out `path`, an entry below its root, and everything
/// below it: a hidden entry, one under `excludes`, or a link to a directory outside `bounds`.
/// `is_symlinked_dir` says `path` is a link that resolves to a directory.
pub(crate) fn task_walk_skips_entry(
    path: &Path,
    is_symlinked_dir: bool,
    excludes: &[PathBuf],
    bounds: Option<&[PathBuf]>,
) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with('.'))
        || excludes
            .iter()
            .any(|exclude| task_path_is_below(path, exclude, bounds))
        // Only a link leaves the directory it is in: below a directory that stays inside the
        // bounds, anything else does too.
        || (is_symlinked_dir && skip_task_file_outside(path, bounds))
}

fn collect_task_files_with_limit(
    root: &Path,
    excludes: &[PathBuf],
    bounds: Option<&[PathBuf]>,
    limit: usize,
) -> Result<Vec<PathBuf>> {
    if bounds.is_some() {
        return collect_bounded_task_files(root, excludes, bounds, limit);
    }
    let walk = WalkDir::new(root)
        .follow_links(true)
        .into_iter()
        // skip hidden directories (if the root is hidden that's ok)
        .filter_entry(|entry| {
            entry.path() == root
                || !task_walk_skips_entry(
                    entry.path(),
                    entry.path_is_symlink() && entry.file_type().is_dir(),
                    excludes,
                    bounds,
                )
        });
    let mut files = vec![];
    for (visited, entry) in walk.enumerate() {
        if visited >= limit {
            bail!(
                "task directory {} has more than {limit} entries; check it for symlinks that reach the same directories many times",
                display_path(root)
            );
        }
        match entry {
            Ok(entry) if entry.file_type().is_file() => files.push(entry.path().to_path_buf()),
            Ok(_) => {}
            Err(err)
                if err
                    .io_error()
                    .is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound) =>
            {
                debug!("skipping missing task entry: {err}");
            }
            // Losing nothing by skipping: walkdir reports this only when a link resolves to a
            // directory already on the walk stack, so everything under it has been visited
            // through the real path. A permission or I/O error is not like that -- a whole
            // subtree goes unseen -- so those stay fatal. One `mise-tasks/current -> mise-tasks`
            // used to fail every task command, including tasks defined in `mise.toml` that
            // involve no file at all.
            Err(err) if err.loop_ancestor().is_some() => {
                debug!("skipping task path that links back into itself: {err}");
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(files)
}

/// [`collect_task_files_with_limit`] for safe mode. `WalkDir` looks at where a link leads before
/// it asks whether to skip it, which for a link to a network share already contacts the server.
/// This walks without following links, and follows each one itself once it knows it may.
fn collect_bounded_task_files(
    root: &Path,
    excludes: &[PathBuf],
    bounds: Option<&[PathBuf]>,
    limit: usize,
) -> Result<Vec<PathBuf>> {
    let mut files = vec![];
    let mut visited = 0;
    // `root`, then every link to a directory
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let mut walk = WalkDir::new(&dir).into_iter().filter_entry(|entry| {
            entry.depth() == 0 || !task_walk_skips_entry(entry.path(), false, excludes, bounds)
        });
        while let Some(entry) = walk.next() {
            if visited >= limit {
                bail!(
                    "task directory {} has more than {limit} entries; check it for symlinks that reach the same directories many times",
                    display_path(root)
                );
            }
            visited += 1;
            let entry = match entry {
                Ok(entry) => entry,
                Err(err)
                    if err
                        .io_error()
                        .is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound) =>
                {
                    debug!("skipping missing task entry: {err}");
                    continue;
                }
                Err(err) => return Err(err.into()),
            };
            let path = entry.path();
            if entry.depth() == 0 || !is_link(path) {
                if entry.file_type().is_file() {
                    files.push(path.to_path_buf());
                }
                continue;
            }
            if entry.file_type().is_dir() {
                // a junction that is taken for a plain folder
                walk.skip_current_dir();
            }
            if leads_to_network_share(path) {
                skip_task_file_outside(path, bounds);
                continue;
            }
            let meta = match path.metadata() {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    debug!("skipping missing task entry {}: {err}", display_path(path));
                    continue;
                }
                Err(err) => {
                    return Err(err)
                        .wrap_err_with(|| format!("failed to read {}", display_path(path)));
                }
            };
            if meta.is_file() {
                files.push(path.to_path_buf());
            } else if meta.is_dir() && !skip_task_file_outside(path, bounds) {
                // As in the walk above, a link back to a directory the path to it goes through
                // hides nothing.
                let resolved = path.canonicalize()?;
                let loops = path
                    .ancestors()
                    .skip(1)
                    .take_while(|dir| dir.starts_with(root))
                    .any(|dir| dir.canonicalize().is_ok_and(|dir| dir == resolved));
                if loops {
                    debug!(
                        "skipping task path that links back into itself: {}",
                        display_path(path)
                    );
                } else {
                    dirs.push(path.to_path_buf());
                }
            }
        }
    }
    Ok(files)
}

/// A file that a task include selects, with what it needs before it loads.
pub(super) struct TaskIncludeFile {
    pub(super) path: PathBuf,
    require_trust: bool,
}

impl TaskIncludeFile {
    /// See [`task_include_needs_trust`]. Decided as the file is about to load, so a file
    /// over the size limit fails no sooner than it would load.
    pub(super) fn needs_trust(&self) -> Result<bool> {
        task_include_needs_trust(&self.path, self.require_trust)
    }

    /// Whether the file may load. An untrusted one fails, unless this command skips untrusted
    /// config ([`skip_untrusted_configs`]): then it is skipped like a config file, and the
    /// tasks of the trusted files still load.
    fn trust_check(&self) -> Result<bool> {
        let Err(err) = trust_check_task_include(&self.path, self.require_trust) else {
            return Ok(true);
        };
        let skipped =
            untrusted_reason(&err).is_some_and(|why| skip_untrusted_path_because(&self.path, why));
        if skipped { Ok(false) } else { Err(err) }
    }
}

/// The files of one task include path, in the order they load.
struct TaskIncludeFiles {
    toml_files: Vec<TaskIncludeFile>,
    scripts: Vec<TaskIncludeFile>,
}

/// The TOML task files and the scripts that the include path `root` selects: `root` itself if
/// it is a TOML file, or the TOML files and executables below it if it is a directory. Nothing
/// that `excludes` or `task.disable_paths` excludes, that resolves outside `bounds`, that is
/// below a hidden directory, or that is named like a mise config. `require_trust` is the
/// include plan's (see [`TaskIncludePlan`]); each file's own decision also counts the size
/// limit and global task directories, which vouch for themselves.
fn select_task_include_files(
    root: &Path,
    excludes: &[PathBuf],
    bounds: Option<&[PathBuf]>,
    require_trust: bool,
) -> Result<TaskIncludeFiles> {
    let include_file = |path: PathBuf| TaskIncludeFile {
        path,
        require_trust,
    };
    let (toml_files, scripts): (Vec<_>, Vec<_>) =
        list_task_include_files(root, excludes, bounds, TASK_DIR_ENTRY_LIMIT, |_| true)?
            .into_iter()
            .partition(|p| is_task_toml(p));
    Ok(TaskIncludeFiles {
        toml_files: toml_files.into_iter().map(include_file).collect(),
        scripts: scripts.into_iter().map(include_file).collect(),
    })
}

/// The TOML task files of [`select_task_include_files`], with no script opened to see whether
/// it is one. The walk visits at most `limit` entries and fails where discovery's would.
pub(super) fn select_task_include_toml_files(
    root: &Path,
    excludes: &[PathBuf],
    bounds: Option<&[PathBuf]>,
    require_trust: bool,
    limit: usize,
) -> Result<Vec<TaskIncludeFile>> {
    Ok(
        list_task_include_files(root, excludes, bounds, limit, is_task_toml)?
            .into_iter()
            .map(|path| TaskIncludeFile {
                path,
                require_trust,
            })
            .collect(),
    )
}

/// Whether [`select_task_include_files`] lists `path`, an absolute path, among the scripts of
/// the include path `root`. Only `path` and the directories it is in are looked at, so no other
/// file in the directory is read: a large one is not walked, and on Windows no other file is
/// opened to look for a shebang. `path` is judged by the walk's own filters, so it counts only
/// where the walk would reach it.
pub(super) fn task_include_selects_script(
    root: &Path,
    path: &Path,
    excludes: &[PathBuf],
    bounds: Option<&[PathBuf]>,
) -> bool {
    if is_task_path_excluded(root, excludes, bounds)
        || skip_task_file_outside(root, bounds)
        || !root.is_dir()
        || is_task_toml(path)
    {
        return false;
    }
    let Ok(relative) = root.absolutize().map_err(|_| ()).and_then(|root| {
        path.strip_prefix(root)
            .map(Path::to_path_buf)
            .map_err(|_| ())
    }) else {
        return false;
    };
    let Ok(root_dir) = root.canonicalize() else {
        return false;
    };
    let excludes = task_include_dir_excludes(excludes);
    let components = relative.components().collect::<Vec<_>>();
    let mut entry = root.to_path_buf();
    let mut dirs = vec![root_dir];
    for (i, component) in components.iter().enumerate() {
        let Component::Normal(name) = component else {
            return false;
        };
        entry.push(name);
        let is_dir = i + 1 < components.len();
        let is_link = is_link(&entry);
        if task_walk_skips_entry(&entry, is_link && is_dir, &excludes, bounds) {
            return false;
        }
        if is_dir {
            // The walk does not descend a link back into a directory it is already in.
            let Ok(dir) = entry.canonicalize() else {
                return false;
            };
            if dirs.contains(&dir) {
                return false;
            }
            dirs.push(dir);
        }
    }
    // Whether it is a file is asked last: in safe mode a link to a network share is not to be
    // followed.
    !components.is_empty()
        && !skip_task_file_outside(&entry, bounds)
        && entry.is_file()
        && task_include_file_kept(root, &entry, bounds)
}

fn is_task_toml(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "toml")
}

/// `excludes` and the `task.disable_paths` setting, which a task directory walk skips.
fn task_include_dir_excludes(excludes: &[PathBuf]) -> Vec<PathBuf> {
    Settings::get()
        .task
        .disable_paths
        .iter()
        .chain(excludes)
        .cloned()
        .collect()
}

/// Whether a file the walk of the task include directory `root` found is a task file: one that
/// resolves inside `bounds`, and a TOML file not named like a mise config or an executable.
fn task_include_file_kept(root: &Path, path: &Path, bounds: Option<&[PathBuf]>) -> bool {
    // Where a file resolves is checked first: on Windows, `is_executable` opens a file with no
    // known extension to look for a shebang, and one outside the project is not to be read.
    !skip_task_file_outside(path, bounds)
        && match is_task_toml(path) {
            true => !is_mise_config_file_in_task_include(root, path),
            false => file::is_executable(path),
        }
}

/// The files [`select_task_include_files`] selects, in load order, of those `wanted` keeps.
/// `wanted` is asked first, so a file it drops is never opened. A directory walk visits at most
/// `limit` entries, [`TASK_DIR_ENTRY_LIMIT`] outside tests.
fn list_task_include_files(
    root: &Path,
    excludes: &[PathBuf],
    bounds: Option<&[PathBuf]>,
    limit: usize,
    wanted: impl Fn(&Path) -> bool,
) -> Result<Vec<PathBuf>> {
    if is_task_path_excluded(root, excludes, bounds) || skip_task_file_outside(root, bounds) {
        return Ok(vec![]);
    }
    if root.is_file() && is_task_toml(root) {
        return Ok(vec![root.to_path_buf()]);
    }
    if !root.is_dir() {
        return Ok(vec![]);
    }
    Ok(
        collect_task_files_with_limit(root, &task_include_dir_excludes(excludes), bounds, limit)?
            .into_iter()
            .filter(|p| wanted(p) && task_include_file_kept(root, p, bounds))
            .collect(),
    )
}

/// Inspect only local files selected by discovery, without rendering any tasks.
pub(crate) fn local_task_packages_for_dir(dir: &Path, files: &ConfigMap) -> Result<bool> {
    let (mut roots, bounds, uses_defaults) = task_includes_bounds_and_defaults_for_dir(dir, files)?;
    let global_tasks = dirs::CONFIG.join("tasks");
    if uses_defaults
        && dir == env::MISE_GLOBAL_CONFIG_ROOT.as_path()
        && !roots.contains(&global_tasks)
    {
        roots.push(global_tasks);
    }
    let excludes = task_excludes_for_dir(dir, files)?;
    local_task_packages_in_roots(&roots, &excludes, bounds.as_deref())
}

/// Inspect global, system, and override task scopes for local package
/// declarations, including `$MISE_CONFIG_DIR/tasks` when no global config file
/// exists. Follows the same scope precedence, conf.d folder root splitting, and
/// `task_config` cascade rules as global task loading.
pub(crate) fn local_global_task_packages(files: &ConfigMap) -> Result<bool> {
    local_global_task_packages_in(
        files,
        env::MISE_GLOBAL_CONFIG_ROOT.as_path(),
        &global_config_files(),
        &system_config_files(),
        &override_config_files(),
        &dirs::CONFIG.join("tasks"),
    )
}

fn local_global_task_packages_in(
    files: &ConfigMap,
    global_root: &Path,
    user_global_paths: &IndexSet<PathBuf>,
    system_paths: &IndexSet<PathBuf>,
    override_paths: &IndexSet<PathBuf>,
    global_tasks: &Path,
) -> Result<bool> {
    let tiers = [
        (
            vec![(true, user_global_paths), (false, system_paths)],
            false,
        ),
        (vec![(false, override_paths)], true),
    ];
    for (scopes, no_default_includes) in tiers {
        let mut seen_configs = BTreeSet::new();
        for (user_scope, config_paths) in scopes {
            let configs = config_paths
                .iter()
                .rev()
                .filter_map(|path| {
                    files.get(path).or_else(|| {
                        let path = file::desymlink_path(path);
                        files
                            .iter()
                            .find(|(loaded, _)| file::desymlink_path(loaded) == path)
                            .map(|(_, cf)| cf)
                    })
                })
                .filter(|cf| seen_configs.insert(file::desymlink_path(cf.get_path())))
                .collect::<Vec<_>>();
            let default_includes = if user_scope {
                Some(user_global_task_includes_in(
                    !configs.is_empty(),
                    global_root,
                    global_tasks,
                ))
            } else if configs.is_empty() {
                continue;
            } else {
                no_default_includes.then(Vec::new)
            };
            if local_task_packages_for_scoped_configs(global_root, configs, default_includes)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn local_task_packages_for_scoped_configs(
    dir: &Path,
    configs: Vec<&Arc<dyn ConfigFile>>,
    mut default_includes: Option<Vec<String>>,
) -> Result<bool> {
    let mut by_root: IndexMap<PathBuf, Vec<&Arc<dyn ConfigFile>>> = IndexMap::new();
    by_root.insert(dir.to_path_buf(), vec![]);
    for cf in configs {
        let root = if is_conf_d_folder_file(cf.get_path()) {
            cf.config_root()
        } else {
            dir.to_path_buf()
        };
        by_root.entry(root).or_default().push(cf);
    }
    let mut folder_cascaded_task_config = None;
    cascade_through_root(
        &mut folder_cascaded_task_config,
        dir,
        &by_root[dir],
        TaskConfigEntries::Rendered,
    )?;
    if let Some(tc) = &mut folder_cascaded_task_config {
        tc.task_config.includes = None;
    }
    for (i, (root, root_configs)) in by_root.into_iter().enumerate() {
        let root_default_includes = default_includes.take();
        let cascaded = if i == 0
            || root_configs.iter().find_map(|cf| cf.task_config().cascade) == Some(false)
        {
            None
        } else {
            folder_cascaded_task_config.as_ref()
        };
        let (includes, resolve_dir) = root_configs
            .iter()
            .find_map(|cf| match cf.task_config_includes() {
                Ok(Some(includes)) => Some(Ok((includes, cf.config_root()))),
                Ok(None) => None,
                Err(err) => Some(Err(err)),
            })
            .transpose()?
            .unwrap_or_else(|| {
                (
                    root_default_includes.unwrap_or_else(default_task_includes),
                    root.clone(),
                )
            });
        let (excludes, excludes_root) = root_configs
            .iter()
            .find_map(|cf| match cf.task_config_excludes() {
                Ok(Some(excludes)) => Some(Ok((excludes, cf.config_root()))),
                Ok(None) => None,
                Err(err) => Some(Err(err)),
            })
            .transpose()?
            .or_else(|| {
                cascaded.and_then(|tc| {
                    tc.task_config
                        .excludes
                        .clone()
                        .map(|excludes| (excludes, tc.excludes_root.clone()))
                })
            })
            .unwrap_or_default();
        let excludes = resolve_task_excludes(&excludes_root, &excludes, true);
        let expanded: Vec<PathBuf> = includes
            .into_iter()
            .filter(|p| !is_remote_task_include(p))
            .flat_map(|p| expand_bounded_task_include(&resolve_dir, &p, &excludes, None))
            .filter(|p| !is_task_path_excluded(p, &excludes, None))
            .unique()
            .collect();
        if local_task_packages_in_roots(&expanded, &excludes, None)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn local_task_packages_in_roots(
    roots: &[PathBuf],
    excludes: &[PathBuf],
    bounds: Option<&[PathBuf]>,
) -> Result<bool> {
    for root in roots {
        for path in list_task_include_files(root, excludes, bounds, TASK_DIR_ENTRY_LIMIT, |_| true)?
        {
            if crate::task::file_may_declare_packages(&path, &file::read_config_to_string(&path)?) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) async fn load_tasks_includes(
    config: &Arc<Config>,
    root: &Path,
    config_root: &Path,
    task_config: &ResolvedTaskConfig,
    templates: &TaskDefinitions,
    options: LoadTaskIncludesOptions<'_>,
) -> Result<Vec<Task>> {
    let LoadTaskIncludesOptions {
        monorepo_cf,
        require_trust,
        mut rendered_file_tasks,
        excludes,
        bounds,
        global,
    } = options;
    let TaskIncludeFiles {
        toml_files,
        scripts,
    } = select_task_include_files(root, excludes, bounds, require_trust)?;
    let mut tasks = vec![];
    for toml_file in toml_files {
        if !toml_file.trust_check()? {
            continue;
        }
        tasks.extend(
            load_task_file(
                config,
                &toml_file.path,
                config_root,
                task_config,
                templates,
                TaskFileLoad {
                    monorepo_cf,
                    rendered_file_tasks: rendered_file_tasks.as_deref_mut(),
                    global,
                },
            )
            .await?,
        );
    }
    let root = Arc::new(root.to_path_buf());
    let config_root = Arc::new(config_root.to_path_buf());
    for script in scripts {
        let root = root.clone();
        let config_root = config_root.clone();
        let config = config.clone();
        if !script.trust_check()? {
            continue;
        }
        let path = script.path;
        let mut task =
            Task::from_path_unrendered_with_cf(&path, &root, &config_root, monorepo_cf.cloned())?;
        if templates.skip_filtered_task(&task) {
            continue;
        }
        if let Err(err) = resolve_task_template(&mut task, templates) {
            if monorepo_cf.is_some() {
                warn!(
                    "Failed to resolve task {} in {}: {err:#}. Task will not be available.",
                    task.name,
                    display_path(&path)
                );
                continue;
            } else {
                return Err(err);
            }
        }
        task.global = global;
        let cache_key = rendered_task_cache_key(&task);
        if let Some(cached) = rendered_file_tasks
            .as_deref()
            .and_then(|cache| cache.get(&cache_key))
        {
            tasks.push(cached.clone());
            continue;
        }
        if task.shell.is_none() {
            task.shell = task_config.shell.clone();
        }
        if let Err(err) = task.render(&config, &config_root).await {
            if monorepo_cf.is_some() {
                warn!(
                    "Failed to render task {} in {}: {err:#}. Task will not be available.",
                    task.name,
                    display_path(&path)
                );
                continue;
            } else {
                return Err(err);
            }
        }
        if task.dir.is_none()
            && let Some(ref dir) = task_config.dir
        {
            task.dir = Some(if contains_template_syntax(dir) {
                let mut tera = crate::tera::get_tera(Some(config_root.as_ref()));
                let tera_ctx = task.tera_ctx(&config).await?;
                // A broken template stays raw so `Task::dir` reports it for this task only.
                match render_str(&mut tera, dir, &tera_ctx) {
                    Ok(rendered) => {
                        task.dir_rendered = true;
                        // kept for a `[tasks.<name>]` block that sets `mise_env`
                        task.set_raw_dir(Some(dir.as_str().into()));
                        rendered
                    }
                    Err(err) => {
                        debug!("failed to render task_config dir {dir:?}: {err:#}");
                        dir.clone()
                    }
                }
            } else {
                dir.clone()
            });
        }
        if let Some(cache) = rendered_file_tasks.as_deref_mut() {
            cache.insert(cache_key, task.clone());
        }
        tasks.push(task);
    }
    Ok(tasks)
}

pub(crate) fn is_mise_config_file_in_task_include(root: &Path, path: &Path) -> bool {
    let Ok(relative_path) = path.strip_prefix(root) else {
        return false;
    };
    let relative_path = relative_path.to_string_lossy().replace('\\', "/");
    let file_name = path
        .file_name()
        .map(|file_name| file_name.to_string_lossy().replace('\\', "/"));
    TOML_CONFIG_MATCHERS.iter().any(|matcher| {
        matcher.is_match(&relative_path) || file_name.as_ref().is_some_and(|f| matcher.is_match(f))
    })
}

pub(super) static SKIP_REMOTE_TASK_INCLUDES: AtomicBool = AtomicBool::new(false);

pub(super) static CACHED_REMOTE_TASK_INCLUDES: AtomicBool = AtomicBool::new(false);

/// Makes task loading skip, from now on in this process, the includes it would fetch from a
/// remote source. For a command that reads only the project's own files, such as
/// `mise status`.
pub fn skip_remote_task_includes() {
    SKIP_REMOTE_TASK_INCLUDES.store(true, Ordering::Relaxed);
}

/// Makes task loading read, from now on in this process, only the cached copy of each
/// include it would fetch from a remote source, and skip one that has none. For a command
/// that makes no network requests but must see the tasks a run would, such as
/// `mise lock --check`.
pub fn use_cached_remote_task_includes() {
    CACHED_REMOTE_TASK_INCLUDES.store(true, Ordering::Relaxed);
}

/// The cached copy of a remote task include. There is none with `task.remote_no_cache`,
/// since a run then fetches a fresh one and never reads what an earlier run cached.
pub(super) fn cached_remote_task_include(include: &str) -> Option<TaskFileArtifact> {
    if Settings::get().task.remote_no_cache.unwrap_or(false) {
        return None;
    }
    TaskFileProvidersBuilder::new()
        .with_cache(true)
        .build()
        .get_provider(include)?
        .cached_path(include)
        .map(TaskFileArtifact::persistent)
}

/// Includes that are fetched from a remote source instead of read from disk.
pub(crate) fn is_remote_task_include(include: &str) -> bool {
    include.starts_with("git::")
        || include.starts_with(OCI_INCLUDE_PREFIX)
        || include.starts_with(ZIP_INCLUDE_PREFIX)
}

pub(super) async fn resolve_oci_url_to_path(oci_url: &str) -> Result<TaskFileArtifact> {
    let no_cache = Settings::get().task.remote_no_cache.unwrap_or(false);
    let providers = TaskFileProvidersBuilder::new()
        .with_cache(!no_cache)
        .build();
    let provider = providers
        .get_provider(oci_url)
        .ok_or_else(|| err!("No provider found for OCI URL: {}", oci_url))?;
    if !no_cache {
        return provider.get_local_artifact(oci_url).await;
    }
    // Pull a given artifact once per run, even when several configs include it.
    let pulled = REMOTE_TASK_INCLUDE_ARTIFACTS
        .entry((oci_url.to_string(), None))
        .or_insert_with(|| Arc::new(OnceCell::new()))
        .clone();
    Ok(pulled
        .get_or_try_init(|| provider.get_local_artifact(oci_url))
        .await?
        .clone())
}

pub(super) async fn resolve_git_url_to_path(git_url: &str) -> Result<TaskFileArtifact> {
    let no_cache = Settings::get().task.remote_no_cache.unwrap_or(false);
    if !no_cache {
        let task_file_providers = TaskFileProvidersBuilder::new().with_cache(true).build();
        return match task_file_providers.get_provider(git_url) {
            Some(provider) => provider.get_local_artifact(git_url).await,
            None => bail!("No provider found for git URL: {}", git_url),
        };
    }

    let source = RemoteSource::parse_git(git_url)
        .ok_or_else(|| err!("No provider found for git URL: {}", git_url))?;
    let cache_key = (source.url.clone(), source.git_ref.clone());
    let checkout = REMOTE_TASK_INCLUDE_ARTIFACTS
        .entry(cache_key)
        .or_insert_with(|| Arc::new(OnceCell::new()))
        .clone();
    let checkout = checkout
        .get_or_try_init(|| async {
            let task_file_providers = TaskFileProvidersBuilder::new().with_cache(false).build();
            let provider = task_file_providers
                .get_provider(git_url)
                .ok_or_else(|| err!("No provider found for git URL: {}", git_url))?;
            let artifact = provider.get_local_artifact(git_url).await?;
            let checkout_path = artifact
                .cleanup_path()
                .ok_or_else(|| err!("no cleanup path for no-cache Git task include"))?
                .to_path_buf();
            Ok::<TaskFileArtifact, jdx_err::Report>(artifact.with_path(checkout_path))
        })
        .await?;

    let artifact = checkout.with_path(checkout.path.join(source.path));
    validate_remote_git_path(&checkout.path, &artifact.path)?;
    Ok(artifact)
}

///
/// In safe mode a glob that is not global config's (`is_global`) and would reach a network share is left out, as expanding it would
/// contact the server. What it excludes is then unknown, which is recorded like a skipped file.
pub(crate) fn resolve_task_excludes(
    dir: &Path,
    patterns: &[String],
    is_global: bool,
) -> Vec<PathBuf> {
    patterns
        .iter()
        .flat_map(|pattern| {
            if is_glob_pattern(pattern) {
                if !is_global
                    && Settings::safe_mode()
                    && task_glob_reaches_network_share(dir, pattern)
                {
                    record_safe_mode_skip(|| {
                        format!(
                            "the task exclude `{pattern}` in {}, which may lead to a network share",
                            display_path(dir)
                        )
                    });
                    return vec![];
                }
                expand_task_include(dir, pattern)
            } else {
                let path = file::replace_path(pattern);
                if path.is_absolute() {
                    vec![path]
                } else {
                    vec![dir.join(path)]
                }
            }
        })
        .unique()
        .collect()
}

/// The task include patterns of `dir`, the directory they resolve against, whether they
/// are the defaults, and whether they are global config's: global config declared them,
/// or they are the defaults where global config sits at `dir`. A project config that
/// shares `dir` with global config (`~/mise.toml`) declares project includes.
pub(crate) fn task_include_patterns_for_dir(
    dir: &Path,
    config_files: &ConfigMap,
) -> Result<(Vec<String>, PathBuf, bool, bool)> {
    let configs = configs_at_root(dir, config_files);
    let global_at_root = configs.iter().any(|cf| is_global_config(cf.get_path()));
    let cascaded_task_config =
        if configs.iter().find_map(|cf| cf.task_config().cascade) == Some(false) {
            None
        } else {
            cascaded_task_config_for_dir(dir, config_files)?
        };

    // Find the highest-precedence config that has explicit task_config.includes
    // and resolve paths relative to that config file's directory
    Ok(configs
        .iter()
        .find_map(|cf| match cf.task_config_includes() {
            Ok(Some(includes)) => Some(Ok({
                // Resolve relative paths from the config root, not the config file's directory
                (
                    includes,
                    cf.config_root(),
                    false,
                    is_global_config(cf.get_path()),
                )
            })),
            Ok(None) => None,
            Err(err) => Some(Err(err)),
        })
        .transpose()?
        .or_else(|| {
            cascaded_task_config.and_then(|tc| {
                tc.task_config
                    .includes
                    .map(|includes| (includes, tc.includes_root, false, false))
            })
        })
        .unwrap_or_else(|| {
            // Default includes should be resolved relative to the search directory
            (
                default_task_includes(),
                dir.to_path_buf(),
                true,
                global_at_root,
            )
        }))
}

pub fn task_includes_for_dir(dir: &Path, config_files: &ConfigMap) -> Result<Vec<PathBuf>> {
    Ok(task_includes_and_bounds_for_dir(dir, config_files)?.0)
}

/// [`task_includes_for_dir`], with the [`safe_mode_task_include_bounds`] that the files
/// found below them must stay inside (see [`skip_task_file_outside`]).
pub fn task_includes_and_bounds_for_dir(
    dir: &Path,
    config_files: &ConfigMap,
) -> Result<(Vec<PathBuf>, Option<Vec<PathBuf>>)> {
    let (includes, bounds, _) = task_includes_bounds_and_defaults_for_dir(dir, config_files)?;
    Ok((includes, bounds))
}

fn task_includes_bounds_and_defaults_for_dir(
    dir: &Path,
    config_files: &ConfigMap,
) -> Result<(Vec<PathBuf>, Option<Vec<PathBuf>>, bool)> {
    let (includes, resolve_dir, uses_defaults, is_global) =
        task_include_patterns_for_dir(dir, config_files)?;
    let bounds = safe_mode_task_include_bounds(&resolve_dir, is_global, config_files);
    // An excluded include is dropped before anything walks it, and safe mode did not skip it:
    // it contributes no tasks either way, so it must not stop `mise prune` or `mise lock`. A
    // broken `excludes` is reported where the tasks load.
    let excludes = task_excludes_for_dir(dir, config_files).unwrap_or_default();

    let includes = includes
        .into_iter()
        .flat_map(|p| {
            // Git URLs are handled by load_file_tasks, not here
            if is_remote_task_include(&p) {
                note_remote_include_skipped(&p, bounds.as_deref());
                return vec![];
            }
            expand_bounded_task_include(&resolve_dir, &p, &excludes, bounds.as_deref())
        })
        .filter(|p| {
            !is_task_path_excluded(p, &excludes, bounds.as_deref())
                && !skip_task_file_outside(p, bounds.as_deref())
        })
        .unique()
        .collect::<Vec<_>>();
    Ok((includes, bounds, uses_defaults))
}

pub fn task_excludes_for_dir(dir: &Path, config_files: &ConfigMap) -> Result<Vec<PathBuf>> {
    let configs = configs_at_root(dir, config_files);
    let cascaded_task_config =
        if configs.iter().find_map(|cf| cf.task_config().cascade) == Some(false) {
            None
        } else {
            cascaded_task_config_for_dir(dir, config_files)?
        };
    let (excludes, resolve_dir, is_global) = configs
        .iter()
        .find_map(|cf| match cf.task_config_excludes() {
            Ok(Some(excludes)) => Some(Ok((
                excludes,
                cf.config_root(),
                is_global_config(cf.get_path()),
            ))),
            Ok(None) => None,
            Err(err) => Some(Err(err)),
        })
        .transpose()?
        .or_else(|| {
            cascaded_task_config.and_then(|tc| {
                tc.task_config
                    .excludes
                    .map(|excludes| (excludes, tc.excludes_root, tc.excludes_global))
            })
        })
        .unwrap_or_default();
    Ok(resolve_task_excludes(&resolve_dir, &excludes, is_global))
}

/// Returns the directory where a new file task should be created.
///
/// Existing directories are selected in effective `task_config.includes` order. When the
/// built-in defaults are in use and none exist yet, the first default path is returned so the
/// caller can create it. Explicit includes must contain an existing directory because a missing
/// path cannot be distinguished from a task file.
pub(crate) fn task_creation_dir_for_dir(dir: &Path, config_files: &ConfigMap) -> Result<PathBuf> {
    let (includes, resolve_dir, uses_defaults, is_global) =
        task_include_patterns_for_dir(dir, config_files)?;
    let bounds = safe_mode_task_include_bounds(&resolve_dir, is_global, config_files);
    let default_create_dir = if uses_defaults {
        includes
            .first()
            .map(|include| resolve_dir.join(file::replace_path(include)))
    } else {
        None
    };
    if let Some(path) = includes
        .iter()
        .filter(|include| !is_remote_task_include(include))
        .flat_map(|include| {
            expand_bounded_task_include(&resolve_dir, include, &[], bounds.as_deref())
        })
        .filter(|path| !skip_task_file_outside(path, bounds.as_deref()))
        .find(|path| path.is_dir())
    {
        return Ok(path);
    }
    if let Some(dir) = default_create_dir {
        return Ok(dir);
    }
    bail!("task includes do not contain an existing directory where a file task can be created")
}

#[cfg(test)]
mod remote_task_include_tests {
    use super::*;

    #[test]
    fn take_remote_task_include_artifacts_drains_cache() {
        drop(take_remote_task_include_artifacts());
        REMOTE_TASK_INCLUDE_ARTIFACTS.insert(
            ("https://example.test/repo.git".into(), None),
            Arc::new(OnceCell::new()),
        );

        let artifacts = take_remote_task_include_artifacts();

        assert!(REMOTE_TASK_INCLUDE_ARTIFACTS.is_empty());
        assert_eq!(artifacts.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn local_global_task_packages_scans_global_tasks_without_global_config_and_respects_effective_precedence()
    -> Result<()> {
        use crate::config::config_file::mise_toml::MiseToml;
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir()?;
        let global_root = tmp.path();
        let config_dir = global_root.join(".config/mise");
        let global_tasks = config_dir.join("tasks");
        std::fs::create_dir_all(&global_tasks)?;
        let script = global_tasks.join("check");
        std::fs::write(
            &script,
            "#!/bin/sh\n#MISE packages = { zlib = '*' }\necho ok\n",
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let no_paths = IndexSet::new();

        // No global config file: global task script is still scanned.
        let empty = ConfigMap::new();
        assert!(local_global_task_packages_in(
            &empty,
            global_root,
            &no_paths,
            &no_paths,
            &no_paths,
            &global_tasks
        )?);

        // Explicit user-global `[task_config] includes = []` skips default global tasks.
        let global_cfg_path = config_dir.join("config.toml");
        let global_cf: Arc<dyn ConfigFile> = Arc::new(
            MiseToml::from_str("[task_config]\nincludes = []\n", &global_cfg_path).unwrap(),
        );
        let with_explicit_empty = ConfigMap::from([(global_cfg_path.clone(), global_cf)]);
        let user_paths = IndexSet::from([global_cfg_path.clone()]);
        assert!(!local_global_task_packages_in(
            &with_explicit_empty,
            global_root,
            &user_paths,
            &no_paths,
            &no_paths,
            &global_tasks
        )?);

        // A global conf.d folder fragment setting `includes = []` is its own root and
        // must not suppress the enclosing user-global default task directory.
        let folder_cfg_path = config_dir.join("conf.d/sub/mise.toml");
        std::fs::create_dir_all(folder_cfg_path.parent().unwrap())?;
        let folder_cf: Arc<dyn ConfigFile> = Arc::new(
            MiseToml::from_str("[task_config]\nincludes = []\n", &folder_cfg_path).unwrap(),
        );
        let with_folder = ConfigMap::from([(folder_cfg_path.clone(), folder_cf)]);
        let folder_paths = IndexSet::from([folder_cfg_path]);
        assert!(local_global_task_packages_in(
            &with_folder,
            global_root,
            &folder_paths,
            &no_paths,
            &no_paths,
            &global_tasks
        )?);

        // An override file setting `includes = []` belongs to the override tier and
        // must not suppress the user-global default task directory.
        let override_cfg_path = config_dir.join("config.override.toml");
        let override_cf: Arc<dyn ConfigFile> = Arc::new(
            MiseToml::from_str("[task_config]\nincludes = []\n", &override_cfg_path).unwrap(),
        );
        let with_override = ConfigMap::from([(override_cfg_path.clone(), override_cf)]);
        let override_paths = IndexSet::from([override_cfg_path]);
        assert!(local_global_task_packages_in(
            &with_override,
            global_root,
            &no_paths,
            &no_paths,
            &override_paths,
            &global_tasks
        )?);

        // Higher-precedence `excludes = []` overrides lower-precedence `excludes`
        // regardless of ConfigMap insertion order.
        let low_cfg_path = config_dir.join("conf.d/01.toml");
        let high_cfg_path = config_dir.join("config.local.toml");
        let low_cf: Arc<dyn ConfigFile> = Arc::new(
            MiseToml::from_str(
                &format!("[task_config]\nexcludes = ['{}']\n", global_tasks.display()),
                &low_cfg_path,
            )
            .unwrap(),
        );
        let high_cf: Arc<dyn ConfigFile> =
            Arc::new(MiseToml::from_str("[task_config]\nexcludes = []\n", &high_cfg_path).unwrap());
        // Insert lower-precedence first in ConfigMap; `user_paths` is lowest-to-highest.
        let ordered_map = ConfigMap::from([
            (low_cfg_path.clone(), low_cf),
            (high_cfg_path.clone(), high_cf),
        ]);
        let precedence_paths = IndexSet::from([low_cfg_path, high_cfg_path]);
        assert!(local_global_task_packages_in(
            &ordered_map,
            global_root,
            &precedence_paths,
            &no_paths,
            &no_paths,
            &global_tasks
        )?);
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests;
