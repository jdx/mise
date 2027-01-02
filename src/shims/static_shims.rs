//! Shims that start a tool's global version without running mise first, for a global tool with
//! `shim = "static"`.
//!
//! Such a shim is a small `sh` script holding the path of the global version and the projects
//! that need mise to pick what runs. Inside one of those it goes through mise as any other shim
//! does, and so it does whenever the global version is gone or the environment selects another.
//!
//! What each script was made from is kept in an index in the state directory. That lets a command
//! run in a project mise had not seen before add it to the scripts, without a full reshim, and
//! notice that global config was edited, which takes one.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jdx_err::Result;
use mise_config::tools::unalias_backend;
use mise_util::env::PROJECT_TOOLS_ONLY_ENV;
use serde::{Deserialize, Serialize};

use super::{
    ConfiguredTools, DesiredShims, RESHIM_LOCK, installed_as, is_same_launcher, same_command_name,
    shim_dir_lock, shim_name_key,
};
use crate::args::{BackendArg, ProjectTools};
use crate::backend::ABackend;
use crate::backend::backend_type::BackendType;
use crate::config::config_file::config_root::project_by_name;
use crate::config::config_file::{self, ConfigFile, is_path_version};
use crate::config::settings::{IdiomaticVersionFileSettings, SettingsLoadPolicy};
use crate::config::tracking::Tracker;
use crate::config::{
    AliasMap, Config, Settings, SettingsExt, config_path_is_ignored, global_config_files_for_task,
    is_global_config, is_global_config_for_any_env, load_command_wrappers,
    load_config_files_from_paths, miserc, skipped_untrusted_configs,
};
use crate::env::TaskEnvironments;
use crate::file::{GENERATED_SHELL_SHIM_HEADER, display_path};
use crate::flake::FLAKE_ENV;
use crate::lockfile::lockfile_path_for_config;
use crate::registry::REGISTRY;
use crate::toolset::{
    ResolveOptions, ToolRequest, ToolRequestSet, ToolSource, ToolVersion, Toolset, ToolsetBuilder,
    install_state, tool_env_var_name,
};
use crate::{dirs, env, file, hash, runtime_symlinks};

/// The line after [`GENERATED_SHELL_SHIM_HEADER`] that tells these scripts from other shims.
const MARKER: &str = "# static\n";

/// Settings that change which tools a project uses. Rather than work out what they do to each
/// command, a project config that mentions one leaves every command to mise.
const TOOL_FILTER_SETTINGS: &[&str] = &[
    "disable_tools",
    "enable_tools",
    "disable_backends",
    "enable_backends",
];

/// Like [`VERSION_FILE_SETTING`], from before it. mise still accepts it, with no effect.
const OLD_VERSION_FILE_SETTING: &str = "idiomatic_version_file_disable_tools";

/// A setting that contains the name of one in [`TOOL_FILTER_SETTINGS`], but only says which
/// version files mise reads. Those files speak for themselves.
const VERSION_FILE_SETTING: &str = "idiomatic_version_file_enable_tools";

/// The option that names the commands of a tool that may not be installed. Where the options of
/// a tool cannot be read, a config that mentions this one leaves every command to mise as well.
const LAZY_BINS: &str = "lazy_bins";

/// The commands that Node.js's Corepack provides. `corepack enable` adds them to an installed
/// Node.js without a reshim, so the index may not have Node.js as their provider.
const COREPACK_BINS: &[&str] = &["corepack", "pnpm", "pnpx", "yarn", "yarnpkg"];

/// Where in an install the tools that read version files have commands. Package managers add some
/// of them: `mix escript.install` and `deno install` to the last two.
const BIN_DIRS: &[&str] = &["", "bin", ".mix/escripts", ".deno/bin"];

/// What one static shim is made from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StaticShim {
    /// The global tool, by its short name.
    tool: String,
    /// The executable of its global version.
    target: PathBuf,
    /// The installs directory of every tool that provides this command. A project that declares
    /// any of them needs mise to pick.
    providers: BTreeSet<PathBuf>,
    /// The directories of the projects that need mise to pick.
    projects: BTreeSet<PathBuf>,
}

/// What the static shims in a directory were made from.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct Index {
    /// `None` when global config asks for no static shims.
    config: Option<GlobalConfig>,
    /// By command. Empty when global config asks for static shims and none could be made.
    shims: BTreeMap<String, StaticShim>,
    /// The projects of commands that had static shims, for when they have them again.
    former: BTreeMap<String, BTreeSet<PathBuf>>,
}

impl Index {
    /// The projects of each command that has a static shim or had one.
    fn into_projects(self) -> BTreeMap<String, BTreeSet<PathBuf>> {
        let mut projects = self.former;
        for (name, shim) in self.shims {
            projects.entry(name).or_default().extend(shim.projects);
        }
        projects
    }
}

/// The global config that static shims go by.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct GlobalConfig {
    /// The tools it gives another backend, or a version alias for a `path:` version. Names only:
    /// backend specifications can contain credentials. Older indexes lack this list.
    #[serde(default)]
    backend_aliases: Option<BTreeSet<String>>,
    /// A hash of where mise looks for it, which a variable can change for one command.
    place: String,
    /// The files it includes, where mise keeps its copies of them.
    included: BTreeSet<String>,
    /// A hash of its files, those it includes, and its lockfiles.
    contents: String,
}

impl GlobalConfig {
    /// The one `config` was loaded from. An edit made since then is one that the shims made from
    /// `config` do not have.
    fn of(config: &Config) -> Self {
        let files = || {
            config
                .config_files
                .iter()
                .filter(|(path, _)| is_global_config(path))
        };
        let included = files()
            .flat_map(|(_, cf)| cf.included_paths())
            .filter_map(|path| path.to_str().map(str::to_string))
            .collect();
        let loaded = files()
            .flat_map(|(path, cf)| {
                let own = cf.loaded_text().map(|text| (path.as_path(), text));
                own.into_iter().chain(cf.included_texts())
            })
            .collect();
        let mut made_from = Self::read(included, &loaded);
        made_from.backend_aliases = Some(
            files()
                .flat_map(|(_, cf)| match cf.aliases() {
                    Ok(aliases) => aliases
                        .into_iter()
                        .filter(|(_, alias)| {
                            alias.backend.is_some()
                                || alias.versions.values().any(|v| is_path_version(v))
                        })
                        .map(|(name, _)| name)
                        .collect(),
                    Err(_) => cf
                        .aliases_without_versions()
                        .into_keys()
                        .collect::<Vec<_>>(),
                })
                .collect(),
        );
        made_from
    }

    /// As it is now, for a command that selects no environment. A change of what it includes is
    /// one of its own text, so the files it `included` before are the ones to look at.
    fn current(included: BTreeSet<String>) -> Self {
        Self::read(included, &HashMap::new())
    }

    fn read(included: BTreeSet<String>, loaded: &HashMap<&Path, &str>) -> Self {
        let environments = TaskEnvironments::unselected();
        let (overrides, global, system) = global_config_files_for_task(&environments.with_auto);
        let files: Vec<PathBuf> = [overrides, global, system].into_iter().flatten().collect();
        let lock_names: Vec<String> = ["mise".to_string()]
            .into_iter()
            .chain(environments.with_auto.iter().map(|e| format!("mise.{e}")))
            .flat_map(|name| [format!("{name}.lock"), format!("{name}.local.lock")])
            .collect();
        let lock_dirs: BTreeSet<PathBuf> = files
            .iter()
            .filter_map(|path| {
                let (lock, _) = lockfile_path_for_config(path, None);
                lock.parent().map(Path::to_path_buf)
            })
            .collect();
        let locks = lock_dirs
            .iter()
            .flat_map(|dir| lock_names.iter().map(|name| dir.join(name)));
        let paths: Vec<PathBuf> = files
            .iter()
            .cloned()
            .chain(locks)
            .chain(included.iter().map(PathBuf::from))
            .collect();
        Self {
            // `MISE_USE_TOML=0` adds `~/.tool-versions`.
            place: Self::place(),
            backend_aliases: None,
            included,
            contents: hash_contents(&paths, loaded),
        }
    }

    fn place() -> String {
        let place: [Option<&Path>; 4] = [
            Some(&dirs::CONFIG),
            Some(&dirs::SYSTEM_CONFIG),
            env::MISE_GLOBAL_CONFIG_FILE.as_deref(),
            env::MISE_SYSTEM_CONFIG_FILE.as_deref(),
        ];
        hash::hash_to_str(&(place, *env::MISE_USE_TOML))
    }
}

/// A hash of the files at `paths`, with the text of those that are `loaded` already.
fn hash_contents(paths: &[PathBuf], loaded: &HashMap<&Path, &str>) -> String {
    let contents: Vec<(&PathBuf, Option<Vec<u8>>)> = paths
        .iter()
        .map(|path| {
            let contents = match loaded.get(path.as_path()) {
                Some(text) => Some(text.as_bytes().to_vec()),
                None => fs::read(path).ok(),
            };
            (path, contents)
        })
        .collect();
    hash::hash_to_str(&contents)
}

impl StaticShim {
    /// Whether the script already goes through mise in `dir`.
    fn covers(&self, dir: &Path) -> bool {
        self.projects.iter().any(|project| dir.starts_with(project))
    }

    /// Whether a script made from `self` does all that one made from `wanted` would. It may know
    /// projects that `wanted` does not, such as a deleted one: going through mise there is only
    /// slower.
    fn serves(&self, wanted: &StaticShim) -> bool {
        self.tool == wanted.tool
            && self.target == wanted.target
            && wanted.projects.iter().all(|dir| self.covers(dir))
    }

    /// The script, or `None` when a path in it is not UTF-8.
    ///
    /// The variables it checks select another version than the global one: a task that uses
    /// project tools only, a `MISE_ENV` (or an older name of it) whose config may pin the tool,
    /// a `MISE_FLAKE` whose shell may have the command, and the tool's own `MISE_<TOOL>_VERSION`.
    /// An empty `MISE_ENV` counts, as it turns off the environments that the global `miserc.toml`
    /// selects, and so does a `MISE_AUTO_ENV` that says no.
    fn script(&self, shims_dir: &Path, name: &str) -> Option<String> {
        let target = quote(&self.target)?;
        let fallback = quote(&fallback_path(shims_dir, name))?;
        let version_var = tool_env_var_name(&self.tool);
        let version_var = if is_shell_name(&version_var) {
            format!("${{{version_var}-}}")
        } else {
            String::new()
        };
        let run = format!("exec {target} \"$@\"");
        // A project inside another one that is listed needs no pattern of its own.
        let mut patterns: Vec<String> = vec![];
        let mut last: Option<&PathBuf> = None;
        for dir in &self.projects {
            if last.is_some_and(|last| dir.starts_with(last)) {
                continue;
            }
            patterns.push(format!("{}*", dir_pattern(dir, cfg!(macos))?));
            last = Some(dir);
        }
        let run = if patterns.is_empty() {
            format!("  {run}\n")
        } else {
            format!(
                "  case \"$(pwd -P 2>/dev/null)/\" in\n  {}) ;;\n  *) {run} ;;\n  esac\n",
                patterns.join(" |\\\n  ")
            )
        };
        Some(format!(
            "{GENERATED_SHELL_SHIM_HEADER}{MARKER}\
             if [ -z \"${{{PROJECT_TOOLS_ONLY_ENV}-}}${{MISE_ENV+x}}${{MISE_PROFILE+x}}${{MISE_ENVIRONMENT+x}}${{MISE_AUTO_ENV+x}}${{{FLAKE_ENV}+x}}{version_var}\" ] && [ -x {target} ]; then\n\
             {run}\
             fi\n\
             exec {fallback} \"$@\"\n"
        ))
    }
}

/// `path` as one `sh` word.
fn quote(path: &Path) -> Option<String> {
    Some(shell_escape::unix::escape(path.to_str()?.into()).into_owned())
}

fn is_shell_name(name: &str) -> bool {
    !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A `case` pattern for `dir` with a slash after it.
///
/// With `fold_case`, letters match in either case. The shell of macOS reports a directory as it
/// was typed, so `cd ~/SRC` gives another spelling than the one on disk. Characters outside ASCII
/// can also be composed differently there, so they match anything: a pattern that matches too
/// much only means that mise picks. So does a newline, which the script does not see at the end
/// of the directory.
fn dir_pattern(dir: &Path, fold_case: bool) -> Option<String> {
    let dir = dir.to_str()?;
    let mut pattern = String::new();
    for c in dir.trim_end_matches('/').chars() {
        match c {
            c if fold_case && c.is_ascii_alphabetic() => {
                let (lower, upper) = (c.to_ascii_lowercase(), c.to_ascii_uppercase());
                pattern.extend(['[', lower, upper, ']']);
            }
            c if c == '\n' || fold_case && !c.is_ascii() => {
                if !pattern.ends_with('*') {
                    pattern.push('*');
                }
            }
            c if c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.') => pattern.push(c),
            '\'' => pattern.push_str("\\'"),
            c => pattern.extend(['\'', c, '\'']),
        }
    }
    pattern.push('/');
    Some(pattern)
}

/// The link to mise that a static shim runs when mise has to pick. It has the command's name, so
/// mise acts as the ordinary shim of that command.
///
/// It is not in the shims directory, which may be one that other programs' commands share.
fn fallback_path(shims_dir: &Path, name: &str) -> PathBuf {
    fallback_dir(shims_dir).join(name)
}

fn fallback_dir(shims_dir: &Path) -> PathBuf {
    dirs::DATA
        .join("static-shims")
        .join(hash::hash_to_str(&shims_dir))
}

/// Whether `path` is a script this module wrote.
pub(super) fn is_static_shim(path: &Path) -> bool {
    let mut start = vec![];
    let len = GENERATED_SHELL_SHIM_HEADER.len() + MARKER.len();
    !path.is_symlink()
        && fs::File::open(path)
            .and_then(|f| f.take(len as u64).read_to_end(&mut start))
            .is_ok()
        && start
            .strip_prefix(GENERATED_SHELL_SHIM_HEADER.as_bytes())
            .is_some_and(|rest| rest == MARKER.as_bytes())
}

/// Whether the config at `path` is global config, in this environment or another. One of another
/// environment is no project, wherever it is.
pub(super) fn is_global(path: &Path) -> bool {
    is_global_config(path) || is_global_config_for_any_env(path)
}

/// Whether `request` asks for a static shim.
fn is_requested(request: &ToolRequest) -> bool {
    request.options().static_shim()
}

/// What a project config says about the commands static shims stand for.
#[derive(Default)]
pub(super) struct ProjectUse {
    dir: PathBuf,
    /// The installs directories of the tools it declares.
    tools: BTreeSet<PathBuf>,
    /// The commands it declares by name: wrappers, and those of tools that may not be installed.
    commands: BTreeSet<String>,
    /// The tools it gives another backend or version alias.
    aliases: BTreeSet<String>,
    /// The tools for which it has a version alias that may stand for a `path:` version.
    path_aliases: BTreeSet<String>,
    /// The tools that read it, when it is a version file such as `.nvmrc`.
    version_file_tools: BTreeSet<String>,
    /// Whether it may change any command, because mise cannot tell what it says.
    any: bool,
}

impl ProjectUse {
    /// What `cf` says, whose tools are `requests` and those named in `unknown`, which could not
    /// be resolved.
    pub(super) fn new<'a>(
        cf: &dyn ConfigFile,
        requests: impl Iterator<Item = &'a ToolRequest>,
        unknown: &[String],
    ) -> Self {
        let mut project = Self::at(cf.get_path());
        let is_version_file = matches!(cf.source(), ToolSource::IdiomaticVersionFile(_));
        if is_version_file {
            project.add_version_file_readers(cf.get_path());
        }
        for request in requests {
            let ba = installed_as(request);
            project.add_tool(&ba);
            // The same as `version_file` says of it before it is loaded.
            if is_version_file {
                project.any |= is_path_version(&request.version());
                // A plugin can read a file that the registry does not list for it.
                project.add_version_file_reader(&ba.short);
            }
            match request.lazy_bins() {
                Ok(bins) => project.commands.extend(bins.into_iter().flatten()),
                Err(_) => project.any = true,
            }
        }
        for short in unknown {
            project.add_tool(&BackendArg::from(short.as_str()));
        }
        match cf.command_wrappers() {
            Ok(wrappers) => project.commands.extend(wrappers.into_keys()),
            Err(_) => project.any = true,
        }
        match cf.aliases() {
            Ok(aliases) => {
                project.path_aliases.extend(path_alias_names(&aliases));
                project.aliases.extend(aliases.into_keys());
            }
            Err(_) => project.any = true,
        }
        // A flake shell sets variables for every command, and may have the command itself.
        project.any |= cf.flake_config().is_some();
        project.any |= cf.loaded_text().is_some_and(|text| {
            filters_tools(text) || (!unknown.is_empty() && text.contains(LAZY_BINS))
        });
        project
    }

    /// What the config at `path` says that this process may not or cannot load, from its text
    /// alone: nothing in it is rendered or run. `project` resolves its tool names.
    pub(super) fn unread(path: &Path) -> Self {
        let mut project = Self::at(path);
        let names = if Settings::get().paranoid.config() {
            // Paranoid mode does not go by a config that is not trusted.
            None
        } else {
            file::read_config_to_string(path)
                .ok()
                // Until such a config is trusted, nothing looks for the version files it enables.
                .filter(|text| {
                    !text.contains(VERSION_FILE_SETTING) || config_file::is_path_trusted(path)
                })
                .and_then(|text| written_names(path, &text))
        };
        match names {
            Some(names) => {
                for tool in names.tools {
                    project.add_tool(&BackendArg::from(tool.as_str()));
                }
                project.commands.extend(names.commands);
                project.path_aliases.extend(
                    names
                        .aliases
                        .iter()
                        .map(|tool| unalias_backend(tool).into_owned()),
                );
                project.aliases.extend(names.aliases);
            }
            None => project.any = true,
        }
        project
    }

    /// What the version file at `path`, such as `.nvmrc`, says by its name alone. No backend
    /// starts to interpret it: the tools that can read it come from the registry. `settings` are
    /// those of its project, if they loaded.
    fn version_file(path: &Path, settings: Option<&IdiomaticVersionFileSettings>) -> Self {
        let mut project = Self::at(path);
        let tools = project.add_version_file_readers(path);
        project.any = tools.is_empty()
            // `cargo install` adds commands outside the install.
            || tools.contains("rust")
            // A plugin can read more files than the registry says, and in its own way. It would
            // have to start to tell.
            || settings.is_none_or(|settings| {
                settings.enable_tools.iter().any(|tool| may_be_plugin(tool))
            })
            // The commands of such a version are not in an installs directory.
            || file::read_config_to_string(path).map_or(true, |text| text.contains("path:"));
        project
    }

    /// Add the registry tools that can read the version file at `path`, enabled or not: a
    /// variable can enable one for a single command, which no script or reshim notices.
    fn add_version_file_readers(&mut self, path: &Path) -> BTreeSet<&'static str> {
        let tools = config_file::registry_tools_reading(path);
        for tool in &tools {
            self.add_tool(&BackendArg::from(*tool));
            self.add_version_file_reader(tool);
        }
        tools
    }

    /// Add what only counts for `tool` when a version file is for it, besides [`Self::add_tool`].
    fn add_version_file_reader(&mut self, tool: &str) {
        self.version_file_tools.insert(tool.to_string());
        if tool == "node" {
            self.commands
                .extend(COREPACK_BINS.iter().map(|bin| bin.to_string()));
        }
    }

    /// Add those of `names` that an install of one of its tools has now. A package manager can
    /// have added one since the last reshim, which the index does not show.
    fn add_installed_commands<'a>(&mut self, names: impl Iterator<Item = &'a String>) {
        // Of the system and shared installs as well, which the tool has under the same name.
        let shared = env::shared_install_dirs();
        let roots: Vec<PathBuf> = self
            .tools
            .iter()
            .flat_map(|installs| {
                let others = installs
                    .file_name()
                    .into_iter()
                    .flat_map(|name| shared.iter().map(move |dir| dir.join(name)));
                std::iter::once(installs.clone()).chain(others)
            })
            .filter_map(|installs| installs.read_dir().ok())
            .flat_map(|versions| versions.flatten().map(|version| version.path()))
            .collect();
        self.commands.extend(
            names
                .filter(|name| {
                    roots.iter().any(|root| {
                        BIN_DIRS
                            .iter()
                            .any(|dir| root.join(dir).join(name).exists())
                    })
                })
                .cloned(),
        );
    }

    fn at(path: &Path) -> Self {
        Self::in_dir(&project_by_name(path))
    }

    fn in_dir(dir: &Path) -> Self {
        Self {
            // The shell reports the directory without links in it.
            dir: file::canonicalize_or_self(dir),
            ..Default::default()
        }
    }

    fn add_tool(&mut self, ba: &BackendArg) {
        let ba = ba.with_registry_install().unwrap_or_else(|| ba.clone());
        if let Some(tool) = ba.registry_tool() {
            self.commands
                .extend(tool.bins.iter().map(|bin| bin.to_string()));
        }
        self.tools.insert(ba.installs_path().to_path_buf());
        self.commands.insert(ba.short.clone());
    }

    /// Whether mise has to pick what `name` runs in this project.
    fn needs_mise(&self, name: &str, shim: &StaticShim) -> bool {
        self.any
            || self.commands.iter().any(|own| same_command_name(own, name))
            || self.aliases.contains(&shim.tool)
            || !self.tools.is_disjoint(&shim.providers)
    }
}

/// The tools for which `aliases` has a `path:` version, whose commands are in no installs directory.
fn path_alias_names(aliases: &AliasMap) -> impl Iterator<Item = String> + '_ {
    aliases
        .iter()
        .filter(|(_, alias)| alias.versions.values().any(|v| is_path_version(v)))
        .map(|(name, _)| unalias_backend(name).into_owned())
}

/// Leave every command to mise where a version file may name an alias of a `path:` version, which
/// another config of the project has, or global config as the loaded `config` says.
pub(super) fn apply_path_aliases(projects: &mut Vec<ProjectUse>, config: Option<&Config>) {
    if projects.iter().all(|p| p.version_file_tools.is_empty()) {
        return;
    }
    let global: BTreeSet<String> = config
        .into_iter()
        .flat_map(|config| &config.config_files)
        .filter(|(path, _)| is_global_config(path))
        .filter_map(|(_, cf)| cf.aliases().ok())
        .flat_map(|aliases| path_alias_names(&aliases).collect::<Vec<_>>())
        .collect();
    let aliased: Vec<(PathBuf, BTreeSet<String>)> = projects
        .iter()
        .filter(|project| !project.path_aliases.is_empty())
        .map(|project| (project.dir.clone(), project.path_aliases.clone()))
        .collect();
    let mut below = vec![];
    for project in projects.iter_mut() {
        let tools = &project.version_file_tools;
        let mut any = !tools.is_disjoint(&global);
        for (dir, _) in aliased
            .iter()
            .filter(|(_, names)| !tools.is_disjoint(names))
        {
            if project.dir.starts_with(dir) {
                any = true;
            } else if dir.starts_with(&project.dir) {
                // The version file applies there too, but the alias only there.
                below.push(ProjectUse {
                    any: true,
                    ..ProjectUse::in_dir(dir)
                });
            }
        }
        project.any |= any;
    }
    projects.extend(below);
}

/// Whether a plugin may provide `tool`, so that the registry does not tell which version files it
/// reads.
fn may_be_plugin(tool: &str) -> bool {
    !REGISTRY.contains_key(tool)
        || install_state::get_plugin_type(tool).is_some()
        || matches!(
            BackendArg::from(tool).backend_type(),
            BackendType::Asdf
                | BackendType::Vfox
                | BackendType::VfoxBackend(_)
                | BackendType::Unknown
        )
}

/// The projects that the static shims in `shims_dir` list now, or did when they were static.
pub(super) fn listed_projects(shims_dir: &Path) -> BTreeSet<PathBuf> {
    read_index(shims_dir)
        .unwrap_or_default()
        .into_projects()
        .into_values()
        .flatten()
        .collect()
}

/// Add the directories, of `projects`, `listed` and the current one, where a `.miserc.toml`
/// selects other environments or filenames. Their configs can change any command.
/// mise does not track these files, so only `listed` has the ones seen before.
pub(super) fn add_miserc_projects(projects: &mut Vec<ProjectUse>, mut listed: BTreeSet<PathBuf>) {
    listed.extend(dirs::CWD.iter().cloned());
    add_miserc_projects_for_dirs(projects, listed);
}

fn add_miserc_projects_for_dirs(projects: &mut Vec<ProjectUse>, listed: BTreeSet<PathBuf>) {
    let dirs: BTreeSet<&Path> = projects
        .iter()
        .map(|project| project.dir.as_path())
        .chain(listed.iter().map(PathBuf::as_path))
        .collect();
    let selecting: BTreeSet<PathBuf> = dirs
        .into_iter()
        .flat_map(miserc::dirs_selecting_other_configs)
        .collect();
    projects.extend(selecting.iter().map(|dir| ProjectUse {
        any: true,
        ..ProjectUse::in_dir(dir)
    }));
}

/// Whether the text of a config mentions one of [`TOOL_FILTER_SETTINGS`], or has mise read version
/// files that a plugin names, which nothing here would look for.
fn filters_tools(text: &str) -> bool {
    let rest = text
        .replace(VERSION_FILE_SETTING, " ")
        .replace(OLD_VERSION_FILE_SETTING, " ");
    TOOL_FILTER_SETTINGS.iter().any(|name| rest.contains(name))
        || (text.contains(VERSION_FILE_SETTING) && enables_plugin_version_files(text))
}

/// Whether the text of a config enables the version files of a tool that may be a plugin, or does
/// not tell.
fn enables_plugin_version_files(text: &str) -> bool {
    let Ok(config) = toml::from_str::<toml::Table>(text) else {
        return true;
    };
    let enabled = config
        .get("settings")
        .and_then(|settings| settings.get(VERSION_FILE_SETTING));
    match enabled.map(|tools| tools.as_array()) {
        // Such as in a comment.
        None => false,
        Some(None) => true,
        Some(Some(tools)) => tools
            .iter()
            .any(|tool| tool.as_str().is_none_or(may_be_plugin)),
    }
}

/// The names in the text of a config.
#[derive(Debug, Default, PartialEq)]
struct WrittenNames {
    tools: Vec<String>,
    commands: Vec<String>,
    aliases: Vec<String>,
}

/// The names in `text`, of the config at `path`, or `None` when it does not tell.
fn written_names(path: &Path, text: &str) -> Option<WrittenNames> {
    let mut names = WrittenNames::default();
    let file_name = path.file_name()?.to_str()?;
    if file_name == ".tool-versions"
        || file_name == env::MISE_DEFAULT_TOOL_VERSIONS_FILENAME.as_str()
    {
        names.tools = text
            .lines()
            .filter_map(|line| line.split('#').next()?.split_whitespace().next())
            .map(|tool| tool.trim_end_matches(':').to_string())
            .collect();
        return Some(names);
    }
    if !file_name.ends_with(".toml") || text.contains(LAZY_BINS) || filters_tools(text) {
        return None;
    }
    let config: toml::Table = toml::from_str(text).ok()?;
    // An included fragment can declare tools of its own, and a flake shell is for every command.
    if config.contains_key("include") || config.contains_key("flake") {
        return None;
    }
    let keys = |table: &str| -> Option<Vec<String>> {
        match config.get(table) {
            None => Some(vec![]),
            Some(value) => Some(value.as_table()?.keys().cloned().collect()),
        }
    };
    names.tools = keys("tools")?
        .iter()
        .map(|tool| {
            crate::args::split_bracketed_opts(tool)
                .map_or(tool.as_str(), |(name, _)| name)
                .to_string()
        })
        .collect();
    names.commands = keys("wrappers")?;
    names.aliases = keys("tool_alias")?;
    names.aliases.extend(keys("alias")?);
    Some(names)
}

/// The static shims a shims directory should have, by command.
#[derive(Default)]
pub(super) struct StaticShims {
    shims: BTreeMap<String, StaticShim>,
    /// Why a tool that asks for static shims has none.
    pub(super) problems: Vec<String>,
    /// The global config that asks for static shims, if it does.
    config: Option<GlobalConfig>,
}

impl StaticShims {
    /// Decide which of the `desired` shims are static.
    pub(super) async fn plan(
        config: &Arc<Config>,
        configured: &ConfiguredTools,
        desired: &DesiredShims,
        shims_dir: &Path,
    ) -> Result<Self> {
        let mut plan = Self::default();
        let mut requested = BTreeSet::new();
        for (path, _, set) in &configured.files {
            for request in set.tools.values().flatten().filter(|r| is_requested(r)) {
                if is_global(path) {
                    requested.insert(request.ba().short.clone());
                } else if config.config_files.contains_key(path) {
                    plan.problems.push(format!(
                        "{}: `shim = \"static\"` in {} has no effect: set it in global config",
                        request.ba().short,
                        display_path(path)
                    ));
                }
            }
        }
        let Some(projects) = &configured.projects else {
            return Ok(plan);
        };
        plan.config = (!cfg!(windows)).then(|| GlobalConfig::of(config));
        let why_not = if cfg!(windows) {
            Some("is not available on Windows yet".to_string())
        } else if !Settings::get().experimental_enabled(&mise_config::experimental::STATIC_SHIMS) {
            Some("is experimental: enable it with `mise settings experimental=true`".to_string())
        } else {
            None
        };
        if let Some(why_not) = why_not {
            plan.problems.extend(
                requested
                    .iter()
                    .map(|tool| format!("{tool}: `shim = \"static\"` {why_not}")),
            );
            return Ok(plan);
        }
        // The ordinary shims do without any of this, so no error here may stop them.
        if let Err(err) = Box::pin(plan.find_targets(config, desired)).await {
            plan.shims.clear();
            plan.problems.extend(requested.iter().map(|tool| {
                format!(
                    "{tool}: `shim = \"static\"` has no effect: global config did not load: {err:#}"
                )
            }));
        }
        plan.shims.retain(|name, _| desired.names.contains(name));
        let known: BTreeSet<&PathBuf> = projects.iter().map(|project| &project.dir).collect();
        let mut listed = read_index(shims_dir).unwrap_or_default().into_projects();
        for (name, shim) in &mut plan.shims {
            shim.providers.extend(desired.unlisted.iter().cloned());
            if let Some(providers) = desired.providers.get(&shim_name_key(name)) {
                shim.providers.extend(providers.iter().cloned());
            }
            shim.projects = projects
                .iter()
                .filter(|project| project.needs_mise(name, shim))
                .map(|project| project.dir.clone())
                .collect();
            // A project can be listed that mise does not track, such as one that is not trusted.
            // Nothing says anymore why it is, so it stays for as long as it exists.
            shim.projects.extend(
                listed
                    .remove(name)
                    .into_iter()
                    .flatten()
                    .filter(|dir| !known.contains(dir) && dir.is_dir()),
            );
        }
        plan.shims.retain(|name, shim| {
            let valid = shim.script(shims_dir, name).is_some();
            if !valid {
                debug!("no static shim for {name}: a path it needs is not UTF-8");
            }
            valid
        });
        Ok(plan)
    }

    /// Find the executables of the global tools that ask for static shims.
    async fn find_targets(&mut self, config: &Arc<Config>, desired: &DesiredShims) -> Result<()> {
        let config = &Box::pin(outside_projects(config)).await?;
        self.config = Some(GlobalConfig::of(config));
        let Some(global) =
            runtime_symlinks::global_toolset(config, crate::toolset::ConfigScope::GlobalOnly).await
        else {
            return Ok(());
        };
        let global_files = config
            .config_files
            .iter()
            .filter(|(path, _)| is_global_config(path))
            .map(|(path, cf)| (path.clone(), cf.clone()))
            .collect();
        let wrappers = load_command_wrappers(&global_files, global.list_current_requests())?;
        for (backend, tv) in global.list_current_installed_versions(config) {
            if !is_requested(&tv.request) {
                continue;
            }
            let tool = tv.ba().short.clone();
            let found = Box::pin(tool_targets(config, &global, &backend, &tv, desired)).await;
            let targets = match found.unwrap_or_else(|err| Err(format!("{err:#}"))) {
                Ok(targets) => targets,
                Err(reason) => {
                    self.problems.push(format!(
                        "{tool}: `shim = \"static\"` has no effect: {reason}"
                    ));
                    continue;
                }
            };
            for (name, target) in targets {
                // Another global tool, or another version of this one, can come first.
                let picked = Box::pin(global.which(config, &name)).await;
                if wrappers.keys().any(|own| same_command_name(own, &name))
                    || !picked.is_some_and(|(_, picked)| {
                        picked.ba() == tv.ba() && picked.version == tv.version
                    })
                {
                    continue;
                }
                self.shims.insert(
                    name,
                    StaticShim {
                        tool: tool.clone(),
                        target,
                        providers: BTreeSet::from([tv.ba().installs_path().to_path_buf()]),
                        projects: BTreeSet::new(),
                    },
                );
            }
        }
        Ok(())
    }

    fn contains(&self, name: &str) -> bool {
        self.shims.contains_key(name)
    }

    /// Leave `name` to the other shims.
    pub(super) fn remove(&mut self, name: &str) {
        self.shims.remove(name);
    }

    /// Go by what the shims in `shims_dir` were made from where that still serves, so that they
    /// are not written again.
    pub(super) fn keep_current(&mut self, shims_dir: &Path) {
        if self.shims.is_empty() {
            return;
        }
        let mut index = read_index(shims_dir).unwrap_or_default().shims;
        for (name, wanted) in &mut self.shims {
            if let Some(mut current) = index.remove(name)
                && current.serves(wanted)
            {
                current.providers = wanted.providers.clone();
                *wanted = current;
            }
        }
    }

    /// Whether the shim `name` in `shims_dir` is not the one this plan wants there, as far as
    /// static shims go.
    pub(super) fn is_stale(&self, shims_dir: &Path, name: &str, mise_bin: &Path) -> bool {
        let path = shims_dir.join(name);
        match self.shims.get(name) {
            None => is_static_shim(&path),
            Some(shim) => {
                !shim.script(shims_dir, name).is_some_and(|script| {
                    !path.is_symlink()
                        && fs::read(&path).is_ok_and(|text| text == script.as_bytes())
                }) || !fs::read_link(fallback_path(shims_dir, name))
                    .is_ok_and(|target| is_same_launcher(&target, mise_bin))
            }
        }
    }

    /// Write the shim `name` of `shims_dir` to `path`, if it is a static one.
    pub(super) fn write(
        &self,
        shims_dir: &Path,
        name: &str,
        path: &Path,
        mise_bin: &Path,
    ) -> Result<bool> {
        let shim = self.shims.get(name);
        let Some(script) = shim.and_then(|shim| shim.script(shims_dir, name)) else {
            return Ok(false);
        };
        let fallback = fallback_path(shims_dir, name);
        file::create_dir_all(fallback.parent().unwrap())?;
        file::make_symlink(mise_bin, &fallback)?;
        file::write(path, script)?;
        file::make_executable(path)?;
        Ok(true)
    }

    /// Record what the shims just published to `shims_dir` were made from.
    pub(super) fn save(&self, shims_dir: &Path) -> Result<()> {
        let mut former = read_index(shims_dir).unwrap_or_default().into_projects();
        former.retain(|name, projects| {
            projects.retain(|dir| dir.is_dir());
            !self.contains(name) && !projects.is_empty()
        });
        if self.config.is_some() || !former.is_empty() {
            save_index(
                shims_dir,
                &Index {
                    config: self.config.clone(),
                    shims: self.shims.clone(),
                    former,
                },
            )?;
        } else {
            let path = index_path(shims_dir);
            if path.exists() {
                file::remove_file(path)?;
            }
        }
        let Ok(links) = fallback_dir(shims_dir).read_dir() else {
            return Ok(());
        };
        for link in links {
            let link = link?;
            if !link
                .file_name()
                .to_str()
                .is_some_and(|name| self.contains(name))
            {
                file::remove_file(link.path())?;
            }
        }
        Ok(())
    }
}

/// `config` as a command sees it that selects no environment and runs outside any project. The
/// shims serve every process, and this one may have selected other global versions, or be in a
/// project whose aliases give another meaning to them.
async fn outside_projects(config: &Arc<Config>) -> Result<Arc<Config>> {
    let environments = TaskEnvironments::unselected();
    if environments.are_current()
        && config
            .config_files
            .keys()
            .all(|path| is_global_config(path))
    {
        return Ok(config.clone());
    }
    let (overrides, global, system) = global_config_files_for_task(&environments.with_auto);
    // These are lowest first, and config files are kept highest first.
    let paths: Vec<PathBuf> = [overrides, global, system]
        .into_iter()
        .flat_map(|files| files.into_iter().rev())
        .filter(|path| !config_path_is_ignored(path, false))
        .collect();
    let files = load_config_files_from_paths(&paths, &BTreeMap::new()).await?;
    config
        .seen_with_environments(&dirs::HOME, files, &environments)
        .await
}

/// The commands of `tv` that get shims and what they run, or why they cannot be static.
async fn tool_targets(
    config: &Arc<Config>,
    global: &Toolset,
    backend: &ABackend,
    tv: &ToolVersion,
    desired: &DesiredShims,
) -> Result<std::result::Result<Vec<(String, PathBuf)>, String>> {
    let mut bins = super::list_tool_bins(config, backend.clone(), tv).await?;
    // Not the ones the tool gets no shim for.
    bins.retain(|bin| desired.names.contains(bin));
    bins.sort();
    let mut targets = vec![];
    for bin in bins {
        if let Some(target) = backend.which(config, tv, &bin).await? {
            targets.push((bin, target));
        }
    }
    let reason = Box::pin(ineligible(config, global, tv, &targets)).await?;
    Ok(reason.map_or(Ok(targets), Err))
}

/// Why `tv` cannot have static shims, given its commands.
async fn ineligible(
    config: &Arc<Config>,
    global: &Toolset,
    tv: &ToolVersion,
    targets: &[(String, PathBuf)],
) -> Result<Option<String>> {
    // A script finds its interpreter on `PATH`, where only mise puts the right one.
    if let Some((name, _)) = targets.iter().find(|(_, path)| !is_native_executable(path)) {
        return Ok(Some(format!("its command {name} is a script")));
    }
    let vars = tv.backend()?.exec_env(config, global, tv).await?;
    Ok(vars
        .keys()
        .next()
        .map(|var| format!("it needs mise to set {var}")))
}

/// Whether the system runs `path` itself: an ELF or Mach-O file.
fn is_native_executable(path: &Path) -> bool {
    let mut magic = [0; 4];
    fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && matches!(
            magic,
            [0x7f, b'E', b'L', b'F']
                | [0xcf | 0xce, 0xfa, 0xed, 0xfe]
                | [0xca, 0xfe, 0xba, 0xbe | 0xbf]
        )
}

fn index_path(shims_dir: &Path) -> PathBuf {
    dirs::STATE
        .join("static-shims")
        .join(format!("{}.json", hash::hash_to_str(&shims_dir)))
}

/// What the static shims in `shims_dir` were made from. Without a readable index there are none,
/// and the next reshim writes them again.
fn read_index(shims_dir: &Path) -> Option<Index> {
    let text = fs::read(index_path(shims_dir)).ok()?;
    serde_json::from_slice(&text).ok()
}

fn save_index(shims_dir: &Path, index: &Index) -> Result<()> {
    if read_index(shims_dir).is_some_and(|saved| saved == *index) {
        return Ok(());
    }
    let path = index_path(shims_dir);
    file::create_dir_all(path.parent().unwrap())?;
    file::write_atomic(&path, serde_json::to_vec(index)?)
}

/// Have the static shims go through mise in the projects of the loaded config, where one of its
/// files says something about their commands.
///
/// A reshim does this for every project mise knows. A project it had not seen by then, or one
/// whose config was edited since, needs no install when its versions are already there, and so
/// causes no reshim. Without this, its commands would run the global version.
///
/// Global config can be edited as well, where an ordinary shim goes by the new text at once. The
/// scripts hold what the old one selected, so this makes them again.
pub async fn ensure_static_shims(config: &Arc<Config>) {
    if cfg!(windows) || Settings::no_config() {
        return;
    }
    let shims_dir = dirs::shims();
    let Some(made_from) = read_index(&shims_dir).and_then(|index| index.config) else {
        return;
    };
    let current = GlobalConfig::current(made_from.included.clone());
    // With global config from another place, for this command alone, the usual one can count as the
    // config of a project, such as the home directory. That says nothing about the shims.
    if made_from.place != current.place {
        return;
    }
    let edited = made_from.contents != current.contents;
    let updated = async {
        if edited {
            debug!("global config changed, updating the static shims");
            Box::pin(reshim_offline(config)).await?;
        }
        add_projects(config, &shims_dir).await
    };
    if let Err(err) = updated.await {
        // The shims directory may be read-only, which must not fail the command.
        debug!(
            "updating the static shims in {}: {err:#}",
            display_path(&shims_dir)
        );
    }
}

async fn reshim_offline(config: &Arc<Config>) -> Result<()> {
    let ts = ToolsetBuilder::new()
        .with_resolve_options(ResolveOptions {
            offline: true,
            ..ResolveOptions::without_lockfile_warnings()
        })
        .build(config)
        .await?;
    super::reshim_for(config, &ts, false, super::ShimScope::User).await
}

async fn add_projects(config: &Arc<Config>, shims_dir: &Path) -> Result<()> {
    let index = read_index(shims_dir).unwrap_or_default().shims;
    if index.is_empty() {
        return Ok(());
    }
    let mut projects: Vec<ProjectUse> = config
        .config_files
        .iter()
        .filter(|(path, _)| !is_global_config(path))
        .map(|(_, cf)| {
            let (set, unknown) = super::readable_tools(cf.as_ref());
            ProjectUse::new(
                cf.as_ref(),
                set.tools.values().flatten(),
                &unknown.unwrap_or_default(),
            )
        })
        .collect();
    // Those this command skipped because they are not trusted.
    let skipped = skipped_untrusted_configs();
    if !skipped.is_empty() {
        let global_aliases = super::global_aliases(config);
        projects.extend(
            skipped
                .iter()
                .filter(|path| !is_global(path))
                .map(|path| unread_project(path, &global_aliases)),
        );
    }
    apply_path_aliases(&mut projects, Some(config));
    add_miserc_projects(&mut projects, BTreeSet::new());
    update_projects(shims_dir, index, &projects).await
}

/// Find the declarations a command in this directory will see. Read settings afresh
/// because the caller can be outside the project or have just granted it trust.
fn trusted_project_files(dir: &Path, named: Option<&Path>, projects: &mut Vec<ProjectUse>) {
    let settings = IdiomaticVersionFileSettings::resolve_from_foreign_root(
        dir,
        SettingsLoadPolicy::TRUSTED_HIERARCHY,
    )
    .ok();
    let versions = match &settings {
        Some(settings) => config_file::enabled_registry_files(settings),
        None => config_file::enabled_registry_files(&IdiomaticVersionFileSettings::current()),
    };
    let is_version = |path: &Path| versions.iter().any(|name| path.ends_with(name));
    // Explicit trust also accepts env files and task scripts.
    if let Some(path) = named
        && !crate::config::has_own_config_filename(path)
        && !is_version(path)
    {
        // A custom name can be selected by the project's miserc. Never treat its
        // contents as config here. Only route an independently trusted file.
        if config_file::is_path_trusted(path)
            && !config_path_is_ignored(path, false)
            && !is_global(path)
            && miserc::selects_config_file(path)
        {
            projects.push(ProjectUse {
                any: true,
                ..ProjectUse::at(path)
            });
        }
        return;
    }
    let mut filenames = crate::config::DEFAULT_CONFIG_FILENAMES.clone();
    filenames.extend(versions.iter().map(|name| name.to_string()));
    let mut paths = crate::config::load_config_paths_from(dir, &filenames, false);
    if let Some(path) = named
        && !paths.iter().any(|p| p == path)
    {
        paths.push(path.to_path_buf());
    }
    let mut version_files = vec![];
    for path in paths {
        if is_global(&path) || config_path_is_ignored(&path, false) || !path.is_file() {
            continue;
        }
        if is_version(&path) {
            // Outside paranoid mode these files need no trust.
            if !config_file::is_skipped_version_file_link(&path, &versions)
                && (!Settings::get().paranoid.config() || config_file::is_path_trusted(&path))
            {
                version_files.push(path);
            }
        } else if config_file::is_path_trusted(&path)
            || (!Settings::get().paranoid.config() && !config_file::config_requires_trust(&path))
        {
            projects.push(unread_project(&path, &AliasMap::default()));
        }
    }
    for path in version_files {
        let scope = super::other_project_tools(&path, AliasMap::default());
        let mut project = scope.scope(|| ProjectUse::version_file(&path, settings.as_ref()));
        // Paranoid mode does not go by what a config says here.
        project.any |= Settings::get().paranoid.config();
        // A reshim goes by the configs mise tracks. It has to find this one when it learns that
        // one of these tools provides another command, such as after installing it.
        if let Err(err) = Tracker::track(&path) {
            debug!("tracking {}: {err:#}", display_path(&path));
            project.any = true;
        }
        projects.push(project);
    }
}

/// Explicit trust can precede the first invocation of a static shim. Inspect declarations
/// without rendering templates or resolving versions. The ordinary shim still checks trust
/// when the command actually runs.
pub async fn register_trusted_configs(target: Option<&Path>, descendants: &[PathBuf]) {
    if cfg!(windows) || Settings::no_config() {
        return;
    }
    let shims_dir = dirs::shims();
    let Some(index) = read_index(&shims_dir) else {
        return;
    };
    let Some(global) = index.config else {
        return;
    };
    if index.shims.is_empty() || global.place != GlobalConfig::place() {
        return;
    }
    let mut projects = Vec::new();
    let mut dirs = BTreeSet::new();
    match target {
        Some(path) => {
            let Ok(path) = std::path::absolute(path) else {
                return;
            };
            if path.is_dir() {
                dirs.insert(path);
            } else {
                trusted_project_files(&project_by_name(&path), Some(&path), &mut projects);
            }
        }
        None => {
            dirs.extend(dirs::CWD.iter().cloned());
            dirs.extend(descendants.iter().map(|path| project_by_name(path)));
        }
    }
    for dir in &dirs {
        trusted_project_files(dir, None, &mut projects);
    }
    // `backend_aliases` has those of global config.
    apply_path_aliases(&mut projects, None);
    // A hand edit can add an alias missing from the index. Trust does not rebuild
    // global targets, so only rely on the saved names while their inputs match.
    let aliases = global
        .backend_aliases
        .filter(|_| GlobalConfig::current(global.included).contents == global.contents);
    for project in &mut projects {
        project.add_installed_commands(index.shims.keys());
        // Resolving a backend alias would require loading global config. Delegate to
        // mise for this project instead, as for other ambiguous declarations.
        project.any |= !project.tools.is_empty()
            && aliases
                .as_ref()
                .is_none_or(|names| !names.is_disjoint(&project.commands));
    }
    add_miserc_projects_for_dirs(&mut projects, dirs);
    if projects.is_empty() {
        return;
    }
    if let Err(err) = update_projects(&shims_dir, index.shims, &projects).await {
        debug!("updating static shims after trust: {err:#}");
    }
}

async fn update_projects(
    shims_dir: &Path,
    index: BTreeMap<String, StaticShim>,
    projects: &[ProjectUse],
) -> Result<()> {
    let add = |index: &mut BTreeMap<String, StaticShim>| -> BTreeSet<String> {
        let mut changed = BTreeSet::new();
        for (name, shim) in index {
            for project in projects {
                if project.needs_mise(name, shim) && !shim.covers(&project.dir) {
                    shim.projects.insert(project.dir.clone());
                    changed.insert(name.clone());
                }
            }
        }
        changed
    };
    if add(&mut index.clone()).is_empty() {
        return Ok(());
    }
    let _in_process_lock = RESHIM_LOCK.lock().await;
    let _lock = shim_dir_lock(shims_dir).lock()?;
    // A reshim may have run since.
    let Some(mut index) = read_index(shims_dir) else {
        return Ok(());
    };
    let changed = add(&mut index.shims);
    for name in &changed {
        let path = shims_dir.join(name);
        // Something else may have taken the name.
        if !is_static_shim(&path) {
            continue;
        }
        let staged = tempfile::Builder::new()
            .prefix(".mise-static-shim-")
            .tempfile_in(shims_dir)?
            .into_temp_path();
        match index.shims[name].script(shims_dir, name) {
            Some(script) => {
                file::write(&staged, script)?;
                file::make_executable(&staged)?;
            }
            // A path that no script can hold: leave the command to mise.
            None => {
                fs::remove_file(&staged)?;
                file::make_symlink(&fs::read_link(fallback_path(shims_dir, name))?, &staged)?;
            }
        }
        // Not `persist`, which would refuse the link.
        fs::rename(&staged, &path)?;
    }
    save_index(shims_dir, &index)
}

/// How the tool names of the config at `path`, of a project that is not the current one,
/// resolve. See [`super::other_project_tools`].
pub(super) fn unread_project(path: &Path, global_aliases: &AliasMap) -> ProjectUse {
    let project: Arc<ProjectTools> = super::other_project_tools(path, global_aliases.clone());
    project.scope(|| ProjectUse::unread(path))
}

/// The commands each installed tool provides, by [`shim_name_key`], as installs directories.
pub(super) type Providers = HashMap<String, BTreeSet<PathBuf>>;

/// Whether global config asks for a static shim, so that a reshim has to look at what every
/// project says.
pub(super) fn any_requested<'a>(sets: impl Iterator<Item = &'a ToolRequestSet>) -> bool {
    sets.flat_map(|set| set.tools.values().flatten())
        .any(is_requested)
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    fn shim(target: &Path, projects: &[&str]) -> StaticShim {
        StaticShim {
            tool: "ripgrep".into(),
            target: target.to_path_buf(),
            providers: BTreeSet::from(["/installs/ripgrep".into()]),
            projects: projects.iter().map(PathBuf::from).collect(),
        }
    }

    #[test]
    fn a_script_lists_each_outermost_project_once() {
        let script = shim(Path::new("/t/rg"), &["/a", "/a/nested", "/ab", "/b c"])
            .script(Path::new("/shims"), "rg")
            .unwrap();
        assert!(script.starts_with(&format!("{GENERATED_SHELL_SHIM_HEADER}{MARKER}")));
        assert!(!script.contains("nested") && !script.contains("[nN][eE]"));
        assert_eq!(script.matches("/*").count(), 3, "{script}");
        assert!(script.contains("${MISE_RIPGREP_VERSION-}"), "{script}");
        // No project needs a check, so none is made.
        let script = shim(Path::new("/t/rg"), &[]).script(Path::new("/shims"), "rg");
        assert!(!script.unwrap().contains("pwd"));
    }

    #[test]
    fn an_edit_after_config_was_loaded_changes_the_hash() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config.toml");
        file::write(&config, "old").unwrap();
        let paths = [config.clone(), tmp.path().join("missing")];
        let loaded = HashMap::from([(config.as_path(), "old")]);
        let hash = hash_contents(&paths, &loaded);
        assert_eq!(hash_contents(&paths, &HashMap::new()), hash);
        file::write(&config, "new").unwrap();
        assert_eq!(hash_contents(&paths, &loaded), hash);
        assert_ne!(hash_contents(&paths, &HashMap::new()), hash);
    }

    #[test]
    fn dir_patterns_quote_what_the_shell_reads() {
        let pattern = |dir: &str, fold| dir_pattern(Path::new(dir), fold).unwrap();
        assert_eq!(pattern("/", false), "/");
        assert_eq!(pattern("/a b/$x*'", false), "/a' 'b/'$'x'*'\\'/");
        assert_eq!(pattern("/Ab1", true), "/[aA][bB]1/");
        assert_eq!(pattern("/a\n", false), "/a*/");
        assert_eq!(pattern("/é/日本", false), "/'é'/'日''本'/");
        assert_eq!(pattern("/é/日本", true), "/*/*/");
    }

    #[cfg(unix)]
    #[test]
    fn a_script_runs_the_target_outside_its_projects() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let target = root.join("it's $HOME");
        file::write(&target, "#!/bin/sh\necho \"static $# $1\"\n").unwrap();
        file::make_executable(&target).unwrap();
        let project = root.join("pro ject['x']*");
        let sibling = root.join("pro ject['x']*2");
        let newline = root.join("new\nline\n");
        for dir in [&project.join("sub"), &sibling, &newline.join("sub")] {
            fs::create_dir_all(dir).unwrap();
        }
        let script = shim(
            &target,
            &[newline.to_str().unwrap(), project.to_str().unwrap()],
        )
        .script(&root, "rg")
        .unwrap();
        // The link to mise does not exist here, so going through it fails.
        let runs_target = |dir: &Path, vars: &[(&str, &str)]| {
            let out = std::process::Command::new("sh")
                .args(["-c", &script, "rg", "a b", "c"])
                .current_dir(dir)
                .env_remove("MISE_ENV")
                .env_remove("MISE_PROFILE")
                .env_remove("MISE_ENVIRONMENT")
                .env_remove("MISE_AUTO_ENV")
                .env_remove(FLAKE_ENV)
                .envs(vars.iter().copied())
                .output()
                .unwrap();
            out.status.success() && out.stdout == b"static 2 a b\n"
        };
        assert!(runs_target(&root, &[]));
        assert!(runs_target(&sibling, &[]));
        assert!(!runs_target(&project, &[]));
        assert!(!runs_target(&project.join("sub"), &[]));
        assert!(!runs_target(&newline, &[]));
        assert!(!runs_target(&newline.join("sub"), &[]));
        assert!(!runs_target(&root, &[("MISE_ENV", "ci")]));
        assert!(!runs_target(&root, &[("MISE_ENV", "")]));
        assert!(!runs_target(&root, &[("MISE_PROFILE", "ci")]));
        assert!(!runs_target(&root, &[("MISE_ENVIRONMENT", "ci")]));
        assert!(!runs_target(&root, &[("MISE_AUTO_ENV", "1")]));
        assert!(!runs_target(&root, &[("MISE_RIPGREP_VERSION", "14")]));
        assert!(!runs_target(&root, &[(FLAKE_ENV, "github:a/b")]));
        assert!(!runs_target(&root, &[(PROJECT_TOOLS_ONLY_ENV, "1")]));
        fs::remove_file(&target).unwrap();
        assert!(!runs_target(&root, &[]));
    }

    #[test]
    fn written_names_come_from_the_text_alone() {
        let names = |file: &str, text: &str| written_names(Path::new(file), text);
        let found = names(
            "/p/mise.toml",
            "[tools]\n\"rg[a=b]\" = '{{ exec(command=\"false\") }}'\n[wrappers.jq]\ncommand = 'x'\n[tool_alias]\nfd = 'y'\n",
        )
        .unwrap();
        assert_eq!(found.tools, ["rg"]);
        assert_eq!(found.commands, ["jq"]);
        assert_eq!(found.aliases, ["fd"]);
        assert_eq!(
            names("/p/.tool-versions", "# x\nrg 14 # y\n\nnode 20\n")
                .unwrap()
                .tools,
            ["rg", "node"]
        );
        // What these say about a command cannot be told.
        assert_eq!(names("/p/mise.toml", "[tools\n"), None);
        assert_eq!(names("/p/mise.toml", "include = ['x']\n"), None);
        assert_eq!(names("/p/mise.toml", "[flake]\nshell = 'x'\n"), None);
        assert_eq!(
            names("/p/mise.toml", "[settings]\ndisable_tools = ['rg']\n"),
            None
        );
        // Which version files mise reads does not change what this config says.
        assert_eq!(
            names(
                "/p/mise.toml",
                "[settings]\nidiomatic_version_file_enable_tools = ['node']\nidiomatic_version_file_disable_tools = ['ruby']\n"
            ),
            Some(WrittenNames::default())
        );
        // A plugin can name files that the registry does not.
        for tools in ["['node', 'my-plugin']", "'node'"] {
            let text = format!("[settings]\nidiomatic_version_file_enable_tools = {tools}\n");
            assert_eq!(names("/p/mise.toml", &text), None, "{tools}");
        }
        assert_eq!(names("/p/.nvmrc", "20\n"), None);
        assert_eq!(
            names(
                "/p/mise.toml",
                "[tools]\n\"github:a/b\" = { version = '1', lazy_bins = ['rg'] }\n"
            ),
            None
        );
    }

    #[test]
    fn a_project_command_matches_as_a_shim_would() {
        let project = ProjectUse {
            commands: BTreeSet::from(["RG".to_string()]),
            ..Default::default()
        };
        let shim = shim(Path::new("/t/rg"), &[]);
        assert!(project.needs_mise("RG", &shim));
        assert_eq!(
            project.needs_mise("rg", &shim),
            same_command_name("RG", "rg")
        );
        assert!(!project.needs_mise("fd", &shim));
    }

    fn version_settings(enabled: &[&str]) -> IdiomaticVersionFileSettings {
        IdiomaticVersionFileSettings {
            enable_tools: enabled.iter().map(|tool| tool.to_string()).collect(),
            ..Default::default()
        }
    }

    /// What a version file `name` holding `text` says, with the tools `enabled`.
    /// `aliases` are the tools that `mise.toml` next to it has aliases for.
    fn version_file(name: &str, text: &str, enabled: &[&str], aliases: &[&str]) -> ProjectUse {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(name);
        file::write(&path, text).unwrap();
        let project = ProjectUse::version_file(&path, Some(&version_settings(enabled)));
        let other = ProjectUse {
            path_aliases: aliases.iter().map(|tool| tool.to_string()).collect(),
            ..ProjectUse::in_dir(&project.dir)
        };
        let mut projects = vec![project, other];
        apply_path_aliases(&mut projects, None);
        projects.swap_remove(0)
    }

    #[test]
    fn a_version_file_needs_mise_for_the_commands_of_its_tools() {
        let rg = shim(Path::new("/t/rg"), &[]);
        let project = version_file(".nvmrc", "20\n", &["node", "python"], &[]);
        for name in ["node", "npm", "npx", "corepack", "pnpm", "yarn"] {
            assert!(project.needs_mise(name, &rg), "{name}");
        }
        assert!(!project.needs_mise("rg", &rg));
        assert!(!project.needs_mise("python", &rg));
        // An install of Node.js has the command too, such as an npm global.
        let mut provided = rg.clone();
        provided
            .providers
            .insert(BackendArg::from("node").installs_path().to_path_buf());
        assert!(project.needs_mise("rg", &provided));
        // Several tools read this one, and settings can enable any of them later.
        let project = version_file("package.json", "{}", &["node"], &[]);
        for name in ["node", "pnpm", "yarn", "bun", "deno"] {
            assert!(project.needs_mise(name, &rg), "{name}");
        }
        assert!(!project.needs_mise("rg", &rg));
    }

    #[test]
    fn a_version_file_mise_cannot_judge_by_name_leaves_every_command_to_mise() {
        assert!(!version_file(".nvmrc", "20\n", &["node"], &["python"]).any);
        // Another backend or version alias for the tool.
        assert!(version_file(".nvmrc", "20\n", &["node"], &["node"]).any);
        // A plugin may read the file as well.
        assert!(version_file(".nvmrc", "20\n", &["node", "my-plugin"], &[]).any);
        // The commands are in a directory mise does not manage.
        assert!(version_file(".nvmrc", "path:/opt/node\n", &["node"], &[]).any);
        // `cargo install` adds commands to a directory of its own.
        assert!(version_file("rust-toolchain.toml", "", &["rust"], &[]).any);
        // No registry tool reads it.
        assert!(version_file(".my-version", "1\n", &["node"], &[]).any);
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".nvmrc");
        // The file is gone, then the settings of the project did not load.
        assert!(ProjectUse::version_file(&path, Some(&version_settings(&["node"]))).any);
        file::write(&path, "20\n").unwrap();
        assert!(ProjectUse::version_file(&path, None).any);
    }

    #[test]
    fn a_loaded_version_file_says_the_same_with_no_version_in_it() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("package.json");
        file::write(&path, "{}").unwrap();
        let unread = ProjectUse::version_file(&path, Some(&version_settings(&["node"])));
        let cf = config_file::idiomatic_version::IdiomaticVersionFile::init(path);
        let loaded = ProjectUse::new(&cf, std::iter::empty(), &[]);
        assert!(!unread.any && !loaded.any);
        assert_eq!(loaded.commands, unread.commands);
        assert_eq!(loaded.tools, unread.tools);
        assert_eq!(loaded.version_file_tools, unread.version_file_tools);
        assert!(loaded.version_file_tools.contains("bun"));
        // A plugin for Node.js can read a file of another name.
        let mut plugin = ProjectUse::default();
        plugin.add_version_file_reader("node");
        assert!(plugin.commands.contains("pnpm"));
    }

    #[test]
    fn an_alias_below_a_version_file_applies_only_there() {
        let aliased = |dir: &str| ProjectUse {
            dir: dir.into(),
            path_aliases: BTreeSet::from(["node".to_string()]),
            ..Default::default()
        };
        let any = |others: Vec<ProjectUse>| {
            let mut projects = vec![ProjectUse {
                dir: "/work".into(),
                version_file_tools: BTreeSet::from(["node".to_string()]),
                ..Default::default()
            }];
            projects.extend(others);
            apply_path_aliases(&mut projects, None);
            projects
                .into_iter()
                .filter(|project| project.any)
                .map(|project| project.dir)
                .collect::<Vec<_>>()
        };
        assert_eq!(any(vec![aliased("/work/a")]), [PathBuf::from("/work/a")]);
        assert_eq!(any(vec![aliased("/")]), [PathBuf::from("/work")]);
        assert!(any(vec![aliased("/other")]).is_empty());
    }

    #[test]
    fn commands_added_to_an_install_since_the_last_reshim_are_found() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("20.0.0/bin");
        fs::create_dir_all(&bin).unwrap();
        file::write(bin.join("rg"), "").unwrap();
        file::write(tmp.path().join("20.0.0/fd"), "").unwrap();
        let mut project = ProjectUse {
            tools: BTreeSet::from([tmp.path().to_path_buf(), "/missing".into()]),
            ..Default::default()
        };
        for (dir, name) in [(".mix/escripts", "bat"), (".deno/bin", "yq")] {
            let dir = tmp.path().join("20.0.0").join(dir);
            fs::create_dir_all(&dir).unwrap();
            file::write(dir.join(name), "").unwrap();
        }
        let names = ["rg", "fd", "bat", "yq", "jq"].map(str::to_string);
        project.add_installed_commands(names.iter());
        assert_eq!(
            project.commands,
            BTreeSet::from(["bat", "fd", "rg", "yq"].map(str::to_string))
        );
    }

    #[test]
    fn a_shim_that_knows_more_projects_still_serves() {
        let target = Path::new("/t/rg");
        let current = shim(target, &["/a", "/gone"]);
        assert!(current.serves(&shim(target, &["/a/sub"])));
        assert!(!current.serves(&shim(target, &["/new"])));
        assert!(!current.serves(&shim(Path::new("/t2/rg"), &["/a"])));
    }

    #[test]
    fn native_executables_are_told_from_scripts() {
        let tmp = tempfile::tempdir().unwrap();
        let native = |contents: &[u8]| {
            let path = tmp.path().join("bin");
            fs::write(&path, contents).unwrap();
            is_native_executable(&path)
        };
        assert!(native(b"\x7fELF\x02"));
        assert!(native(&[0xcf, 0xfa, 0xed, 0xfe, 0]));
        assert!(native(&[0xca, 0xfe, 0xba, 0xbe, 0]));
        assert!(!native(b"#!/bin/sh\n"));
        assert!(!native(b"\x7f"));
    }
}
