use super::settings::{Settings, SettingsExt};
use crate::config::config_file::config_root::is_link;
use crate::config::config_file::config_trust_root;
use crate::env::{MISE_DEFAULT_CONFIG_FILENAME, MISE_DEFAULT_TOOL_VERSIONS_FILENAME};
use crate::file::display_path;
use crate::{dirs, env, file};
use indexmap::IndexSet;
use itertools::Itertools;
use jdx_err::Result;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock as Lazy;
use std::sync::Mutex;

use super::filenames::{
    DEFAULT_CONFIG_FILENAMES, any_env_config_patterns, default_config_filenames_for,
    idiomatic_filenames_for_root, load_idiomatic_filenames,
};
use super::global_config::{
    config_set_contains, global_config_files, global_config_files_for_task, is_global_config,
    is_project_link_to_global_config, override_config_files, system_config_files,
};
use super::tasks::include_glob::glob_reaches_network_share;
use super::tasks::include_glob::is_glob_pattern;
use super::tasks::trust::record_safe_mode_skip;
use super::windows_share::{
    avoids_network_shares, leads_to_network_share, note_off_share, skip_config_on_share,
    skip_on_share,
};
use super::{config_file, settings};

// pub static LOCAL_CONFIG_FILES: Lazy<Vec<PathBuf>> = Lazy::new(|| {
//     ALL_CONFIG_FILES
//         .iter()
//         .filter(|cf| !is_global_config(cf))
//         .cloned()
//         .collect()
// });

/// By directory, pattern and whether [`project_glob`] left out what is on a network share.
type GlobResults = HashMap<(PathBuf, String, bool), Vec<PathBuf>>;

/// Work to do whenever the configuration is reloaded, registered by modules above the config
/// layer (such as the dotfiles declarations) that cache what they read from it.
pub(super) static RESET_HOOKS: Mutex<Vec<fn()>> = Mutex::new(Vec::new());

/// Run `hook` on every configuration reload.
pub fn register_reset_hook(hook: fn()) {
    RESET_HOOKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(hook);
}

static GLOB_RESULTS: Lazy<Mutex<GlobResults>> = Lazy::new(Default::default);

/// Discover files created by a child process without loading their contents.
pub fn clear_config_glob_cache() {
    GLOB_RESULTS.lock().unwrap().clear();
}

pub(crate) fn glob(dir: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
    cached_glob(dir, pattern, false)
}

/// [`glob`] for config files and lockfiles in `dir`, which a project can hold: in safe mode it
/// leaves out what leads to a network share, without contacting the server (see
/// [`skip_config_on_share`]).
pub(crate) fn project_glob(dir: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
    cached_glob(dir, pattern, avoids_network_shares())
}

fn cached_glob(dir: &Path, pattern: &str, avoid_shares: bool) -> Result<Vec<PathBuf>> {
    let mut results = GLOB_RESULTS.lock().unwrap();
    let key = (dir.to_path_buf(), pattern.to_string(), avoid_shares);
    if let Some(glob) = results.get(&key) {
        let mut paths = glob.clone();
        if avoid_shares {
            // One may have become a link to a share since it was found.
            paths.retain(|path| !skip_on_share(path));
        }
        return Ok(paths);
    }
    // `dir` is a literal directory, so escape any glob metacharacters in it:
    // only `pattern` is meant to match.
    let full_pattern = Path::new(&glob::Pattern::escape(&dir.to_string_lossy())).join(pattern);
    let full_pattern = full_pattern.to_string_lossy();
    // Reject a malformed pattern, as `glob::glob` would, so callers can report
    // it, also when its directory is missing.
    glob::Pattern::new(full_pattern.as_ref())?;
    let paths = if avoid_shares {
        glob_off_shares(dir, pattern, skip_on_share)?
    } else if glob_parent_exists(dir, pattern) {
        glob_in_dir(dir, pattern)?
    } else {
        vec![]
    };
    results.insert(key, paths.clone());
    Ok(paths)
}

/// Paths under the literal directory `dir` that match `pattern`, like
/// `glob::glob(dir/pattern)` with `dir` escaped, in the same order (by name
/// within each directory, hidden entries included).
///
/// `glob::glob` takes one absolute pattern and stats every component of `dir`
/// again, twice, before it reaches `pattern`. Config discovery and the
/// hook-env fast path glob in every ancestor of the cwd, whose depth a
/// checkout decides, so that would cost the cube of the depth on every prompt.
/// This starts at `dir`: one lookup per literal component and one listing per
/// directory a wildcard is matched in. `**`, `..` and absolute patterns are
/// left to `glob::glob`.
fn glob_in_dir(dir: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
    let crate_glob = || -> Result<Vec<PathBuf>> {
        let escaped_dir = glob::Pattern::escape(&dir.to_string_lossy());
        Ok(
            glob::glob(&Path::new(&escaped_dir).join(pattern).to_string_lossy())?
                .flatten()
                .collect(),
        )
    };
    if needs_glob_crate(pattern) {
        return crate_glob();
    }
    let mut current = vec![dir.to_path_buf()];
    // `components` splits on the platform's separators, so a Windows pattern
    // with backslashes walks the same way as one with slashes.
    for component in Path::new(pattern).components() {
        let Component::Normal(name) = component else {
            continue;
        };
        let component = name.to_string_lossy();
        let component = component.as_ref();
        if component.contains(['*', '?', '[']) {
            let matcher = glob::Pattern::new(component)?;
            let mut next = vec![];
            for base in &current {
                let Ok(entries) = std::fs::read_dir(base) else {
                    continue;
                };
                let mut names = entries
                    .flatten()
                    .map(|entry| entry.file_name())
                    // as `glob::glob` does, skip a name that is not valid UTF-8
                    .filter(|name| name.to_str().is_some_and(|name| matcher.matches(name)))
                    .collect_vec();
                names.sort();
                next.extend(names.into_iter().map(|name| base.join(name)));
            }
            current = next;
        } else {
            for base in &mut current {
                base.push(component);
            }
            current.retain(|p| p.symlink_metadata().is_ok());
        }
    }
    // A trailing separator matches directories only, as with `glob::glob`.
    if pattern.ends_with(std::path::is_separator) {
        current.retain(|p| p.is_dir());
    }
    Ok(current)
}

/// [`glob_in_dir`] for config files in `dir`, as [`project_glob`] but not cached.
pub(crate) fn project_glob_in_dir(dir: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
    if avoids_network_shares() {
        glob_off_shares(dir, pattern, skip_on_share)
    } else {
        glob_in_dir(dir, pattern)
    }
}

/// The paths below `dir` that match `pattern`, without those that lead to a network share, which
/// are warned about. A folder that could not be listed is an error among them.
pub(super) fn glob_off_shares_with_errors(
    dir: &Path,
    pattern: &str,
) -> Result<Vec<Result<PathBuf, UnlistedDir>>> {
    let mut unlisted = vec![];
    let paths = glob_off_shares_noting(dir, pattern, skip_on_share, |dir, err| {
        unlisted.push(Err(UnlistedDir { dir, err }));
    })?;
    unlisted.extend(paths.into_iter().map(Ok));
    Ok(unlisted)
}

/// A folder that a glob could not list.
#[derive(Debug, thiserror::Error)]
#[error("cannot list `{}`: {err}", dir.display())]
pub(super) struct UnlistedDir {
    pub(super) dir: PathBuf,
    err: std::io::Error,
}

impl From<glob::GlobError> for UnlistedDir {
    fn from(err: glob::GlobError) -> Self {
        let dir = err.path().to_path_buf();
        Self {
            dir,
            err: err.into(),
        }
    }
}

/// The files below `root` that the `[[watch_files]]` pattern `pattern` matches, without those
/// that lead to a network share. Nothing says that one was left out: this runs at every prompt,
/// and safe mode runs none of the hooks the files are watched for.
pub(crate) fn watch_glob_off_shares(root: &Path, pattern: &str) -> Vec<PathBuf> {
    if !pattern.contains("**") {
        return glob_off_shares(root, pattern, leads_to_network_share).unwrap_or_default();
    }
    // `**` is left to `glob::glob_with`, which goes through every link it comes to.
    if glob_reaches_network_share(root, pattern) {
        debug!(
            "not watching `{pattern}` in {}: it may lead to a network share and safe mode (MISE_SAFE=1) is on",
            display_path(root)
        );
        return vec![];
    }
    let mut paths =
        crate::watch_files::glob_following_links(root, &[pattern.to_string()]).unwrap_or_default();
    paths.retain(|path| {
        if leads_to_network_share(path) {
            return false;
        }
        note_off_share(path);
        true
    });
    paths
}

/// Whether safe mode leaves out all of the workspace member glob `pattern` in `root`, such as
/// `packages/*`, because finding out what it matches would reach a network share. This warns
/// about it. What only the matches hold is not looked for.
pub(crate) fn skip_workspace_glob_on_share(root: &Path, pattern: &str) -> bool {
    // With a separator at the end each match counts as looked at, as a member has to be a folder.
    if !avoids_network_shares() || !glob_reaches_network_share(root, &format!("{pattern}/")) {
        return false;
    }
    let members = format!("workspace members `{pattern}` in {}", display_path(root));
    warn_once!(
        "ignoring the {members}: they may lead to a network share and safe mode (MISE_SAFE=1) is on"
    );
    record_safe_mode_skip(|| format!("the {members}, which may lead to a network share"));
    true
}

/// [`glob_in_dir`] that leaves out each path `skip` holds for, and looks at none
/// before asking. Nothing is left to `glob::glob`, which follows every link it comes to: a
/// config filename has no `**`, and `.` and `..`, which only `glob::glob` matches for a wildcard
/// that starts with a dot, are not config.
fn glob_off_shares(dir: &Path, pattern: &str, skip: fn(&Path) -> bool) -> Result<Vec<PathBuf>> {
    glob_off_shares_noting(dir, pattern, skip, |_, _| {})
}

/// [`glob_off_shares`] that calls `unlisted` with each folder that is there and cannot be listed.
fn glob_off_shares_noting(
    dir: &Path,
    pattern: &str,
    skip: fn(&Path) -> bool,
    mut unlisted: impl FnMut(PathBuf, std::io::Error),
) -> Result<Vec<PathBuf>> {
    if skip(dir) {
        return Ok(vec![]);
    }
    let mut current = vec![dir.to_path_buf()];
    for component in Path::new(pattern).components() {
        let name = component.as_os_str().to_string_lossy();
        if !matches!(component, Component::Normal(_)) {
            // It can lead anywhere, also when it is no link.
            for base in &mut current {
                base.push(component);
            }
            current.retain(|path| !skip(path));
            continue;
        }
        if name.contains(['*', '?', '[']) {
            let matcher = glob::Pattern::new(&name)?;
            current = current
                .iter()
                .filter_map(|base| match std::fs::read_dir(base) {
                    Ok(entries) => Some((base, entries)),
                    Err(err) => {
                        // `glob::glob` lists only folders too.
                        if base.is_dir() {
                            unlisted(base.clone(), err);
                        }
                        None
                    }
                })
                .flat_map(|(base, entries)| {
                    entries
                        .flatten()
                        .map(|entry| entry.file_name())
                        .filter(|name| name.to_str().is_some_and(|name| matcher.matches(name)))
                        .sorted()
                        .map(|name| base.join(name))
                        .collect_vec()
                })
                .collect();
        } else {
            for base in &mut current {
                base.push(component);
            }
        }
        // The folders above are off the share, so this looks at no server, and only a link can
        // lead to one.
        current.retain(|path| {
            if path.symlink_metadata().is_err() || (is_link(path) && skip(path)) {
                return false;
            }
            note_off_share(path);
            true
        });
    }
    if pattern.ends_with(std::path::is_separator) {
        current.retain(|path| path.is_dir());
    }
    Ok(current)
}

/// Whether [`glob_in_dir`] leaves `pattern` to `glob::glob`, which follows every link it lists to
/// find out what it is: one that is not a plain path below the folder, has `**`, or has a
/// wildcard that [`matches_dot_dirs`].
pub(super) fn needs_glob_crate(pattern: &str) -> bool {
    Path::new(pattern)
        .components()
        .any(|component| match component {
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                name.contains("**") || matches_dot_dirs(&name)
            }
            Component::CurDir => false,
            _ => true,
        })
}

/// Whether the wildcard `name` matches `.` or `..`, as `.*` does and `.foo*` does not.
/// `glob::glob` tries both for one that starts with a dot; a directory listing never returns them.
pub(super) fn matches_dot_dirs(name: &str) -> bool {
    name.starts_with('.')
        && name.contains(['*', '?', '['])
        && glob::Pattern::new(name)
            .is_ok_and(|pattern| pattern.matches(".") || pattern.matches(".."))
}

/// Whether the directory spelled out by `pattern` before its first wildcard
/// exists under `dir`. Nothing can match below a missing directory, and config
/// discovery globs about a dozen `conf.d` patterns in every ancestor directory,
/// where those directories almost never exist: one lookup here replaces
/// compiling and walking each pattern. A component with any glob metacharacter,
/// escaped ones included, ends the literal part, so this never skips a pattern
/// that could match.
fn glob_parent_exists(dir: &Path, pattern: &str) -> bool {
    let literal = glob_literal_parent(pattern);
    literal.as_os_str().is_empty() || dir.join(literal).is_dir()
}

/// The directory `pattern` spells out before its first wildcard, empty when the
/// first component already has one. A component with any glob metacharacter,
/// escaped ones included, ends it, so every match of `pattern` is below it.
pub(super) fn glob_literal_parent(pattern: &str) -> PathBuf {
    let components = Path::new(pattern).components().collect_vec();
    components
        .iter()
        .take(components.len().saturating_sub(1))
        .take_while(|c| {
            !c.as_os_str()
                .to_string_lossy()
                .contains(['*', '?', '[', ']'])
        })
        .collect::<PathBuf>()
}

pub(super) fn config_glob(dir: &Path, pattern: &str) -> Vec<PathBuf> {
    // Match global/system conf.d discovery: editor backups and other hidden
    // files are not configuration fragments.
    project_glob(dir, pattern)
        .unwrap_or_default()
        .into_iter()
        // Only regular files are config. A checkout can ship a config name
        // that links to a device or is a pipe, and reading one of those whole
        // never ends. `is_file` follows symlinks, so a link to a real file
        // still loads.
        .filter(|path| path.is_file())
        .filter(|path| {
            if path.parent().is_some_and(is_conf_d_file) {
                return is_conf_d_folder_file(path);
            }
            !is_conf_d_file(path)
                || !path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with('.'))
        })
        .collect()
}

fn is_unconditional_conf_d_pattern(pattern: &str) -> bool {
    pattern.ends_with("conf.d/*.toml")
}

/// The `conf.d/*.local.toml` pattern, which names the fragments that load with the
/// other `.local` files when `env_conf_d` is on.
fn is_local_conf_d_pattern(pattern: &str) -> bool {
    pattern.ends_with("conf.d/*.local.toml")
}

/// A pattern such as `conf.d/*.linux.toml`, which names environment fragments.
fn is_environment_conf_d_pattern(pattern: &str) -> bool {
    pattern.contains("conf.d/*.")
        && !is_unconditional_conf_d_pattern(pattern)
        && !is_local_conf_d_pattern(pattern)
}

/// Whether a conf.d fragment reserves a filename component for an environment.
///
/// `name.toml` and `name.local.toml` are unconditional. `name.dev.toml` and
/// `name.dev.local.toml` are environment-specific. Environment names themselves
/// may contain dots; active files are selected by exact glob patterns.
pub(super) fn conf_d_file_environment(path: &Path) -> Option<(&str, bool)> {
    if !is_conf_d_file(path) {
        return None;
    }
    let filename = path.file_name()?.to_str()?;
    let stem = filename.strip_suffix(".toml")?;
    let (stem, local) = stem
        .strip_suffix(".local")
        .map_or((stem, false), |stem| (stem, true));
    let (name, environment) = stem.split_once('.')?;
    (!name.is_empty() && !environment.is_empty()).then_some((environment, local))
}

pub(super) fn is_environment_conf_d_file(path: &Path) -> bool {
    conf_d_file_environment(path).is_some()
}

/// Whether `path` is an unconditional local fragment such as `conf.d/tools.local.toml`.
/// With `env_conf_d` on, these load with the directory's other `.local` files instead of
/// with `conf.d/tools.toml`.
pub(super) fn is_local_conf_d_file(path: &Path) -> bool {
    is_conf_d_file(path)
        && !is_environment_conf_d_file(path)
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".local.toml"))
            .is_some_and(|name| !name.is_empty())
}

/// Whether `path` is in the global or system config directory, whose `conf.d`
/// fragments follow [`env::global_env_conf_d`].
fn is_in_global_config_dir(path: &Path) -> bool {
    path.starts_with(*dirs::CONFIG) || path.starts_with(*dirs::SYSTEM_CONFIG)
}

/// The `env_conf_d` setting and decision that apply to `path`.
fn env_conf_d_for(path: &Path) -> (Option<bool>, bool) {
    let setting = if is_in_global_config_dir(path) {
        env::global_env_conf_d_setting()
    } else {
        env::env_conf_d_setting()
    };
    (setting, setting.unwrap_or_else(env::env_conf_d_default))
}

/// Warn about a dotted `conf.d` fragment whose name will become an environment
/// selector once `env_conf_d` defaults to on. Only fires inside the migration
/// window: the setting is unset (so the meaning is still going to change) and
/// the version default is still legacy (so it hasn't changed yet).
pub(super) fn warn_on_dotted_conf_d_file(path: &Path) {
    if settings::is_loaded()
        && !settings::is_bootstrapping()
        && env_conf_d_for(path) == (None, false)
        && is_environment_conf_d_file(path)
    {
        deprecated_at!(
            "2026.8.10",
            "2027.8.10",
            "dotted_conf_d_filename",
            "dots in unconditional conf.d filenames are deprecated because the suffix will become an environment selector; rename fragments such as `node.tools.toml` to `node-tools.toml`, or set `env_conf_d = true` in a miserc.toml file to opt in now"
        );
    }
}

pub(super) fn load_config_glob(dir: &Path, pattern: &str) -> Vec<PathBuf> {
    load_config_glob_for_envs(dir, pattern, &env::MISE_ENV_WITH_AUTO)
}

/// [`load_config_glob`] where `environments` are the active ones.
fn load_config_glob_for_envs(dir: &Path, pattern: &str, environments: &[String]) -> Vec<PathBuf> {
    // The walk from the home directory reaches `~/.config/mise/conf.d`.
    let env_conf_d = env_conf_d_for(&dir.join(pattern)).1;
    if !env_conf_d && (is_environment_conf_d_pattern(pattern) || is_local_conf_d_pattern(pattern)) {
        return vec![];
    }
    let paths = config_glob(dir, pattern);
    if !env_conf_d {
        for path in &paths {
            warn_on_dotted_conf_d_file(path);
        }
        return paths;
    }
    paths
        .into_iter()
        .filter(|path| {
            if is_unconditional_conf_d_pattern(pattern) {
                !is_environment_conf_d_file(path) && !is_local_conf_d_file(path)
            } else if is_local_conf_d_pattern(pattern) {
                is_local_conf_d_file(path)
            } else if let Some((environment, _)) = conf_d_file_environment(path) {
                environments.iter().any(|env| env == environment)
            } else {
                true
            }
        })
        .collect()
}

pub fn config_files_in_dir(dir: &Path) -> IndexSet<PathBuf> {
    DEFAULT_CONFIG_FILENAMES
        .iter()
        .flat_map(|f| config_glob(dir, f))
        .collect()
}

/// [`config_files_in_dir`] plus the files of every `MISE_ENV`, not only the selected ones:
/// trust recorded for `dir` covers `mise.staging.toml` too, and it loads as soon as that
/// environment is selected.
pub fn config_files_in_dir_for_any_env(dir: &Path) -> IndexSet<PathBuf> {
    let mut files = config_files_in_dir(dir);
    if env::MISE_OVERRIDE_CONFIG_FILENAMES.is_empty() {
        for pattern in any_env_config_patterns() {
            files.extend(config_glob(dir, &pattern));
        }
    }
    files
}

/// [`config_files_in_dir_for_any_env`] plus the files in `dir` named in `filenames`, such as the
/// idiomatic version files that paranoid mode asks trust for: every config of the project at
/// `dir` that `mise trust` can approve on its own.
pub fn project_config_files(dir: &Path, filenames: &[String]) -> IndexSet<PathBuf> {
    let mut files = config_files_in_dir_for_any_env(dir);
    files.extend(filenames.iter().flat_map(|f| config_glob(dir, f)));
    files
}

pub fn config_paths_in_dir(dir: &Path) -> Vec<PathBuf> {
    config_paths_in_dir_with_filenames(dir, &DEFAULT_CONFIG_FILENAMES)
}

/// Return the active configuration environment encoded in a loaded config
/// filename. A vector matches the ordered MISE_ENV model and leaves room for
/// future config forms that represent more than one environment.
pub fn environments_for_config_path(path: &Path) -> Vec<String> {
    let Some(filename) = path.file_name().and_then(|name| name.to_str()) else {
        return vec![];
    };
    env::MISE_ENV_WITH_AUTO
        .iter()
        .filter(|environment| {
            ["config", "mise", ".mise"].into_iter().any(|prefix| {
                filename == format!("{prefix}.{environment}.toml")
                    || filename == format!("{prefix}.{environment}.local.toml")
            }) || (env_conf_d_for(path).1
                && conf_d_file_environment(path)
                    .is_some_and(|(file_environment, _)| file_environment == environment.as_str()))
        })
        .cloned()
        .collect()
}

pub fn config_paths_in_dir_with_filenames(dir: &Path, filenames: &[String]) -> Vec<PathBuf> {
    let config_paths: Vec<PathBuf> = filenames
        .iter()
        .rev()
        .flat_map(|f| {
            if is_glob_pattern(f) {
                load_config_glob(dir, f).into_iter().rev().collect()
            } else {
                let path = dir.join(f);
                // Same regular-file rule as `config_glob`.
                if !skip_config_on_share(&path) && path.is_file() {
                    vec![path]
                } else {
                    vec![]
                }
            }
        })
        .collect();

    let mut seen = std::collections::HashSet::new();
    config_paths
        .into_iter()
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

pub(super) fn all_dirs() -> Result<Vec<PathBuf>> {
    file::all_dirs(env::current_dir()?, &env::MISE_CEILING_PATHS)
}

/// Get all directories in the hierarchy from a starting directory up to ceiling paths
pub(super) fn all_dirs_from(start_dir: &Path) -> Result<Vec<PathBuf>> {
    file::all_dirs(start_dir, &env::MISE_CEILING_PATHS)
}

/// Returns true if a path is a .tool-versions file (lower priority for writes)
pub(crate) fn is_tool_versions_file(p: &Path) -> bool {
    p.file_name()
        .is_some_and(|f| f.to_string_lossy().ends_with(".tool-versions"))
}

/// Get the first (lowest precedence) config file, but skip .tool-versions unless
/// it's the only option. This ensures commands like `mise use` write to mise.toml
/// instead of mise.local.toml or .tool-versions when multiple configs exist.
/// See: https://github.com/jdx/mise/discussions/6475
///
/// The two exclusions are not the same kind. `.tool-versions` is a *preference*: it is passed
/// over while choosing and comes back once nothing else qualifies. A `conf.d` drop-in must not
/// be written to at all, so it is excluded from the fallback as well, and this returns `None`
/// instead — every caller turns that into a config of its own, which is the wanted outcome.
///
/// Carrying the drop-in exclusion in a filtered view rather than repeating it in each arm is
/// what keeps the two apart: the preference needs a fallback, the exclusion must not have one,
/// and a chain of `or_else` arms only holds that line for as long as every arm remembers to.
/// See: <https://github.com/jdx/mise/discussions/5842>
pub(super) fn first_config_file(files: &IndexSet<PathBuf>) -> Option<&PathBuf> {
    // conf.d fragments, including folder fragments, are never written to
    let writable = || {
        files
            .iter()
            .filter(|p| !is_conf_d_file(p) && !is_conf_d_folder_file(p))
    };
    writable()
        .find(|p| !is_tool_versions_file(p))
        .or_else(|| writable().next())
}

pub(super) fn is_conf_d_file(p: &Path) -> bool {
    p.parent()
        .is_some_and(|d| d.file_name().is_some_and(|n| n == "conf.d"))
}

/// A config file inside a `conf.d` folder fragment, such as `conf.d/git/mise.toml`
/// or `conf.d/git/mise.linux.toml`. The folder is the file's config root, so
/// fragments keep their own sources and helpers next to their config.
///
/// Only `conf.d` directories mise reads count: a project that merely lives at
/// `nginx/conf.d/site/mise.toml` is an ordinary project.
pub fn is_conf_d_folder_file(p: &Path) -> bool {
    let is_mise_filename = p
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("mise.") && name.ends_with(".toml"));
    let Some(folder) = p.parent() else {
        return false;
    };
    if !is_mise_filename
        || !is_conf_d_file(folder)
        || folder
            .file_name()
            .is_none_or(|name| name.to_string_lossy().starts_with('.'))
    {
        return false;
    }
    folder.parent().and_then(Path::parent).is_some_and(|owner| {
        owner
            .file_name()
            .is_some_and(|name| name == "mise" || name == ".mise")
            || owner == *dirs::CONFIG
            || owner == *dirs::SYSTEM_CONFIG
    })
}

/// The config files in `dir` that config loading would actually read, with the same
/// exclusions `load_config_paths` applies.
///
/// [`config_files_in_dir`] deliberately does **not** filter — `mise trust` has to see a
/// file in order to un-ignore it, and `mise fmt` and task discovery want everything on
/// disk. Choosing a file to *write* to is the one case that must not.
fn loadable_config_files_in_dir(dir: &Path, filenames: &[String]) -> IndexSet<PathBuf> {
    if config_dir_is_ignored(dir, false) {
        return IndexSet::new();
    }
    filenames
        .iter()
        .flat_map(|f| load_config_glob(dir, f))
        .filter(|p| !config_path_is_ignored(p, false))
        .unique_by(|p| file::desymlink_path(p))
        .collect()
}

/// The config file to write to **inside `dir` itself**, or where one should be created.
///
/// `--path`/`--file` name a specific directory, so the answer has to be inside it: "if a directory
/// is specified, it will look for a config file in that directory" (`mise use --help`). This
/// deliberately does not walk up. [`config_file_from_dir`] is the walking one, and it is only ever
/// asked about the cwd.
///
/// Candidates that config loading skips are skipped here too: writing into one produces a
/// file mise will never read back. When nothing in `dir` is loadable the default name is
/// still returned — the directory was named explicitly, so mise creates what was asked for
/// — but the caller is warned that it will not be read.
pub fn config_file_in_dir(dir: &Path) -> PathBuf {
    let files = loadable_config_files_in_dir(dir, &DEFAULT_CONFIG_FILENAMES);
    if let Some(cf) = first_config_file(&files)
        && !is_global_config(cf)
    {
        return cf.clone();
    }
    let fallback = match Settings::get().asdf_compat {
        true => dir.join(&*MISE_DEFAULT_TOOL_VERSIONS_FILENAME),
        false => dir.join(&*MISE_DEFAULT_CONFIG_FILENAME),
    };
    if config_dir_is_ignored(dir, false) || config_path_is_ignored(&fallback, false) {
        warn_once!(
            "{p} is excluded from config loading, so mise will not read back what it writes there",
            p = display_path(&fallback)
        );
    }
    fallback
}

/// The nearest local config file walking up from `start`: the highest-precedence directory
/// that has one, then the lowest-precedence file inside it.
///
/// Both write-target resolvers share this. They were separate implementations of the same
/// rule, and only one of them was kept current — the ignore filter added for
/// <https://github.com/jdx/mise/discussions/7015> reached `local_toml_config_path_from_dir`
/// and not `config_file_from_dir`, so `mise use` picked a file that config loading
/// deliberately skips and wrote a tool into it that mise would never read back.
pub(super) fn nearest_local_config_file(start: &Path, filenames: &[String]) -> Option<PathBuf> {
    if Settings::no_config() {
        return None;
    }
    for dir in all_dirs_from(start).unwrap_or_default() {
        if config_dir_is_ignored(&dir, false) {
            continue;
        }
        let files: IndexSet<PathBuf> = filenames
            .iter()
            .flat_map(|f| project_glob(&dir, f).unwrap_or_default())
            .filter(|p| !config_path_is_ignored(p, false))
            .unique_by(|p| file::desymlink_path(p))
            .collect();
        if let Some(cf) = first_config_file(&files)
            && !is_global_config(cf)
        {
            return Some(cf.clone());
        }
    }
    None
}

pub(crate) fn config_file_from_dir(p: &Path) -> PathBuf {
    if !p.is_dir() {
        return p.to_path_buf();
    }
    // Walk from the cwd rather than from `p`, which is what this has always done.
    if let Some(cf) = env::current_dir()
        .ok()
        .and_then(|cwd| nearest_local_config_file(&cwd, &DEFAULT_CONFIG_FILENAMES))
    {
        return cf;
    }
    match Settings::get().asdf_compat {
        true => p.join(&*MISE_DEFAULT_TOOL_VERSIONS_FILENAME),
        false => p.join(&*MISE_DEFAULT_CONFIG_FILENAME),
    }
}

fn load_config_paths_from_dirs(
    dirs: Vec<PathBuf>,
    config_filenames: &[String],
    include_ignored: bool,
) -> Vec<PathBuf> {
    let mut config_files = dirs
        .iter()
        .flat_map(|dir| {
            if config_dir_is_ignored(dir, include_ignored) {
                vec![]
            } else {
                config_paths_in_dir_with_filenames(dir, config_filenames)
            }
        })
        .collect::<Vec<_>>();

    // rev: these groups are lowest-first, this list is highest-first
    config_files.splice(0..0, override_config_files().into_iter().rev());
    config_files.extend(global_config_files().into_iter().rev());
    config_files.extend(system_config_files().into_iter().rev());

    let idiomatic_filenames = idiomatic_filenames_in(config_filenames);
    config_files
        .into_iter()
        .filter(|p| !config_path_is_ignored(p, include_ignored))
        // A project path that is a symlink to global or system config is that
        // config, which the entries above already list where discovery found
        // it. Dropping the project spelling keeps everything derived from a
        // config's location (its root, task roots, lockfile) with the global
        // entry rather than inside a directory the user may not control. The
        // reverse, a global config the user linked to a real file in their own
        // project (a dotfiles layout), keeps the project spelling, so its
        // lockfile stays beside the file.
        .filter(|p| !is_project_link_to_global_config(p))
        .unique_by(|p| config_path_identity(p, &idiomatic_filenames))
        .collect()
}

/// The entries of a discovery filename list that name idiomatic version files.
/// Callers pass mise's own config filenames, with the idiomatic filenames
/// added when they look for those too, so every other entry is idiomatic.
fn idiomatic_filenames_in(config_filenames: &[String]) -> Vec<&str> {
    // A set: both lists grow with the selected environments and the override
    // filenames, so a scan of one per entry of the other is quadratic.
    let own: HashSet<&str> = DEFAULT_CONFIG_FILENAMES
        .iter()
        .map(String::as_str)
        .collect();
    config_filenames
        .iter()
        .map(String::as_str)
        .filter(|f| !own.contains(f))
        .collect()
}

/// What discovered config paths are deduplicated by, so that two spellings of
/// one file load once: the file the path resolves to. A version file linked to
/// a file of another name is its own entry instead. Loading skips it, so it
/// must not take the place of a spelling that loads: a `.nvmrc` linked to the
/// `.node-version` beside it would otherwise hide that `.node-version`.
fn config_path_identity(path: &Path, idiomatic_filenames: &[&str]) -> PathBuf {
    if config_file::is_skipped_version_file_link(path, idiomatic_filenames) {
        return path.to_path_buf();
    }
    file::desymlink_path(path)
}

pub(crate) fn load_config_paths_from(
    start_dir: &Path,
    config_filenames: &[String],
    include_ignored: bool,
) -> Vec<PathBuf> {
    if Settings::no_config() {
        return vec![];
    }
    load_config_paths_from_dirs(
        all_dirs_from(start_dir).unwrap_or_default(),
        config_filenames,
        include_ignored,
    )
}

pub fn load_config_paths(config_filenames: &[String], include_ignored: bool) -> Vec<PathBuf> {
    if Settings::no_config() {
        return vec![];
    }
    load_config_paths_from_dirs(
        all_dirs().unwrap_or_default(),
        config_filenames,
        include_ignored,
    )
}

/// Load config hierarchy from a specific directory (for monorepo tasks)
/// This loads all config files from start_dir up through parent directories,
/// including MISE_ENV-specific configs and idiomatic version files.
/// Returns (paths, idiomatic_filenames) so callers can pass the map to
/// load_config_files_from_paths without a redundant second computation.
///
/// `start_dir` is typically a monorepo config root (or a directory under one)
/// that differs from the process's invocation directory. Idiomatic version
/// file discovery is therefore resolved from `start_dir`'s own config
/// hierarchy via `idiomatic_filenames_for_root`, the same helper
/// `monorepo_union_with_root_toolset` uses for lockfile maintenance, rather
/// than from the invocation-rooted `Settings::get()` snapshot: a config root
/// can enable `idiomatic_version_file_enable_tools` for a tool that the
/// invocation directory's settings never mention.
pub async fn load_config_hierarchy_from_dir(
    start_dir: &Path,
) -> Result<(Vec<PathBuf>, BTreeMap<String, Vec<String>>)> {
    load_config_hierarchy(start_dir, None).await
}

/// [`load_config_hierarchy_from_dir`] with the environments a task selects in place of
/// the invocation's, when it selects any.
pub(crate) async fn load_config_hierarchy(
    start_dir: &Path,
    task_envs: Option<&env::TaskEnvironments>,
) -> Result<(Vec<PathBuf>, BTreeMap<String, Vec<String>>)> {
    if Settings::no_config() {
        return Ok((vec![], BTreeMap::new()));
    }

    let default_idiomatic_files = load_idiomatic_filenames().await;
    let idiomatic_files = idiomatic_filenames_for_root(start_dir, &default_idiomatic_files).await?;
    let environments: &[String] = match task_envs {
        Some(envs) => &envs.with_auto,
        None => &env::MISE_ENV_WITH_AUTO,
    };
    let default_filenames = match task_envs {
        Some(_) => default_config_filenames_for(environments),
        None => DEFAULT_CONFIG_FILENAMES.clone(),
    };
    let config_filenames: Vec<String> = idiomatic_files
        .keys()
        .cloned()
        .chain(default_filenames)
        .collect();

    // Get all directories from start_dir up to root/ceiling
    let dirs = all_dirs_from(start_dir)?;

    let mut config_files = dirs
        .iter()
        .flat_map(|dir| {
            if config_dir_is_ignored(dir, false) {
                vec![]
            } else {
                config_filenames
                    .iter()
                    .rev()
                    .flat_map(|f| {
                        load_config_glob_for_envs(dir, f, environments)
                            .into_iter()
                            .rev()
                    })
                    .collect()
            }
        })
        .collect::<Vec<_>>();

    // rev: these groups are lowest-first, this list is highest-first
    let (overrides, global, system) = match task_envs {
        Some(_) => global_config_files_for_task(environments),
        None => (
            override_config_files(),
            global_config_files(),
            system_config_files(),
        ),
    };
    config_files.splice(0..0, overrides.into_iter().rev());
    config_files.extend(global.into_iter().rev());
    config_files.extend(system.into_iter().rev());

    let idiomatic_filenames = idiomatic_files.keys().map(String::as_str).collect_vec();
    let paths = config_files
        .into_iter()
        .filter(|p| !config_path_is_ignored(p, false))
        .unique_by(|p| config_path_identity(p, &idiomatic_filenames))
        .collect();

    Ok((paths, idiomatic_files))
}

/// The TOML config files that a run from `dir` would also read if the `.miserc.toml` of a project
/// didn't hide them. That loads without trust. What the user hides is not in here.
#[cfg(nix_store)]
pub(crate) async fn hidden_by_project(dir: &Path) -> Result<Vec<PathBuf>> {
    if Settings::no_config() {
        return Ok(vec![]);
    }
    let resolve = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.into());
    let (loaded, _) = load_config_hierarchy_from_dir(dir).await?;
    let loaded: HashSet<_> = loaded.iter().map(|path| resolve(path)).collect();
    let dirs = file::all_dirs(dir, &env::global_ceiling_paths())?;
    let names = super::filenames::config_filenames_despite_project();
    // With another `env_conf_d`, other fragments of a `conf.d` count.
    let find = match env::env_conf_d() == env::global_env_conf_d() {
        true => load_config_glob,
        false => config_glob,
    };
    let files: IndexSet<PathBuf> = (dirs.iter())
        .flat_map(|dir| names.iter().flat_map(|name| find(dir, name)))
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
        .filter(|path| !loaded.contains(&resolve(path)))
        .collect();
    Ok(config_file::with_global_ignored_config_paths(async {
        let by_user = |path: &PathBuf| {
            path.ancestors()
                .skip(1)
                .any(|dir| config_dir_is_ignored(dir, false))
                || config_path_is_ignored(path, false)
        };
        files.into_iter().filter(|path| !by_user(path)).collect()
    })
    .await)
}

/// Returns true if the path should be filtered out due to MISE_CONFIG_DIR override.
/// When MISE_CONFIG_DIR is set to a non-default location, this filters out configs
/// found under the default location (~/.config/mise) during traversal.
/// See: https://github.com/jdx/mise/discussions/7015
fn is_default_config_dir_override_filtered(path: &Path) -> bool {
    *env::MISE_CONFIG_DIR_OVERRIDDEN
        && !config_set_contains(&global_config_files(), path)
        && path.starts_with(&*env::MISE_DEFAULT_CONFIG_DIR)
}

pub(crate) fn config_dir_is_ignored(dir: &Path, include_ignored: bool) -> bool {
    !include_ignored && config_file::is_ignored_via_setting(dir)
}

pub(crate) fn config_path_is_ignored(path: &Path, include_ignored: bool) -> bool {
    if is_default_config_dir_override_filtered(path) {
        return true;
    }
    if include_ignored {
        return false;
    }
    let ctr = config_trust_root(path);
    // The `ignored_config_paths` setting is a hard filter.
    if config_file::is_config_ignored_via_setting(path) {
        return true;
    }
    // The persisted ignore list (dismissed prompt / `mise trust --ignore`) is
    // overridden by `trusted_config_paths`, matching is_trusted's precedence so
    // a settings-trusted config is still discovered and loaded.
    // Global config shares its trust root, the home directory, with a project
    // config there, so ignoring that project must not drop the global config
    // and the global-only settings it holds.
    let ctr_ignored = !is_global_config(path) && config_file::is_persisted_ignored(&ctr);
    if ctr_ignored
        || config_file::is_persisted_ignored(path)
        || config_file::project_is_ignored(path)
    {
        // Config reached through a link in a project is trusted as that project, so the setting
        // is matched against the project, as loading it does, not where the link leads.
        let project = config_file::config_root::linked_project(path);
        return !config_file::is_trusted_via_config_paths(project.as_deref().unwrap_or(path));
    }
    false
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(all(test, windows))]
mod windows_tests;
