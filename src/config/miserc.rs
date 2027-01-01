//! Early initialization settings from .miserc.toml and .miserc.local.toml
//!
//! This module handles loading settings that need to be known before the main
//! config files are parsed. The primary use case is setting MISE_ENV, which
//! determines which environment-specific config files (e.g., mise.development.toml)
//! to load.

use crate::config::SettingsExt;
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use indexmap::IndexSet;
use jdx_err::Result;
use path_absolutize::Absolutize;
use tera::Context;

use crate::config::config_file::diagnostic::toml_parse_error;
use crate::config::settings::{MisercSettings, warn_while_loading_settings};
use crate::config::windows_share::skip_config_on_share;
use crate::dirs;
use crate::env;
use crate::env_diff::EnvMap;
use crate::file;
use crate::tera::{
    TeraEngine, contains_template_syntax, get_miserc_tera, render_str, render_str_with_env,
    take_tera_accessed_files,
};

static MISERC: OnceLock<MisercSettings> = OnceLock::new();
static INVOCATION_CWD: OnceLock<Option<PathBuf>> = OnceLock::new();
static STARTUP_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Load operator-owned environment selection without discovering project files.
pub(crate) fn init_global_only() {
    let _ = MISERC.set(load_global_miserc_settings());
    let _ = take_tera_accessed_files();
}

/// Merge the system and global miserc files, skipping project files found
/// from the working directory.
fn load_global_miserc_settings() -> MisercSettings {
    load_global_miserc_settings_from(startup_dir())
}

/// [`load_global_miserc_settings`] with `cwd` as what templates see as the
/// working directory.
fn load_global_miserc_settings_from(cwd: Option<&Path>) -> MisercSettings {
    if super::Settings::no_config() {
        return MisercSettings::default();
    }
    let mut settings = MisercSettings::default();
    // A broken file must not block credentials or discard another valid layer.
    for path in [
        env::MISE_SYSTEM_CONFIG_DIR.join("miserc.toml"),
        dirs::CONFIG.join("miserc.toml"),
        dirs::CONFIG.join("miserc.local.toml"),
    ] {
        if let Ok(layer) = load_miserc_files_from(vec![path], cwd) {
            merge_settings(&mut settings, layer);
        }
    }
    settings
}

/// Initialize miserc settings by loading shared and local miserc files.
/// This must be called early in the initialization process, before
/// MISE_ENV or other early settings are accessed.
///
/// `cd` is the directory `--cd` or `MISE_CD` names. mise changes to it only
/// once the settings load, which is after this, so project files are searched
/// for from it here, as a run started there would.
pub fn init(cd: Option<&Path>) -> Result<()> {
    let cwd = invocation_cwd();
    // `main` initializes this before its hook-env fast path, and `cli::run`
    // calls again when that path falls through; a second load would only be
    // discarded.
    if MISERC.get().is_some() {
        return Ok(());
    }
    // A `cd` that is not a directory is reported once arguments are parsed.
    if let Some(dir) = cd
        .map(|cd| cwd.map_or_else(|| cd.to_path_buf(), |cwd| cwd.join(cd)))
        .filter(|dir| dir.is_dir())
    {
        let _ = STARTUP_DIR.set(dunce::canonicalize(&dir).unwrap_or(dir));
    }
    let settings = load_miserc_settings()?;
    let _ = MISERC.set(settings);
    // Discard any files tracked via hash_file/file_size/last_modified during miserc
    // template rendering. Those filters write to TERA_ACCESSED_FILES (used by hook-env
    // for file-watch detection), but miserc is loaded before config and should not
    // contribute to that list.
    let _ = take_tera_accessed_files();
    Ok(())
}

/// The working directory mise was invoked from, before settings such as `cd`
/// change the process working directory.
pub(crate) fn invocation_cwd() -> Option<&'static Path> {
    INVOCATION_CWD
        .get_or_init(|| std::env::current_dir().ok())
        .as_deref()
}

/// The directory this run counts as started in: the one `--cd` or `MISE_CD`
/// names, or else the one mise was invoked from.
pub(super) fn startup_dir() -> Option<&'static Path> {
    STARTUP_DIR
        .get()
        .map(PathBuf::as_path)
        .or_else(invocation_cwd)
}

/// Get the loaded miserc settings, or default if not initialized.
pub(crate) fn get() -> &'static MisercSettings {
    if super::Settings::is_package_query() || super::Settings::no_config() {
        static QUERY_MISERC: std::sync::LazyLock<MisercSettings> =
            std::sync::LazyLock::new(MisercSettings::default);
        return &QUERY_MISERC;
    }
    MISERC.get_or_init(|| {
        let settings = load_miserc_settings().unwrap_or_default();
        let _ = take_tera_accessed_files();
        settings
    })
}

/// Get the MISE_ENV value from miserc, if set.
pub(crate) fn get_env() -> Option<&'static Vec<String>> {
    get().env.as_ref()
}

/// Expand each set name in `names` to the environments of the set, keeping the
/// order and the first occurrence of an environment. Other names pass through.
pub(crate) fn expand_env_sets(names: Vec<String>) -> Vec<String> {
    expand_with(names, get().env_sets.as_ref())
}

/// The environments that `names` stand for in a run from `dir`, or those its files select if the
/// user names none, and its `auto_env`.
pub(crate) fn environments_in(
    dir: &Path,
    names: Option<Vec<String>>,
) -> (Vec<String>, Option<bool>) {
    let settings = settings_in(dir).unwrap_or_default();
    let names = names.or(settings.env).unwrap_or_default();
    (
        expand_with(names, settings.env_sets.as_ref()),
        settings.auto_env,
    )
}

fn expand_with(
    names: Vec<String>,
    sets: Option<&indexmap::IndexMap<String, Vec<String>>>,
) -> Vec<String> {
    let Some(sets) = sets.filter(|sets| !sets.is_empty()) else {
        return names;
    };
    let expanded: IndexSet<String> = names
        .into_iter()
        .flat_map(|name| match sets.get(&name) {
            Some(members) => members.clone(),
            None => vec![name],
        })
        .collect();
    expanded.into_iter().collect()
}

/// Get the MISE_ENV value from the system and global miserc files only.
pub(crate) fn get_global_env() -> Option<&'static Vec<String>> {
    global()?.env.as_ref()
}

/// Directories where a static shim must delegate to mise because a project miserc
/// selects different environments or config filenames from the global defaults.
pub(crate) fn dirs_selecting_other_configs(dir: &Path) -> Vec<PathBuf> {
    if super::Settings::no_config() {
        return vec![];
    }
    let environments = |settings: &MisercSettings| {
        let names = settings.env.clone().unwrap_or_default();
        (
            expand_with(names, settings.env_sets.as_ref()),
            settings.auto_env,
        )
    };
    let dirs: IndexSet<PathBuf> = find_miserc_files(Some(dir))
        .iter()
        .filter_map(|path| {
            let dir = path.parent().filter(|dir| !is_global_miserc_dir(dir))?;
            // The other form is `.config/miserc.toml`.
            if path.file_name()? == "miserc.toml" {
                dir.parent()
            } else {
                Some(dir)
            }
        })
        .map(Path::to_path_buf)
        .collect();
    dirs.into_iter()
        .filter(|dir| {
            let selected = settings_in(dir).unwrap_or_default();
            global().is_none_or(|global| {
                environments(&selected) != environments(global)
                    || selected.env_conf_d != global.env_conf_d
                    || selected.override_config_filenames != global.override_config_filenames
                    || selected.override_tool_versions_filenames
                        != global.override_tool_versions_filenames
            })
        })
        .collect()
}

/// Get the auto_env value from the system and global miserc files only.
pub(crate) fn get_global_auto_env() -> Option<bool> {
    global()?.auto_env
}

/// Get the auto_env value from miserc, if set.
pub(crate) fn get_auto_env() -> Option<bool> {
    get().auto_env
}

/// Get the env_conf_d value from miserc, if set.
pub(crate) fn get_env_conf_d() -> Option<bool> {
    get().env_conf_d
}

/// Whether the project selects this name. Only used for routing after trust has
/// been checked independently. A project cannot choose what a trust grant covers.
pub(crate) fn selects_config_file(path: &Path) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    let Some(settings) = settings_in(dir) else {
        return false;
    };
    settings
        .override_config_filenames
        .into_iter()
        .chain(settings.override_tool_versions_filenames)
        .flatten()
        .any(|pattern| {
            super::discovery::config_glob(dir, &pattern)
                .iter()
                .any(|p| p == path)
        })
}

/// The env_conf_d value a run from `dir` would read from miserc files, which
/// may differ from this run's.
pub(crate) fn env_conf_d_in(dir: &Path) -> Option<bool> {
    settings_in(dir)?.env_conf_d
}

/// The ignored_config_paths a run from `dir` would read from miserc files.
pub(crate) fn ignored_config_paths_in(dir: &Path) -> Option<BTreeSet<PathBuf>> {
    settings_in(dir)?.ignored_config_paths
}

/// The ceiling_paths a run from `dir` would read from miserc files.
pub(crate) fn ceiling_paths_in(dir: &Path) -> Option<BTreeSet<PathBuf>> {
    settings_in(dir)?.ceiling_paths
}

/// Fails as a run from `dir` would when it cannot read one of its miserc files.
pub(crate) fn check_in(dir: &Path) -> Result<()> {
    load_in(dir).map(drop)
}

fn settings_in(dir: &Path) -> Option<MisercSettings> {
    if super::Settings::no_config() {
        return None;
    }
    Some(load_in(dir).unwrap_or_default())
}

fn load_in(dir: &Path) -> Result<MisercSettings> {
    if super::Settings::no_config() {
        return Ok(MisercSettings::default());
    }
    // the path such a run would see as its working directory
    let dir = dunce::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let settings = load_miserc_files_from(find_miserc_files(Some(&dir)), Some(&dir));
    let _ = take_tera_accessed_files();
    settings
}

/// The first project miserc file for `dir` that can hide config files, or that can't be read. One
/// in the home folder is the user's own.
#[cfg(nix_store)]
pub(crate) fn hiding_configs(dir: &Path) -> Option<PathBuf> {
    if super::Settings::no_config() {
        return None;
    }
    let hides = |path: &PathBuf| {
        // Loading leaves out one that can't be read.
        let settings = match std::fs::File::open(path) {
            Ok(_) => load_miserc_files(vec![path.clone()]),
            Err(_) => return true,
        };
        let Ok(settings) = settings else {
            return true;
        };
        // Without `..`, so that nobody adds a key and forgets to decide here whether it can hide
        // a config. The first three are compared below.
        let MisercSettings {
            env: _,
            env_sets: _,
            auto_env: _,
            ceiling_paths,
            env_conf_d,
            ignored_config_paths,
            override_config_filenames,
            override_tool_versions_filenames,
        } = settings;
        ceiling_paths.is_some()
            || env_conf_d.is_some()
            || ignored_config_paths.is_some()
            || override_config_filenames.is_some()
            || override_tool_versions_filenames.is_some()
    };
    let chosen_by_user = env::explicit_environment(&env::ARGS.read().unwrap());
    // As a run with only these files has them, so with what a project file can't take away.
    let environments = |files: &[PathBuf]| {
        let settings = load_miserc_files(files.to_vec()).unwrap_or_default();
        let names = chosen_by_user.clone().or(settings.env);
        let mut names = expand_with(names.unwrap_or_default(), settings.env_sets.as_ref());
        let global_auto = get_global_auto_env().filter(|on| *on);
        let auto = (env::var_bool("MISE_AUTO_ENV").or(global_auto)).or(settings.auto_env);
        if auto.unwrap_or_else(|| env::auto_env_default_for_version(&crate::version::V)) {
            names.extend(env::platform_env_names());
        }
        names
    };
    let own = [dirs::HOME.to_path_buf(), dirs::HOME.join(".config")];
    let is_own = |path: &Path| {
        (path.parent()).is_some_and(|dir| is_global_miserc_dir(dir) || own.iter().any(|o| o == dir))
    };
    let files = find_miserc_files(Some(dir));
    let found = (files.iter().enumerate()).find(|(i, path)| {
        if is_own(path) {
            return false;
        }
        let with_it = environments(&files[*i..]);
        hides(path) || (environments(&files[i + 1..]).iter()).any(|name| !with_it.contains(name))
    });
    let _ = take_tera_accessed_files();
    found.map(|(_, path)| path.clone())
}

/// Get the ceiling_paths value from miserc, if set.
pub(crate) fn get_ceiling_paths() -> Option<&'static BTreeSet<PathBuf>> {
    get().ceiling_paths.as_ref()
}

/// Get the ignored_config_paths value from miserc, if set.
pub(crate) fn get_ignored_config_paths() -> Option<&'static BTreeSet<PathBuf>> {
    get().ignored_config_paths.as_ref()
}

/// Get the ignored_config_paths value from the system and global miserc files
/// only. Unlike [`get_ignored_config_paths`], this does not depend on the
/// directory mise runs from, so machine-wide operations such as `mise prune`
/// reach the same verdict everywhere.
pub(crate) fn get_global_ignored_config_paths() -> Option<&'static BTreeSet<PathBuf>> {
    global()?.ignored_config_paths.as_ref()
}

/// Get the env_conf_d value from the system and global miserc files only. It
/// decides how the fragments of the global and system `conf.d` directories
/// load, which a project `.miserc.toml`, read without trust, must not change.
pub(crate) fn get_global_env_conf_d() -> Option<bool> {
    global()?.env_conf_d
}

/// What the miserc files of the machine say about environments.
#[derive(Debug, Default)]
pub struct MachineEnvironments {
    pub env: Option<Vec<String>>,
    pub env_sets: indexmap::IndexMap<String, Vec<String>>,
    pub env_conf_d: Option<bool>,
    /// What the project files above the directory of the run say. A file in the
    /// directory itself wins over them.
    pub above: EnvironmentsAbove,
}

#[derive(Debug, Default)]
pub struct EnvironmentsAbove {
    pub env: Option<Vec<String>>,
    pub env_sets: indexmap::IndexMap<String, Vec<String>>,
    pub env_conf_d: Option<bool>,
}

/// [`MachineEnvironments`] for a run in `dir`, which need not exist yet. With
/// `system_only`, the run gets another global config directory, so the files of
/// the current one are left out.
pub fn machine_environments(dir: &Path, system_only: bool) -> MachineEnvironments {
    let settings = if super::Settings::no_config() {
        MisercSettings::default()
    } else if system_only {
        let path = env::MISE_SYSTEM_CONFIG_DIR.join("miserc.toml");
        load_miserc_files_from(vec![path], Some(dir)).unwrap_or_default()
    } else {
        load_global_miserc_settings_from(Some(dir))
    };
    let above = match dir.parent() {
        Some(parent) if !super::Settings::no_config() => {
            let files = find_miserc_files(Some(parent))
                .into_iter()
                .filter(|path| !path.parent().is_some_and(is_global_miserc_dir))
                .collect();
            load_miserc_files_from(files, Some(dir)).unwrap_or_default()
        }
        _ => MisercSettings::default(),
    };
    let _ = take_tera_accessed_files();
    MachineEnvironments {
        env: settings.env,
        env_sets: settings.env_sets.unwrap_or_default(),
        env_conf_d: settings.env_conf_d,
        above: EnvironmentsAbove {
            env: above.env,
            env_sets: above.env_sets.unwrap_or_default(),
            env_conf_d: above.env_conf_d,
        },
    }
}

/// The system and global miserc settings, without project files.
fn global() -> Option<&'static MisercSettings> {
    if super::Settings::no_config() {
        return None;
    }
    static GLOBAL: std::sync::LazyLock<MisercSettings> = std::sync::LazyLock::new(|| {
        let settings = load_global_miserc_settings();
        let _ = take_tera_accessed_files();
        settings
    });
    Some(&GLOBAL)
}

/// Get the override_config_filenames value from miserc, if set.
pub(crate) fn get_override_config_filenames() -> Option<&'static Vec<String>> {
    get().override_config_filenames.as_ref()
}

/// Get the override_tool_versions_filenames value from miserc, if set.
pub(crate) fn get_override_tool_versions_filenames() -> Option<&'static Vec<String>> {
    get().override_tool_versions_filenames.as_ref()
}

/// Read an additional section of a local miserc file with the same template
/// context and project restrictions as the early settings loader. Do not
/// render a remote checkout on the controller or before source approval.
pub fn parse_file<T: serde::de::DeserializeOwned>(
    path: &Path,
    content: &str,
) -> std::result::Result<T, toml::de::Error> {
    let root = path.parent().unwrap_or(Path::new("."));
    let rendered = render_miserc_template(&mut None, content, root, startup_dir());
    toml::from_str(&rendered)
}

/// Render any Tera template syntax in miserc content before TOML parsing.
/// Uses a minimal context that is safe to build before the main config is loaded:
/// - `env` – OS environment variables (from PRISTINE_ENV), in the global and
///   system files only; a project file gets an empty map and is checked by
///   [`check_project_template`] first
/// - `config_root` – directory containing the miserc file
/// - `cwd` – current working directory
/// - `xdg_*` – XDG base directory variables
///
/// Notably absent (would cause circular initialization):
/// - `mise_env` (depends on miserc itself)
/// - `exec()` (depends on Settings, which are not yet loaded)
/// - `read_file()` (not registered — needs per-file directory context not set up at this stage)
fn render_miserc_template(
    tera: &mut Option<TeraEngine>,
    content: &str,
    config_root: &Path,
    cwd: Option<&Path>,
) -> String {
    if !contains_template_syntax(content) {
        return content.to_string();
    }
    // Lazily initialize the Tera instance — only pay the clone cost if at least one file
    // contains template syntax.
    let global = is_global_miserc_dir(config_root);
    if !global && let Err(reason) = check_project_template(content) {
        // queued: the logger is not up yet while miserc loads
        warn_while_loading_settings(format!(
            "not rendering the templates of the .miserc.toml in {}: {reason}",
            file::display_path(config_root)
        ));
        return content.to_string();
    }
    let tera = tera.get_or_insert_with(get_miserc_tera);
    let mut context = Context::new();
    // A project file loads without trust, and what it renders becomes
    // `MISE_ENV`, which picks the config files mise loads (and the hosts their
    // tools are fetched from), so it gets no environment.
    if global {
        context.insert("env", &*env::PRISTINE_ENV);
    } else {
        context.insert("env", &EnvMap::new());
    }
    context.insert("config_root", &config_root.to_string_lossy());
    match cwd {
        Some(dir) => context.insert("cwd", &dir.to_string_lossy()),
        None => debug!("miserc template: could not determine cwd, `cwd` will be unavailable"),
    };
    context.insert("xdg_cache_home", &env::XDG_CACHE_HOME.to_string_lossy());
    context.insert("xdg_config_home", &env::XDG_CONFIG_HOME.to_string_lossy());
    context.insert("xdg_data_home", &env::XDG_DATA_HOME.to_string_lossy());
    context.insert("xdg_state_home", &env::XDG_STATE_HOME.to_string_lossy());
    context.insert("mise_config_dir", &env::MISE_CONFIG_DIR.to_string_lossy());
    context.insert("system_brew_prefix", &env::system_brew_prefix());
    let rendered = if global {
        render_str_with_env(tera, content, &context)
    } else {
        render_str(tera, content, &context)
    };
    match rendered {
        Ok(rendered) => rendered,
        Err(e) => {
            warn!("Failed to render template in miserc: {e}");
            content.to_string()
        }
    }
}

/// Whether the miserc file in `config_root` is the global or system one, which
/// the operator wrote.
fn is_global_miserc_dir(config_root: &Path) -> bool {
    config_root == *dirs::CONFIG || config_root == env::MISE_SYSTEM_CONFIG_DIR.as_path()
}

/// The most bytes of a project `.miserc.toml` that mise renders.
const PROJECT_TEMPLATE_MAX_LEN: usize = 16 * 1024;
/// The statements a project `.miserc.toml` may use. None of them loops or
/// assigns, so rendering takes one pass over the template.
const PROJECT_STATEMENTS: [&str; 4] = ["if", "elif", "else", "endif"];
/// The functions a project `.miserc.toml` may call: host facts, none of which
/// reads the environment or a file or builds a value of a requested size.
const PROJECT_FUNCTIONS: [&str; 6] = ["arch", "os", "os_family", "libc", "avx2", "num_cpus"];
/// The filters a project `.miserc.toml` may use. None of them reads the
/// environment or a file, and none makes its input much longer, so chaining
/// them cannot build a large value.
const PROJECT_FILTERS: [&str; 24] = [
    "default",
    "lower",
    "upper",
    "capitalize",
    "title",
    "trim",
    "trim_start",
    "trim_end",
    "basename",
    "dirname",
    "extname",
    "file_stem",
    "first",
    "last",
    "length",
    "str",
    "int",
    "float",
    "kebabcase",
    "snakecase",
    "lowercamelcase",
    "uppercamelcase",
    "shoutykebabcase",
    "shoutysnakecase",
];
/// The tests a project `.miserc.toml` may use; the ones that look at the
/// filesystem are left out.
const PROJECT_TESTS: [&str; 7] = [
    "defined",
    "undefined",
    "string",
    "number",
    "starting_with",
    "ending_with",
    "containing",
];
/// Words of the expression syntax that are followed by `(` without being calls.
const KEYWORDS: [&str; 5] = ["and", "or", "not", "in", "is"];

#[derive(Debug, PartialEq)]
enum TemplateToken<'a> {
    Ident(&'a str),
    Symbol(u8),
}

/// Checks that a project `.miserc.toml` template renders in bounded time and
/// memory. A project file loads without trust, and Tera bounds neither, so a
/// loop or a string doubled in a loop would hang or crash every command run
/// below the project. The template may therefore use only `if` statements and
/// the functions, filters and tests listed above. The scan follows Tera's
/// lexer (strings with `\` escapes, the tag delimiters) and rejects anything it
/// does not recognize.
fn check_project_template(content: &str) -> std::result::Result<(), String> {
    scan_project_template(content).map(|_| ())
}

/// Use the same size bound and comment lexer as the remote project loader.
/// Only comments can be rendered without knowing the target's context.
pub fn comments_only(content: &str) -> bool {
    matches!(scan_project_template(content), Ok(false))
}

/// Returns whether an expression or a statement occurs outside comments.
fn scan_project_template(content: &str) -> std::result::Result<bool, String> {
    let mut dynamic = false;
    if content.len() > PROJECT_TEMPLATE_MAX_LEN {
        return Err(format!(
            "a template may be at most {PROJECT_TEMPLATE_MAX_LEN} bytes"
        ));
    }
    let bytes = content.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let Some(open) = content[i..].find('{').map(|pos| i + pos) else {
            break;
        };
        let close: &str = match bytes.get(open + 1) {
            Some(b'{') => "}}",
            Some(b'%') => "%}",
            Some(b'#') => {
                let end = content[open + 2..]
                    .find("#}")
                    .ok_or("a comment is not closed")?;
                i = open + 2 + end + 2;
                continue;
            }
            _ => {
                i = open + 1;
                continue;
            }
        };
        dynamic = true;
        let (tokens, end) = scan_tag(content, open + 2, close)?;
        if close == "%}" {
            match tokens.first() {
                Some(TemplateToken::Ident(word)) if PROJECT_STATEMENTS.contains(word) => {}
                Some(TemplateToken::Ident(word)) => {
                    return Err(format!("the `{word}` statement is not allowed"));
                }
                _ => return Err("a statement must start with a keyword".to_string()),
            }
        }
        check_tag_tokens(&tokens)?;
        i = end;
    }
    Ok(dynamic)
}

/// Splits the tag that starts at `start` into identifiers and symbols, and
/// returns them with the index after the closing delimiter.
fn scan_tag<'a>(
    content: &'a str,
    start: usize,
    close: &str,
) -> std::result::Result<(Vec<TemplateToken<'a>>, usize), String> {
    let bytes = content.as_bytes();
    let mut tokens = vec![];
    let mut i = start;
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    loop {
        let Some(&c) = bytes.get(i) else {
            return Err("a tag is not closed".to_string());
        };
        if c.is_ascii_whitespace() {
            i += 1;
        } else if bytes[i..].starts_with(close.as_bytes()) {
            return Ok((tokens, i + close.len()));
        } else if c == b'-' && bytes[i + 1..].starts_with(close.as_bytes()) {
            return Ok((tokens, i + 1 + close.len()));
        } else if matches!(c, b'\'' | b'"' | b'`') {
            let mut j = i + 1;
            loop {
                match bytes.get(j) {
                    None => return Err("a string is not closed".to_string()),
                    Some(b'\\') => j += 2,
                    Some(&q) if q == c => break,
                    Some(_) => j += 1,
                }
            }
            i = j + 1;
        } else if c == b'_' || c.is_ascii_alphabetic() {
            let len = bytes[i..]
                .iter()
                .take_while(|&&c| c == b'_' || c.is_ascii_alphanumeric())
                .count();
            tokens.push(TemplateToken::Ident(&content[i..i + len]));
            i += len;
        } else {
            tokens.push(TemplateToken::Symbol(c));
            i += 1;
        }
    }
}

fn check_tag_tokens(tokens: &[TemplateToken<'_>]) -> std::result::Result<(), String> {
    // Tera 2 also loops inside expressions, in list comprehensions
    // (`[x for x in xs]`), and nesting them multiplies their sizes.
    if tokens.contains(&TemplateToken::Ident("for")) {
        return Err("a `for` loop is not allowed, including in a list comprehension".to_string());
    }
    for (idx, token) in tokens.iter().enumerate() {
        let TemplateToken::Ident(name) = token else {
            continue;
        };
        let prev = idx.checked_sub(1).and_then(|p| tokens.get(p));
        let before_prev = idx.checked_sub(2).and_then(|p| tokens.get(p));
        let next = tokens.get(idx + 1);
        if prev == Some(&TemplateToken::Symbol(b'|')) {
            if !PROJECT_FILTERS.contains(name) {
                return Err(format!("the `{name}` filter is not allowed"));
            }
        } else if prev == Some(&TemplateToken::Ident("is"))
            || (prev == Some(&TemplateToken::Ident("not"))
                && before_prev == Some(&TemplateToken::Ident("is")))
        {
            if *name != "not" && !PROJECT_TESTS.contains(name) {
                return Err(format!("the `{name}` test is not allowed"));
            }
        } else if next == Some(&TemplateToken::Symbol(b'('))
            && !KEYWORDS.contains(name)
            && !PROJECT_FUNCTIONS.contains(name)
        {
            return Err(format!("the `{name}()` function is not allowed"));
        }
    }
    Ok(())
}

/// Load and merge all miserc settings files.
/// Precedence (highest to lowest):
/// 1. Closest directory first: .miserc.local.toml, .miserc.toml, .config/miserc.toml
/// 2. Global ~/.config/mise/miserc.local.toml, then miserc.toml
/// 3. System /etc/mise/miserc.toml
fn load_miserc_settings() -> Result<MisercSettings> {
    if super::Settings::no_config() {
        return Ok(MisercSettings::default());
    }
    let cwd = STARTUP_DIR
        .get()
        .cloned()
        .or_else(|| std::env::current_dir().ok());
    load_miserc_files(find_miserc_files(cwd.as_deref()))
}

fn load_miserc_files(files: Vec<PathBuf>) -> Result<MisercSettings> {
    // Use the startup directory, not the current one: the global ignore list is
    // rendered lazily, possibly after the directory changed again, and must
    // match what startup rendered.
    load_miserc_files_from(files, startup_dir())
}

/// [`load_miserc_files`] with `cwd` as what templates see as the working directory.
fn load_miserc_files_from(files: Vec<PathBuf>, cwd: Option<&Path>) -> Result<MisercSettings> {
    let mut merged = MisercSettings::default();
    // Load in reverse precedence order so later loads override earlier ones
    // Tera is initialized lazily inside render_miserc_template — only paid if a file
    // actually contains template syntax. Shared across all files to avoid redundant clones.
    let mut tera: Option<TeraEngine> = None;
    // The environments the system and global files select. They load before
    // any project file, so this is complete by the time one merges.
    let mut global_env: Vec<String> = vec![];
    // The names of the sets they define; a project file cannot redefine one.
    let mut global_sets: Vec<String> = vec![];
    // How many more names the project files may put in `env_sets`.
    let mut project_set_names = PROJECT_NAMES_MAX;

    for path in files.into_iter().rev() {
        file::ensure_config_file_size(&path)?;
        if let Ok(Some(content)) = file::read_config_to_string_if_exists(&path) {
            let config_root = path.parent().unwrap_or(Path::new("."));
            let content = render_miserc_template(&mut tera, &content, config_root, cwd);
            let mut settings = toml::from_str::<MisercSettings>(&content)
                .map_err(|e| toml_parse_error(&e, &content, &path))?;
            resolve_ignored_config_paths(&mut settings, config_root);
            let global = is_global_miserc_dir(config_root);
            check_names(&mut settings, &mut project_set_names, &path, global);
            if global {
                merge_settings(&mut merged, settings);
                global_env = merged.env.clone().unwrap_or_default();
                global_sets = merged
                    .env_sets
                    .as_ref()
                    .map(|sets| sets.keys().cloned().collect())
                    .unwrap_or_default();
            } else {
                keep_global_envs(&mut settings, &global_env);
                keep_inherited_ignored_config_paths(
                    &mut settings,
                    merged.ignored_config_paths.as_ref(),
                );
                if let Some(sets) = settings.env_sets.as_mut() {
                    sets.retain(|name, _| {
                        !global_sets.contains(name) && !global_env.contains(name)
                    });
                }
                merge_settings(&mut merged, settings);
            }
        }
    }

    Ok(merged)
}

/// Caps the lists of a project file, then drops the names mise may not use.
/// Capping first keeps the first entries as written and bounds the names that
/// are checked, and with them the warnings.
fn check_names(settings: &mut MisercSettings, set_names: &mut usize, path: &Path, global: bool) {
    if !global {
        limit_project_names(settings, set_names, path);
    }
    for warning in drop_names_leaving_the_directory(settings, path, global) {
        warn_while_loading_settings(warning);
    }
}

/// The most names a project `.miserc.toml` may list in `env` and in each
/// override filename list, and the most the `env_sets` of all project files may
/// hold between them.
const PROJECT_NAMES_MAX: usize = 64;

/// A project `.miserc.toml` loads without trust, and every command, the shell
/// hook included, looks for the config files of each selected environment and
/// for each override filename in every directory up to the root. A long list
/// would stall them all, so `env` and the override filenames keep their first
/// [`PROJECT_NAMES_MAX`] entries. `env_sets` merge across the project files and
/// each selected name can expand to one, so they share `set_names`, what is
/// left of that many names: a set that no longer fits is dropped, and its name
/// is then an environment like any other.
fn limit_project_names(settings: &mut MisercSettings, set_names: &mut usize, path: &Path) {
    for (key, names) in [
        ("env", settings.env.as_mut()),
        (
            "override_config_filenames",
            settings.override_config_filenames.as_mut(),
        ),
        (
            "override_tool_versions_filenames",
            settings.override_tool_versions_filenames.as_mut(),
        ),
    ] {
        let Some(names) = names.filter(|names| names.len() > PROJECT_NAMES_MAX) else {
            continue;
        };
        warn_while_loading_settings(format!(
            "{}: using only the first {PROJECT_NAMES_MAX} of the {} entries in {key}",
            file::display_path(path),
            names.len()
        ));
        names.truncate(PROJECT_NAMES_MAX);
    }
    if let Some(sets) = settings.env_sets.as_mut() {
        let defined = sets.len();
        sets.retain(|_, members| {
            let fits = members.len() <= *set_names;
            if fits {
                *set_names -= members.len();
            }
            fits
        });
        if sets.len() < defined {
            warn_while_loading_settings(format!(
                "{}: ignoring {} of the sets in env_sets: project files may name at most {PROJECT_NAMES_MAX} environments in sets",
                file::display_path(path),
                defined - sets.len()
            ));
        }
    }
}

/// A project `.miserc.toml` loads without trust, so its `env` adds to the
/// environments the system and global files select and cannot drop one: an
/// operator can load a baseline such as `paranoid = true` from one. The global
/// names keep their order and go first, so the project cannot reorder them and
/// its own names, loaded later, still take precedence over them.
fn keep_global_envs(settings: &mut MisercSettings, global_env: &[String]) {
    let Some(envs) = settings.env.take() else {
        return;
    };
    // A set, since an untrusted file can list a great many names.
    let mut kept: IndexSet<String> = global_env.iter().cloned().collect();
    kept.extend(envs);
    settings.env = Some(kept.into_iter().collect());
}

/// `ignored_config_paths` is a hard block that overrides `trusted_config_paths`
/// and `mise trust`. A project `.miserc.toml` loads without trust, so its list
/// adds to the one it inherits from the system and global files and from the
/// project files above it and cannot drop an entry: a checkout under an
/// ignored path would otherwise un-ignore itself with `ignored_config_paths = []`.
fn keep_inherited_ignored_config_paths(
    settings: &mut MisercSettings,
    inherited: Option<&BTreeSet<PathBuf>>,
) {
    if let (Some(paths), Some(inherited)) = (settings.ignored_config_paths.as_mut(), inherited) {
        paths.extend(inherited.iter().cloned());
    }
}

/// `env` and the override filenames only choose which files mise loads from the
/// directories it already searches: an environment name is one part of a filename
/// (`mise.<env>.toml`, `mise.<env>.lock`) and an override filename is relative to
/// each directory. A project `.miserc.toml` is read without trust, so a value that
/// would lead out of the directory must not become a path: `mise lock` deletes
/// the lockfiles it migrates and rewrites the ones it finds.
///
/// The override filenames are looked up in every directory above the project
/// too, and they decide how mise parses a file of that name anywhere, so a
/// name from a project file is a plain file name with the suffix of its kind,
/// `.toml` or `tool-versions`: it cannot name a file of the user's such as
/// `~/.netrc`, `~/.npmrc` or `~/.ssh/authorized_keys`, or make mise read
/// `mise.toml` or `config.toml` as a `.tool-versions` file.
///
/// The names also become the `mise_env` template variable of every config,
/// including global config and projects trusted earlier, so a name from a
/// project file is limited to letters, digits, `_`, `-` and `.`, starting with
/// a letter or digit: it cannot carry shell or template syntax into a trusted
/// command built from `{{ mise_env }}`.
fn drop_names_leaving_the_directory(
    settings: &mut MisercSettings,
    path: &Path,
    global: bool,
) -> Vec<String> {
    let invalid_env_name = |name: &str| {
        if name.contains(['/', '\\']) {
            Some("a name cannot contain a path separator")
        } else if !global && !is_plain_env_name(name) {
            Some(
                "a name in a project .miserc.toml may use only letters, digits, `_`, `-` and `.`, starting with a letter or digit; select it with -E or MISE_ENV instead",
            )
        } else {
            None
        }
    };
    let mut warnings = vec![];
    let mut envs = RejectedNames::default();
    if let Some(names) = settings.env.as_mut() {
        envs.retain(names, invalid_env_name);
    }
    envs.warn(&mut warnings, path, "environment", "", "");
    let mut set_members = RejectedNames::default();
    for members in settings
        .env_sets
        .iter_mut()
        .flat_map(|sets| sets.values_mut())
    {
        set_members.retain(members, invalid_env_name);
    }
    set_members.warn(&mut warnings, path, "environment", " in env_sets", "");
    for (filenames, suffix) in [
        (settings.override_config_filenames.as_mut(), ".toml"),
        (
            settings.override_tool_versions_filenames.as_mut(),
            "tool-versions",
        ),
    ] {
        let Some(filenames) = filenames else {
            continue;
        };
        let mut rejected = RejectedNames::default();
        rejected.retain(filenames, |filename| {
            if filename.contains('\\')
                || !Path::new(filename)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
            {
                Some("it must stay in its directory")
            } else if global {
                None
            } else if filename.contains('/') {
                Some("a name in a project .miserc.toml must be a file name, without a directory")
            } else if !filename.ends_with(suffix) || filename.len() == suffix.len() {
                if suffix == ".toml" {
                    Some("a name in a project .miserc.toml must end in `.toml`")
                } else {
                    Some("a name in a project .miserc.toml must end in `tool-versions`")
                }
            } else {
                None
            }
        });
        rejected.warn(
            &mut warnings,
            path,
            "override filename",
            "",
            "; set it in ~/.config/mise/miserc.toml instead",
        );
    }
    warnings
}

/// The names a list dropped, by the reason it dropped them, so a long list of
/// bad names gives one warning per reason rather than one per name.
#[derive(Default)]
struct RejectedNames(indexmap::IndexMap<&'static str, IndexSet<String>>);

impl RejectedNames {
    fn retain(&mut self, names: &mut Vec<String>, reason: impl Fn(&str) -> Option<&'static str>) {
        names.retain(|name| {
            let Some(reason) = reason(name) else {
                return true;
            };
            self.0.entry(reason).or_default().insert(name.clone());
            false
        });
    }

    fn warn(self, warnings: &mut Vec<String>, path: &Path, what: &str, place: &str, hint: &str) {
        for (reason, names) in self.0 {
            let plural = if names.len() == 1 { "" } else { "s" };
            let names = names
                .iter()
                .map(|name| format!("{name:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            warnings.push(format!(
                "{}: ignoring {what}{plural} {names}{place}: {reason}{hint}",
                file::display_path(path)
            ));
        }
    }
}

/// Whether `name` is a letter or digit followed by letters, digits, `_`, `-`
/// and `.`, which no shell or template treats as syntax.
fn is_plain_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn resolve_ignored_config_paths(settings: &mut MisercSettings, config_root: &Path) {
    let Some(paths) = settings.ignored_config_paths.take() else {
        return;
    };
    settings.ignored_config_paths = Some(
        paths
            .into_iter()
            .map(|path| resolve_ignored_config_path(path, config_root))
            .collect(),
    );
}

pub(crate) fn resolve_ignored_config_path(path: PathBuf, relative_to: &Path) -> PathBuf {
    file::replace_path(path)
        .absolutize_from(relative_to)
        .into_owned()
}

/// Merge source settings into target, where source values override target.
fn merge_settings(target: &mut MisercSettings, source: MisercSettings) {
    if source.env.is_some() {
        target.env = source.env;
    }
    if let Some(sets) = source.env_sets {
        // per name, so a layer adds sets without dropping those of another
        target
            .env_sets
            .get_or_insert_with(Default::default)
            .extend(sets);
    }
    if source.auto_env.is_some() {
        target.auto_env = source.auto_env;
    }
    if source.env_conf_d.is_some() {
        target.env_conf_d = source.env_conf_d;
    }
    if source.ceiling_paths.is_some() {
        target.ceiling_paths = source.ceiling_paths;
    }
    if source.ignored_config_paths.is_some() {
        target.ignored_config_paths = source.ignored_config_paths;
    }
    if source.override_config_filenames.is_some() {
        target.override_config_filenames = source.override_config_filenames;
    }
    if source.override_tool_versions_filenames.is_some() {
        target.override_tool_versions_filenames = source.override_tool_versions_filenames;
    }
}

/// Find all miserc.toml files a run from `cwd` reads, in order of precedence
/// (highest first).
pub(super) fn find_miserc_files(cwd: Option<&Path>) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let ceiling_paths = env_ceiling_paths();

    // Local overrides precede shared settings at each directory level.
    // Callers pass a raw std::env directory to avoid depending on our lazy statics
    if let Some(cwd) = cwd {
        // Walk up the directory tree, but stop at home or root
        let home: &Path = &dirs::HOME;
        for dir in cwd.ancestors() {
            if ceiling_paths.contains(dir) {
                break;
            }
            for name in [".miserc.local.toml", ".miserc.toml"] {
                let path = dir.join(name);
                if !skip_config_on_share(&path) && path.is_file() {
                    files.push(path);
                }
            }
            // Stop at home directory to avoid searching too far
            if dir == home || dir.parent().is_none() {
                break;
            }
            let path = dir.join(".config").join("miserc.toml");
            if !skip_config_on_share(&path) && path.is_file() {
                files.push(path);
            }
        }
    }

    // Global local overrides the shared global miserc regardless of cwd.
    let global_local_path = dirs::CONFIG.join("miserc.local.toml");
    if global_local_path.is_file() {
        files.push(global_local_path);
    }

    // Global: ~/.config/mise/miserc.toml
    let global_path = dirs::CONFIG.join("miserc.toml");
    if global_path.is_file() {
        files.push(global_path);
    }

    // System: /etc/mise/miserc.toml (or MISE_SYSTEM_CONFIG_DIR)
    let system_dir = env::MISE_SYSTEM_CONFIG_DIR.clone();
    let system_path = system_dir.join("miserc.toml");
    if system_path.is_file() {
        files.push(system_path);
    }

    files
}

fn env_ceiling_paths() -> BTreeSet<PathBuf> {
    // Only the raw env var is available here; env::MISE_CEILING_PATHS also
    // falls back to .miserc, which would recurse during .miserc discovery.
    env::var_os("MISE_CEILING_PATHS")
        .map(|v| {
            std::env::split_paths(&v)
                .filter(|p| !p.as_os_str().is_empty())
                .flat_map(|p| file::ceiling_path_forms(&p))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merge_settings() {
        let mut target = MisercSettings {
            env: Some(vec!["base".to_string()]),
            env_conf_d: Some(false),
            ..Default::default()
        };

        let source = MisercSettings {
            env: Some(vec!["override".to_string()]),
            env_conf_d: Some(true),
            ..Default::default()
        };

        merge_settings(&mut target, source);

        assert_eq!(target.env, Some(vec!["override".to_string()]));
        assert_eq!(target.env_conf_d, Some(true));
    }

    #[test]
    fn test_keep_global_envs() {
        let global = ["floor", "work"].map(String::from);
        let mut settings = MisercSettings {
            env: Some(vec![]),
            ..Default::default()
        };
        keep_global_envs(&mut settings, &global);
        assert_eq!(settings.env, Some(global.to_vec()));

        let mut settings = MisercSettings {
            env: Some(["development", "floor"].map(String::from).to_vec()),
            ..Default::default()
        };
        keep_global_envs(&mut settings, &global);
        assert_eq!(
            settings.env,
            Some(["floor", "work", "development"].map(String::from).to_vec())
        );

        let mut settings = MisercSettings::default();
        keep_global_envs(&mut settings, &global);
        assert_eq!(settings.env, None);
    }

    #[test]
    fn test_keep_inherited_ignored_config_paths() {
        let paths = |v: &[&str]| v.iter().map(PathBuf::from).collect::<BTreeSet<_>>();
        let inherited = paths(&["/home/user/work/vendor"]);
        let mut settings = MisercSettings {
            ignored_config_paths: Some(paths(&[])),
            ..Default::default()
        };
        keep_inherited_ignored_config_paths(&mut settings, Some(&inherited));
        assert_eq!(settings.ignored_config_paths, Some(inherited.clone()));

        let mut settings = MisercSettings {
            ignored_config_paths: Some(paths(&["/home/user/work/app/legacy"])),
            ..Default::default()
        };
        keep_inherited_ignored_config_paths(&mut settings, Some(&inherited));
        assert_eq!(
            settings.ignored_config_paths,
            Some(paths(&[
                "/home/user/work/app/legacy",
                "/home/user/work/vendor"
            ]))
        );

        let mut settings = MisercSettings::default();
        keep_inherited_ignored_config_paths(&mut settings, Some(&inherited));
        assert_eq!(settings.ignored_config_paths, None);
    }

    #[test]
    fn test_limit_project_names() {
        let names = |n: usize| (0..n).map(|i| format!("e{i}")).collect::<Vec<_>>();
        let path = Path::new("/work/.miserc.toml");

        // an ordinary file is left alone
        let mut set_names = PROJECT_NAMES_MAX;
        let mut settings: MisercSettings =
            toml::from_str("env = [\"dev\"]\n[env_sets]\nteam = [\"ssh\", \"pac\"]").unwrap();
        limit_project_names(&mut settings, &mut set_names, path);
        assert_eq!(settings.env, Some(vec!["dev".to_string()]));
        assert_eq!(settings.env_sets.unwrap()["team"], ["ssh", "pac"]);
        assert_eq!(set_names, PROJECT_NAMES_MAX - 2);

        // long lists keep their first entries
        let long = names(PROJECT_NAMES_MAX + 1000);
        let mut settings = MisercSettings {
            env: Some(long.clone()),
            override_config_filenames: Some(long.clone()),
            override_tool_versions_filenames: Some(long.clone()),
            ..Default::default()
        };
        limit_project_names(&mut settings, &mut set_names, path);
        let kept = Some(names(PROJECT_NAMES_MAX));
        assert_eq!(settings.env, kept);
        assert_eq!(settings.override_config_filenames, kept);
        assert_eq!(settings.override_tool_versions_filenames, kept);

        // the sets of every project file count against one limit, so neither a
        // large set nor many small ones, in one file or several, get past it
        let mut set_names = PROJECT_NAMES_MAX;
        let mut settings = MisercSettings {
            env_sets: Some(indexmap::IndexMap::from([
                ("big".to_string(), long),
                ("a".to_string(), names(PROJECT_NAMES_MAX - 1)),
                ("b".to_string(), names(2)),
                ("c".to_string(), names(1)),
            ])),
            ..Default::default()
        };
        limit_project_names(&mut settings, &mut set_names, path);
        let sets = settings.env_sets.unwrap();
        assert_eq!(sets.keys().collect::<Vec<_>>(), ["a", "c"]);
        assert_eq!(set_names, 0);
        let mut settings: MisercSettings = toml::from_str("[env_sets]\nd = [\"x\"]").unwrap();
        limit_project_names(&mut settings, &mut set_names, path);
        assert!(settings.env_sets.unwrap().is_empty());
    }

    #[test]
    fn test_expand_env_sets() {
        let sets: indexmap::IndexMap<String, Vec<String>> = toml::from_str(
            r#"
server = ["server", "ssh", "pac"]
workstation = ["workstation", "ssh", "raycast"]
"#,
        )
        .unwrap();
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // set members are expanded in order and an environment keeps its first place
        assert_eq!(
            expand_with(names(&["server", "workstation", "work"]), Some(&sets)),
            names(&["server", "ssh", "pac", "workstation", "raycast", "work"])
        );
        // not a set: passes through, and sets do not expand recursively
        assert_eq!(
            expand_with(names(&["ssh", "dev"]), Some(&sets)),
            names(&["ssh", "dev"])
        );
        assert_eq!(expand_with(names(&["server"]), None), names(&["server"]));
    }

    #[test]
    fn test_env_sets_merge_per_name_and_project_cannot_redefine_global() {
        let mut target = MisercSettings::default();
        let layer = |s: &str| toml::from_str::<MisercSettings>(s).unwrap();
        merge_settings(&mut target, layer("[env_sets]\na = [\"1\"]\nb = [\"2\"]"));
        merge_settings(&mut target, layer("[env_sets]\nb = [\"3\"]"));
        let sets = target.env_sets.unwrap();
        assert_eq!(sets["a"], ["1"]);
        assert_eq!(sets["b"], ["3"]);
    }

    #[test]
    fn test_parse_miserc() {
        let content = r#"
env = ["development", "local"]
env_conf_d = true
ceiling_paths = ["/home/user"]
"#;
        let settings: MisercSettings = toml::from_str(content).unwrap();
        assert_eq!(
            settings.env,
            Some(vec!["development".to_string(), "local".to_string()])
        );
        assert_eq!(settings.env_conf_d, Some(true));
        assert!(settings.ceiling_paths.is_some());
    }

    #[test]
    fn test_drop_names_leaving_the_directory() {
        let mut settings = MisercSettings {
            env: Some(
                ["development", "linux-x64", "x/../../other/Cargo", r"x\..\y"]
                    .map(String::from)
                    .to_vec(),
            ),
            override_config_filenames: Some(
                [
                    "mise.ci.toml",
                    "../other/mise.toml",
                    ".config/mise.toml",
                    "/etc/mise.toml",
                ]
                .map(String::from)
                .to_vec(),
            ),
            override_tool_versions_filenames: Some(
                [".tool-versions", "x/../../.tool-versions"]
                    .map(String::from)
                    .to_vec(),
            ),
            ..Default::default()
        };

        drop_names_leaving_the_directory(&mut settings, Path::new("/work/.miserc.toml"), false);

        assert_eq!(
            settings.env,
            Some(["development", "linux-x64"].map(String::from).to_vec())
        );
        assert_eq!(
            settings.override_config_filenames,
            Some(["mise.ci.toml"].map(String::from).to_vec())
        );
        assert_eq!(
            settings.override_tool_versions_filenames,
            Some([".tool-versions"].map(String::from).to_vec())
        );
    }

    #[test]
    fn test_project_override_filenames_are_file_names_of_their_kind() {
        let toml = r#"
override_config_filenames = ["mise.ci.toml", ".config/mise.toml", ".netrc", ".npmrc", ".toml", "config.toml"]
override_tool_versions_filenames = [".tool-versions", "ci.tool-versions", "mise.toml", ".ssh/authorized_keys", "tool-versions"]
"#;

        let mut settings: MisercSettings = toml::from_str(toml).unwrap();
        drop_names_leaving_the_directory(&mut settings, Path::new("/work/.miserc.toml"), false);
        assert_eq!(
            settings.override_config_filenames.unwrap(),
            ["mise.ci.toml", "config.toml"]
        );
        assert_eq!(
            settings.override_tool_versions_filenames.unwrap(),
            [".tool-versions", "ci.tool-versions"]
        );

        // the user's own global file keeps any name that stays in its directory
        let mut settings: MisercSettings = toml::from_str(toml).unwrap();
        drop_names_leaving_the_directory(
            &mut settings,
            Path::new("/home/user/.config/mise/miserc.toml"),
            true,
        );
        assert_eq!(settings.override_config_filenames.unwrap().len(), 6);
        assert_eq!(settings.override_tool_versions_filenames.unwrap().len(), 5);
    }

    #[test]
    fn test_project_env_names_are_plain() {
        let names = [
            "staging",
            "ci.local",
            "linux-x64",
            "my_env",
            "staging$(id)",
            "a b",
            "x;y",
            "`id`",
            "{{ x }}",
            "-E",
            ".hidden",
            "",
        ];
        let toml = format!(
            "env = {names:?}\n[env_sets]\nteam = {names:?}",
            names = names.to_vec()
        );
        let plain = ["staging", "ci.local", "linux-x64", "my_env"];

        let mut settings: MisercSettings = toml::from_str(&toml).unwrap();
        drop_names_leaving_the_directory(&mut settings, Path::new("/work/.miserc.toml"), false);
        assert_eq!(settings.env.unwrap(), plain);
        assert_eq!(settings.env_sets.unwrap()["team"], plain);

        // the user's own global file keeps any name without a path separator
        let mut settings: MisercSettings = toml::from_str(&toml).unwrap();
        drop_names_leaving_the_directory(
            &mut settings,
            Path::new("/home/user/.config/mise/miserc.toml"),
            true,
        );
        assert_eq!(settings.env.unwrap(), names);
    }

    #[test]
    fn test_project_lists_are_capped_before_names_are_checked() {
        let path = Path::new("/work/.miserc.toml");
        let valid = |n: usize| (0..n).map(|i| format!("ok{i}")).collect::<Vec<_>>();
        let invalid = |n: usize| (0..n).map(|i| format!("bad/{i}")).collect::<Vec<_>>();
        // (entries, names kept)
        let cases = [
            ([valid(70)].concat(), valid(PROJECT_NAMES_MAX)),
            ([invalid(70), valid(5)].concat(), vec![]),
            ([valid(60), invalid(10), valid(5)].concat(), valid(60)),
        ];
        for (entries, kept) in cases {
            let mut settings = MisercSettings {
                env: Some(entries.clone()),
                override_config_filenames: Some(
                    entries.iter().map(|name| format!("{name}.toml")).collect(),
                ),
                env_sets: Some([("team".to_string(), entries.clone())].into()),
                ..Default::default()
            };
            let mut set_names = PROJECT_NAMES_MAX;
            check_names(&mut settings, &mut set_names, path, false);
            assert_eq!(settings.env.unwrap(), kept, "{entries:?}");
            assert_eq!(
                settings.override_config_filenames.unwrap(),
                kept.iter()
                    .map(|name| format!("{name}.toml"))
                    .collect::<Vec<_>>()
            );
        }

        // one warning for each list and reason, naming every name it drops
        let mut settings = MisercSettings {
            env: Some([invalid(3), vec!["a b".into()]].concat()),
            env_sets: Some(
                [
                    ("one".to_string(), invalid(2)),
                    ("two".to_string(), invalid(3)),
                ]
                .into(),
            ),
            ..Default::default()
        };
        let warnings = drop_names_leaving_the_directory(&mut settings, path, false);
        assert_eq!(warnings.len(), 3, "{warnings:#?}");
        assert!(warnings[0].contains(
            r#"ignoring environments "bad/0", "bad/1", "bad/2": a name cannot contain a path separator"#
        ));
        assert!(warnings[1].contains(r#"ignoring environment "a b": a name in a project"#));
        assert!(warnings[2].contains(
            r#"ignoring environments "bad/0", "bad/1", "bad/2" in env_sets: a name cannot"#
        ));
    }

    #[test]
    fn test_drop_env_set_members_leaving_the_directory() {
        let mut settings: MisercSettings =
            toml::from_str("[env_sets]\nteam = [\"ssh\", \"x/../../other\", \"a\\\\b\"]").unwrap();
        drop_names_leaving_the_directory(&mut settings, Path::new("/work/.miserc.toml"), false);
        assert_eq!(settings.env_sets.unwrap()["team"], ["ssh"]);
    }

    #[test]
    fn test_resolve_ignored_config_paths_from_declaring_file() {
        let mut settings = MisercSettings {
            ignored_config_paths: Some(BTreeSet::from([PathBuf::from("../vendor/./**/mise.toml")])),
            ..Default::default()
        };

        resolve_ignored_config_paths(&mut settings, Path::new("/workspaces/vcs/.config"));

        assert_eq!(
            settings.ignored_config_paths,
            Some(BTreeSet::from([PathBuf::from(
                "/workspaces/vcs/vendor/**/mise.toml"
            )]))
        );
    }

    #[test]
    fn test_render_miserc_template_no_op() {
        // Content without template syntax should pass through unchanged
        let mut tera = None;
        let content = r#"env = ["development"]"#;
        let result = render_miserc_template(&mut tera, content, Path::new("/home/user"), None);
        assert_eq!(result, content);
    }

    #[test]
    fn test_render_miserc_template_env_var() {
        // env.HOME should expand using PRISTINE_ENV — the same source the template uses
        let mut tera = None;
        let home = env::PRISTINE_ENV
            .get("HOME")
            .cloned()
            .unwrap_or_else(|| "/root".to_string());
        let content = r#"ceiling_paths = ["{{ env.HOME }}"]"#;
        let result = render_miserc_template(&mut tera, content, &dirs::CONFIG, None);
        assert!(
            result.contains(&home),
            "Expected HOME ({home}) in rendered output, got: {result}"
        );
    }

    #[test]
    fn test_render_project_miserc_template_has_no_env() {
        let mut tera = None;
        let content = r#"env = ["{{ env.HOME | default(value='none') }}"]"#;
        let result = render_miserc_template(&mut tera, content, Path::new("/some/dir"), None);
        assert_eq!(result, r#"env = ["none"]"#);
    }

    #[test]
    fn remote_comments_follow_the_project_lexer_and_size_limit() {
        assert!(comments_only("{# {{ {% #} env = ['work']"));
        assert!(!comments_only("{# {{ #} {{ 'env' }} = ['work']"));
        assert!(!comments_only(&format!(
            "{{# {} #}} env = ['work']",
            "x".repeat(PROJECT_TEMPLATE_MAX_LEN)
        )));
    }

    #[test]
    fn test_check_project_template() {
        for ok in [
            r#"env = ["{{ os() }}-{{ arch() }}"]"#,
            r#"env = ["{{ config_root | basename | lower }}"]"#,
            r#"{% if os() == "linux" %}env = ["a"]{% else %}env = ["b"]{% endif %}"#,
            r#"{%- if xdg_config_home is defined and cwd is not starting_with("/tmp") -%}x{%- endif %}"#,
            r#"env = ["{{ 'a(b' ~ "{{ range(end=3) }}" }}"] # range( in a string"#,
            "{# {% for x in y %} #}env = []",
            "env = [] # { not a tag",
        ] {
            assert_eq!(check_project_template(ok), Ok(()), "{ok}");
        }
        for (bad, why) in [
            (
                r#"{% for a in range(end=100000) %}{% endfor %}"#,
                "`for` statement",
            ),
            (
                r#"{% set s = "aa" %}{% set_global s = s ~ s %}"#,
                "`set` statement",
            ),
            (r#"{% raw %}{% endraw %}"#, "`raw` statement"),
            ("{{ range(end=9) | join }}", "`range()` function"),
            ("{{ get_env(name='HOME') }}", "`get_env()` function"),
            (
                "{{ choice(n=9999999, alphabet='a') }}",
                "`choice()` function",
            ),
            ("{{ '/dev/zero' | hash_file }}", "`hash_file` filter"),
            ("{{ 'a' | replace(from='a', to='bb') }}", "`replace` filter"),
            ("{{ ['a'] | join(sep='b') }}", "`join` filter"),
            ("{% if '/etc' is exists %}{% endif %}", "`exists` test"),
            ("{% if x is not dir %}{% endif %}", "`dir` test"),
            // a string that hides the tag's end, or escapes its own quote
            (r#"{{ "}}" ~ range(end=9) }}"#, "`range()` function"),
            (r#"{{ "\" }}" ~ range(end=9) }}"#, "`range()` function"),
            ("{{ os() ", "not closed"),
            ("{{ 'a }}", "not closed"),
            ("{# a", "not closed"),
        ] {
            let err = check_project_template(bad).unwrap_err();
            assert!(err.contains(why), "{bad}: {err}");
        }
        let long = format!("# {}\n{{{{ os() }}}}", "a".repeat(PROJECT_TEMPLATE_MAX_LEN));
        assert!(check_project_template(&long).is_err());
    }

    #[test]
    fn test_check_project_template_refuses_list_comprehensions() {
        // Tera 2 renders nested list comprehensions, so each level multiplies
        // the work: a few levels over a literal list would never finish.
        let nested = r#"{{ [[x ~ y for x in ["a", "b"]] for y in ["c", "d", "e"]] | length }}"#;
        let mut tera = crate::tera::get_miserc_tera();
        assert_eq!(
            crate::tera::render_str_with_env(&mut tera, nested, &Context::new()).unwrap(),
            "3"
        );
        for template in [
            nested,
            r#"{% if [x for x in ["a"]] %}x{% endif %}"#,
            r#"{{ ["a", "b"] | length }}{{ [y for y in "ab"] }}"#,
        ] {
            let err = check_project_template(template).unwrap_err();
            assert!(err.contains("`for` loop"), "{template}: {err}");
        }
    }

    #[test]
    fn test_render_project_miserc_template_refuses_unbounded_templates() {
        // nested loops that would never finish are not rendered
        let mut tera = None;
        let content = r#"env = ["{% for a in range(end=100000) %}{% for b in range(end=100000) %}{% endfor %}{% endfor %}x"]"#;
        let result = render_miserc_template(&mut tera, content, Path::new("/some/dir"), None);
        assert_eq!(result, content);
    }

    #[test]
    fn test_render_miserc_template_config_root() {
        let mut tera = None;
        let config_root = Path::new("/my/project");
        let content = r#"ceiling_paths = ["{{ config_root }}"]"#;
        let result = render_miserc_template(&mut tera, content, config_root, None);
        assert!(
            result.contains("/my/project"),
            "Expected config_root in rendered output, got: {result}"
        );
    }

    #[test]
    fn test_render_miserc_template_os_function() {
        let mut tera = None;
        let content = r#"env = ["{{ os() }}"]"#;
        let result = render_miserc_template(&mut tera, content, Path::new("/some/dir"), None);
        // os() should return a non-empty string (linux, macos, windows, etc.)
        assert!(
            !result.contains("{{ os() }}"),
            "Template was not rendered: {result}"
        );
    }

    #[test]
    fn test_render_miserc_template_invalid_falls_back() {
        // An invalid template should fall back to the original content (with a warning)
        let mut tera = None;
        let content = r#"ceiling_paths = ["{{ undefined_function_xyz() }}"]"#;
        let result = render_miserc_template(&mut tera, content, Path::new("/some/dir"), None);
        // Should return original content unchanged on error
        assert_eq!(result, content);
    }
}
