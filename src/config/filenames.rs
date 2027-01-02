use super::settings::Settings;
use crate::{backend, env};
use indexmap::IndexSet;
use itertools::Itertools;
use jdx_err::Result;
use path_absolutize::Absolutize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock as Lazy, Mutex};
use tokio::task::JoinSet;

use super::discovery::{
    all_dirs_from, config_glob, config_path_is_ignored, load_config_paths, load_config_paths_from,
};
use super::global_config::is_override_config;
use super::{config_file, settings};

/// The filenames `mise trust` looks for. Idiomatic version files need trust
/// only in paranoid mode, so only then are they listed.
///
/// Finding the idiomatic filenames loads the tool backends. If that fails,
/// this falls back to the default filenames with a warning rather than failing
/// the trust command: it only widens what a pathless `mise trust` looks for.
pub async fn trust_config_filenames() -> Vec<String> {
    if !Settings::get().paranoid.config() {
        return DEFAULT_CONFIG_FILENAMES.clone();
    }
    if let Err(err) = backend::load_tools().await {
        warn!("could not look for idiomatic version files: {err:#}");
        return DEFAULT_CONFIG_FILENAMES.clone();
    }
    load_idiomatic_filenames()
        .await
        .into_keys()
        .chain(DEFAULT_CONFIG_FILENAMES.iter().cloned())
        .unique()
        .collect()
}

/// Every config path [`Config::load`] considers, idiomatic version files included, from the
/// highest precedence down, with the idiomatic filenames it looked for. A file that is skipped,
/// such as an untrusted one, is still in the list.
///
/// [`Config::load`]: super::Config::load
pub async fn config_paths_in_load_order() -> Vec<PathBuf> {
    discover_config_paths().await.0
}

/// The names of the version files, such as `.nvmrc`, that [`discover_config_paths`] last looked for.
static VERSION_FILENAMES: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub(crate) fn enabled_version_filenames() -> Vec<String> {
    VERSION_FILENAMES.lock().unwrap().clone()
}

pub(super) async fn discover_config_paths() -> (Vec<PathBuf>, BTreeMap<String, Vec<String>>) {
    let idiomatic_files = measure!("config::load idiomatic_files", {
        load_idiomatic_filenames().await
    });
    *VERSION_FILENAMES.lock().unwrap() = idiomatic_files.keys().cloned().collect();
    let config_filenames = idiomatic_files
        .keys()
        .chain(DEFAULT_CONFIG_FILENAMES.iter())
        .cloned()
        .collect_vec();
    let config_paths = measure!("config::load config_paths", {
        load_config_paths(&config_filenames, false)
    });
    (config_paths, idiomatic_files)
}

pub(super) async fn load_idiomatic_filenames() -> BTreeMap<String, Vec<String>> {
    let settings = Settings::get();
    let enable_tools = settings.idiomatic_version_file_enable_tools.clone();
    let disable_files = settings.idiomatic_version_file_disable_files.clone();
    if !settings.idiomatic_version_file_disable_tools.is_empty() {
        deprecated!(
            "idiomatic_version_file_disable_tools",
            "is deprecated, use idiomatic_version_file_enable_tools instead"
        );
    }
    load_idiomatic_filenames_for_tools(&enable_tools, &disable_files).await
}

/// Same as [`load_idiomatic_filenames`] but for explicit `enable_tools`/`disable_files` rather
/// than the process-wide `Settings::get()` snapshot. Used by monorepo union resolution, where a
/// config root's own `idiomatic_version_file_enable_tools` can differ from the settings
/// resolved from the invocation directory (see [`idiomatic_filenames_for_root`]).
async fn load_idiomatic_filenames_for_tools(
    enable_tools: &BTreeSet<String>,
    disable_files: &BTreeSet<String>,
) -> BTreeMap<String, Vec<String>> {
    if enable_tools.is_empty() {
        return BTreeMap::new();
    }
    let mut jset = JoinSet::new();
    for tool in backend::list() {
        let enable_tools = enable_tools.clone();
        let disable_files = disable_files.clone();
        jset.spawn(async move {
            if !enable_tools.contains(tool.id()) {
                return vec![];
            }
            match tool.idiomatic_filenames().await {
                Ok(filenames) => filenames
                    .iter()
                    .filter(|filename| {
                        !idiomatic_version_file_disabled(&disable_files, tool.id(), filename)
                    })
                    .map(|f| (f.to_string(), tool.id().to_string()))
                    .collect::<Vec<_>>(),
                Err(err) => {
                    eprintln!("Error: {err}");
                    vec![]
                }
            }
        });
    }
    let idiomatic = jset
        .join_all()
        .await
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

    let mut idiomatic_filenames = BTreeMap::new();
    for (filename, plugin) in idiomatic {
        idiomatic_filenames
            .entry(filename)
            .or_insert_with(Vec::new)
            .push(plugin);
    }
    idiomatic_filenames
}

pub(super) fn idiomatic_version_file_disabled(
    disable_files: &BTreeSet<String>,
    tool: &str,
    filename: &str,
) -> bool {
    disable_files.iter().any(|entry| {
        entry
            .rsplit_once(':')
            .is_some_and(|(disabled_tool, disabled_filename)| {
                disabled_tool == tool && disabled_filename == filename
            })
    })
}

/// Resolves idiomatic version filenames for a single monorepo config root through the
/// canonical settings loader.
///
/// `Settings::get()` is a process-wide snapshot rooted at the invocation directory. Resolving
/// from the monorepo config root keeps normal environment, hierarchy, global/system, safe-mode,
/// and `--no-config` behavior without maintaining a second precedence implementation.
/// Like the main settings load, it skips the `[settings]` of untrusted project configs, so
/// a subproject cannot turn on idiomatic version files for itself before it is trusted.
pub(super) async fn idiomatic_filenames_for_root(
    root: &Path,
    default_idiomatic_filenames: &BTreeMap<String, Vec<String>>,
) -> Result<BTreeMap<String, Vec<String>>> {
    let rooted = settings::IdiomaticVersionFileSettings::resolve_from(
        root,
        settings::SettingsLoadPolicy::TRUSTED_HIERARCHY,
    )?;
    if rooted == settings::IdiomaticVersionFileSettings::current() {
        return Ok(default_idiomatic_filenames.clone());
    }
    Ok(load_idiomatic_filenames_for_tools(&rooted.enable_tools, &rooted.disable_files).await)
}

/// Shared (non-`.local`) config filenames for one directory, lowest precedence first.
/// `DEFAULT_CONFIG_FILENAMES` places the environment files and then the `.local`
/// overrides above these.
static SHARED_CONFIG_FILENAMES: Lazy<IndexSet<String>> = Lazy::new(|| {
    shared_config_filenames(
        env::MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES.as_ref(),
        &env::MISE_OVERRIDE_CONFIG_FILENAMES,
    )
});

/// `SHARED_CONFIG_FILENAMES` with the override lists injected, so tests can
/// cover them without touching global state.
///
/// Every entry is expanded as a glob pattern in each directory on the way up to
/// the root. The configured names are filenames, not patterns, and a project
/// `.miserc.toml` sets the overrides before anything is trusted: unescaped, `**`
/// would walk the whole filesystem and `*` would load every file in every
/// ancestor directory as a config.
fn shared_config_filenames(
    override_tool_versions_filenames: Option<&IndexSet<String>>,
    override_config_filenames: &IndexSet<String>,
) -> IndexSet<String> {
    let escape = |s: &String| glob::Pattern::escape(s);
    let mut paths: IndexSet<String> = IndexSet::new();
    if let Some(o) = override_tool_versions_filenames {
        paths.extend(o.iter().map(escape));
    } else {
        paths.extend([
            ".tool-versions".to_string(),
            escape(&env::MISE_DEFAULT_TOOL_VERSIONS_FILENAME), // .tool-versions
        ]);
    }
    if !override_config_filenames.is_empty() {
        paths.extend(override_config_filenames.iter().map(escape))
    } else {
        let (before_default, after_default) = MISE_CONFIG_FILENAMES.split_at(12);
        paths.extend(before_default.iter().map(|s| s.to_string()));
        paths.insert(escape(&env::MISE_DEFAULT_CONFIG_FILENAME)); // mise.toml
        paths.extend(after_default.iter().map(|s| s.to_string()));
    }

    paths
}

/// mise's own shared config filename patterns, lowest precedence first. The
/// default config filename goes after the twelfth.
const MISE_CONFIG_FILENAMES: [&str; 13] = [
    ".config/mise/conf.d/*.toml",
    ".config/mise/conf.d/*/mise.toml",
    ".config/mise/config.toml",
    ".config/mise/mise.toml",
    ".config/mise.toml",
    ".mise/conf.d/*.toml",
    ".mise/conf.d/*/mise.toml",
    ".mise/config.toml",
    "mise/conf.d/*.toml",
    "mise/conf.d/*/mise.toml",
    "mise/config.toml",
    "mise.toml",
    ".mise.toml",
];

/// mise's own `.local` config filename patterns, lowest precedence first. The
/// `conf.d/*.local.toml` patterns load only with `env_conf_d`; without it,
/// `conf.d/*.toml` loads those fragments with the shared ones.
const LOCAL_CONFIG_FILENAMES: [&str; 13] = [
    ".config/mise/conf.d/*.local.toml",
    ".config/mise/conf.d/*/mise.local.toml",
    ".config/mise/config.local.toml",
    ".config/mise/mise.local.toml",
    ".config/mise.local.toml",
    ".mise/conf.d/*.local.toml",
    ".mise/conf.d/*/mise.local.toml",
    ".mise/config.local.toml",
    "mise/conf.d/*.local.toml",
    "mise/conf.d/*/mise.local.toml",
    "mise/config.local.toml",
    "mise.local.toml",
    ".mise.local.toml",
];

/// The config filenames that the `MISE_OVERRIDE_*_FILENAMES` and `MISE_DEFAULT_*_FILENAME`
/// environment variables set, without the ones a `.miserc.toml` adds.
fn user_config_filenames() -> Vec<String> {
    user_config_filenames_from(|var| std::env::var(var).ok())
}

/// [`user_config_filenames`] reading the variables through `var`, so tests need no global state.
/// `MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES=none` turns `.tool-versions` discovery off, as in
/// `env::MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES`: it names no file, and counting it would let an
/// env file named `none` trust its directory.
fn user_config_filenames_from(var: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut names = vec![];
    for name in [
        "MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES",
        "MISE_OVERRIDE_CONFIG_FILENAMES",
    ] {
        if let Some(value) = var(name) {
            if name == "MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES" && value == "none" {
                continue;
            }
            names.extend(value.split(':').filter(|s| !s.is_empty()).map(String::from));
        }
    }
    for name in [
        "MISE_DEFAULT_TOOL_VERSIONS_FILENAME",
        "MISE_DEFAULT_CONFIG_FILENAME",
    ] {
        if let Some(value) = var(name).filter(|v| !v.is_empty()) {
            names.push(value);
        }
    }
    names
}

/// Whether `path` is found under one of mise's own config filenames, for any environment, or
/// under a name that the `MISE_OVERRIDE_*_FILENAMES` and `MISE_DEFAULT_*_FILENAME` environment
/// variables set. A name that only a `.miserc.toml` adds does not count: a project's
/// `.miserc.toml` loads before anything is trusted, so it must not decide what an approval of a
/// file covers. Environment files count for every environment, as the trust of their root
/// covers them (`config_files_in_dir_for_any_env`), not only for the ones `MISE_ENV`, which a
/// `.miserc.toml` can set, selects.
///
/// The search starts in the directory holding `path`, so it covers every directory above the
/// file whatever directory mise runs in: `mise trust app/.mise/config.staging.toml` from the
/// parent decides the same as from inside `app`.
pub fn has_own_config_filename(path: &Path) -> bool {
    let start = path
        .absolutize()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| env::current_dir().unwrap_or_default());
    has_own_config_filename_from(path, &start, &user_config_filenames())
}

/// [`has_own_config_filename`] searching from `start` with the operator-set names `user_names`.
fn has_own_config_filename_from(path: &Path, start: &Path, user_names: &[String]) -> bool {
    // A name the user set counts wherever the file is: the search below only looks in the
    // working directory and the ones above it, and would miss `child/project.toml`.
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| user_names.iter().any(|user| user == name))
    {
        return true;
    }
    let mut names: Vec<String> = [".tool-versions"]
        .into_iter()
        .chain(MISE_CONFIG_FILENAMES)
        .chain(LOCAL_CONFIG_FILENAMES)
        .map(String::from)
        .collect();
    let Ok(path) = path.absolutize() else {
        return false;
    };
    // mise's own names are matched against the path as given first: discovery keeps one path
    // per file, so with `.mise.toml` linking to `mise.toml` it drops `mise.toml`, which is still
    // one of mise's own configs.
    if names.iter().any(|name| path_tail_matches(&path, name)) {
        return true;
    }
    names.extend(user_names.iter().map(|name| glob::Pattern::escape(name)));
    let is_path = |config: &PathBuf| config.absolutize().is_ok_and(|config| config == path);
    if load_config_paths_from(start, &names, true)
        .iter()
        .any(is_path)
    {
        return true;
    }
    // Environment files, matched without the `MISE_ENV` filter loading applies, as
    // `config_files_in_dir_for_any_env` matches them for the trust of their root. With
    // `env_conf_d` on, loading also skips dotted `conf.d` fragments of other environments.
    let any_env: Vec<String> = any_env_config_patterns()
        .into_iter()
        .chain(
            [".config/mise", "mise", ".mise"]
                .into_iter()
                .map(|prefix| format!("{prefix}/conf.d/*.toml")),
        )
        .collect();
    all_dirs_from(start).unwrap_or_default().iter().any(|dir| {
        any_env
            .iter()
            .any(|pattern| config_glob(dir, pattern).iter().any(is_path))
    })
}

/// Whether the last components of `path` match the config filename pattern `pattern`, one
/// component for each of the pattern's, so `.config/mise/conf.d/*.toml` matches
/// `app/.config/mise/conf.d/web.toml` and not `app/web.toml`.
fn path_tail_matches(path: &Path, pattern: &str) -> bool {
    let Ok(glob) = glob::Pattern::new(pattern) else {
        return false;
    };
    let wanted = Path::new(pattern).components().count();
    let components: Vec<_> = path.components().collect();
    if components.len() < wanted {
        return false;
    }
    let tail: PathBuf = components[components.len() - wanted..].iter().collect();
    let options = glob::MatchOptions {
        require_literal_separator: true,
        require_literal_leading_dot: true,
        ..Default::default()
    };
    tail.to_str()
        .is_some_and(|tail| glob.matches_with(&tail.replace('\\', "/"), options))
}

/// mise's own environment config filename patterns with the environment left open: they match
/// `mise.staging.toml`, `.config/mise/config.prod.local.toml` and
/// `mise/conf.d/web/mise.dev.toml` whatever `MISE_ENV` selects. `conf.d/*.toml` already holds
/// the dotted `conf.d` fragments.
pub(super) fn any_env_config_patterns() -> Vec<String> {
    [".config/mise", "mise", ".mise"]
        .into_iter()
        .flat_map(|prefix| {
            [
                format!("{prefix}.*.toml"),
                format!("{prefix}/config.*.toml"),
                format!("{prefix}/conf.d/*/mise.*.toml"),
            ]
        })
        .collect()
}

/// The mise configs and dotenv files in `dirs`, the folders above them and the user's and the
/// system's config folder, whether or not anything selects them.
#[cfg(nix_store)]
pub(crate) fn all_config_files(dirs: &[&Path]) -> BTreeSet<PathBuf> {
    let any_env = any_env_config_patterns();
    let patterns = (MISE_CONFIG_FILENAMES.into_iter())
        .chain(LOCAL_CONFIG_FILENAMES)
        .chain([".env", ".env.*"])
        .chain(any_env.iter().map(String::as_str))
        .collect_vec();
    let above: BTreeSet<_> = dirs.iter().flat_map(|dir| dir.ancestors()).collect();
    let above = (above.into_iter()).flat_map(|dir| patterns.iter().map(move |p| (dir, *p)));
    let global = [*crate::dirs::CONFIG, *crate::dirs::SYSTEM_CONFIG];
    let global = (global.into_iter())
        .flat_map(|dir| ["*.toml", "conf.d/*.toml", "conf.d/*/*.toml"].map(|p| (dir, p)));
    (above.chain(global))
        .flat_map(|(dir, pattern)| config_glob(dir, pattern))
        .collect()
}

/// `.local` override filenames for one directory, lowest precedence first. They
/// outrank every shared and environment file in the same directory, except the
/// environment-specific `.local` files. `MISE_OVERRIDE_CONFIG_FILENAMES` replaces
/// these together with the shared filenames.
static LOCAL_OVERRIDE_CONFIG_FILENAMES: Lazy<Vec<&'static str>> = Lazy::new(|| {
    if !env::MISE_OVERRIDE_CONFIG_FILENAMES.is_empty() {
        return vec![];
    }
    LOCAL_CONFIG_FILENAMES.to_vec()
});

/// Config filename patterns for a single MISE_ENV environment, in precedence order
/// (later wins). `local` selects the `mise.{env}.local.toml` family instead of
/// `mise.{env}.toml`.
pub(super) fn env_config_patterns(env: &str, local: bool) -> Vec<String> {
    env_config_patterns_with_conf_d(env, local, env::env_conf_d())
}

/// `env_config_patterns` with the `env_conf_d` decision injected, so tests can
/// cover both sides of the migration without touching global state.
fn env_config_patterns_with_conf_d(env: &str, local: bool, env_conf_d: bool) -> Vec<String> {
    let env = glob::Pattern::escape(env);
    let env = if local { format!("{env}.local") } else { env };
    let mut patterns = vec![];
    for dir in [".config/mise", "mise", ".mise"] {
        if env_conf_d {
            patterns.push(format!("{dir}/conf.d/*.{env}.toml"));
        }
        patterns.extend([
            format!("{dir}/conf.d/*/mise.{env}.toml"),
            format!("{dir}/config.{env}.toml"),
            format!("{dir}.{env}.toml"),
        ]);
    }
    patterns
}

/// Whether a directory above `dir` has a config file for the environment `env`.
/// Dotted `conf.d` fragments count also where `env_conf_d` is off.
pub fn environment_file_above(dir: &Path, env: &str) -> bool {
    let patterns = [false, true]
        .into_iter()
        .flat_map(|local| env_config_patterns_with_conf_d(env, local, true))
        .collect_vec();
    dir.ancestors().skip(1).any(|dir| {
        patterns
            .iter()
            .any(|pattern| config_glob(dir, pattern).into_iter().any(|p| p.is_file()))
    })
}

pub static DEFAULT_CONFIG_FILENAMES: Lazy<Vec<String>> = Lazy::new(|| {
    layer_config_filenames(
        SHARED_CONFIG_FILENAMES.iter().map(String::as_str),
        LOCAL_OVERRIDE_CONFIG_FILENAMES.iter().copied(),
        &env::MISE_ENV_WITH_AUTO,
    )
});

/// [`DEFAULT_CONFIG_FILENAMES`] for `envs` instead of the selected environments.
pub(super) fn default_config_filenames_for(envs: &[String]) -> Vec<String> {
    layer_config_filenames(
        SHARED_CONFIG_FILENAMES.iter().map(String::as_str),
        LOCAL_OVERRIDE_CONFIG_FILENAMES.iter().copied(),
        envs,
    )
}

/// Config filename patterns for one directory, lowest precedence first:
/// `mise.toml` < `mise.{env}.toml` < `mise.local.toml` < `mise.{env}.local.toml`.
/// The global config directory uses the same order (`config_files_with_incoming`),
/// so a directory's files rank the same way whether it is found by walking up from
/// the cwd or as the global config.
fn layer_config_filenames<'a>(
    shared: impl IntoIterator<Item = &'a str>,
    local: impl IntoIterator<Item = &'a str>,
    envs: &[String],
) -> Vec<String> {
    let shared = shared.into_iter().map(String::from);
    // The walk reaches the global config directory from the home directory, and
    // its fragments follow the global decision, so list the environment
    // fragments when either decision is on; `load_config_glob` drops them where
    // the directory's own decision is off.
    let env_conf_d = env::env_conf_d() || env::global_env_conf_d();
    let env_shared = envs
        .iter()
        .flat_map(|env| env_config_patterns_with_conf_d(env, false, env_conf_d));
    let local = local.into_iter().map(String::from);
    let env_local = envs
        .iter()
        .flat_map(|env| env_config_patterns_with_conf_d(env, true, env_conf_d));
    shared
        .chain(env_shared)
        .chain(local)
        .chain(env_local)
        .collect()
}

pub(crate) static TOML_CONFIG_FILENAMES: Lazy<Vec<String>> = Lazy::new(|| {
    DEFAULT_CONFIG_FILENAMES
        .iter()
        .filter(|s| s.ends_with(".toml"))
        .map(|s| s.to_string())
        .collect()
});

pub(super) static TOML_CONFIG_MATCHERS: Lazy<Vec<globset::GlobSet>> = Lazy::new(|| {
    TOML_CONFIG_FILENAMES
        .iter()
        .filter_map(|pattern| {
            config_file::compile_path_glob(pattern)
                .map_err(|e| warn!("failed to compile config glob pattern {pattern}: {e}"))
                .ok()
        })
        .collect()
});

/// Every loaded config file except the global override files, which are never a
/// default target: `mise trust` and `mise untrust` pick `.first()` of this set.
pub static ALL_CONFIG_FILES: Lazy<IndexSet<PathBuf>> = Lazy::new(|| {
    load_config_paths(&DEFAULT_CONFIG_FILENAMES, false)
        .into_iter()
        .filter(|p| !is_override_config(p))
        .collect()
});

/// The config files discovery found but left out because they are ignored.
///
/// Decided by [`config_path_is_ignored`], the check discovery itself makes, so a file is listed
/// here exactly when it is not loaded: `trusted_config_paths` matched against the project that
/// holds a link, and a global config that the ignore of a home-directory project leaves loaded.
pub static IGNORED_CONFIG_FILES: Lazy<IndexSet<PathBuf>> = Lazy::new(|| {
    load_config_paths(&DEFAULT_CONFIG_FILENAMES, true)
        .into_iter()
        .filter(|p| config_path_is_ignored(p, false))
        .collect()
});

#[cfg(all(test, unix))]
mod tests;
