use super::settings::{Settings, SettingsExt};
use crate::{dirs, env, file};
use indexmap::IndexSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock as Lazy;
use std::sync::Mutex;

use super::config_file;
use super::discovery::{
    conf_d_file_environment, is_conf_d_folder_file, is_environment_conf_d_file,
    is_local_conf_d_file, warn_on_dotted_conf_d_file,
};
use super::warnings::home_tool_versions_path;

pub fn is_global_config(path: &Path) -> bool {
    config_set_contains(&global_config_files(), path)
        || config_set_contains(&TASK_ENV_GLOBAL_CONFIG_FILES.lock().unwrap(), path)
        || is_override_config(path)
        || is_system_config(path)
}

/// [`is_global_config`] for a file a write may be about to create.
///
/// Discovery lists the global config files that exist, so the `config.toml` that a first
/// `mise use -g` creates is not among them. A file directly in the global or system config
/// directory, or in its `conf.d`, is global config by where it is, and so is a folder fragment
/// in that `conf.d` (see [`global_folder_fragment`]); a file deeper below it is a project like
/// any other. A directory that `MISE_GLOBAL_CONFIG_FILE` or `MISE_SYSTEM_CONFIG_FILE` replaces
/// holds no global config, as discovery reads only the file the variable names.
pub fn is_global_config_write(path: &Path) -> bool {
    if is_global_config(path) || env::MISE_GLOBAL_CONFIG_FILE.as_deref() == Some(path) {
        return true;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    global_config_dirs()
        .flat_map(|dir| [dir.to_path_buf(), dir.join("conf.d")])
        .any(|dir| file::same_file(parent, &dir))
        || global_folder_fragment(path).is_some()
}

/// Whether global or system config discovery loads `path`, or will once it exists, for some
/// environment: a discovered global file, the file `MISE_GLOBAL_CONFIG_FILE` names, an override
/// file, a file [`is_global_config_for_any_env`] recognizes by its name (`config.toml`,
/// `mise.prod.local.toml`, any `conf.d/*.toml`, ...), or a folder fragment, also in a folder
/// linked into `conf.d`. Unlike [`is_global_config_write`], which goes by directory so that a
/// write there never records trust for the home directory, a file in the global config
/// directory that discovery would never load is not global config.
pub fn is_global_config_by_name(path: &Path) -> bool {
    is_global_config(path)
        || env::MISE_GLOBAL_CONFIG_FILE.as_deref() == Some(path)
        || is_global_config_for_any_env(path)
        || global_folder_fragment(path).is_some()
}

/// The global and system config directories that discovery reads, as
/// [`is_global_config_for_any_env`] has them: one that `MISE_GLOBAL_CONFIG_FILE` or
/// `MISE_SYSTEM_CONFIG_FILE` replaces is left out.
fn global_config_dirs() -> impl Iterator<Item = &'static Path> {
    [
        env::MISE_GLOBAL_CONFIG_FILE
            .is_none()
            .then_some(*dirs::CONFIG),
        env::MISE_SYSTEM_CONFIG_FILE
            .is_none()
            .then_some(*dirs::SYSTEM_CONFIG),
    ]
    .into_iter()
    .flatten()
}

/// The spelling in the global or system config directory of `path`, when `path` is a folder
/// fragment there, one that discovery would load from a folder of `conf.d`, whether or not the
/// file or its folder exists yet. The folder is found as an entry of `conf.d` that `path`'s
/// directory resolves to, so a link to the folder, or a folder the user linked into `conf.d`,
/// is spelled as discovery spells it; a folder that does not exist yet is spelled in `conf.d`.
pub(super) fn global_folder_fragment(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?;
    let dir = path.parent()?;
    let real_dir = dir.canonicalize().ok();
    global_config_dirs()
        .find_map(|config| {
            let conf_d = config.join("conf.d");
            let folder = match &real_dir {
                Some(real) => std::fs::read_dir(&conf_d)
                    .ok()?
                    .flatten()
                    .map(|entry| conf_d.join(entry.file_name()))
                    .find(|folder| folder.canonicalize().is_ok_and(|c| c == *real))?,
                None => {
                    let folder_name = dir.file_name()?;
                    if !file::same_file(dir.parent()?, &conf_d) {
                        return None;
                    }
                    conf_d.join(folder_name)
                }
            };
            Some(folder.join(name))
        })
        .filter(|file| is_conf_d_folder_file(file))
}

/// Whether `path` is one of the global override files, which outrank all project config.
/// See [`override_config_files`].
///
/// Matched by name and directory rather than against the files found on disk, so a
/// file `--override` has just created is already recognized: its lockfile and trust
/// must not change once a later load discovers it.
pub fn is_override_config(path: &Path) -> bool {
    if env::MISE_GLOBAL_CONFIG_FILE.is_some() {
        return false;
    }
    let is_override_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("config."))
        .and_then(|n| n.strip_suffix(".override.toml"))
        .is_some()
        || path
            .file_name()
            .is_some_and(|n| n == "config.override.toml");
    is_override_name
        && path.parent().is_some_and(|dir| {
            file::desymlink_path_cached(dir) == file::desymlink_path_cached(&dirs::CONFIG)
        })
}

/// Whether `path` is a link to global or system config from somewhere else,
/// such as a project `mise.toml` linked to the user's global config. Global
/// config spelled where discovery found it is not, and neither is a real file
/// the user linked into their global config (a dotfiles checkout): that file
/// is global config because the user made it so.
pub fn is_project_link_to_global_config(path: &Path) -> bool {
    discovered_global_config(path)
        .is_some_and(|global| global != path && !path.canonicalize().is_ok_and(|real| real == path))
}

/// Whether writing `path` would reach global or system config through a link a project placed:
/// a project file linked to a global config file, or a project's `.mise` or `.config` linked to
/// the global config directory, where the file need not exist yet.
///
/// What decides is where each link on the way to the file is placed and what it stands for, not
/// where the file finally lands: two spellings of global config resolve to the same file whoever
/// placed the link between them, and the user's global config directory may itself link into a
/// dotfiles checkout anywhere. A link that global config's own spelling also passes through is
/// the user's layout (a linked `~/.config`). Any other link is the user's own only when it is
/// another name for a directory above the global config directory, placed in such a directory
/// itself, and not below the directory the path spells as its project: a linked `/home`, or a
/// link to the home directory placed beside it (see [`is_alias_above_global_config_dir`]). A
/// link to the global config directory itself (`~/cfg` or a project's `.mise`), one below the
/// project directory, or one placed in a directory that does not hold global config, such as a
/// checkout's `home` linked to the home directory, is a project's link to global config.
pub fn write_reaches_global_config_through_link(path: &Path) -> bool {
    let Some(global) = global_config_spelling(path) else {
        return false;
    };
    if global == path || resolve_for_write(path).is_none_or(|real| real == path) {
        return false;
    }
    let users_links = link_placements(&global)
        .map(|(_, placement)| placement)
        .collect::<Vec<_>>();
    let project = config_file::config_root::spelled_project(path);
    link_placements(path).any(|(spelled, placement)| {
        let below_project = spelled.starts_with(&project) && spelled != project;
        !users_links.contains(&placement)
            && (below_project
                || !is_alias_above_global_config_dir(spelled, &placement.0, path, &global))
    })
}

/// Whether `link`, a symlink on `path` placed in `link_dir` (resolved), is another name for a
/// directory above the directory of `global`, the spelling of the global config file `path`
/// reaches, and is placed in such a directory too: `/usr/home` for `/home`, or `~/../linkhome`
/// for `~`. The rest of `path` below the link must spell the global config file as `global`
/// does below that directory, so the link stands above the global config directory, which is
/// compared as spelled, before any link the two paths share is followed.
fn is_alias_above_global_config_dir(
    link: &Path,
    link_dir: &Path,
    path: &Path,
    global: &Path,
) -> bool {
    let (Ok(rest), Ok(target)) = (path.strip_prefix(link), link.canonicalize()) else {
        return false;
    };
    let Some(config_dir) = global.parent().map(|dir| match dir.parent() {
        Some(owner) if dir.ends_with("conf.d") => owner,
        _ => dir,
    }) else {
        return false;
    };
    let (mut placed_above, mut stands_above) = (false, false);
    for holder in config_dir.ancestors().skip(1) {
        let Ok(resolved) = holder.canonicalize() else {
            continue;
        };
        placed_above |= resolved == link_dir;
        stands_above |= resolved == target && global.strip_prefix(holder).is_ok_and(|r| r == rest);
    }
    placed_above && stands_above
}

/// The links (symlinks, and junctions on Windows) `path` passes through on the way to its file,
/// the file itself included: each as spelled in `path`, with where it is placed, the directory
/// that holds it (resolved) and its name there.
fn link_placements(
    path: &Path,
) -> impl Iterator<Item = (&Path, (PathBuf, std::ffi::OsString))> + '_ {
    path.ancestors()
        .filter(|p| config_file::config_root::is_link(p))
        .filter_map(|p| {
            let dir = p.parent()?.canonicalize().ok()?;
            Some((p, (dir, p.file_name()?.to_os_string())))
        })
}

/// Where global or system config is spelled for a file `path` resolves to: where discovery
/// found it, or for a file that does not exist yet, the global or system config directory (or
/// its `conf.d`, or a folder fragment's folder there) that `path`'s directory resolves to.
fn global_config_spelling(path: &Path) -> Option<PathBuf> {
    if let Some(global) = discovered_global_config(path) {
        return Some(global);
    }
    // A file that does not exist yet can still be a link, as `~/mise.toml` linked to a missing
    // `~/.config/mise/config.toml` is: the write creates the file the link leads to, so that is
    // the one compared with the global config directories.
    let real = resolve_for_write(path)?;
    // Discovery's lookup reuses resolutions made earlier in the command, so a file that has
    // become a link to the configured global or system config file since then is compared with
    // those files here, resolved again.
    if let Some(configured) = [
        env::MISE_GLOBAL_CONFIG_FILE.as_deref(),
        env::MISE_SYSTEM_CONFIG_FILE.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find(|configured| file::same_file(configured, &real))
    {
        return Some(configured.to_path_buf());
    }
    let dir = real.parent()?;
    let name = real.file_name()?;
    // The config directory, or its `conf.d`, may not exist yet either, as when it is inside the
    // project and the write would create it, so it is resolved through the part of it that
    // exists, the way `dir` is.
    global_config_dirs()
        .flat_map(|config| [config.to_path_buf(), config.join("conf.d")])
        .find(|candidate| file::same_file(candidate, dir))
        .map(|candidate| candidate.join(name))
        .or_else(|| global_folder_fragment(&real))
}

/// `path` with every link resolved, for a file that may not exist yet: its own link, if it is a
/// dangling one, and then its directory, through the part of it that exists, so a folder of
/// `conf.d` that the write would create is compared where the write creates it. A directory that
/// is itself a dangling link, as a project's `.mise` linked to a global config directory that
/// does not exist yet, is followed the way the write follows it (see
/// [`config_file::checked_write_destination`]), which creates the directory the link names. So is
/// a dangling link further up, as that `.mise` is for a `conf.d` below it.
fn resolve_for_write(path: &Path) -> Option<PathBuf> {
    if let Ok(real) = path.canonicalize() {
        return Some(real);
    }
    let target = crate::file::atomic_write_target(path).ok()?;
    Some(resolve_missing_dir(target.parent()?).join(target.file_name()?))
}

/// `dir` resolved through the part of it that exists, and then through each dangling link where
/// that part ends, so a directory below a link to a directory that does not exist yet is the one
/// the link names. Link chains are followed as far as the OS follows them.
fn resolve_missing_dir(dir: &Path) -> PathBuf {
    let mut resolved = file::desymlink_path(dir);
    for _ in 0..40 {
        let Some(link) = resolved
            .ancestors()
            .find(|dir| dir.parent().is_some_and(|parent| parent.exists()) && !dir.exists())
            .filter(|missing| missing.is_symlink())
        else {
            break;
        };
        let (Ok(target), Some(parent), Ok(rest)) = (
            std::fs::read_link(link),
            link.parent(),
            resolved.strip_prefix(link),
        ) else {
            break;
        };
        resolved = file::desymlink_path(&parent.join(target).join(rest));
    }
    resolved
}

/// Whether global or system config discovery loads `path` from its config
/// directory, followed through links to it such as a dotfiles checkout that the
/// global config dir links to, for some environment: a `config.staging.toml`
/// there is global config as soon as staging is selected, so a project's trust
/// must not reach it while staging is not. Other files below the directory,
/// such as a checkout's own `.mise/config.toml`, are project config. Only the
/// directory is resolved, so a project's own link to a global file does not
/// count. A directory that `MISE_GLOBAL_CONFIG_FILE` or
/// `MISE_SYSTEM_CONFIG_FILE` replaces holds no global config.
pub fn is_global_config_for_any_env(path: &Path) -> bool {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    let path = file::desymlink_path_cached(dir).join(name);
    // The environment that could select the file is the rest of its name after the first dot, as
    // in `config.prod.eu.toml` or `conf.d/node.prod.eu.local.toml`, with or without `.local`.
    let environments: Vec<String> = name
        .to_str()
        .and_then(|name| name.strip_suffix(".toml"))
        .and_then(|stem| stem.split_once('.'))
        .map(|(_, rest)| {
            [Some(rest), rest.strip_suffix(".local")]
                .into_iter()
                .flatten()
                .filter(|environment| !environment.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let incoming = [path.clone()].into_iter().collect();
    [
        (env::MISE_GLOBAL_CONFIG_FILE.is_none()).then_some(*dirs::CONFIG),
        (env::MISE_SYSTEM_CONFIG_FILE.is_none()).then_some(*dirs::SYSTEM_CONFIG),
    ]
    .into_iter()
    .flatten()
    .map(file::desymlink_path_cached)
    .filter(|global| path.starts_with(global))
    .any(|global| config_files_for_envs(&global, &incoming, &environments).contains(&path))
}

/// The path global or system config discovery found `path` at, if `path` is
/// global config. The two differ when `path` only resolves to that file, which
/// also holds for a symlink to it from a directory the user does not control,
/// so whatever global config derives from its location has to come from here.
pub(crate) fn discovered_global_config(path: &Path) -> Option<PathBuf> {
    config_set_get(&global_config_files(), path)
        .cloned()
        .or_else(|| config_set_get(&system_config_files(), path).cloned())
        .or_else(|| config_set_get(&TASK_ENV_GLOBAL_CONFIG_FILES.lock().unwrap(), path).cloned())
        .or_else(|| config_set_get(&TASK_ENV_SYSTEM_CONFIG_FILES.lock().unwrap(), path).cloned())
        // Override files are recognized by name and directory, so one that
        // `--override` has just created counts before discovery lists it.
        .or_else(|| {
            is_override_config(path)
                .then(|| path.file_name().map(|name| dirs::CONFIG.join(name)))
                .flatten()
        })
}

/// Whether `path` was loaded from a `[bootstrap].config_roots` root that global
/// or system config selected. The operator chose those roots, so safe mode
/// treats their bootstrap and dotfiles sections like global config even though
/// the files sit outside the global config directory. Every other setting in
/// them is still handled as project config.
fn is_global_bootstrap_root_config(path: &Path) -> bool {
    config_set_contains(&GLOBAL_BOOTSTRAP_ROOT_CONFIG_FILES.lock().unwrap(), path)
}

/// Whether safe mode drops `[bootstrap]`, `[dotfiles]` and `[dotfile_groups]`
/// from the config file at `path`. Applying them writes files, installs
/// packages, clones repositories and renders templates on the host, so only
/// operator-owned config may declare them in safe mode: global and system
/// config, and the `[bootstrap].config_roots` roots that config selects.
pub fn safe_mode_ignores_bootstrap(path: &Path) -> bool {
    Settings::safe_mode() && !is_global_config(path) && !is_global_bootstrap_root_config(path)
}

pub fn is_system_config(path: &Path) -> bool {
    config_set_contains(&system_config_files(), path)
        || config_set_contains(&TASK_ENV_SYSTEM_CONFIG_FILES.lock().unwrap(), path)
}

/// How global, override or system config discovery names `path`, when it is
/// one of those files: the name it has when found from outside its directory,
/// which differs from the name found from inside through a linked home.
pub(crate) fn discovered_global_spelling(path: &Path) -> Option<PathBuf> {
    [
        global_config_files(),
        override_config_files(),
        system_config_files(),
    ]
    .iter()
    .find_map(|set| config_set_get(set, path).cloned())
}

/// Membership test that tolerates symlinked path prefixes (e.g. Fedora Atomic's
/// `/home` -> `/var/home`, where the shell PWD and `$HOME` disagree on the
/// prefix). The fast path is raw equality (no filesystem hit); only on a miss do
/// we canonicalize via [`file::desymlink_path`], matching how `load_config_paths`
/// already dedupes config paths. Without this, a global config discovered via the
/// PWD prefix is not byte-equal to its `$HOME`-derived entry and is wrongly
/// treated as a local config (stripping global-only settings).
pub(super) fn config_set_contains(set: &IndexSet<PathBuf>, path: &Path) -> bool {
    config_set_get(set, path).is_some()
}

/// The member of `set` that [`config_set_contains`] matches `path` to.
fn config_set_get<'a>(set: &'a IndexSet<PathBuf>, path: &Path) -> Option<&'a PathBuf> {
    if let Some(p) = set.get(path) {
        return Some(p);
    }
    // This runs for every config file each time a tool resolves, so resolving
    // the same paths again would dominate short commands.
    let target = file::desymlink_path_cached(path);
    set.iter()
        .find(|p| file::desymlink_path_cached(p) == target)
}

pub(super) static GLOBAL_CONFIG_FILES: Lazy<Mutex<Option<IndexSet<PathBuf>>>> =
    Lazy::new(Default::default);

pub(super) static OVERRIDE_CONFIG_FILES: Lazy<Mutex<Option<IndexSet<PathBuf>>>> =
    Lazy::new(Default::default);

pub(super) static SYSTEM_CONFIG_FILES: Lazy<Mutex<Option<IndexSet<PathBuf>>>> =
    Lazy::new(Default::default);

/// Config files loaded from `[bootstrap].config_roots` that global config
/// declared; rebuilt on every config load. See [`is_global_bootstrap_root_config`].
pub(super) static GLOBAL_BOOTSTRAP_ROOT_CONFIG_FILES: Lazy<Mutex<IndexSet<PathBuf>>> =
    Lazy::new(Default::default);

/// Global and system config files loaded for a task's `mise_env`. The invocation's lists
/// leave out those of environments it did not select, which are global config all the same.
pub(super) static TASK_ENV_GLOBAL_CONFIG_FILES: Lazy<Mutex<IndexSet<PathBuf>>> =
    Lazy::new(Default::default);
pub(super) static TASK_ENV_SYSTEM_CONFIG_FILES: Lazy<Mutex<IndexSet<PathBuf>>> =
    Lazy::new(Default::default);

/// The override, global and system config files with `environments` active.
pub(crate) fn global_config_files_for_task(
    environments: &[String],
) -> (IndexSet<PathBuf>, IndexSet<PathBuf>, IndexSet<PathBuf>) {
    let overrides = match &*env::MISE_GLOBAL_CONFIG_FILE {
        Some(_) => IndexSet::new(),
        None => override_config_files_for_envs(environments),
    };
    let global = match &*env::MISE_GLOBAL_CONFIG_FILE {
        Some(file) => [file.clone()].into_iter().collect(),
        None => {
            let mut files = config_files_for_envs(&dirs::CONFIG, &Default::default(), environments);
            if !*env::MISE_USE_TOML {
                files.insert(home_tool_versions_path());
            }
            files
        }
    };
    let system = match &*env::MISE_SYSTEM_CONFIG_FILE {
        Some(file) => [file.clone()].into_iter().collect(),
        None => config_files_for_envs(&dirs::SYSTEM_CONFIG, &Default::default(), environments),
    };
    TASK_ENV_GLOBAL_CONFIG_FILES
        .lock()
        .unwrap()
        .extend(global.iter().cloned());
    TASK_ENV_SYSTEM_CONFIG_FILES
        .lock()
        .unwrap()
        .extend(system.iter().cloned());
    (overrides, global, system)
}

fn override_config_files_for_envs(environments: &[String]) -> IndexSet<PathBuf> {
    let mut files = vec![dirs::CONFIG.join("config.override.toml")];
    files.extend(
        environments
            .iter()
            .map(|environment| dirs::CONFIG.join(format!("config.{environment}.override.toml"))),
    );
    files.into_iter().filter(|p| p.is_file()).collect()
}

pub(crate) fn global_config_files() -> IndexSet<PathBuf> {
    let mut g = GLOBAL_CONFIG_FILES.lock().unwrap();
    if let Some(g) = &*g {
        return g.clone();
    }
    if let Some(global_config_file) = &*env::MISE_GLOBAL_CONFIG_FILE {
        return vec![global_config_file.clone()].into_iter().collect();
    }
    let mut config_files: IndexSet<PathBuf> = config_files_from_dir(&dirs::CONFIG);
    if !*env::MISE_USE_TOML {
        // only add ~/.tool-versions if MISE_CONFIG_FILE is not set
        // because that's how the user overrides the default
        config_files.insert(home_tool_versions_path());
    };
    *g = Some(config_files.clone());
    config_files
}

/// The global override files, lowest precedence first: `config.override.toml`, then
/// `config.{env}.override.toml` for each active `MISE_ENV`, later environments winning.
///
/// This tier ranks above every project config file, including `mise.local.toml`, so a user
/// can force a section of their own config over whatever a project declares. It is not
/// part of [`global_config_files`]: that set keeps its position below project config and
/// is where default writes land. `MISE_GLOBAL_CONFIG_FILE` names the only global config,
/// so it disables this tier.
pub(crate) fn override_config_files() -> IndexSet<PathBuf> {
    let mut o = OVERRIDE_CONFIG_FILES.lock().unwrap();
    if let Some(o) = &*o {
        return o.clone();
    }
    if env::MISE_GLOBAL_CONFIG_FILE.is_some() {
        return IndexSet::new();
    }
    let files = override_config_files_for_envs(&env::MISE_ENV_WITH_AUTO);
    *o = Some(files.clone());
    files
}

pub(crate) fn system_config_files() -> IndexSet<PathBuf> {
    let mut s = SYSTEM_CONFIG_FILES.lock().unwrap();
    if let Some(s) = &*s {
        return s.clone();
    }
    if let Some(p) = &*env::MISE_SYSTEM_CONFIG_FILE {
        return vec![p.clone()].into_iter().collect();
    }
    let config_files = config_files_from_dir(&dirs::SYSTEM_CONFIG);
    *s = Some(config_files.clone());
    config_files
}

/// Config files in a global/system config dir, lowest precedence first: `conf.d`,
/// then `config.toml`/`mise.toml`, then the `.local` variants.
fn config_files_from_dir(dir: &Path) -> IndexSet<PathBuf> {
    config_files_with_incoming(dir, &Default::default())
}

/// Discover the configuration that would exist after an incoming batch,
/// using the same precedence and environment selection as live discovery.
pub(crate) fn config_files_with_incoming(
    dir: &Path,
    incoming: &std::collections::BTreeSet<PathBuf>,
) -> IndexSet<PathBuf> {
    config_files_for_envs(dir, incoming, &env::MISE_ENV_WITH_AUTO)
}

/// [`config_files_with_incoming`] for the given environments instead of the selected ones.
fn config_files_for_envs(
    dir: &Path,
    incoming: &std::collections::BTreeSet<PathBuf>,
    environments: &[String],
) -> IndexSet<PathBuf> {
    let mut files = IndexSet::new();
    let env_conf_d = env::global_env_conf_d();
    let conf_dir = dir.join("conf.d");
    let conf_files: std::collections::BTreeSet<PathBuf> = file::ls(&conf_dir)
        .unwrap_or_default()
        .into_iter()
        .chain(
            incoming
                .iter()
                .filter(|p| p.parent() == Some(&conf_dir))
                .cloned(),
        )
        .collect();
    // Folder fragments (`conf.d/<name>/mise.toml`) are found by their folder, so an
    // incoming batch can introduce one through any of its files.
    let conf_folders: std::collections::BTreeSet<PathBuf> = conf_files
        .iter()
        .filter(|p| p.is_dir())
        .cloned()
        .chain(
            incoming
                .iter()
                .filter_map(|p| p.parent())
                .filter(|folder| folder.parent() == Some(&conf_dir))
                .map(Path::to_path_buf),
        )
        .filter(|folder| {
            folder
                .file_name()
                .is_some_and(|name| !name.to_string_lossy().starts_with('.'))
        })
        .collect();
    let mut conf_folders: Vec<_> = conf_folders.into_iter().collect();
    if dir == *dirs::CONFIG {
        conf_folders.extend(super::conf_d::folders(dir, environments));
        conf_folders.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    }
    let conf_folder_files = |name: &str| {
        conf_folders
            .iter()
            .map(|folder| folder.join(name))
            .collect::<Vec<_>>()
    };
    for p in &conf_files {
        if let Some(file_name) = p.file_name().map(|f| f.to_string_lossy().to_string())
            && !file_name.starts_with(".")
            && file_name.ends_with(".toml")
            && (!env_conf_d || !(is_environment_conf_d_file(p) || is_local_conf_d_file(p)))
        {
            warn_on_dotted_conf_d_file(p);
            files.insert(p.clone());
        }
    }
    files.extend(conf_folder_files("mise.toml"));
    files.extend([dir.join("config.toml"), dir.join("mise.toml")]);
    for environment in environments {
        if env_conf_d {
            files.extend(conf_d_environment_candidates(
                &conf_files,
                environment,
                false,
            ));
        }
        files.extend(conf_folder_files(&format!("mise.{environment}.toml")));
        files.extend([
            dir.join(format!("config.{environment}.toml")),
            dir.join(format!("mise.{environment}.toml")),
        ]);
    }
    if env_conf_d {
        files.extend(
            conf_files
                .iter()
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|name| !name.to_string_lossy().starts_with('.'))
                        && is_local_conf_d_file(p)
                })
                .cloned(),
        );
    }
    files.extend(conf_folder_files("mise.local.toml"));
    files.extend([dir.join("config.local.toml"), dir.join("mise.local.toml")]);
    for environment in environments {
        if env_conf_d {
            files.extend(conf_d_environment_candidates(
                &conf_files,
                environment,
                true,
            ));
        }
        files.extend(conf_folder_files(&format!("mise.{environment}.local.toml")));
        files.extend([
            dir.join(format!("config.{environment}.local.toml")),
            dir.join(format!("mise.{environment}.local.toml")),
        ]);
    }
    files
        .into_iter()
        .filter(|p| p.is_file() || incoming.contains(p))
        .collect()
}

pub(super) fn conf_d_environment_files(dir: &Path, environment: &str, local: bool) -> Vec<PathBuf> {
    conf_d_environment_candidates(
        &file::ls(&dir.join("conf.d"))
            .unwrap_or_default()
            .into_iter()
            .collect(),
        environment,
        local,
    )
}

fn conf_d_environment_candidates(
    candidates: &std::collections::BTreeSet<PathBuf>,
    environment: &str,
    local: bool,
) -> Vec<PathBuf> {
    candidates
        .iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| !name.starts_with('.'))
                && conf_d_file_environment(path) == Some((environment, local))
        })
        .cloned()
        .collect()
}

/// Global config files that may receive a write. Environment-specific files such as
/// `config.work.toml` are loaded when that environment is active but are never a default
/// target: with no `config.toml` yet, `mise use -g` creates one rather than putting a
/// machine-local tool into an environment module.
pub(super) fn global_write_candidates() -> IndexSet<PathBuf> {
    let envs = &*env::MISE_ENV_WITH_AUTO;
    global_config_files()
        .into_iter()
        .filter(|p| !is_active_env_config_file(p, envs))
        .collect()
}

/// Whether this machine's own config has a file for the environment `name`, which
/// has to be active. `system_only` leaves out the global config.
pub fn machine_has_environment_file(name: &str, system_only: bool) -> bool {
    let name = [name.to_string()];
    let global = if system_only {
        IndexSet::new()
    } else {
        global_config_files()
    };
    global
        .iter()
        .chain(&system_config_files())
        .any(|path| is_active_env_config_file(path, &name))
}

pub(super) fn is_active_env_config_file(path: &Path, envs: &[String]) -> bool {
    let Some(stem) = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".toml"))
    else {
        return false;
    };
    // An environment name may itself end in `.local`, so test the whole stem first.
    let local_stripped = stem.strip_suffix(".local");
    envs.iter().any(|e| {
        [Some(stem), local_stripped]
            .into_iter()
            .flatten()
            .any(|s| s.strip_suffix(e.as_str()).is_some_and(|r| r.ends_with('.')))
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_config_set_contains_matches_symlinked_prefix() {
        // Regression for https://github.com/jdx/mise/discussions/10483:
        // a global config discovered via a symlinked path prefix (e.g. Fedora
        // Atomic's `/home` -> `/var/home`) must still be recognized as global.
        let tmp = TempDir::new().unwrap();
        let real_dir = tmp.path().join("real");
        fs::create_dir_all(&real_dir).unwrap();
        let real_file = real_dir.join("config.toml");
        fs::write(&real_file, "").unwrap();
        // Symlinked alias of the dir, mimicking `/home` -> `/var/home`.
        let link_dir = tmp.path().join("link");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        let aliased_file = link_dir.join("config.toml");

        let mut set = IndexSet::new();
        set.insert(real_file.clone());

        // exact match (fast path)
        assert!(config_set_contains(&set, &real_file));
        // same file reached via a symlinked prefix — false before the fix
        assert!(config_set_contains(&set, &aliased_file));
        // an unrelated path is not a member
        assert!(!config_set_contains(&set, &real_dir.join("other.toml")));
    }
}
