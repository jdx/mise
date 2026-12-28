use crate::Result;
use crate::config::miserc;
use crate::env_diff::EnvMap;
use crate::file;
use crate::shell::ShellType;
use crate::{args::ToolArg, file::display_path};
use eyre::Context;
use indexmap::IndexSet;
pub use mise_util::env::*;
use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::LazyLock as Lazy;
use std::sync::RwLock;
use std::{path::Path, string::ToString};

pub static TOOL_ARGS: RwLock<Vec<ToolArg>> = RwLock::new(vec![]);
pub static MISE_SHELL: Lazy<Option<ShellType>> =
    Lazy::new(|| detect_shell(var("MISE_SHELL").ok(), var("SHELL").ok(), &SHELL));

/// Which shell mise should speak, from the environment.
///
/// `SHELL` is consulted here but deliberately *not* through [`SHELL`], which on Windows reads
/// `COMSPEC`. Git Bash, MSYS2 and Cygwin all set `SHELL` to a real shell there, and
/// [`ShellType::from_str`] already understands the form they use, but nothing ever looked. Reading
/// it through [`SHELL`] instead would be wrong: [`SHELL_COMMAND_FLAG`] is `/c` on Windows and
/// `mise exec -c` and `mise en` pair the two, so `bash.exe /c …` is what that would run.
///
/// Split out from the `Lazy` because that is process-wide and reads the real environment, so the
/// precedence below cannot be exercised from a test any other way.
fn detect_shell(
    mise_shell: Option<String>,
    shell_var: Option<String>,
    fallback: &str,
) -> Option<ShellType> {
    // What `mise activate` exports, so it decides on its own. Set but unparseable is an answer,
    // not a reason to start guessing.
    if let Some(s) = mise_shell {
        return s.parse().ok();
    }
    // On unix `SHELL` *is* the fallback, so consulting it separately would be the same lookup
    // twice. On Windows it is the one the fallback cannot reach.
    if cfg!(windows)
        && let Some(st) = shell_var.and_then(|s| s.parse().ok())
    {
        return Some(st);
    }
    fallback.parse().ok()
}

// paths and directories

// data subdirs

pub static MISE_DEFAULT_TOOL_VERSIONS_FILENAME: Lazy<String> = Lazy::new(|| {
    var("MISE_DEFAULT_TOOL_VERSIONS_FILENAME")
        .ok()
        .or(MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES
            .as_ref()
            .and_then(|v| v.first().cloned()))
        .or(var("MISE_DEFAULT_TOOL_VERSIONS_FILENAME").ok())
        .unwrap_or_else(|| ".tool-versions".into())
});
pub static MISE_DEFAULT_CONFIG_FILENAME: Lazy<String> = Lazy::new(|| {
    var("MISE_DEFAULT_CONFIG_FILENAME")
        .ok()
        .or(MISE_OVERRIDE_CONFIG_FILENAMES.first().cloned())
        .unwrap_or_else(|| "mise.toml".into())
});
pub(crate) static MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES: Lazy<Option<IndexSet<String>>> =
    Lazy::new(|| match var("MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES") {
        Ok(v) if v == "none" => Some([].into()),
        Ok(v) => Some(split_colon_list(&v)),
        Err(_) => {
            miserc::get_override_tool_versions_filenames().map(|v| v.iter().cloned().collect())
        }
    });
pub(crate) static MISE_OVERRIDE_CONFIG_FILENAMES: Lazy<IndexSet<String>> =
    Lazy::new(|| match var("MISE_OVERRIDE_CONFIG_FILENAMES") {
        Ok(v) => split_colon_list(&v),
        Err(_) => miserc::get_override_config_filenames()
            .map(|v| v.iter().cloned().collect())
            .unwrap_or_default(),
    });
pub static MISE_ENV: Lazy<Vec<String>> = Lazy::new(|| environment(&ARGS.read().unwrap()));

/// The tri-state auto_env setting: MISE_AUTO_ENV env var > .miserc.toml > unset.
///
/// A project `.miserc.toml` cannot turn off an `auto_env = true` from the
/// global or system miserc: the platform files it loads, such as
/// `~/.config/mise/config.linux.toml`, may hold settings like `paranoid`.
pub(crate) fn auto_env_setting() -> Option<bool> {
    var_bool("MISE_AUTO_ENV").or_else(|| match miserc::get_global_auto_env() {
        Some(true) => Some(true),
        _ => miserc::get_auto_env(),
    })
}

/// The tri-state env_conf_d setting: MISE_ENV_CONF_D env var > .miserc.toml > unset.
pub(crate) fn env_conf_d_setting() -> Option<bool> {
    MISE_ENV_CONF_D.or_else(miserc::get_env_conf_d)
}

/// `MISE_ENV_CONF_D` as this process started with it. Config discovery asks
/// for it once per `conf.d` pattern of every directory it walks.
static MISE_ENV_CONF_D: Lazy<Option<bool>> = Lazy::new(|| var_bool("MISE_ENV_CONF_D"));

/// Keep dotted conf.d fragments unconditional through the deprecation window.
pub(crate) fn env_conf_d_default_for_version(v: &versions::Versioning) -> bool {
    *v >= versions::Versioning::new("2027.8.10").unwrap()
}

/// Whether `conf.d` filenames carry environment suffixes, resolving the
/// setting against the version-gated default.
pub(crate) fn env_conf_d() -> bool {
    env_conf_d_setting().unwrap_or_else(env_conf_d_default)
}

/// [`env_conf_d_default_for_version`] for this mise. Config discovery asks for every `conf.d`
/// pattern of every directory it walks.
pub(crate) fn env_conf_d_default() -> bool {
    static DEFAULT: Lazy<bool> = Lazy::new(|| env_conf_d_default_for_version(&crate::version::V));
    *DEFAULT
}

/// [`env_conf_d`] as a run from `dir` would resolve it.
pub(crate) fn env_conf_d_in(dir: &Path) -> bool {
    MISE_ENV_CONF_D
        .or_else(|| miserc::env_conf_d_in(dir))
        .unwrap_or_else(env_conf_d_default)
}

/// [`env_conf_d_setting`] for the global and system config directories, which
/// ignores project `.miserc.toml` files: those load without trust and must not
/// change which global fragments load, such as one that turns `paranoid` on.
pub(crate) fn global_env_conf_d_setting() -> Option<bool> {
    MISE_ENV_CONF_D.or_else(miserc::get_global_env_conf_d)
}

/// [`env_conf_d`] for the global and system config directories.
pub(crate) fn global_env_conf_d() -> bool {
    global_env_conf_d_setting().unwrap_or_else(env_conf_d_default)
}

/// Default for auto_env when the setting is unset: off until mise 2027.6.0
pub(crate) fn auto_env_default_for_version(v: &versions::Versioning) -> bool {
    *v >= versions::Versioning::new("2027.6.0").unwrap()
}

/// Platform-derived environment names, regardless of whether auto_env is enabled.
/// Ordered least to most specific: os family ("unix"), os, Linux distro family,
/// "wsl", "{os}-{arch}".
/// On Windows the family equals the os so it dedupes to ["windows", "windows-{arch}"].
pub(crate) fn platform_env_names() -> Vec<String> {
    let linux = *crate::platform::OS == "linux";
    // Other systems, such as FreeBSD, have an os-release file too.
    let distro = linux
        .then(crate::platform::linux_os_release)
        .flatten()
        .and_then(distro_family);
    platform_env_names_for(
        consts::FAMILY,
        &crate::platform::OS,
        &crate::platform::ARCH,
        distro,
        linux && is_wsl(Path::new("/")),
    )
}

fn platform_env_names_for(
    family: &str,
    os: &str,
    arch: &str,
    distro: Option<&str>,
    wsl: bool,
) -> Vec<String> {
    let os_arch = format!("{os}-{arch}");
    let mut names: Vec<String> = vec![];
    for name in [
        Some(family),
        Some(os),
        distro,
        wsl.then_some("wsl"),
        Some(os_arch.as_str()),
    ]
    .into_iter()
    .flatten()
    {
        if !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// The Linux distro families that are platform environments. Only these names
/// can come out of os-release, so its contents never pick other config files.
const DISTRO_FAMILIES: [&str; 5] = ["alpine", "arch", "debian", "fedora", "suse"];

/// The family of a distro: the first of `ID` and the `ID_LIKE` entries that
/// mise knows, so Ubuntu is `debian` and Rocky Linux is `fedora`.
fn distro_family(release: &crate::platform::LinuxOsRelease) -> Option<&'static str> {
    release.ids().find_map(|id| {
        // Some derivatives name only their parent, such as `ID_LIKE=ubuntu`.
        let id = match id {
            "ubuntu" => "debian",
            "centos" | "rhel" => "fedora",
            "opensuse" => "suse",
            id => id,
        };
        DISTRO_FAMILIES.into_iter().find(|family| *family == id)
    })
}

/// Whether the filesystem at `root` is a WSL distribution. The kernel release
/// alone is not enough: containers on Docker Desktop share the WSL kernel.
fn is_wsl(root: &Path) -> bool {
    let exists = |path: &str| root.join(path).exists();
    // WSL creates this at runtime, so no image carries it. It outranks the
    // container markers, which a distribution imported from one may keep.
    if exists("run/WSL") {
        return true;
    }
    // A privileged container can mount the kernel-wide binfmt_misc entries,
    // and an image can carry wsl.conf.
    if exists(".dockerenv") || exists("run/.containerenv") {
        return false;
    }
    exists("proc/sys/fs/binfmt_misc/WSLInterop")
        || exists("proc/sys/fs/binfmt_misc/WSLInterop-late")
        // A distribution with interop turned off says so in wsl.conf.
        || (exists("etc/wsl.conf")
            && std::fs::read_to_string(root.join("proc/sys/kernel/osrelease"))
                .is_ok_and(|release| release.to_ascii_lowercase().contains("microsoft")))
}

/// Platform environments active for config file discovery and lockfile selection.
/// Empty unless auto_env is enabled. Names already in MISE_ENV are excluded so
/// explicit environments keep their user-specified (higher) precedence.
/// These are deliberately not part of MISE_ENV: they do not affect the
/// `{{ mise_env }}` template variable or MISE_ENV propagation to subprocesses.
pub(crate) static AUTO_ENV_NAMES: Lazy<Vec<String>> = Lazy::new(|| {
    let enabled =
        auto_env_setting().unwrap_or_else(|| auto_env_default_for_version(&crate::version::V));
    if !enabled {
        return vec![];
    }
    platform_env_names()
        .into_iter()
        .filter(|name| !MISE_ENV.contains(name))
        .collect()
});

/// Auto platform envs followed by explicit MISE_ENV entries, for "later wins"
/// consumers like config filename enumeration.
pub(crate) static MISE_ENV_WITH_AUTO: Lazy<Vec<String>> = Lazy::new(|| {
    AUTO_ENV_NAMES
        .iter()
        .chain(MISE_ENV.iter())
        .cloned()
        .collect()
});

/// The environments a task's `mise_env` selects, which stand in for the invocation's
/// while mise builds that task's environment, as `-E` would.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TaskEnvironments {
    /// The names as written in `mise_env`.
    selected: Vec<String>,
    /// `selected` with env sets expanded: what `MISE_ENV` holds.
    pub(crate) names: Vec<String>,
    /// Auto platform environments followed by `names`; see [`MISE_ENV_WITH_AUTO`].
    pub(crate) with_auto: Vec<String>,
}

impl TaskEnvironments {
    pub(crate) fn new(mise_env: &str) -> Self {
        Self::select(split_env_names(mise_env), auto_env_setting())
    }

    /// Those of a command that selects none itself and runs outside any project: what the
    /// system and global miserc files say.
    pub(crate) fn unselected() -> Self {
        Self::select(
            miserc::get_global_env().cloned().unwrap_or_default(),
            var_bool("MISE_AUTO_ENV").or_else(miserc::get_global_auto_env),
        )
    }

    /// Whether these are the ones this process runs with.
    pub(crate) fn are_current(&self) -> bool {
        self.with_auto == *MISE_ENV_WITH_AUTO
    }

    fn select(selected: Vec<String>, auto_env: Option<bool>) -> Self {
        let names = miserc::expand_env_sets(selected.clone());
        let auto_env = auto_env.unwrap_or_else(|| auto_env_default_for_version(&crate::version::V));
        let auto = if auto_env {
            platform_env_names()
        } else {
            vec![]
        };
        let with_auto = auto
            .into_iter()
            .filter(|name| !names.contains(name))
            .chain(names.iter().cloned())
            .collect();
        Self {
            selected,
            names,
            with_auto,
        }
    }

    /// The auto platform environments these leave unnamed, least specific first. Not
    /// [`AUTO_ENV_NAMES`], which leaves out what the invocation names.
    pub(crate) fn auto_names(&self) -> &[String] {
        &self.with_auto[..self.with_auto.len() - self.names.len()]
    }

    /// Set the `mise_env` template variable to these environments.
    pub(crate) fn apply_to(&self, tera_ctx: &mut tera::Context) {
        if self.names.is_empty() {
            // as with `-E`, the variable is only defined when something is selected
            tera_ctx.remove("mise_env");
        } else {
            tera_ctx.insert("mise_env", &self.names);
        }
    }

    /// The process env as a command run with these environments would inherit it.
    pub(crate) fn base_env(&self) -> EnvMap {
        let mut env = PRISTINE_ENV.clone();
        self.insert_child_vars(&mut env);
        env
    }

    pub(crate) fn insert_child_vars(&self, env: &mut EnvMap) {
        for (key, value) in self.env_for_child() {
            env.insert(key.to_string(), value);
        }
    }

    /// [`mise_env_for_child`] for a command that runs with these environments.
    pub(crate) fn env_for_child(&self) -> Vec<(&'static str, String)> {
        child_env_vars(&self.names, &self.selected)
    }
}

pub(crate) static MISE_IGNORED_CONFIG_PATHS: Lazy<Vec<PathBuf>> = Lazy::new(|| {
    env_ignored_config_paths(&invocation_dir())
        .or_else(|| miserc::get_ignored_config_paths().map(|paths| paths.iter().cloned().collect()))
        .unwrap_or_default()
});
/// `ignored_config_paths` without project `.miserc.toml` files, for operations
/// over every tracked config whose result must not depend on the working directory,
/// and for global and system config, which a project must not be able to hide.
pub(crate) static MISE_GLOBAL_IGNORED_CONFIG_PATHS: Lazy<Vec<PathBuf>> = Lazy::new(|| {
    env_ignored_config_paths(&invocation_dir())
        .or_else(|| {
            miserc::get_global_ignored_config_paths().map(|paths| paths.iter().cloned().collect())
        })
        .unwrap_or_default()
});
/// `ignored_config_paths` as a run from `dir` would see it.
pub(crate) fn ignored_config_paths_in(dir: &Path) -> Vec<PathBuf> {
    env_ignored_config_paths(dir)
        .or_else(|| miserc::ignored_config_paths_in(dir).map(|paths| paths.into_iter().collect()))
        .unwrap_or_default()
}
fn invocation_dir() -> PathBuf {
    miserc::invocation_cwd()
        .map(Path::to_path_buf)
        .or_else(|| current_dir().ok())
        .unwrap_or_default()
}
/// The env var's entries, relative ones resolved against `cwd`.
fn env_ignored_config_paths(cwd: &Path) -> Option<Vec<PathBuf>> {
    var_os("MISE_IGNORED_CONFIG_PATHS").map(|v| {
        split_paths(&v)
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| miserc::resolve_ignored_config_path(p, cwd))
            .collect()
    })
}
pub static MISE_CEILING_PATHS: Lazy<HashSet<PathBuf>> =
    Lazy::new(|| ceiling_paths(miserc::get_ceiling_paths(), Path::to_path_buf));

/// [`MISE_CEILING_PATHS`] as a run from `dir` would resolve it.
pub(crate) fn ceiling_paths_in(dir: &Path) -> HashSet<PathBuf> {
    ceiling_paths(miserc::ceiling_paths_in(dir).as_ref(), |p| {
        dir.join(file::replace_path(p))
    })
}

/// The ceiling directories: MISE_CEILING_PATHS env var > `from_miserc`, each
/// resolved by `from` as the run would from its working directory.
fn ceiling_paths(
    from_miserc: Option<&BTreeSet<PathBuf>>,
    from: impl Fn(&Path) -> PathBuf,
) -> HashSet<PathBuf> {
    var_os("MISE_CEILING_PATHS")
        .map(|v| {
            split_paths(&v)
                .filter(|p| !p.as_os_str().is_empty())
                .flat_map(|p| file::ceiling_path_forms(&from(&p)))
                .collect()
        })
        .or_else(|| {
            from_miserc.map(|paths| {
                paths
                    .iter()
                    .flat_map(|p| file::ceiling_path_forms(&from(p)))
                    .collect()
            })
        })
        .unwrap_or_default()
}

#[cfg(feature = "self_update")]
pub(crate) static MISE_SELF_UPDATE_AVAILABLE: Lazy<Option<bool>> =
    Lazy::new(|| var_bool("MISE_SELF_UPDATE_AVAILABLE"));
#[cfg(feature = "self_update")]
pub(crate) static MISE_SELF_UPDATE_DISABLED_PATH: Lazy<Option<PathBuf>> = Lazy::new(|| {
    let base = mise_install_base()?;
    find_in_tree(
        &base,
        &[
            &["lib", ".disable-self-update"],
            &["lib", "mise", ".disable-self-update"],
            &["lib64", "mise", ".disable-self-update"],
        ],
    )
});

// true if running inside a shim

// true if the current process is running as a shim (not direct mise invocation)

pub(crate) static LINUX_DISTRO: Lazy<Option<String>> = Lazy::new(linux_distro);

/// Whether terminal-width presentation output should be truncated.
pub fn should_truncate() -> bool {
    crate::config::Settings::get().truncate && !*AI_AGENT
}

// python

fn environment(args: &[String]) -> Vec<String> {
    if let Some(names) = arg_environment(args) {
        return miserc::expand_env_sets(names);
    }
    // A list a parent mise gave is already expanded, so it counts here as it
    // is, even where a set has the name of one of its environments; see
    // [`mise_env_for_child`].
    if selection_from_parent().is_some() {
        return env_var_environment().unwrap_or_default();
    }
    // an empty MISE_ENV selects nothing, so only an absent selection falls back.
    let names = env_var_environment()
        .or_else(|| miserc::get_env().cloned())
        .unwrap_or_default();
    miserc::expand_env_sets(names)
}

/// The environments the user selected with `-E` or `MISE_ENV`, before set
/// names expand. `None` when neither is given; an empty `MISE_ENV` is `Some` of
/// an empty list. In a command a parent mise started, this is the selection the
/// parent recorded; see [`mise_env_for_child`].
pub fn explicit_environment(args: &[String]) -> Option<Vec<String>> {
    // Precedence: CLI args > env vars > .miserc.toml
    if let Some(names) = arg_environment(args) {
        return Some(names);
    }
    if let Some(selected) = selection_from_parent() {
        return selected;
    }
    env_var_environment()
}

/// The environments named by `MISE_ENV` (or `MISE_PROFILE`, `MISE_ENVIRONMENT`).
fn env_var_environment() -> Option<Vec<String>> {
    var("MISE_ENV")
        .ok()
        .or_else(|| var("MISE_PROFILE").ok())
        .or_else(|| var("MISE_ENVIRONMENT").ok())
        .map(|s| split_env_names(&s))
}

fn split_env_names(s: &str) -> Vec<String> {
    s.split(',')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// The environments named by `-E`, `None` when there are none.
fn arg_environment(args: &[String]) -> Option<Vec<String>> {
    let arg_defs = HashSet::from(["--profile", "-P", "--env", "-E"]);

    let from_args: Vec<String> = if *IS_RUNNING_AS_SHIM {
        // When running as shim, ignore command line args and use env vars only
        vec![]
    } else {
        // Subcommands where positional args accept hyphen values, so -E after the
        // first positional would be a task arg, not a global flag.
        let run_subcommands: HashSet<&str> = HashSet::from(["run", "r"]);
        // Try to get from command line args first
        // Handles `--env production`, `--env=production`, `-E production`, `-E=production`,
        // and `-Eproduction`.
        let mut values = Vec::new();
        let mut it = args.iter().take_while(|a| a.as_str() != "--");
        let mut in_run_subcommand = false;
        while let Some(arg) = it.next() {
            if arg.starts_with('-') {
                if arg_defs.contains(arg.as_str()) {
                    // Case: `-E production` or `--env production`
                    if let Some(next) = it.next() {
                        values.push(next.to_string());
                    }
                } else if let Some((prefix, rest)) = arg.split_at_checked(2)
                    && !rest.starts_with('=')
                    && arg_defs.contains(prefix)
                {
                    // Case: `-Eproduction`
                    values.push(rest.to_string());
                } else if let Some((flag, value)) = arg.split_once('=') {
                    // Case: `-E=production` or `--env=production`
                    if arg_defs.contains(flag) {
                        values.push(value.to_string());
                    }
                }
            } else {
                // After `run`/`r`, the first positional is the task name — everything
                // after that belongs to the task, so stop scanning for env flags.
                if in_run_subcommand {
                    break;
                }
                if run_subcommands.contains(arg.as_str()) {
                    in_run_subcommand = true;
                }
            }
        }
        values.iter().flat_map(|s| split_env_names(s)).collect()
    };
    (!from_args.is_empty()).then_some(from_args)
}

/// The `MISE_ENV` value mise gave a command it started, set next to it.
const MISE_ENV_GIVEN: &str = "__MISE_ENV_GIVEN";
/// The environments the user selected where mise gave that `MISE_ENV`, empty
/// when the user selected none and the `.miserc.toml` files chose them all.
const MISE_ENV_SELECTED: &str = "__MISE_ENV_SELECTED";

/// The variables that give a command mise starts the active environments.
///
/// A mise command among its descendants sees the environments its parent saw,
/// also when it runs in another directory, and knows which of them the user
/// selected with `-E` or `MISE_ENV`.
///
/// So `MISE_ENV` lists them all, expanded, for the command to read and for a
/// nested mise to use as it is, and mise records next to it the list it gave
/// and which environments the user selected. While `MISE_ENV` still holds that
/// list, a nested mise takes that selection as the user's; a `MISE_ENV` set to
/// anything else is a new selection. A selection whose sets expand to nothing
/// still gets these variables, with an empty `MISE_ENV`; nothing is set when
/// the user selected nothing and no environment is active, or the selection is
/// an empty `MISE_ENV`, which the command inherits as it is.
pub fn mise_env_for_child() -> Vec<(&'static str, String)> {
    let selected = explicit_environment(&ARGS.read().unwrap()).unwrap_or_default();
    child_env_vars(&MISE_ENV, &selected)
}

fn child_env_vars(given: &[String], selected: &[String]) -> Vec<(&'static str, String)> {
    if given.is_empty() && selected.is_empty() {
        return vec![];
    }
    let given = given.join(",");
    vec![
        ("MISE_ENV", given.clone()),
        (MISE_ENV_GIVEN, given),
        (MISE_ENV_SELECTED, selected.join(",")),
    ]
}

/// The selection a parent mise recorded, while `MISE_ENV` is still the list
/// it gave: `Some(None)` when the user selected nothing there.
fn selection_from_parent() -> Option<Option<Vec<String>>> {
    recorded_selection(
        var("MISE_ENV").ok().as_deref(),
        var(MISE_ENV_GIVEN).ok().as_deref(),
        var(MISE_ENV_SELECTED).ok().as_deref(),
    )
}

fn recorded_selection(
    mise_env: Option<&str>,
    given: Option<&str>,
    selected: Option<&str>,
) -> Option<Option<Vec<String>>> {
    if mise_env? != given? {
        return None;
    }
    let selected = split_env_names(selected.unwrap_or_default());
    Some((!selected.is_empty()).then_some(selected))
}

fn linux_distro() -> Option<String> {
    crate::platform::linux_os_release().map(|release| release.id.clone())
}

/// Split a colon-separated string into a set, filtering empty segments.
/// Empty segments arise from empty strings, leading/trailing colons, or
/// consecutive colons — all of which should be ignored rather than
/// injected as empty paths into config discovery.
fn split_colon_list(value: &str) -> IndexSet<String> {
    value
        .split(':')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

/// The directory mise started in, before `--cd`, `MISE_CD` or `mise en`
/// changed it.
static ORIGINAL_CWD: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

/// The directory mise was started in. A process mise starts with its own
/// arguments runs from here, so a relative `--cd` resolves as it first did.
pub fn original_cwd() -> Option<PathBuf> {
    ORIGINAL_CWD
        .get()
        .cloned()
        .unwrap_or_else(|| std::env::current_dir().ok())
}

pub fn set_current_dir<P: AsRef<Path>>(path: P) -> Result<()> {
    let path = path.as_ref();
    ORIGINAL_CWD.get_or_init(|| std::env::current_dir().ok());
    trace!("cd {}", display_path(path));
    std::env::set_current_dir(path)
        .wrap_err_with(|| format!("failed to set current directory to {}", display_path(path)))?;
    Ok(())
}

/// The `PATHEXT` a Windows install starts with.
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC";

/// On Windows, give `PATHEXT` its default when it is unset or empty.
///
/// A command named without an extension is found through the extensions `PATHEXT` lists, both by
/// mise's own lookups and by the programs it starts. Some launchers start mise with an environment
/// that lacks it, such as an editor starting an MCP server: `npx` then matches no file, not even
/// the `npx.cmd` node ships, and a shim reports that no version is set for it (#16580).
///
/// Call this before any other thread starts, as it may change the process environment.
pub fn default_missing_pathext() {
    if let Some(value) = pathext_default(cfg!(windows), std::env::var_os("PATHEXT").as_deref()) {
        set_var("PATHEXT", value);
    }
}

/// The `PATHEXT` to set, given the current value, `None` to leave it alone. A value with nothing in
/// it lists no extension, so it is treated as unset. Any other value is the user's to keep.
fn pathext_default(windows: bool, current: Option<&std::ffi::OsStr>) -> Option<&'static str> {
    let unset = current.is_none_or(|v| v.to_string_lossy().split(';').all(|e| e.trim().is_empty()));
    (windows && unset).then_some(DEFAULT_PATHEXT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use pretty_assertions::assert_eq;

    /// What a parent mise gives a command it starts, and what a nested mise
    /// there reads back from it.
    struct ChildCase {
        active: &'static [&'static str],
        selected: &'static [&'static str],
        /// The `MISE_ENV` the command gets, `None` when mise sets nothing.
        mise_env: Option<&'static str>,
        /// The user's selection a nested mise reads back.
        recorded: Option<&'static [&'static str]>,
    }

    #[test]
    fn test_child_sees_the_environments_of_its_parent() {
        let names = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let cases = [
            // the project chose the environments: no selection of the user's
            ChildCase {
                active: &["ci"],
                selected: &[],
                mise_env: Some("ci"),
                recorded: None,
            },
            // a user selection that a project set expanded
            ChildCase {
                active: &["ci", "dev"],
                selected: &["dev"],
                mise_env: Some("ci,dev"),
                recorded: Some(&["dev"]),
            },
            ChildCase {
                active: &["ci"],
                selected: &["ci"],
                mise_env: Some("ci"),
                recorded: Some(&["ci"]),
            },
            // a user selection that a project set expanded to nothing
            ChildCase {
                active: &[],
                selected: &["none"],
                mise_env: Some(""),
                recorded: Some(&["none"]),
            },
            // nothing active and nothing selected: nothing to give
            ChildCase {
                active: &[],
                selected: &[],
                mise_env: None,
                recorded: None,
            },
        ];
        for case in cases {
            let what = format!("{:?} {:?}", case.active, case.selected);
            let vars: std::collections::HashMap<_, _> =
                child_env_vars(&names(case.active), &names(case.selected))
                    .into_iter()
                    .collect();
            let get = |key| vars.get(key).map(String::as_str);
            assert_eq!(get("MISE_ENV"), case.mise_env, "{what}");
            let child =
                recorded_selection(get("MISE_ENV"), get(MISE_ENV_GIVEN), get(MISE_ENV_SELECTED));
            let expected = case.mise_env.map(|_| case.recorded.map(names));
            assert_eq!(child, expected, "{what}");
        }
        // a MISE_ENV the command changed is a selection of its own
        assert_eq!(
            recorded_selection(Some("ci,other"), Some("ci"), Some("")),
            None
        );
        assert_eq!(recorded_selection(None, Some("ci"), Some("ci")), None);
    }

    #[tokio::test]
    async fn test_var_path() {
        let _config = Config::get().await.unwrap();
        set_var("MISE_TEST_PATH", "/foo/bar");
        assert_eq!(
            var_path("MISE_TEST_PATH").unwrap(),
            PathBuf::from("/foo/bar")
        );
        remove_var("MISE_TEST_PATH");
    }

    /// An empty value is not a directory. Callers all join onto the result, so returning
    /// `Some("")` would hand them a relative path resolved against the cwd — e.g. an empty
    /// `XDG_CONFIG_HOME` turning `MISE_CONFIG_DIR` into the relative `mise`.
    #[tokio::test]
    async fn test_var_path_treats_empty_as_unset() {
        let _config = Config::get().await.unwrap();
        set_var("MISE_TEST_EMPTY_PATH", "");
        assert_eq!(var_path("MISE_TEST_EMPTY_PATH"), None);
        remove_var("MISE_TEST_EMPTY_PATH");
    }

    /// vars_safe() must skip pairs whose key or value is not valid UTF-8 rather
    /// than panicking the way std::env::vars() does (#5370).
    #[cfg(unix)]
    #[test]
    fn test_vars_safe_skips_invalid_utf8() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        // 0xff can never appear in valid UTF-8.
        let bad_value_key = "MISE_TEST_VARS_SAFE_BAD_VALUE";
        let bad_key = OsString::from_vec(b"MISE_TEST_VARS_SAFE_BAD_KEY_\xff".to_vec());
        let good_key = "MISE_TEST_VARS_SAFE_GOOD";

        // the guard restores the previous environment on drop, so even a failing
        // assertion below cannot leak a non-UTF-8 var into the test process
        let mut guard = crate::test::EnvVarGuard::new();
        guard
            .set(bad_value_key, OsString::from_vec(vec![0xff]))
            .set(&bad_key, "ok")
            .set(good_key, "1");

        // Both malformed vars really are in the process environment...
        assert!(vars_os().any(|(k, _)| k == bad_value_key));
        assert!(vars_os().any(|(k, _)| k == bad_key));
        // ...and vars_safe() returns without panicking.
        let safe: Vec<(String, String)> = vars_safe().collect();

        assert!(!safe.iter().any(|(k, _)| k == bad_value_key));
        assert!(
            !safe
                .iter()
                .any(|(k, _)| k.starts_with("MISE_TEST_VARS_SAFE_BAD_KEY_"))
        );
        // Valid neighbours are still returned.
        assert!(safe.iter().any(|(k, v)| k == good_key && v == "1"));
    }

    #[test]
    fn test_auto_env_default_for_version() {
        let v = |s: &str| versions::Versioning::new(s).unwrap();
        assert!(!auto_env_default_for_version(&v("2026.6.2")));
        assert!(!auto_env_default_for_version(&v("2026.12.0")));
        assert!(!auto_env_default_for_version(&v("2027.5.9")));
        assert!(auto_env_default_for_version(&v("2027.6.0")));
        assert!(auto_env_default_for_version(&v("2028.1.0")));
    }

    #[test]
    fn test_env_conf_d_default_for_version() {
        let v = |s: &str| versions::Versioning::new(s).unwrap();
        assert!(!env_conf_d_default_for_version(&v("2026.8.10")));
        assert!(!env_conf_d_default_for_version(&v("2027.8.9")));
        assert!(env_conf_d_default_for_version(&v("2027.8.10")));
    }

    #[test]
    fn test_platform_env_names_order() {
        assert_eq!(
            platform_env_names_for("unix", "linux", "x64", Some("debian"), true),
            ["unix", "linux", "debian", "wsl", "linux-x64"]
        );
        assert_eq!(
            platform_env_names_for("unix", "macos", "arm64", None, false),
            ["unix", "macos", "macos-arm64"]
        );
    }

    #[test]
    fn test_distro_family() {
        let family = |content: &str| {
            distro_family(&crate::platform::LinuxOsRelease::parse(content).unwrap())
        };
        assert_eq!(family("ID=debian"), Some("debian"));
        assert_eq!(family("ID=ubuntu\nID_LIKE=debian"), Some("debian"));
        assert_eq!(
            family("ID=linuxmint\nID_LIKE=\"ubuntu debian\""),
            Some("debian")
        );
        assert_eq!(family("ID=arch"), Some("arch"));
        assert_eq!(family("ID=manjaro\nID_LIKE=arch"), Some("arch"));
        assert_eq!(family("ID=fedora"), Some("fedora"));
        assert_eq!(
            family("ID=\"rocky\"\nID_LIKE=\"rhel centos fedora\""),
            Some("fedora")
        );
        assert_eq!(
            family("ID=\"opensuse-tumbleweed\"\nID_LIKE=\"opensuse suse\""),
            Some("suse")
        );
        assert_eq!(family("ID=alpine"), Some("alpine"));
        // only the parent is named
        assert_eq!(family("ID=elementary\nID_LIKE=ubuntu"), Some("debian"));
        assert_eq!(family("ID=x\nID_LIKE=rhel"), Some("fedora"));
        assert_eq!(family("ID=x\nID_LIKE=centos"), Some("fedora"));
        assert_eq!(family("ID=x\nID_LIKE=opensuse"), Some("suse"));
        // `ID` outranks `ID_LIKE`
        assert_eq!(family("ID=arch\nID_LIKE=debian"), Some("arch"));
        // names outside the list never become environments
        assert_eq!(family("ID=nixos"), None);
        assert_eq!(family("ID=production\nID_LIKE=\"local ci ../x\""), None);
    }

    #[test]
    fn test_is_wsl() {
        let root = |files: &[(&str, &str)]| {
            let dir = tempfile::tempdir().unwrap();
            for (path, content) in files {
                let path = dir.path().join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, content).unwrap();
            }
            is_wsl(dir.path())
        };
        let kernel = (
            "proc/sys/kernel/osrelease",
            "6.6.87.2-microsoft-standard-WSL2",
        );
        assert!(!root(&[]));
        assert!(root(&[("run/WSL/1_interop", "")]));
        assert!(root(&[("proc/sys/fs/binfmt_misc/WSLInterop", "")]));
        assert!(root(&[("proc/sys/fs/binfmt_misc/WSLInterop-late", "")]));
        assert!(root(&[kernel, ("etc/wsl.conf", "")]));
        // a container on a WSL kernel
        assert!(!root(&[kernel]));
        assert!(!root(&[("etc/wsl.conf", "")]));
        // containers that see the binfmt entry or carry wsl.conf
        for marker in [".dockerenv", "run/.containerenv"] {
            let marker = (marker, "");
            assert!(!root(&[marker, ("proc/sys/fs/binfmt_misc/WSLInterop", "")]));
            assert!(!root(&[marker, kernel, ("etc/wsl.conf", "")]));
            // a distribution imported from a container image
            assert!(root(&[marker, ("run/WSL/1_interop", "")]));
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_platform_env_names_unix() {
        let names = platform_env_names();
        assert_eq!(names[0], "unix");
        assert_eq!(names[1], *crate::platform::OS);
        assert_eq!(
            names.last().unwrap(),
            &format!("{}-{}", *crate::platform::OS, *crate::platform::ARCH)
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_platform_env_names_windows() {
        // os family == os on windows, so the list dedupes to two entries
        let names = platform_env_names();
        assert_eq!(
            names,
            vec![
                "windows".to_string(),
                format!("windows-{}", *crate::platform::ARCH)
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_is_path_key_accepts_any_casing_on_windows() {
        for spelling in ["PATH", "Path", "path", "pAtH"] {
            assert!(is_path_key(spelling), "{spelling}");
            assert_eq!(normalize_path_key(spelling.to_string()), *PATH_KEY);
        }

        assert!(!is_path_key("PATHEXT"));
        assert!(!is_path_key("TEMP"));
        assert!(!is_path_key(""));
        // A name that is not PATH keeps the spelling the config gave it.
        assert_eq!(normalize_path_key("Temp".to_string()), "Temp");
    }

    #[cfg(unix)]
    #[test]
    fn test_is_path_key_is_exact_on_unix() {
        assert!(is_path_key("PATH"));
        assert_eq!(normalize_path_key("PATH".to_string()), "PATH");

        // `Path` is a variable of its own here, so folding it would drop what was asked for.
        assert!(!is_path_key("Path"));
        assert!(!is_path_key("path"));
        assert_eq!(normalize_path_key("Path".to_string()), "Path");

        assert!(!is_path_key("PATHEXT"));
        assert!(!is_path_key(""));
    }

    #[test]
    fn test_split_colon_list() {
        let cases: Vec<(&str, Vec<&str>)> = vec![
            ("", vec![]),    // empty string — was causing panic
            (":", vec![]),   // colon only
            (":::", vec![]), // multiple colons
            ("mise.toml", vec!["mise.toml"]),
            ("a:b", vec!["a", "b"]),
            (":a:b:", vec!["a", "b"]), // leading/trailing colons
            ("a::b", vec!["a", "b"]),  // consecutive colons
        ];
        for (input, expected) in cases {
            let result = split_colon_list(input);
            let expected: IndexSet<String> = expected.into_iter().map(|s| s.to_string()).collect();
            assert_eq!(result, expected, "input: {input:?}");
        }
    }

    #[test]
    fn test_is_mise_binary() {
        // The spellings mise is actually invoked under, on every platform.
        assert!(is_mise_binary("mise"));
        assert!(is_mise_binary("mise.exe"));
        assert!(is_mise_binary("mise.cmd"));
        assert!(is_mise_binary("mise-doctor"));
        // The controls. Real shim names must stay shims, or this stops being a test of anything:
        // a version that always returned true would pass every assertion above.
        assert!(!is_mise_binary("node"));
        assert!(!is_mise_binary("node.exe"));
        assert!(!is_mise_binary("misex"));
        assert!(!is_mise_binary("misex.exe"));
    }

    /// Windows resolves `MISE.EXE` to the same file as `mise.exe` and hands the process `argv[0]`
    /// with the casing the caller wrote, so the test has to ignore case there. See the pair below.
    #[cfg(windows)]
    #[test]
    fn test_is_mise_binary_ignores_case_on_windows() {
        assert!(is_mise_binary("MISE.EXE"));
        assert!(is_mise_binary("Mise.exe"));
        assert!(is_mise_binary("MISE"));
        assert!(is_mise_binary("MISE-DOCTOR"));
        // Case-insensitivity must not widen what counts as mise.
        assert!(!is_mise_binary("NODE.EXE"));
        assert!(!is_mise_binary("MISEX.EXE"));
    }

    /// The other half. On unix `MISE` is a different file from `mise`, so a shim by that name has
    /// to keep being treated as a shim; ignoring case here would make mise run itself instead.
    #[cfg(unix)]
    #[test]
    fn test_is_mise_binary_is_case_sensitive_on_unix() {
        assert!(!is_mise_binary("MISE"));
        assert!(!is_mise_binary("Mise"));
        assert!(!is_mise_binary("MISE-DOCTOR"));
    }

    fn detect(mise_shell: Option<&str>, shell_var: Option<&str>, fallback: &str) -> String {
        detect_shell(
            mise_shell.map(str::to_string),
            shell_var.map(str::to_string),
            fallback,
        )
        .map(|st| st.to_string())
        .unwrap_or_else(|| "(none)".to_string())
    }

    /// `mise activate` exports `MISE_SHELL`, so it decides on its own — including deciding that
    /// the answer is nothing. Falling back after an unparseable value would start guessing at a
    /// shell the session has already named.
    #[test]
    fn mise_shell_wins_and_an_unparseable_one_is_still_the_answer() {
        assert_eq!(detect(Some("zsh"), Some("/bin/bash"), "/bin/bash"), "zsh");
        assert_eq!(
            detect(Some("nonsense"), Some("/bin/bash"), "/bin/bash"),
            "(none)"
        );
    }

    /// The fix: Git Bash, MSYS2 and Cygwin set `SHELL` on Windows, where the fallback reads
    /// `COMSPEC` and so can never see it.
    #[cfg(windows)]
    #[test]
    fn shell_is_consulted_on_windows() {
        for shell_var in [
            r"C:\Program Files\Git\bin\bash.exe",
            "/bin/bash.exe",
            r"C:\msys64\usr\bin\zsh.exe",
        ] {
            let expected = match shell_var.contains("zsh") {
                true => "zsh",
                false => "bash",
            };
            assert_eq!(
                detect(None, Some(shell_var), r"C:\WINDOWS\system32\cmd.exe"),
                expected,
                "{shell_var}"
            );
        }
        // Unchanged where there is nothing to find: cmd.exe is not a shell mise generates for.
        assert_eq!(detect(None, None, r"C:\WINDOWS\system32\cmd.exe"), "(none)");
    }

    /// The control. On unix `SHELL` *is* the fallback, so the extra lookup must not exist —
    /// otherwise this test would pass for the wrong reason on every platform.
    #[cfg(unix)]
    #[test]
    fn the_fallback_is_the_only_second_source_on_unix() {
        // A `SHELL` that disagrees with the fallback is ignored: unix passes the same value as
        // both, so anything else would mean the Windows branch had leaked.
        assert_eq!(detect(None, Some("/bin/zsh"), "/bin/bash"), "bash");
        assert_eq!(detect(None, None, "/bin/zsh"), "zsh");
        assert_eq!(detect(None, None, "sh"), "bash");
    }

    /// The names `self-replace` generates, which mise used to report as broken shims. Measured with
    /// `TEMP` at 199 and 201 characters, where the copy's own init hook stops recognising itself.
    #[test]
    fn a_self_replace_copy_of_this_binary_is_recognised() {
        let rand = "qzcdgqhxhqwhzdwyqchsmdxcqouxxche";
        assert!(is_self_replace_helper(
            &format!(".mise.{rand}.__selfdelete__.exe"),
            "mise"
        ));
        assert!(is_self_replace_helper(
            &format!(".mise.{rand}.__relocated__.exe"),
            "mise"
        ));
        // The stem follows the binary, so a renamed mise is still recognised.
        assert!(is_self_replace_helper(
            &format!(".mise-dev.{rand}.__selfdelete__.exe"),
            "mise-dev"
        ));
    }

    /// The controls. Two of them are the reason the stem is a parameter at all.
    #[test]
    fn ordinary_names_and_other_applications_are_not() {
        let rand = "qzcdgqhxhqwhzdwyqchsmdxcqouxxche";
        // mise itself, and a genuine shim.
        assert!(!is_self_replace_helper("mise.exe", "mise"));
        assert!(!is_self_replace_helper("node.exe", "mise"));
        // Another application's orphan, sitting in the same TEMP. Matching the suffix alone would
        // claim it — and the sweep would delete it.
        assert!(!is_self_replace_helper(
            &format!(".node.{rand}.__selfdelete__.exe"),
            "mise"
        ));
        // Ours by name, but not one of these copies.
        assert!(!is_self_replace_helper(".mise.something.exe", "mise"));
    }

    /// The segment between the stem and the suffix has to be the one `self-replace` generates —
    /// 32 characters from `fastrand`'s `lowercase()`. The caller acting on a `true` here **deletes
    /// the file**, so a name that merely looks similar must not qualify.
    #[test]
    fn a_name_that_only_resembles_a_generated_one_is_left_alone() {
        let ok = "qzcdgqhxhqwhzdwyqchsmdxcqouxxche";
        assert_eq!(ok.len(), SELF_REPLACE_RANDOM_LEN, "premise");
        assert!(is_self_replace_helper(
            &format!(".mise.{ok}.__selfdelete__.exe"),
            "mise"
        ));

        // No segment at all.
        assert!(!is_self_replace_helper(".mise..__selfdelete__.exe", "mise"));
        assert!(!is_self_replace_helper(".mise.__selfdelete__.exe", "mise"));
        // Too short, and too long.
        assert!(!is_self_replace_helper(
            ".mise.abc.__selfdelete__.exe",
            "mise"
        ));
        assert!(!is_self_replace_helper(
            &format!(".mise.{ok}x.__selfdelete__.exe"),
            "mise"
        ));
        // Right length, wrong alphabet — a digit and an uppercase letter.
        let digits = format!("{}1", &ok[..SELF_REPLACE_RANDOM_LEN - 1]);
        assert!(!is_self_replace_helper(
            &format!(".mise.{digits}.__selfdelete__.exe"),
            "mise"
        ));
        let upper = format!("{}A", &ok[..SELF_REPLACE_RANDOM_LEN - 1]);
        assert!(!is_self_replace_helper(
            &format!(".mise.{upper}.__selfdelete__.exe"),
            "mise"
        ));
    }

    /// The stem carries whatever casing the caller used to start mise — measured: `current_exe()`
    /// returns `CASEPROBE` for a `caseprobe.exe` started as `CASEPROBE.EXE`. So an update launched
    /// one way writes an orphan the next one, launched the other way, has to still recognise.
    #[cfg(windows)]
    #[test]
    fn an_orphan_from_a_differently_cased_launch_is_still_ours() {
        let rand = "qzcdgqhxhqwhzdwyqchsmdxcqouxxche";
        for stem in ["mise", "MISE", "Mise"] {
            for written in ["mise", "MISE", "Mise"] {
                assert!(
                    is_self_replace_helper(&format!(".{written}.{rand}.__selfdelete__.exe"), stem),
                    "stem {stem} should claim an orphan written as {written}"
                );
            }
        }
        // Still not another application's, however it is cased.
        assert!(!is_self_replace_helper(
            &format!(".NODE.{rand}.__selfdelete__.exe"),
            "mise"
        ));
    }

    /// The control for the rule above: unix filesystems are case-sensitive, so `MISE` and `mise`
    /// are different files and an orphan of one is not an orphan of the other.
    #[cfg(unix)]
    #[test]
    fn casing_still_separates_names_on_unix() {
        let rand = "qzcdgqhxhqwhzdwyqchsmdxcqouxxche";
        assert!(is_self_replace_helper(
            &format!(".mise.{rand}.__selfdelete__.exe"),
            "mise"
        ));
        assert!(!is_self_replace_helper(
            &format!(".MISE.{rand}.__selfdelete__.exe"),
            "mise"
        ));
    }

    #[test]
    fn pathext_gets_the_default_when_unset_or_empty() {
        use std::ffi::OsStr;
        for current in [None, Some(""), Some(" "), Some(";;")] {
            assert_eq!(
                pathext_default(true, current.map(OsStr::new)),
                Some(DEFAULT_PATHEXT),
                "{current:?}"
            );
        }
    }

    #[test]
    fn pathext_is_left_alone_when_set_or_not_on_windows() {
        use std::ffi::OsStr;
        assert_eq!(pathext_default(true, Some(OsStr::new(".EXE;.PS1"))), None);
        assert_eq!(pathext_default(false, None), None);
    }
}
