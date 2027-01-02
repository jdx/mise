use crate::errors::Error::PluginNotInstalled;
use crate::file::{self, display_path};
use crate::git::{CloneOptions, Git};
use crate::plugins::asdf_plugin::AsdfPlugin;
use crate::plugins::vfox_plugin::VfoxPlugin;
use crate::registry::REGISTRY;
use crate::remote_source::RemoteSource;
use crate::toolset::install_state;
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::ui::progress_report::SingleReport;
use crate::{config::Config, dirs};
use async_trait::async_trait;
use heck::ToKebabCase;
use jdx_err::{Result, WrapErr, bail, err};
use regex::Regex;
pub(crate) use script_manager::{Script, ScriptManager};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock as Lazy;
use std::vec;
use std::{
    fmt::{Debug, Display},
    sync::Arc,
};

pub(crate) mod asdf_plugin;
pub mod bootstrap_lock;
pub mod core;
pub(crate) mod mise_plugin_toml;
pub(crate) mod packslip;
pub(crate) mod script_manager;
pub mod system_plugins;
pub mod versioned;
pub(crate) mod vfox_plugin;

#[derive(Clone, Debug)]
pub struct ExternalCommand {
    pub topic: String,
    pub subcommands: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, strum::EnumString, strum::Display)]
pub enum PluginType {
    Asdf,
    Vfox,
    VfoxBackend,
    Package,
    BootstrapSettings,
    Service,
}

#[derive(Debug)]
pub enum PluginEnum {
    Asdf(Arc<AsdfPlugin>),
    Vfox(Arc<VfoxPlugin>),
    VfoxBackend(Arc<VfoxPlugin>),
    Package(Arc<VfoxPlugin>),
    BootstrapSettings(Arc<VfoxPlugin>),
    Service(Arc<VfoxPlugin>),
}

impl PluginEnum {
    pub fn name(&self) -> &str {
        match self {
            PluginEnum::Asdf(plugin) => plugin.name(),
            PluginEnum::Vfox(plugin) => plugin.name(),
            PluginEnum::VfoxBackend(plugin) => plugin.name(),
            PluginEnum::Package(plugin)
            | PluginEnum::BootstrapSettings(plugin)
            | PluginEnum::Service(plugin) => plugin.name(),
        }
    }

    pub(crate) fn path(&self) -> PathBuf {
        match self {
            PluginEnum::Asdf(plugin) => plugin.path(),
            PluginEnum::Vfox(plugin) => plugin.path(),
            PluginEnum::VfoxBackend(plugin) => plugin.path(),
            PluginEnum::Package(plugin)
            | PluginEnum::BootstrapSettings(plugin)
            | PluginEnum::Service(plugin) => plugin.path(),
        }
    }

    pub fn get_plugin_type(&self) -> PluginType {
        match self {
            PluginEnum::Asdf(_) => PluginType::Asdf,
            PluginEnum::Vfox(_) => PluginType::Vfox,
            PluginEnum::VfoxBackend(_) => PluginType::VfoxBackend,
            PluginEnum::Package(_) => PluginType::Package,
            PluginEnum::BootstrapSettings(_) => PluginType::BootstrapSettings,
            PluginEnum::Service(_) => PluginType::Service,
        }
    }

    pub fn get_remote_url(&self) -> jdx_err::Result<Option<String>> {
        match self {
            PluginEnum::Asdf(plugin) => plugin.get_remote_url(),
            PluginEnum::Vfox(plugin) => plugin.get_remote_url(),
            PluginEnum::VfoxBackend(plugin) => plugin.get_remote_url(),
            PluginEnum::Package(plugin)
            | PluginEnum::BootstrapSettings(plugin)
            | PluginEnum::Service(plugin) => plugin.get_remote_url(),
        }
    }

    pub fn set_remote_url(&self, url: String) {
        match self {
            PluginEnum::Asdf(plugin) => plugin.set_remote_url(url),
            PluginEnum::Vfox(plugin) => plugin.set_remote_url(url),
            PluginEnum::VfoxBackend(plugin) => plugin.set_remote_url(url),
            PluginEnum::Package(plugin)
            | PluginEnum::BootstrapSettings(plugin)
            | PluginEnum::Service(plugin) => plugin.set_remote_url(url),
        }
    }

    pub fn current_abbrev_ref(&self) -> jdx_err::Result<Option<String>> {
        match self {
            PluginEnum::Asdf(plugin) => plugin.current_abbrev_ref(),
            PluginEnum::Vfox(plugin) => plugin.current_abbrev_ref(),
            PluginEnum::VfoxBackend(plugin) => plugin.current_abbrev_ref(),
            PluginEnum::Package(plugin)
            | PluginEnum::BootstrapSettings(plugin)
            | PluginEnum::Service(plugin) => plugin.current_abbrev_ref(),
        }
    }

    pub fn current_sha_short(&self) -> jdx_err::Result<Option<String>> {
        match self {
            PluginEnum::Asdf(plugin) => plugin.current_sha_short(),
            PluginEnum::Vfox(plugin) => plugin.current_sha_short(),
            PluginEnum::VfoxBackend(plugin) => plugin.current_sha_short(),
            PluginEnum::Package(plugin)
            | PluginEnum::BootstrapSettings(plugin)
            | PluginEnum::Service(plugin) => plugin.current_sha_short(),
        }
    }

    pub fn remote_sha(&self) -> jdx_err::Result<Option<String>> {
        match self {
            PluginEnum::Asdf(plugin) => plugin.remote_sha(),
            PluginEnum::Vfox(plugin) => plugin.remote_sha(),
            PluginEnum::VfoxBackend(plugin) => plugin.remote_sha(),
            PluginEnum::Package(plugin)
            | PluginEnum::BootstrapSettings(plugin)
            | PluginEnum::Service(plugin) => plugin.remote_sha(),
        }
    }

    pub fn external_commands(&self) -> jdx_err::Result<Vec<ExternalCommand>> {
        match self {
            PluginEnum::Asdf(plugin) => plugin.external_commands(),
            PluginEnum::Vfox(plugin) => plugin.external_commands(),
            PluginEnum::VfoxBackend(plugin) => plugin.external_commands(),
            PluginEnum::Package(plugin)
            | PluginEnum::BootstrapSettings(plugin)
            | PluginEnum::Service(plugin) => plugin.external_commands(),
        }
    }

    pub fn execute_external_command(
        &self,
        command: &str,
        args: Vec<String>,
    ) -> jdx_err::Result<()> {
        match self {
            PluginEnum::Asdf(plugin) => plugin.execute_external_command(command, args),
            PluginEnum::Vfox(plugin) => plugin.execute_external_command(command, args),
            PluginEnum::VfoxBackend(plugin) => plugin.execute_external_command(command, args),
            PluginEnum::Package(plugin)
            | PluginEnum::BootstrapSettings(plugin)
            | PluginEnum::Service(plugin) => plugin.execute_external_command(command, args),
        }
    }

    pub async fn update(
        &self,
        pr: &dyn SingleReport,
        gitref: Option<String>,
    ) -> jdx_err::Result<()> {
        match self {
            PluginEnum::Asdf(plugin) => plugin.update(pr, gitref).await,
            PluginEnum::Vfox(plugin) => plugin.update(pr, gitref).await,
            PluginEnum::VfoxBackend(plugin) => plugin.update(pr, gitref).await,
            PluginEnum::Package(plugin)
            | PluginEnum::BootstrapSettings(plugin)
            | PluginEnum::Service(plugin) => plugin.update(pr, gitref).await,
        }
    }

    pub async fn uninstall(&self, pr: &dyn SingleReport) -> jdx_err::Result<()> {
        match self {
            PluginEnum::Asdf(plugin) => plugin.uninstall(pr).await,
            PluginEnum::Vfox(plugin) => plugin.uninstall(pr).await,
            PluginEnum::VfoxBackend(plugin) => plugin.uninstall(pr).await,
            PluginEnum::Package(plugin)
            | PluginEnum::BootstrapSettings(plugin)
            | PluginEnum::Service(plugin) => plugin.uninstall(pr).await,
        }
    }

    pub fn is_installed(&self) -> bool {
        match self {
            PluginEnum::Asdf(plugin) => plugin.is_installed(),
            PluginEnum::Vfox(plugin) => plugin.is_installed(),
            PluginEnum::VfoxBackend(plugin) => plugin.is_installed(),
            PluginEnum::Package(plugin)
            | PluginEnum::BootstrapSettings(plugin)
            | PluginEnum::Service(plugin) => plugin.is_installed(),
        }
    }

    pub(crate) fn is_installed_err(&self) -> jdx_err::Result<()> {
        match self {
            PluginEnum::Asdf(plugin) => plugin.is_installed_err(),
            PluginEnum::Vfox(plugin) => plugin.is_installed_err(),
            PluginEnum::VfoxBackend(plugin) => plugin.is_installed_err(),
            PluginEnum::Package(plugin)
            | PluginEnum::BootstrapSettings(plugin)
            | PluginEnum::Service(plugin) => plugin.is_installed_err(),
        }
    }

    pub async fn ensure_installed(
        &self,
        config: &Arc<Config>,
        mpr: &MultiProgressReport,
        force: bool,
        dry_run: bool,
    ) -> jdx_err::Result<()> {
        match self {
            PluginEnum::Asdf(plugin) => plugin.ensure_installed(config, mpr, force, dry_run).await,
            PluginEnum::Vfox(plugin) => plugin.ensure_installed(config, mpr, force, dry_run).await,
            PluginEnum::VfoxBackend(plugin) => {
                plugin.ensure_installed(config, mpr, force, dry_run).await
            }
            PluginEnum::Package(plugin)
            | PluginEnum::BootstrapSettings(plugin)
            | PluginEnum::Service(plugin) => {
                plugin.ensure_installed(config, mpr, force, dry_run).await
            }
        }
    }
}

impl PluginType {
    pub fn from_full(full: &str) -> jdx_err::Result<Self> {
        match full.split(':').next() {
            Some("asdf") => Ok(Self::Asdf),
            Some("vfox") => Ok(Self::Vfox),
            Some("vfox-backend") => Ok(Self::VfoxBackend),
            Some("package") => Ok(Self::Package),
            Some("bootstrap-settings") => Ok(Self::BootstrapSettings),
            Some("service") => Ok(Self::Service),
            _ => Err(err!("unknown plugin type: {full}")),
        }
    }

    pub fn from_plugin_config(key: &str) -> (Self, &str) {
        Self::from_key_prefix(key).unwrap_or_else(|| {
            let path = dirs::PLUGINS.join(key.to_kebab_case());
            (Self::from_plugin_path(&path).unwrap_or(Self::Asdf), key)
        })
    }

    /// The type a `[plugins]` entry installs as. An explicit prefix decides
    /// the type; otherwise [`Self::from_unprefixed_entry`] does.
    pub(crate) fn from_plugin_entry<'a>(key: &'a str, url: &str) -> (Self, &'a str) {
        Self::from_key_prefix(key).unwrap_or_else(|| {
            let path = dirs::PLUGINS.join(key.to_kebab_case());
            (Self::from_unprefixed_entry(&path, url), key)
        })
    }

    /// The type of an unprefixed `[plugins]` entry whose plugin lives at
    /// `path`. A plugin already installed there keeps the type found on disk.
    /// Otherwise a signed packslip archive installs as vfox, and anything else
    /// falls back to asdf.
    fn from_unprefixed_entry(path: &Path, url: &str) -> Self {
        Self::from_plugin_path(path).unwrap_or(if url.starts_with("packslip:") {
            Self::Vfox
        } else {
            Self::Asdf
        })
    }

    /// The type that a prefixed key of the `[plugins]` table `entries` gives the plugin
    /// `plugin_name`.
    pub(crate) fn configured(entries: &HashMap<String, String>, plugin_name: &str) -> Option<Self> {
        entries.keys().find_map(|key| {
            let (plugin_type, name) = Self::from_plugin_config(key);
            (key != name && name == plugin_name).then_some(plugin_type)
        })
    }

    /// The plugin a `[plugins]` key names, without its type prefix.
    pub(crate) fn plugin_entry_name(key: &str) -> &str {
        Self::from_key_prefix(key).map_or(key, |(_, name)| name)
    }

    fn from_key_prefix(key: &str) -> Option<(Self, &str)> {
        if let Some(name) = key.strip_prefix("vfox:") {
            Some((Self::Vfox, name))
        } else if let Some(name) = key.strip_prefix("vfox-backend:") {
            Some((Self::VfoxBackend, name))
        } else if let Some(name) = key.strip_prefix("package:") {
            Some((Self::Package, name))
        } else if let Some(name) = key.strip_prefix("bootstrap-settings:") {
            Some((Self::BootstrapSettings, name))
        } else if let Some(name) = key.strip_prefix("service:") {
            Some((Self::Service, name))
        } else {
            key.strip_prefix("asdf:").map(|name| (Self::Asdf, name))
        }
    }

    pub fn from_plugin_path(path: &Path) -> Option<Self> {
        if path.join("metadata.lua").exists() {
            let hooks = path.join("hooks");
            if hooks.join("backend_install.lua").exists() {
                Some(Self::VfoxBackend)
            } else if hooks.join("settings_read.lua").exists()
                && hooks.join("settings_write.lua").exists()
            {
                Some(Self::BootstrapSettings)
            } else if ["service_status", "service_start", "service_stop"]
                .iter()
                .all(|hook| hooks.join(format!("{hook}.lua")).exists())
            {
                Some(Self::Service)
            } else if hooks.join("package_install.lua").exists()
                && hooks.join("package_installed.lua").exists()
            {
                Some(Self::Package)
            } else {
                Some(Self::Vfox)
            }
        } else if path.join("bin").join("list-all").exists() {
            Some(Self::Asdf)
        } else {
            None
        }
    }

    pub fn plugin(&self, short: String) -> PluginEnum {
        let path = dirs::PLUGINS.join(crate::backend::tool_directory_name(&short));
        match self {
            PluginType::Asdf => PluginEnum::Asdf(Arc::new(AsdfPlugin::new(short, path))),
            PluginType::Vfox => PluginEnum::Vfox(Arc::new(VfoxPlugin::new(short, path))),
            PluginType::VfoxBackend => {
                PluginEnum::VfoxBackend(Arc::new(VfoxPlugin::new(short, path)))
            }
            PluginType::Package => PluginEnum::Package(Arc::new(VfoxPlugin::new(short, path))),
            PluginType::BootstrapSettings => {
                PluginEnum::BootstrapSettings(Arc::new(VfoxPlugin::new(short, path)))
            }
            PluginType::Service => PluginEnum::Service(Arc::new(VfoxPlugin::new(short, path))),
        }
    }
}

/// Warn if a plugin is an env-only vfox plugin that shadows a registry entry.
/// Env-only plugins have `hooks/mise_env.lua` but not `hooks/available.lua`.
pub fn warn_if_env_plugin_shadows_registry(name: &str, plugin_path: &Path) {
    let hooks = plugin_path.join("hooks");
    let is_env_only = hooks.join("mise_env.lua").exists() && !hooks.join("available.lua").exists();
    if is_env_only && REGISTRY.contains_key(name) {
        warn!(
            "plugin '{name}' is an env plugin and is shadowing the '{name}' registry tool - \
            consider renaming the plugin or removing it with: mise plugins rm {name}"
        );
    }
}

pub(crate) static VERSION_REGEX: Lazy<regex::Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(^Available versions:|-src|[-\\.]dev|-latest|-stm|[-\\.]rc|-milestone|-alpha|-beta|[-\\.]pre|-next|-test|-nightly|-canary|-experimental|-insider|-edge|snapshot|SNAPSHOT|master|\d(?:alpha|beta|rc)\d*\b)"
    )
        .unwrap()
});

/// PEP 440 pre-release and developmental-release segments, grounded in the
/// canonical public version grammar:
///
/// > `[N!]N(.N)*[{a|b|rc}N][.postN][.devN]`
///
/// The segment must follow the release segment, so the regex requires a
/// leading digit. It also accepts the spellings PEP 440 normalizes to that
/// form: an optional `-`/`_`/`.` separator on either side, the long names
/// `alpha`, `beta`, `c`, `pre` and `preview`, and an omitted number
/// (`1.0a` is `1.0a0`, `1.0.dev` is `1.0.dev0`). pip and uv exclude all of
/// these unless pre-releases are requested. The trailing boundary
/// `(?:$|[^a-z0-9])` keeps it from matching inside hex hashes or other
/// identifiers.
///
/// Only consulted by Python-flavored backends (currently `pipx`); other
/// backends would false-positive on hex hashes like `f149714c1d54`.
pub(crate) static PEP440_PRERELEASE_REGEX: Lazy<regex::Regex> = Lazy::new(|| {
    Regex::new(r"(?i)[0-9][-_.]?(?:alpha|beta|preview|pre|rc|a|b|c|dev)[-_.]?[0-9]*(?:$|[^a-z0-9])")
        .unwrap()
});

/// The public part of a PEP 440 version, without its local label
/// (`1.1+gpu.dev0` -> `1.1`).
fn pep440_public_version(version: &str) -> &str {
    version
        .split_once('+')
        .map_or(version, |(public, _)| public)
}

/// Pre-release detection for Python-flavored backends: the PEP 440 rule plus
/// the shared [`VERSION_REGEX`] channel tags, both applied to the public
/// version only. A local label (`+gpu.dev0`, `+build1dev0`) is free-form and
/// never makes a release a pre-release.
pub(crate) fn is_python_prerelease(version: &str) -> bool {
    let public = pep440_public_version(version);
    PEP440_PRERELEASE_REGEX.is_match(public) || VERSION_REGEX.is_match(public)
}

pub fn get(short: &str) -> Result<PluginEnum> {
    let (name, full) = short.split_once(':').unwrap_or((short, short));

    // For plugin:tool format, look up the plugin by just the plugin name
    let plugin_lookup_key = if short.contains(':') {
        // Check if the part before the colon is a plugin name
        if let Some(_plugin_type) = install_state::list_plugins().get(name) {
            name
        } else {
            short
        }
    } else {
        short
    };

    let plugin_type =
        if let Some(plugin_type) = install_state::list_plugins().get(plugin_lookup_key) {
            *plugin_type
        } else {
            PluginType::from_full(full)?
        };
    Ok(plugin_type.plugin(name.to_string()))
}

#[allow(unused_variables)]
#[async_trait]
pub(crate) trait Plugin: Debug + Send {
    fn name(&self) -> &str;
    fn path(&self) -> PathBuf;
    fn get_remote_url(&self) -> jdx_err::Result<Option<String>>;
    fn set_remote_url(&self, url: String) {}
    fn current_abbrev_ref(&self) -> jdx_err::Result<Option<String>>;
    fn current_sha_short(&self) -> jdx_err::Result<Option<String>>;
    fn remote_sha(&self) -> jdx_err::Result<Option<String>> {
        Ok(None)
    }
    fn is_installed(&self) -> bool {
        true
    }
    fn is_installed_err(&self) -> jdx_err::Result<()> {
        if !self.is_installed() {
            return Err(PluginNotInstalled(self.name().to_string()).into());
        }
        Ok(())
    }

    async fn ensure_installed(
        &self,
        _config: &Arc<Config>,
        _mpr: &MultiProgressReport,
        _force: bool,
        _dry_run: bool,
    ) -> jdx_err::Result<()> {
        Ok(())
    }
    async fn update(&self, _pr: &dyn SingleReport, _gitref: Option<String>) -> jdx_err::Result<()> {
        Ok(())
    }
    async fn uninstall(&self, _pr: &dyn SingleReport) -> jdx_err::Result<()> {
        Ok(())
    }
    async fn install(&self, _config: &Arc<Config>, _pr: &dyn SingleReport) -> jdx_err::Result<()> {
        Ok(())
    }
    fn external_commands(&self) -> jdx_err::Result<Vec<ExternalCommand>> {
        Ok(vec![])
    }
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn execute_external_command(&self, _command: &str, _args: Vec<String>) -> jdx_err::Result<()> {
        unimplemented!(
            "execute_external_command not implemented for {}",
            self.name()
        )
    }
}

impl Ord for PluginEnum {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.name().cmp(other.name())
    }
}

impl PartialOrd for PluginEnum {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for PluginEnum {
    fn eq(&self, other: &Self) -> bool {
        self.name() == other.name()
    }
}

impl Eq for PluginEnum {}

impl Display for PluginEnum {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name())
    }
}

#[derive(Debug, Clone)]
pub(crate) enum PluginSource {
    /// Git repository with URL and optional ref
    Git {
        url: String,
        git_ref: Option<String>,
        subdir: Option<String>,
    },
    /// Zip file accessible via HTTPS
    Zip { url: String },
}

impl PluginSource {
    pub(crate) fn parse(repository: &str) -> Self {
        if let Some(source) = RemoteSource::parse_git(repository) {
            return PluginSource::Git {
                url: source.url,
                git_ref: source.git_ref,
                subdir: Some(source.path),
            };
        }
        // Split Parameters
        let url_path = repository
            .split('?')
            .next()
            .unwrap_or(repository)
            .split('#')
            .next()
            .unwrap_or(repository);
        // Check if it's a zip file (ends with -zip)
        if url_path.to_lowercase().ends_with(".zip") {
            return PluginSource::Zip {
                url: repository.to_string(),
            };
        }
        // Otherwise treat as git repository
        let (url, git_ref) = Git::split_url_and_ref(repository);
        PluginSource::Git {
            url: url.to_string(),
            git_ref: git_ref.map(|s| s.to_string()),
            subdir: None,
        }
    }
}

pub(crate) fn git_plugin_repo_path(plugin_name: &str) -> PathBuf {
    dirs::DATA
        .join("plugin-repos")
        .join(plugin_name.to_kebab_case())
}

pub(crate) fn managed_git_plugin_repo_path(
    plugin_name: &str,
    plugin_path: &Path,
) -> Result<Option<PathBuf>> {
    if !plugin_path.is_symlink() {
        return Ok(None);
    }

    let target = fs::read_link(plugin_path)?;
    let target = if target.is_absolute() {
        target
    } else {
        plugin_path
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join(target)
    };
    let repo_path = git_plugin_repo_path(plugin_name);
    Ok(target.starts_with(&repo_path).then_some(repo_path))
}

pub(crate) fn remove_git_plugin_source(
    plugin_name: &str,
    plugin_path: &Path,
    pr: &dyn SingleReport,
) -> Result<()> {
    let repo_path = managed_git_plugin_repo_path(plugin_name, plugin_path)?;
    file::remove_all_with_progress(plugin_path, pr)?;
    if let Some(repo_path) = repo_path {
        file::remove_all_with_progress(repo_path, pr)?;
    }
    Ok(())
}

/// Removes what a failed install left behind. A plugin counts as installed when
/// its directory exists, so a process waiting for the plugin lock would
/// otherwise use the incomplete plugin instead of installing it.
pub(crate) fn remove_failed_plugin_install(
    plugin_name: &str,
    plugin_path: &Path,
    pr: &dyn SingleReport,
) {
    if let Err(err) = remove_git_plugin_source(plugin_name, plugin_path, pr) {
        warn!(
            "failed to clean up {} after its install failed: {err:#}",
            file::display_path(plugin_path)
        );
    }
}

pub(crate) fn install_git_plugin_source(
    plugin_name: &str,
    plugin_path: &Path,
    repo_url: &str,
    git_ref: Option<&str>,
    subdir: Option<&str>,
    pr: &dyn SingleReport,
) -> Result<Git> {
    if let Some(subdir) = subdir {
        let repo_path = git_plugin_repo_path(plugin_name);
        file::remove_all_with_progress(plugin_path, pr)?;
        file::remove_all_with_progress(&repo_path, pr)?;

        let git = clone_git_plugin_source(&repo_path, repo_url, git_ref, pr)?;

        let subdir_path = repo_path.join(subdir);
        if !subdir_path.is_dir() {
            let _ = file::remove_all(&repo_path);
            return Err(err!(
                "plugin subdirectory does not exist: {}",
                file::display_path(&subdir_path)
            ));
        }
        // The clone lands in plugin-repos/, so nothing has created the plugins
        // directory yet on a fresh install.
        if let Some(parent) = plugin_path.parent() {
            file::create_dir_all(parent)?;
        }
        pr.set_message(format!("link {}", file::display_path(plugin_path)));
        file::make_symlink(&subdir_path, plugin_path)?;
        // Report from the clone itself: gix does not open a repository from
        // one of its subdirectories.
        Ok(git)
    } else {
        clone_git_plugin_source(plugin_path, repo_url, git_ref, pr)
    }
}

/// Clones `repo_url` into `dir` and checks out `git_ref`. On failure `dir` is
/// removed, so a ref that can't be checked out never leaves the default
/// branch installed in its place.
fn clone_git_plugin_source(
    dir: &Path,
    repo_url: &str,
    git_ref: Option<&str>,
    pr: &dyn SingleReport,
) -> Result<Git> {
    let git = Git::new(dir);
    let result = (|| {
        pr.set_message(format!("clone {repo_url}"));
        git.clone(repo_url, CloneOptions::default().pr(pr))?;
        if let Some(ref_) = git_ref {
            pr.set_message(format!("check out {ref_}"));
            git.update(Some(ref_.to_string()))
                .wrap_err_with(|| format!("failed to check out {ref_} from {repo_url}"))?;
        }
        Ok(())
    })();
    if let Err(err) = result {
        if let Err(cleanup_err) = file::remove_all(dir) {
            warn!(
                "failed to remove {} after install failed: {cleanup_err:#}",
                display_path(dir)
            );
        }
        return Err(err);
    }
    Ok(git)
}

/// The config table that says where a plugin comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginTable {
    Plugins,
    BootstrapPlugins,
}

impl PluginTable {
    fn header(self) -> &'static str {
        match self {
            Self::Plugins => "[plugins]",
            Self::BootstrapPlugins => "[bootstrap.plugins]",
        }
    }
}

/// An installed plugin whose checkout no longer matches its config entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDrift {
    pub name: String,
    pub table: PluginTable,
    pub reason: String,
}

impl Display for PluginDrift {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            name,
            table,
            reason,
        } = self;
        let command = match table {
            PluginTable::Plugins => format!("mise plugins install --force {name}"),
            PluginTable::BootstrapPlugins => "mise bootstrap plugins apply".to_string(),
        };
        let header = table.header();
        write!(
            f,
            "plugin {name} {reason}; run `{command}` to reinstall it from {header}"
        )
    }
}

/// Compares installed git plugins with their `[plugins]` and
/// `[bootstrap.plugins]` entries using only local git state.
///
/// Both tables are applied when a plugin is installed, so editing an entry
/// afterwards leaves the old checkout in place. `mise bootstrap plugins apply`
/// moves a `[bootstrap.plugins]` one; everything else only points out the
/// mismatch. A name in both tables is compared with `[bootstrap.plugins]`, so
/// the two warnings can't undo each other.
pub fn plugin_drift(config: &Config) -> Vec<PluginDrift> {
    let mut entries: BTreeMap<String, String> = BTreeMap::new();
    for key in config.repo_urls.keys() {
        let (_, name) = PluginType::from_plugin_config(key);
        if let Some(url) = config.configured_plugin_url(name) {
            entries.insert(name.to_string(), url);
        }
    }
    let declarations = crate::system::plugin_declarations_from_config(config);
    for name in declarations.keys() {
        entries.remove(name);
    }
    let bootstrap = declarations.into_iter().map(|(name, declared)| {
        let locked = match PluginPin::new(config, &name, &declared) {
            Ok(pin) => pin.and_then(|pin| pin.locked),
            Err(err) => {
                warn_once!("{err:#}");
                None
            }
        };
        let reason = match &declared.version {
            Some(spec) => versioned::drift(&name, &declared.url, spec, locked.as_ref()),
            None => git_plugin_drift(
                &name,
                &declared.url,
                PluginTable::BootstrapPlugins,
                locked.as_ref().map(|release| release.commit.as_str()),
            ),
        };
        (name, PluginTable::BootstrapPlugins, reason)
    });
    let plugins = entries.into_iter().map(|(name, url)| {
        let reason = git_plugin_drift(&name, &url, PluginTable::Plugins, None);
        (name, PluginTable::Plugins, reason)
    });
    let mut drift: Vec<PluginDrift> = plugins
        .chain(bootstrap)
        .filter_map(|(name, table, reason)| match reason {
            Ok(reason) => reason.map(|reason| PluginDrift {
                name,
                table,
                reason,
            }),
            Err(err) => {
                debug!(
                    "failed to compare plugin {name} with {}: {err:#}",
                    table.header()
                );
                None
            }
        })
        .collect();
    drift.sort_by(|a, b| a.name.cmp(&b.name));
    drift
}

pub fn warn_plugin_drift(config: &Config) {
    for drift in plugin_drift(config) {
        warn!("{drift}");
    }
}

use bootstrap_lock::PluginPin;

tokio::task_local! {
    static LOCKED_PLUGIN: PathBuf;
}

/// Takes the lock that serializes installs into `plugin_path`, unless the
/// caller already holds it through [`with_plugin_lock`].
///
/// The wait happens off the runtime's workers: the holder is async too, and
/// could never resume if waiters occupied all of them.
pub async fn lock_plugin(plugin_path: &Path) -> Result<Option<fslock::LockFile>> {
    let held = LOCKED_PLUGIN
        .try_with(|locked| locked == plugin_path)
        .unwrap_or(false);
    let plugin_path = plugin_path.to_path_buf();
    tokio::task::spawn_blocking(move || crate::lock_file::get(&plugin_path, held)).await?
}

/// Runs `install` for a caller that holds the lock on `plugin_path`, so the
/// installer doesn't wait for it again.
pub async fn with_plugin_lock<F: std::future::Future>(
    plugin_path: PathBuf,
    install: F,
) -> F::Output {
    LOCKED_PLUGIN.scope(plugin_path, install).await
}

/// Fails if the package and settings loaders couldn't parse the plugin's
/// `mise.plugin.toml`.
pub fn check_manifest(plugin_path: &Path) -> Result<()> {
    mise_plugin_toml::MisePluginToml::from_file(&plugin_path.join("mise.plugin.toml")).map(drop)
}

/// An installed git plugin moved out of the way while its replacement is
/// installed. Dropping it puts the old plugin back, so neither a ref that can't
/// be fetched nor an interrupted install costs the working one. Call
/// [`Self::discard`] once the replacement is in place.
pub struct SetAsidePlugin {
    moved: Vec<(tempfile::TempDir, PathBuf)>,
    /// The subdirectory clone, when there was none for the replacement to
    /// keep: whatever is there on restore is the replacement's.
    new_repo: Option<PathBuf>,
}

impl SetAsidePlugin {
    pub fn new(plugin_name: &str) -> Result<Self> {
        let plugin_path = dirs::PLUGINS.join(plugin_name.to_kebab_case());
        let repo_path = managed_git_plugin_repo_path(plugin_name, &plugin_path)?;
        let mut set_aside = Self {
            moved: vec![],
            new_repo: None,
        };
        for path in std::iter::once(plugin_path).chain(repo_path) {
            set_aside.take(&path)?;
        }
        let repo_path = git_plugin_repo_path(plugin_name);
        if !repo_path.exists() {
            set_aside.new_repo = Some(repo_path);
        }
        Ok(set_aside)
    }

    fn take(&mut self, path: &Path) -> Result<()> {
        let Some(parent) = path.parent() else {
            bail!("plugin path has no parent: {}", display_path(path));
        };
        // Beside the original, so the move stays on one filesystem. It holds
        // no plugin files of its own, so it isn't listed as a plugin.
        let holder = tempfile::Builder::new()
            .prefix(".replaced-")
            .tempdir_in(parent)?;
        file::rename(path, holder.path().join("plugin"))?;
        self.moved.push((holder, path.to_path_buf()));
        Ok(())
    }

    /// Deletes the old plugin, now that its replacement is in place.
    pub fn discard(mut self) {
        self.moved.clear();
        self.new_repo = None;
    }

    /// Puts the old plugin back over whatever the failed install left.
    pub fn restore(mut self) -> Result<()> {
        self.put_back()
    }

    /// Restores every moved path, even after one fails. A copy that can't be
    /// restored is kept where it is, and the error says where.
    fn put_back(&mut self) -> Result<()> {
        let mut failures = vec![];
        if let Some(path) = self.new_repo.take()
            && let Err(err) = file::remove_all(&path)
        {
            failures.push(format!("failed to remove {}: {err:#}", display_path(&path)));
        }
        for (holder, path) in std::mem::take(&mut self.moved) {
            let removed = if path.is_symlink() {
                file::remove_symlink_or_junction(&path)
            } else {
                file::remove_all(&path)
            };
            let restored = removed.and_then(|_| file::rename(holder.path().join("plugin"), &path));
            if let Err(err) = restored {
                // Don't let the temporary directory delete the only copy.
                let kept = holder.keep().join("plugin");
                failures.push(format!(
                    "failed to restore {}, the old copy is at {}: {err:#}",
                    display_path(&path),
                    display_path(&kept)
                ));
            }
        }
        if !failures.is_empty() {
            bail!("{}", failures.join("\n"));
        }
        Ok(())
    }
}

impl Drop for SetAsidePlugin {
    fn drop(&mut self) {
        if let Err(err) = self.put_back() {
            warn!("{err}");
        }
    }
}

fn git_plugin_drift(
    name: &str,
    configured: &str,
    table: PluginTable,
    locked: Option<&str>,
) -> Result<Option<String>> {
    if configured.starts_with("packslip:") || local_plugin_source_path(configured).is_some() {
        return Ok(None);
    }
    let PluginSource::Git {
        url,
        git_ref,
        subdir,
    } = PluginSource::parse(configured)
    else {
        return Ok(None);
    };
    let header = table.header();
    let plugin_path = dirs::PLUGINS.join(name.to_kebab_case());
    if !plugin_path.exists() || packslip::installed(&plugin_path)?.is_some() {
        return Ok(None);
    }
    let repo_path = match managed_git_plugin_repo_path(name, &plugin_path)? {
        Some(repo_path) => repo_path,
        // A symlink mise didn't create is a linked local plugin.
        None if plugin_path.is_symlink() => return Ok(None),
        None => plugin_path.clone(),
    };
    let git = Git::new(&repo_path);
    if !git.is_repo() {
        return Ok(None);
    }
    if let Some(installed_url) = git.get_remote_url()
        && !is_cloned_from(&git, &installed_url, &url)
    {
        return Ok(Some(format!(
            "is installed from {}, but {header} names {}",
            display_git_url(&installed_url),
            display_git_url(&url)
        )));
    }
    // A plugin from a subdirectory is a link into its clone.
    let installed_subdir = if plugin_path.is_symlink() {
        let target = fs::read_link(&plugin_path)?;
        target.strip_prefix(&repo_path).ok().map(Path::to_path_buf)
    } else {
        None
    };
    if installed_subdir.as_deref() != subdir.as_deref().map(Path::new) {
        let describe = |dir: Option<&Path>| match dir {
            Some(dir) => format!("subdirectory {}", dir.display()),
            None => "the repository root".to_string(),
        };
        return Ok(Some(format!(
            "is installed from {}, but {header} names {}",
            describe(installed_subdir.as_deref()),
            describe(subdir.as_deref().map(Path::new))
        )));
    }
    let Some(git_ref) = git_ref else {
        return Ok(None);
    };
    let head = git.current_sha()?;
    let head_short = head.get(..7).unwrap_or(&head);
    // A locked commit is the answer wherever the tag has moved to since.
    if let Some(locked) = locked {
        let locked_short = locked.get(..7).unwrap_or(locked);
        return Ok((!head.eq_ignore_ascii_case(locked)).then(|| {
            format!(
                "is checked out at {head_short}, but mise.lock records {locked_short} for {git_ref}"
            )
        }));
    }
    let name = git_ref.strip_prefix("refs/heads/").unwrap_or(&git_ref);
    if !git_ref.starts_with("refs/tags/") && git.current_branch()? == name {
        return Ok(None);
    }
    if git.resolve_commit(&git_ref)?.as_deref() != Some(head.as_str()) {
        return Ok(Some(format!(
            "is checked out at {head_short}, but {header} pins {git_ref}"
        )));
    }
    // A branch pin also needs HEAD on that branch, or `mise plugins update`
    // won't follow it. Only local refs count, so upstream commits on the
    // branch aren't reported, and a same-named tag keeps a detached checkout
    // of that tag valid.
    let is_branch_pin = git_ref.starts_with("refs/heads/")
        || (git.resolve_commit(&format!("refs/heads/{name}"))?.is_some()
            && git.resolve_commit(&format!("refs/tags/{name}"))?.is_none());
    if is_branch_pin {
        return Ok(Some(format!(
            "is checked out at {head_short} rather than on branch {name}, which {header} pins"
        )));
    }
    Ok(None)
}

/// Whether a clone whose origin is `installed_url` came from `url`. A
/// `url.<base>.insteadOf` rewrite can make the two differ in either direction.
fn is_cloned_from(git: &Git, installed_url: &str, url: &str) -> bool {
    let same = |a: &str, b: &str| normalize_git_url(a) == normalize_git_url(b);
    if same(installed_url, url) {
        return true;
    }
    let stored = git.stored_remote_url();
    let rewritten = git.rewritten_url(url).ok();
    [Some(installed_url), stored.as_deref()]
        .into_iter()
        .flatten()
        .any(|installed| {
            same(installed, url) || rewritten.as_deref().is_some_and(|url| same(installed, url))
        })
}

/// Strips credentials from a git URL before it is shown to the user, since
/// drift warnings end up in install logs and shared `mise doctor` reports.
pub(crate) fn display_git_url(url: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(url) else {
        // scp-style `user@host:path` can't carry a password.
        return url.to_string();
    };
    if parsed.scheme() != "ssh" {
        let _ = parsed.set_username("");
    }
    let _ = parsed.set_password(None);
    // Some hosts take a token as a query parameter.
    parsed.set_query(None);
    parsed.to_string()
}

fn normalize_git_url(url: &str) -> &str {
    let url = url.trim_end_matches('/');
    url.strip_suffix(".git").unwrap_or(url)
}

pub(crate) fn local_plugin_source_path(repository: &str) -> Option<PathBuf> {
    let path = PathBuf::from(repository);
    let source = PluginSource::parse(repository);
    if path.is_absolute() && path.is_dir() && matches!(&source, PluginSource::Zip { .. }) {
        return Some(path);
    }

    match source {
        PluginSource::Git {
            url,
            git_ref: None,
            subdir: None,
        } if url == repository => path.is_absolute().then_some(path),
        _ => None,
    }
}

pub(crate) fn validate_local_plugin_source(source: &Path, plugin_path: &Path) -> Result<()> {
    if !source.exists() {
        bail!(
            "local plugin directory does not exist: {}",
            display_path(source)
        );
    }
    if !source.is_dir() {
        bail!(
            "local plugin source is not a directory: {}",
            display_path(source)
        );
    }
    let resolved_source = file::desymlink_path(source);
    let resolved_plugin_path = match (plugin_path.parent(), plugin_path.file_name()) {
        (Some(parent), Some(file_name)) => file::desymlink_path(parent).join(file_name),
        _ => plugin_path.to_path_buf(),
    };
    if resolved_source
        .ancestors()
        .any(|path| file::paths_eq(path, &resolved_plugin_path))
        || resolved_plugin_path
            .ancestors()
            .any(|path| file::paths_eq(path, &resolved_source))
    {
        bail!(
            "local plugin source cannot contain, be, or be inside the plugin install path: {}",
            display_path(source)
        );
    }
    Ok(())
}

pub(crate) fn install_local_plugin_source(
    plugin_path: &Path,
    source: &Path,
    pr: &dyn SingleReport,
) -> Result<()> {
    let parent = plugin_path.parent().ok_or_else(|| {
        err!(
            "plugin install path has no parent: {}",
            display_path(plugin_path)
        )
    })?;
    file::create_dir_all(parent)?;
    pr.set_message(format!("link {}", display_path(source)));
    file::make_symlink(source, plugin_path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_lock_plugin_waits_without_blocking_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugin");
        let held = lock_plugin(&path).await.unwrap();
        let waiter = tokio::spawn({
            let path = path.clone();
            async move { lock_plugin(&path).await.map(|lock| lock.is_some()) }
        });
        // This runtime has one thread, so a blocking wait would hang here.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());
        drop(held);
        assert!(waiter.await.unwrap().unwrap());
    }

    #[tokio::test]
    async fn test_lock_plugin_is_not_retaken_by_its_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugin");
        let held = lock_plugin(&path).await.unwrap();
        assert!(held.is_some());
        let nested = with_plugin_lock(path.clone(), lock_plugin(&path)).await;
        assert!(nested.unwrap().is_none());
        let other = dir.path().join("other");
        let nested = with_plugin_lock(path.clone(), lock_plugin(&other)).await;
        assert!(nested.unwrap().is_some());
    }

    #[test]
    fn test_display_git_url_strips_credentials() {
        assert_eq!(
            display_git_url("https://user:token@example.com/org/repo.git?private_token=secret"),
            "https://example.com/org/repo.git"
        );
        assert_eq!(
            display_git_url("ssh://git@example.com/org/repo.git"),
            "ssh://git@example.com/org/repo.git"
        );
        assert_eq!(
            display_git_url("git@github.com:org/repo.git"),
            "git@github.com:org/repo.git"
        );
    }

    #[test]
    fn test_local_plugin_source_path_requires_plain_absolute_path() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().to_string_lossy();

        assert_eq!(
            local_plugin_source_path(&source),
            Some(temp.path().to_path_buf())
        );
        let source_with_ref = format!("{source}#main");
        assert_eq!(local_plugin_source_path(&source_with_ref), None);
        assert!(matches!(
            PluginSource::parse(&source_with_ref),
            PluginSource::Git {
                url,
                git_ref: Some(git_ref),
                subdir: None,
            } if url == source && git_ref == "main"
        ));

        let referenced_directory = temp.path().join("plugin#main");
        fs::create_dir_all(&referenced_directory).unwrap();
        assert_eq!(
            local_plugin_source_path(&referenced_directory.to_string_lossy()),
            None
        );

        let zip_directory = temp.path().join("plugin.zip");
        fs::create_dir_all(&zip_directory).unwrap();
        assert_eq!(
            local_plugin_source_path(&zip_directory.to_string_lossy()),
            Some(zip_directory)
        );

        let archive = temp.path().join("plugin-archive.zip");
        fs::write(&archive, b"archive").unwrap();
        let archive = archive.to_string_lossy();
        assert_eq!(local_plugin_source_path(&archive), None);
        assert!(matches!(
            PluginSource::parse(&archive),
            PluginSource::Zip { url } if url == archive
        ));
    }

    #[test]
    fn test_validate_local_plugin_source_rejects_recursive_layouts() {
        let temp = tempfile::tempdir().unwrap();
        let plugins_dir = temp.path().join("plugins");
        let plugin_path = plugins_dir.join("example");
        let descendant = plugin_path.join("source");
        let separate_source = temp.path().join("source");
        fs::create_dir_all(&descendant).unwrap();
        fs::create_dir_all(&separate_source).unwrap();

        assert!(validate_local_plugin_source(&plugins_dir, &plugin_path).is_err());
        assert!(validate_local_plugin_source(&plugin_path, &plugin_path).is_err());
        assert!(validate_local_plugin_source(&descendant, &plugin_path).is_err());
        assert!(validate_local_plugin_source(&separate_source, &plugin_path).is_ok());
    }

    #[test]
    fn test_validate_local_plugin_source_resolves_symlink_aliases() {
        let temp = tempfile::tempdir().unwrap();
        let plugins_dir = temp.path().join("plugins");
        let plugin_path = plugins_dir.join("example");
        let plugin_alias = temp.path().join("plugin-alias");
        let parent_alias = temp.path().join("parent-alias");
        fs::create_dir_all(&plugin_path).unwrap();
        file::make_symlink(&plugin_path, &plugin_alias).unwrap();
        file::make_symlink(&plugins_dir, &parent_alias).unwrap();

        assert!(validate_local_plugin_source(&plugin_alias, &plugin_path).is_err());
        assert!(validate_local_plugin_source(&parent_alias, &plugin_path).is_err());
    }

    #[test]
    fn test_validate_local_plugin_source_preserves_symlinked_install_slot() {
        let temp = tempfile::tempdir().unwrap();
        let plugins_dir = temp.path().join("plugins");
        let plugin_path = plugins_dir.join("example");
        let old_source = temp.path().join("old-source");
        let new_source = temp.path().join("new-source");
        fs::create_dir_all(&plugins_dir).unwrap();
        fs::create_dir_all(&old_source).unwrap();
        fs::create_dir_all(&new_source).unwrap();
        file::make_symlink(&old_source, &plugin_path).unwrap();

        assert!(validate_local_plugin_source(&plugins_dir, &plugin_path).is_err());
        assert!(validate_local_plugin_source(&new_source, &plugin_path).is_ok());
    }

    #[test]
    fn test_install_git_plugin_source_subdir_creates_the_plugins_dir() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir_all(repo.join("plugin")).unwrap();
        fs::write(repo.join("plugin/metadata.lua"), "PLUGIN = {}\n").unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.email=t@t", "-c", "user.name=t"])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["-c", "init.defaultBranch=main", "init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "v1"]);

        // A data dir that never held a plugin: plugins/ does not exist yet.
        let name = "test-subdir-plugins-dir";
        let plugin_path = temp.path().join("plugins").join(name);
        let _ = file::remove_all(git_plugin_repo_path(name));
        let pr = crate::ui::progress_report::QuietReport::new();
        let url = format!("file://{}", repo.display());
        let result = install_git_plugin_source(name, &plugin_path, &url, None, Some("plugin"), &pr);
        let linked = plugin_path.join("metadata.lua").is_file();
        let _ = file::remove_all(git_plugin_repo_path(name));
        result.unwrap();
        assert!(linked, "plugins/{name} links to the plugin subdirectory");
    }

    #[test]
    fn test_plugin_source_parse_git() {
        // Test parsing Git URL
        let source = PluginSource::parse("https://github.com/user/plugin.git");
        match source {
            PluginSource::Git {
                url,
                git_ref,
                subdir,
            } => {
                assert_eq!(url, "https://github.com/user/plugin.git");
                assert_eq!(git_ref, None);
                assert_eq!(subdir, None);
            }
            _ => panic!("Expected a git plugin"),
        }
    }

    #[test]
    fn test_plugin_source_parse_git_with_ref() {
        // Test parsing Git URL with refs
        let source = PluginSource::parse("https://github.com/user/plugin.git#v1.0.0");
        match source {
            PluginSource::Git {
                url,
                git_ref,
                subdir,
            } => {
                assert_eq!(url, "https://github.com/user/plugin.git");
                assert_eq!(git_ref, Some("v1.0.0".to_string()));
                assert_eq!(subdir, None);
            }
            _ => panic!("Expected a git plugin"),
        }
    }

    #[test]
    fn test_plugin_source_parse_zip() {
        // Test parsing zip URL
        let source = PluginSource::parse("https://example.com/plugins/my-plugin.zip");
        match source {
            PluginSource::Zip { url } => {
                assert_eq!(url, "https://example.com/plugins/my-plugin.zip");
            }
            _ => panic!("Expected a Zip source"),
        }
    }

    #[test]
    fn test_plugin_source_parse_uppercase_zip_with_query() {
        // Test parsing zip URL with query
        let source =
            PluginSource::parse("https://example.com/plugins/my-plugin.ZIP?version=v1.0.0");
        match source {
            PluginSource::Zip { url } => {
                assert_eq!(
                    url,
                    "https://example.com/plugins/my-plugin.ZIP?version=v1.0.0"
                );
            }
            _ => panic!("Expected a Zip source"),
        }
    }

    #[test]
    fn test_plugin_source_parse_remote_git_zip_subdir() {
        let source = PluginSource::parse(
            "git::https://github.com/user/plugin.git//plugins/my-plugin.zip?ref=main",
        );
        match source {
            PluginSource::Git {
                url,
                git_ref,
                subdir,
            } => {
                assert_eq!(url, "https://github.com/user/plugin.git");
                assert_eq!(git_ref, Some("main".to_string()));
                assert_eq!(subdir, Some("plugins/my-plugin.zip".to_string()));
            }
            _ => panic!("Expected a git plugin"),
        }
    }

    #[test]
    fn test_plugin_source_parse_edge_cases() {
        // Test parsing git url which contains `.zip`
        let source = PluginSource::parse("https://example.com/.zip/plugin");
        match source {
            PluginSource::Git { .. } => {}
            _ => panic!("Expected a git plugin"),
        }
    }

    #[test]
    fn test_plugin_source_parse_remote_git_https() {
        let source = PluginSource::parse(
            "git::https://github.com/org/repo.git//dev/plugins/tool?ref=feature/test",
        );
        match source {
            PluginSource::Git {
                url,
                git_ref,
                subdir,
            } => {
                assert_eq!(url, "https://github.com/org/repo.git");
                assert_eq!(git_ref, Some("feature/test".to_string()));
                assert_eq!(subdir, Some("dev/plugins/tool".to_string()));
            }
            _ => panic!("Expected a git plugin"),
        }
    }

    #[test]
    fn test_plugin_source_parse_remote_git_ssh() {
        let source = PluginSource::parse(
            "git::ssh://git@git.acme.com:1222/org/repo.git//plugins/tool?ref=main",
        );
        match source {
            PluginSource::Git {
                url,
                git_ref,
                subdir,
            } => {
                assert_eq!(url, "ssh://git@git.acme.com:1222/org/repo.git");
                assert_eq!(git_ref, Some("main".to_string()));
                assert_eq!(subdir, Some("plugins/tool".to_string()));
            }
            _ => panic!("Expected a git plugin"),
        }
    }

    #[test]
    fn test_plugin_type_from_plugin_config() {
        assert_eq!(
            PluginType::from_plugin_config("vfox:node"),
            (PluginType::Vfox, "node")
        );
        assert_eq!(
            PluginType::from_plugin_config("vfox-backend:npm"),
            (PluginType::VfoxBackend, "npm")
        );
        assert_eq!(
            PluginType::from_plugin_config("package:vscode"),
            (PluginType::Package, "vscode")
        );
        assert_eq!(
            PluginType::from_full("package:vscode").unwrap(),
            PluginType::Package
        );
        assert_eq!(
            PluginType::from_plugin_config("asdf:node"),
            (PluginType::Asdf, "node")
        );
        assert_eq!(
            PluginType::from_plugin_config("missing-test-plugin"),
            (PluginType::Asdf, "missing-test-plugin")
        );
    }

    #[test]
    fn test_plugin_type_from_plugin_entry() {
        let packslip = "packslip:mise-plugins/vfox-bfs#0.1.0-dev.2";
        assert_eq!(
            PluginType::from_plugin_entry("missing-test-plugin", packslip),
            (PluginType::Vfox, "missing-test-plugin")
        );
        assert_eq!(
            PluginType::from_plugin_entry(
                "missing-test-plugin",
                "https://github.com/mise-plugins/missing-test-plugin"
            ),
            (PluginType::Asdf, "missing-test-plugin")
        );
        assert_eq!(
            PluginType::from_plugin_entry("asdf:missing-test-plugin", packslip),
            (PluginType::Asdf, "missing-test-plugin")
        );
        assert_eq!(
            PluginType::from_plugin_entry("vfox-backend:missing-test-plugin", packslip),
            (PluginType::VfoxBackend, "missing-test-plugin")
        );
    }

    #[test]
    fn test_plugin_type_from_unprefixed_entry() {
        let packslip = "packslip:mise-plugins/vfox-bfs#0.1.0-dev.2";
        let git = "https://github.com/mise-plugins/asdf-foo";

        let empty = tempfile::tempdir().unwrap();
        let missing = empty.path().join("foo");
        assert_eq!(
            PluginType::from_unprefixed_entry(&missing, packslip),
            PluginType::Vfox
        );
        assert_eq!(
            PluginType::from_unprefixed_entry(&missing, git),
            PluginType::Asdf
        );

        // An installed asdf plugin keeps its type when its entry changes to a
        // packslip archive, rather than being driven as a vfox plugin.
        let asdf = tempfile::tempdir().unwrap();
        file::create_dir_all(asdf.path().join("bin")).unwrap();
        fs::write(asdf.path().join("bin").join("list-all"), "").unwrap();
        assert_eq!(
            PluginType::from_unprefixed_entry(asdf.path(), packslip),
            PluginType::Asdf
        );

        let vfox = tempfile::tempdir().unwrap();
        fs::write(vfox.path().join("metadata.lua"), "").unwrap();
        assert_eq!(
            PluginType::from_unprefixed_entry(vfox.path(), git),
            PluginType::Vfox
        );
    }

    #[test]
    fn test_plugin_type_from_plugin_path() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(PluginType::from_plugin_path(dir.path()), None);

        let asdf = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(asdf.path().join("bin")).unwrap();
        std::fs::write(asdf.path().join("bin").join("list-all"), "").unwrap();
        assert_eq!(
            PluginType::from_plugin_path(asdf.path()),
            Some(PluginType::Asdf)
        );

        let vfox = tempfile::tempdir().unwrap();
        std::fs::write(vfox.path().join("metadata.lua"), "").unwrap();
        assert_eq!(
            PluginType::from_plugin_path(vfox.path()),
            Some(PluginType::Vfox)
        );

        let backend = tempfile::tempdir().unwrap();
        std::fs::write(backend.path().join("metadata.lua"), "").unwrap();
        std::fs::create_dir_all(backend.path().join("hooks")).unwrap();
        std::fs::write(backend.path().join("hooks").join("backend_install.lua"), "").unwrap();
        assert_eq!(
            PluginType::from_plugin_path(backend.path()),
            Some(PluginType::VfoxBackend)
        );

        let package = tempfile::tempdir().unwrap();
        fs::write(package.path().join("metadata.lua"), "").unwrap();
        file::create_dir_all(package.path().join("hooks")).unwrap();
        fs::write(package.path().join("hooks/package_install.lua"), "").unwrap();
        assert_eq!(
            PluginType::from_plugin_path(package.path()),
            Some(PluginType::Vfox)
        );
        fs::write(package.path().join("hooks/package_installed.lua"), "").unwrap();
        assert_eq!(
            PluginType::from_plugin_path(package.path()),
            Some(PluginType::Package)
        );

        fs::write(package.path().join("hooks/backend_install.lua"), "").unwrap();
        assert_eq!(
            PluginType::from_plugin_path(package.path()),
            Some(PluginType::VfoxBackend)
        );

        let settings = tempfile::tempdir().unwrap();
        fs::write(settings.path().join("metadata.lua"), "").unwrap();
        file::create_dir_all(settings.path().join("hooks")).unwrap();
        fs::write(settings.path().join("hooks/settings_read.lua"), "").unwrap();
        assert_eq!(
            PluginType::from_plugin_path(settings.path()),
            Some(PluginType::Vfox)
        );
        fs::write(settings.path().join("hooks/settings_write.lua"), "").unwrap();
        assert_eq!(
            PluginType::from_plugin_path(settings.path()),
            Some(PluginType::BootstrapSettings)
        );

        let service = tempfile::tempdir().unwrap();
        fs::write(service.path().join("metadata.lua"), "").unwrap();
        file::create_dir_all(service.path().join("hooks")).unwrap();
        for hook in ["service_status", "service_start"] {
            fs::write(service.path().join(format!("hooks/{hook}.lua")), "").unwrap();
            assert_eq!(
                PluginType::from_plugin_path(service.path()),
                Some(PluginType::Vfox)
            );
        }
        fs::write(service.path().join("hooks/service_stop.lua"), "").unwrap();
        assert_eq!(
            PluginType::from_plugin_path(service.path()),
            Some(PluginType::Service)
        );
    }

    #[test]
    fn test_version_regex_filters_prerelease() {
        // Standard pre-release patterns
        assert!(VERSION_REGEX.is_match("1.0.0-alpha"));
        assert!(VERSION_REGEX.is_match("1.0.0-beta"));
        assert!(VERSION_REGEX.is_match("1.0.0-rc1"));
        assert!(VERSION_REGEX.is_match("1.0.0.rc1"));
        assert!(VERSION_REGEX.is_match("1.0.0-dev"));
        assert!(VERSION_REGEX.is_match("1.0.0-pre1"));
        assert!(VERSION_REGEX.is_match("1.0.0.pre1"));

        // PHP separator-less pre-release suffixes (GitHub discussion #4720)
        assert!(VERSION_REGEX.is_match("8.5.9alpha1"));
        assert!(VERSION_REGEX.is_match("8.5.9beta2"));
        assert!(VERSION_REGEX.is_match("8.5.9RC1"));
        assert!(VERSION_REGEX.is_match("4.0.1RC"));
        assert!(VERSION_REGEX.is_match("8.3.1RC1-clean"));

        // PEP 440 dot-separated dev versions (GitHub discussion #8784)
        assert!(
            VERSION_REGEX.is_match("2026.3.3.dev0"),
            "PEP 440 .dev suffix should be filtered"
        );
        assert!(
            VERSION_REGEX.is_match("2026.3.3.162408.dev0"),
            "PEP 440 .dev suffix with build number should be filtered"
        );

        // npm prerelease channels (GitHub discussion #9503).
        // Use suffixes that don't accidentally match `([abc])[0-9]+`, so each
        // assertion exercises only the channel-tag alternative it names.
        assert!(
            VERSION_REGEX.is_match("0.42.0-nightly.20260429.g6d9911393"),
            "npm -nightly tag should be filtered"
        );
        assert!(
            VERSION_REGEX.is_match("13.0.0-canary"),
            "npm -canary tag should be filtered"
        );
        assert!(
            VERSION_REGEX.is_match("18.0.0-experimental.1"),
            "npm -experimental tag should be filtered"
        );
        assert!(
            VERSION_REGEX.is_match("1.99.0-insider"),
            "npm -insider tag should be filtered"
        );
        assert!(
            VERSION_REGEX.is_match("1.99.0-edge"),
            "npm -edge tag should be filtered"
        );

        // Stable versions should NOT match
        assert!(!VERSION_REGEX.is_match("1.0.0"));
        assert!(!VERSION_REGEX.is_match("2026.3.3"));
        assert!(!VERSION_REGEX.is_match("22.6.0"));
        assert!(!VERSION_REGEX.is_match("4.0.1pl1"));
        assert!(!VERSION_REGEX.is_match("4.0.4REL"));

        // PEP 440 separator-less suffixes (`3.12.0a1`, `1.2.3c1`) live in
        // PEP440_PRERELEASE_REGEX, not the general regex — see that test below.
        assert!(!VERSION_REGEX.is_match("3.12.0a1"));
        assert!(!VERSION_REGEX.is_match("1.2.3c1"));

        // Go pseudo-versions and other identifiers with incidental `[abc]\d`
        // substrings (commit hashes) must not be flagged.
        assert!(!VERSION_REGEX.is_match("2.0.0-20260404020628-f149714c1d54"));
    }

    #[test]
    fn test_is_python_prerelease_ignores_local_label() {
        // The shared channel tags still count in the public version...
        assert!(is_python_prerelease("1.0.0-rc1"));
        assert!(is_python_prerelease("1.0.0.dev0"));
        assert!(is_python_prerelease("3.12.0a1"));
        assert!(is_python_prerelease("1.0.0-rc1+gpu"));

        // ...but not inside a local label, which is free-form.
        assert!(VERSION_REGEX.is_match("1.1+gpu.dev0"));
        assert!(!is_python_prerelease("1.1+gpu.dev0"));
        assert!(!is_python_prerelease("1.1+cu121.rc"));
        assert!(!is_python_prerelease("1.1+build-nightly"));
        assert!(!is_python_prerelease("1.1"));
    }

    #[test]
    fn test_pep440_prerelease_regex() {
        // Canonical PEP 440 pre-release segments: `aN`, `bN`, `rcN`, plus the
        // recognized `cN` alias for `rcN`.
        assert!(PEP440_PRERELEASE_REGEX.is_match("3.12.0a1"));
        assert!(PEP440_PRERELEASE_REGEX.is_match("3.12.0b2"));
        assert!(PEP440_PRERELEASE_REGEX.is_match("1.2.3c1"));
        assert!(PEP440_PRERELEASE_REGEX.is_match("1.2.3rc1"));
        assert!(PEP440_PRERELEASE_REGEX.is_match("1.0.0c1+build"));
        assert!(PEP440_PRERELEASE_REGEX.is_match("1.0.0a1.dev0"));

        // Developmental releases are pre-releases too (uv/pip skip them by
        // default).
        assert!(PEP440_PRERELEASE_REGEX.is_match("2026.9.16.232951.dev0"));
        assert!(PEP440_PRERELEASE_REGEX.is_match("1.0.dev1"));
        assert!(PEP440_PRERELEASE_REGEX.is_match("1.0dev"));
        assert!(PEP440_PRERELEASE_REGEX.is_match("1.0.0.post1.dev2"));
        assert!(!PEP440_PRERELEASE_REGEX.is_match("1.0.0-devtools"));

        // Omitted numbers and long/separated spellings normalize to the
        // canonical pre-release forms.
        assert!(PEP440_PRERELEASE_REGEX.is_match("1.0a"));
        assert!(PEP440_PRERELEASE_REGEX.is_match("1.0b"));
        assert!(PEP440_PRERELEASE_REGEX.is_match("1.0rc"));
        assert!(PEP440_PRERELEASE_REGEX.is_match("1.0.alpha.1"));
        assert!(PEP440_PRERELEASE_REGEX.is_match("1.0-beta2"));
        assert!(PEP440_PRERELEASE_REGEX.is_match("1.0_preview3"));
        assert!(PEP440_PRERELEASE_REGEX.is_match("1.0pre"));
        assert!(!PEP440_PRERELEASE_REGEX.is_match("1.0-alpine"));
        assert!(!PEP440_PRERELEASE_REGEX.is_match("1.0.0.post1"));
        assert!(!PEP440_PRERELEASE_REGEX.is_match("1.0.0-post1"));

        // Local version labels are ignored.
        assert!(is_python_prerelease("1.0.0c1+build"));
        assert!(is_python_prerelease("1.0.dev0+local"));
        assert!(!is_python_prerelease("1.1+build1dev0"));
        assert!(!is_python_prerelease("1.1+abc1a1"));

        // Stable releases — including `.postN`, which PEP 440 specifies as a
        // post-release (after a stable), NOT a pre-release.
        assert!(!PEP440_PRERELEASE_REGEX.is_match("1.0.0"));
        assert!(!PEP440_PRERELEASE_REGEX.is_match("3.12.0"));
        assert!(!PEP440_PRERELEASE_REGEX.is_match("1.0.0.post1"));

        // The `{a|b|rc}N` segment must follow the release segment per the
        // PEP 440 grammar — the leading-digit anchor enforces that. Identifiers
        // whose hex hashes happen to contain `c1` / `a1` / `b2` substrings
        // (e.g. Go pseudo-versions) do not match because the `[abc]` is
        // preceded by a hex letter, not a digit.
        assert!(
            !PEP440_PRERELEASE_REGEX.is_match("2.0.0-20260404020628-f149714c1d54"),
            "Go pseudo-version with `c1` in hash should not match"
        );
        assert!(
            !PEP440_PRERELEASE_REGEX.is_match("1.0.0-20240101000000-a1b2c3d4e5f6"),
            "Go pseudo-version with `a1`/`b2`/`c3` in hash should not match"
        );

        // Bare `aN` / `bN` / `cN` not attached to a release segment (uncommon
        // but possible identifier shapes) is also rejected.
        assert!(!PEP440_PRERELEASE_REGEX.is_match("a1"));
        assert!(!PEP440_PRERELEASE_REGEX.is_match("b1234567"));
    }
}
