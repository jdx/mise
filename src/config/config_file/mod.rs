use std::ffi::OsStr;
use std::fmt::{Debug, Display};
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, Once};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use crate::args::{BackendArg, ToolArg};
use crate::config::EnvResults;
use crate::config::config_file::min_version::MinVersionSpec;
use crate::config::config_file::mise_toml::{MiseToml, MonorepoConfig};
use crate::config::env_directive::EnvDirective;
use crate::config::provenance::ConfigProvenance;
use crate::config::settings::IdiomaticVersionFileSettings;
use crate::config::{AliasMap, CommandWrapper, Settings, SettingsExt, settings};
use crate::deps::DepsConfig;
use crate::errors::Error::{UntrustedConfig, UntrustedEnvFile};
use crate::errors::Untrusted;
use crate::file::display_path;
use crate::hash::hash_to_str;
use crate::hooks::Hook;
use crate::redactions::Redactions;
use crate::task::{Task, TaskTemplate};
use crate::toolset::{
    ToolRequest, ToolRequestSet, ToolSource, ToolVersionList, ToolVersionOptions, Toolset,
};
use crate::ui::prompt::Confirmation;
use crate::ui::{prompt, style};
use crate::watch_files::WatchFile;
use crate::{
    backend::{self, Backend},
    config, dirs, env, file, hash,
    registry::REGISTRY,
};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use idiomatic_version::IdiomaticVersionFile;
use indexmap::{IndexMap, IndexSet};
use jdx_err::{Result, bail, err};
use path_absolutize::Absolutize;
use std::sync::LazyLock as Lazy;
use tool_versions::ToolVersions;

use super::Config;

pub mod config_root;
pub mod diagnostic;
pub mod idiomatic_version;
#[cfg(target_os = "linux")]
mod ignore_mounts;
pub(crate) mod min_version;
pub mod mise_toml;
pub(crate) mod tool_versions;
mod typed_consent;
mod unknown_key;

pub use typed_consent::{CommandOrigin, set_command_origin, shell_path_argument};
#[cfg(nix_store)]
pub(crate) use typed_consent::{metadata_owned_by_user, run_by_prompt_or_completion};

#[derive(Debug, PartialEq)]
pub(crate) enum ConfigFileType {
    MiseToml,
    ToolVersions,
    IdiomaticVersion(Vec<Arc<dyn Backend>>),
}

/// Classification result used to share one discovery pass between trust checks and parsing.
pub(super) enum ConfigFileDetection {
    Recognized(ConfigFileType),
    DisabledIdiomatic,
    Unknown,
    DiscoveryFailed(jdx_err::Report),
}

fn idiomatic_version_file_write_error(path: &Path) -> jdx_err::Report {
    err!(
        "cannot update idiomatic version file {}; use mise.toml, .tool-versions, or --path to choose a writable config file",
        display_path(path)
    )
}

fn detection_error(path: &Path, detection: ConfigFileDetection) -> jdx_err::Report {
    match detection {
        ConfigFileDetection::DisabledIdiomatic => idiomatic_version_file_write_error(path),
        ConfigFileDetection::Unknown => {
            err!("unknown config file type: {}", display_path(path))
        }
        ConfigFileDetection::DiscoveryFailed(err) => err,
        ConfigFileDetection::Recognized(_) => {
            unreachable!("recognized config detection cannot be converted to an error")
        }
    }
}

/// Refuse to write a version that the config file would render as a template when it is loaded.
///
/// `mise use --pin` and `mise upgrade --bump` write the version a version list or release API
/// reported, so the text is not the user's, and a template in a trusted config can run commands
/// with exec() and read the environment.
fn ensure_versions_are_not_templates(
    path: &Path,
    ba: &BackendArg,
    versions: &[ToolRequest],
) -> Result<()> {
    for tr in versions {
        let version = tr.version();
        if crate::tera::contains_template_syntax(&version) {
            return Err(err!(
                "refusing to write {}@{version} to {}: the version contains template syntax",
                ba.short,
                display_path(path)
            ));
        }
    }
    Ok(())
}

/// The most tool versions a config file, and the config files together, may request: the
/// `tool_request_limit` setting, with `0` for no limit.
///
/// `.tool-versions`, idiomatic version files and plain `[tools]` entries load without trust, and
/// every request is resolved whenever the toolset is built (on each prompt under `mise activate`),
/// which costs far more time and memory than the few bytes it takes to write one. Real configs
/// name tens of tools, mise's own about thirty; the default of 1000 leaves room for far larger
/// ones while keeping the cost of a hostile file to a fraction of a second. The setting is
/// global-only, so a project cannot raise it for itself.
fn max_tool_requests() -> usize {
    const DEFAULT: usize = 1000;
    match Settings::get().tool_request_limit {
        0 => usize::MAX,
        // Only `0` lifts the limit: a negative value is a mistake, not a request for no bound.
        limit if limit < 0 => {
            warn_once!("tool_request_limit is {limit}, using {DEFAULT}; set it to 0 for no limit");
            DEFAULT
        }
        limit => usize::try_from(limit).unwrap_or(usize::MAX),
    }
}

/// A config file that requests more tool versions than [`max_tool_requests`] allows. It has its
/// own type so a caller that skips a plugin's parse error still refuses the file.
#[derive(Debug, thiserror::Error)]
#[error(
    "{path} requests {count} tool versions, a config file may request {limit}; \
     raise the tool_request_limit setting to allow more"
)]
pub(crate) struct TooManyToolRequests {
    path: String,
    count: usize,
    limit: usize,
}

/// Refuse a config file that requests more than [`max_tool_requests`] tool versions, before any
/// of the requests is built.
pub(crate) fn ensure_tool_request_count(path: &Path, count: usize) -> Result<()> {
    let limit = max_tool_requests();
    if count > limit {
        return Err(TooManyToolRequests {
            path: display_path(path),
            count,
            limit,
        }
        .into());
    }
    Ok(())
}

/// The same bound on what the config files request together: each can stay below it and name
/// other tools, and the toolset is what they add up to.
///
/// What is bounded is the requests that take effect. A config file's list for a tool replaces
/// the lists of lower-priority files for that tool, so the files are given from the highest
/// priority down and [`Self::add`] drops the tools a closer file already named before counting.
/// Past the bound, the closer files win: the tools that would take the count over, and every
/// file below them, are left out with a warning rather than refused. The config still loads, so
/// `mise use` and `mise unuse` can still fix it, and the requests that are built stay bounded.
#[derive(Debug)]
pub(crate) struct EffectiveToolRequests {
    named: HashSet<Arc<BackendArg>>,
    count: usize,
    limit: usize,
    full: bool,
}

impl Default for EffectiveToolRequests {
    fn default() -> Self {
        Self {
            named: HashSet::new(),
            count: 0,
            limit: max_tool_requests(),
            full: false,
        }
    }
}

impl EffectiveToolRequests {
    /// Drop from `tools` the tools a higher-priority file named, and those that would take the
    /// count over [`max_tool_requests`]; count the rest.
    pub(crate) fn add<V>(
        &mut self,
        path: &Path,
        tools: &mut IndexMap<Arc<BackendArg>, V>,
        requests: impl Fn(&V) -> usize,
    ) {
        tools.retain(|ba, _| !self.named.contains(ba));
        let mut ignored = 0;
        tools.retain(|ba, v| {
            let n = requests(v);
            if self.full || self.count.saturating_add(n) > self.limit {
                self.full = true;
                ignored += n;
                return false;
            }
            self.count += n;
            self.named.insert(ba.clone());
            true
        });
        if ignored > 0 {
            self.warn_over_bound(path, &format!("{ignored} tool versions"));
        }
    }

    /// Whether the bound is reached, so the files below need not be built: check before
    /// building a file's requests, and [`Self::skip`] it if so.
    pub(crate) fn is_full(&self) -> bool {
        self.full
    }

    /// Leave out a file below the bound, with a warning.
    pub(crate) fn skip(&self, path: &Path) {
        self.warn_over_bound(path, "its tools");
    }

    fn warn_over_bound(&self, path: &Path, what: &str) {
        warn_once!(
            "ignoring {what} in {}: the config files request more than {} tool versions together; \
             raise the tool_request_limit setting to allow more",
            display_path(path),
            self.limit
        );
    }
}

/// A templated tool entry's options as written and as the config that declares them renders
/// them, so a rewrite can put the template back in place of the value it rendered to.
#[derive(Debug, Clone)]
pub struct ToolOptionTemplate {
    /// The entry's version, rendered, to tell which entry a request came from.
    pub version: String,
    pub written: ToolVersionOptions,
    pub rendered: ToolVersionOptions,
}

/// What a config file declares for one tool, to tell whether another command changed it: every
/// version with its options, as far as possible as written.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDeclaration {
    /// The options in the name, as in `"http:tool[url=...]"`.
    pub name_options: Option<ToolVersionOptions>,
    pub versions: Vec<(String, Option<ToolVersionOptions>)>,
}

pub trait ConfigFile: Debug + Send + Sync {
    fn get_path(&self) -> &Path;
    /// The `cwd` and `vars` this file's templates render with, instead of those
    /// of the current directory. For a file loaded to see another directory's
    /// config. Only the first call takes effect.
    fn set_template_view(
        &self,
        _cwd: &Path,
        _vars: &IndexMap<String, String>,
        _envs: Option<&crate::env::TaskEnvironments>,
    ) {
    }
    /// The resolved `[env]` that the tool templates of a file given
    /// [`Self::set_template_view`] render with. Only the first call takes effect.
    fn set_template_env(&self, _env: &EnvResults) {}
    /// `loaded` is this file as read earlier with its includes merged in. A file read to be
    /// written has none merged, so options that came from an include find their templates
    /// there. Only the first call takes effect.
    fn set_loaded_with_includes(&self, _loaded: Arc<dyn ConfigFile>) {}
    fn provenance(&self) -> ConfigProvenance {
        ConfigProvenance::from_path(self.get_path())
    }
    fn min_version(&self) -> Option<&MinVersionSpec> {
        None
    }
    /// gets the project directory for the config
    /// if it's a global/system config, returns None
    /// files like ~/src/foo/.mise/config.toml will return ~/src/foo
    /// and ~/src/foo/.mise.config.toml will return None
    fn project_root(&self) -> Option<PathBuf> {
        let provenance = self.provenance();
        if !provenance.scope().is_project() {
            return None;
        }
        let p = provenance.path();
        match p.parent() {
            Some(dir) => match dir {
                dir if dir.starts_with(*dirs::CONFIG) => None,
                dir if dir.starts_with(*dirs::SYSTEM_CONFIG) => None,
                dir if dir == *dirs::HOME => None,
                _ => Some(config_root::config_root(p)),
            },
            None => None,
        }
    }
    fn config_root(&self) -> PathBuf {
        config_root::config_root(self.get_path())
    }
    fn plugins(&self) -> Result<HashMap<String, String>> {
        Ok(Default::default())
    }
    fn env_entries(&self) -> Result<Vec<EnvDirective>> {
        Ok(Default::default())
    }
    fn vars_entries(&self) -> Result<Vec<EnvDirective>> {
        Ok(Default::default())
    }
    fn tasks(&self) -> Vec<&Task> {
        Default::default()
    }
    fn remove_tool(&self, ba: &BackendArg) -> jdx_err::Result<()>;
    fn replace_versions(&self, ba: &BackendArg, versions: Vec<ToolRequest>) -> jdx_err::Result<()>;
    fn save(&self) -> jdx_err::Result<()>;
    fn dump(&self) -> jdx_err::Result<String>;
    fn source(&self) -> ToolSource;
    fn to_toolset(&self) -> jdx_err::Result<Toolset> {
        Ok(self.to_tool_request_set()?.into())
    }
    fn to_tool_request_set(&self) -> jdx_err::Result<ToolRequestSet>;
    /// The tools this file declares, read without rendering or resolving any,
    /// so that lockfile lookups can ask. Empty by default.
    fn declared_tool_names(&self) -> Vec<String> {
        vec![]
    }
    /// The tools with a template in their version (`node = "{{ vars.node }}"`) or
    /// options that this platform resolves, each once.
    fn templated_tool_backends(&self) -> Vec<String> {
        vec![]
    }
    /// This config's entries for `ba` that have a template in them, each rendered in this
    /// config's own context.
    fn tool_option_templates(&self, _ba: &BackendArg) -> Vec<ToolOptionTemplate> {
        vec![]
    }
    /// The text this config was parsed from, for a config that keeps it, to tell what
    /// changed in its file after it was loaded. Unlike [`Self::dump`], which reads the file
    /// when it is first asked.
    fn loaded_text(&self) -> Option<&str> {
        None
    }
    /// A hash of [`Self::loaded_text`].
    fn loaded_hash(&self) -> Option<String> {
        let text = self.loaded_text()?;
        Some(crate::install_layout::snapshots::bytes_hash_of(
            text.as_bytes(),
        ))
    }
    /// A top-level field mise does not know, so the config may not mean what mise read.
    fn unknown_field(&self) -> Option<&str> {
        None
    }
    /// What this config declares for `ba`, or `None` if it doesn't have the tool.
    fn tool_declaration(&self, ba: &BackendArg) -> Option<ToolDeclaration> {
        let requests = self.to_tool_request_set().ok()?;
        let versions = requests
            .tools
            .get(ba)?
            .iter()
            .map(|tr| (tr.version(), None));
        Some(ToolDeclaration {
            name_options: None,
            versions: versions.collect(),
        })
    }
    /// Every tool this config sets, templated or not.
    fn tool_backends(&self) -> Vec<String> {
        self.to_tool_request_set()
            .map(|set| {
                set.list_tools()
                    .iter()
                    .map(|ba| ba.short.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }
    /// [`Self::tool_backends`] without a tool whose every version is a `path:` one, which
    /// safe mode ignores in project config. These are the tools a project config asks for in
    /// safe mode.
    fn safe_mode_project_tool_backends(&self) -> Vec<String> {
        self.tool_backends()
    }
    /// Whether any tool's version or options is a template, on any platform.
    fn has_templated_tool_versions(&self) -> bool {
        !self.templated_tool_backends().is_empty()
    }
    /// Whether an entry [`Self::to_tool_request_set_of`] renders for `shorts` has a template
    /// in it, also one that is for another platform.
    fn has_templates_of(&self, _shorts: &[String]) -> bool {
        false
    }
    /// [`ConfigFile::to_tool_request_set`] without the templated versions, for a
    /// caller that has another source for them.
    fn to_tool_request_set_skipping_templated(&self) -> jdx_err::Result<ToolRequestSet> {
        self.to_tool_request_set()
    }
    /// [`ConfigFile::to_tool_request_set`] with only the entries of the tools `shorts`
    /// names, so that a template of another tool cannot fail it.
    fn to_tool_request_set_of(&self, shorts: &[String]) -> jdx_err::Result<ToolRequestSet> {
        Ok(self
            .to_tool_request_set()?
            .into_tools()
            .filter(|(ba, ..)| shorts.contains(&ba.short))
            .collect())
    }
    fn aliases(&self) -> jdx_err::Result<AliasMap> {
        Ok(Default::default())
    }
    /// The backend each `[tool_alias]` stands for, by alias name. Unlike [`Self::aliases`]
    /// it does not render version aliases, so one that fails does not hide these.
    fn backend_aliases(&self) -> IndexMap<String, String> {
        self.aliases_without_versions()
            .into_iter()
            .filter_map(|(name, alias)| Some((name, alias.backend?)))
            .collect()
    }
    /// [`Self::aliases`] with no version aliases, which are not rendered either, so one that
    /// fails does not hide the rest.
    fn aliases_without_versions(&self) -> AliasMap {
        let mut aliases = self.aliases().unwrap_or_default();
        aliases
            .values_mut()
            .for_each(|alias| alias.versions.clear());
        aliases
    }

    fn settings(&self) -> Option<&settings::SettingsPartial> {
        None
    }

    fn daemon_declarations(&self) -> IndexMap<String, crate::daemons::Declaration> {
        IndexMap::new()
    }

    fn daemon_templates(&self) -> IndexMap<String, ::toml::Table> {
        Default::default()
    }

    fn daemon_providers(&self) -> IndexMap<String, ::toml::Table> {
        Default::default()
    }
    fn daemon_settings(&self) -> Option<crate::daemons::DaemonSettings> {
        None
    }
    fn daemon_group_declarations(&self) -> IndexMap<String, crate::daemons::GroupDeclaration> {
        IndexMap::new()
    }

    fn shell_aliases(&self) -> jdx_err::Result<IndexMap<String, String>> {
        Ok(Default::default())
    }

    fn command_wrappers(&self) -> jdx_err::Result<IndexMap<String, CommandWrapper>> {
        Ok(Default::default())
    }

    /// What this file's `[completions]` says about each command.
    fn completions(&self) -> IndexMap<String, mise_config::completions::CompletionDecl> {
        Default::default()
    }

    fn task_config(&self) -> &TaskConfig {
        static DEFAULT_TASK_CONFIG: Lazy<TaskConfig> = Lazy::new(TaskConfig::default);
        &DEFAULT_TASK_CONFIG
    }

    fn tool_config(&self) -> &ToolConfig {
        static DEFAULT_TOOL_CONFIG: Lazy<ToolConfig> = Lazy::new(ToolConfig::default);
        &DEFAULT_TOOL_CONFIG
    }

    fn task_config_includes(&self) -> jdx_err::Result<Option<Vec<String>>> {
        Ok(self.task_config().includes.clone())
    }

    /// This file's `include` as written, with no template rendered.
    fn unrendered_includes(&self) -> &[String] {
        &[]
    }

    /// The remote config fragments this file's `include` names. `cwd` is the directory whose
    /// config this file is loaded for, `None` for the current one.
    fn remote_includes(&self, _cwd: Option<&Path>) -> jdx_err::Result<Vec<String>> {
        Ok(vec![])
    }

    /// A copy of this file with the fetched remote fragments (`(cache file,
    /// body)`, in include order) merged in below its own entries.
    fn with_remote_fragments(
        &self,
        _fragments: Vec<(PathBuf, String)>,
    ) -> jdx_err::Result<Option<Arc<dyn ConfigFile>>> {
        Ok(None)
    }

    /// The cache files of the fragments merged into this file.
    fn included_paths(&self) -> Vec<PathBuf> {
        vec![]
    }

    /// [`Self::included_paths`], each with the text it was merged from.
    fn included_texts(&self) -> Vec<(&Path, &str)> {
        vec![]
    }

    fn task_config_excludes(&self) -> jdx_err::Result<Option<Vec<String>>> {
        Ok(self.task_config().excludes.clone())
    }

    fn task_templates(&self) -> IndexMap<String, TaskTemplate> {
        IndexMap::new()
    }

    fn monorepo_root(&self) -> Option<bool> {
        None
    }

    fn monorepo(&self) -> Option<&MonorepoConfig> {
        None
    }

    fn redactions(&self) -> &Redactions {
        static DEFAULT_REDACTIONS: Lazy<Redactions> = Lazy::new(Redactions::default);
        &DEFAULT_REDACTIONS
    }

    fn watch_files(&self) -> Result<Vec<WatchFile>> {
        Ok(Default::default())
    }

    fn hooks(&self) -> Result<Vec<Hook>> {
        Ok(Default::default())
    }

    fn packages(&self) -> IndexMap<String, String> {
        IndexMap::new()
    }

    fn deps_config(&self) -> Result<Option<DepsConfig>> {
        Ok(None)
    }

    fn oci_config(&self) -> Option<crate::oci::OciConfig> {
        None
    }

    fn doctor_config(&self) -> crate::config::doctor::DoctorConfig {
        Default::default()
    }

    /// Render the text of a check that every report shows: its `description` and `hint`.
    /// Its commands are left for [`Self::render_doctor_command`].
    fn render_doctor_check(
        &self,
        check: &crate::config::doctor::DoctorCheck,
    ) -> Result<crate::config::doctor::DoctorCheck> {
        Ok(check.clone())
    }

    /// Render a check's `run` or `skip_if` with this file's template context. A template can
    /// run commands, so call this only once the check is due to run that command.
    fn render_doctor_command(&self, command: &str) -> Result<String> {
        Ok(command.to_string())
    }

    fn bootstrap_config(&self) -> Option<mise_config::bootstrap::BootstrapTomlConfig> {
        None
    }

    fn secrets_config(&self) -> Option<::toml::Value> {
        None
    }

    /// The skills this file's `[skills]` declares, which safe mode hides in
    /// project config.
    fn skills_config(&self) -> indexmap::IndexMap<String, mise_config::skills::SkillDecl> {
        Default::default()
    }
    /// [`Self::skills_config`] as `mise lock` reads it. Locking a skill runs
    /// nothing and links nothing an agent reads, so safe mode keeps project
    /// skills here.
    fn skills_to_lock(&self) -> indexmap::IndexMap<String, mise_config::skills::SkillDecl> {
        self.skills_config()
    }

    /// The file of the `include` that declares skill `name` for this one, which
    /// is a cached copy for a remote one. `None` where this file has the entry
    /// itself. An edit must not look for it here, as a fragment is never written.
    fn skill_include(&self, _name: &str) -> Option<&Path> {
        None
    }

    fn dotfiles_config(&self) -> Option<mise_config::dotfiles::DotfilesTomlConfig> {
        None
    }

    fn dotfile_groups_config(&self) -> Option<mise_config::dotfiles::DotfileGroupsTomlConfig> {
        None
    }

    fn history_config(&self) -> Option<mise_config::history::HistoryTomlConfig> {
        None
    }

    /// `[upgrade_prs]`, the groups `mise upgrade --pr` opens a pull request for each of.
    /// An error is about a key or value this mise does not know.
    fn upgrade_prs_config(
        &self,
    ) -> Option<jdx_err::Result<mise_config::upgrade_prs::UpgradePrsConfig>> {
        None
    }

    /// `[flake]`, the development shell this project's environment includes.
    fn flake_config(&self) -> Option<mise_config::flake::FlakeConfig> {
        None
    }
}

impl dyn ConfigFile {
    pub async fn add_runtimes(
        &self,
        config: &Arc<Config>,
        tools: &[ToolArg],
        pin: bool,
    ) -> jdx_err::Result<()> {
        // TODO: this has become a complete mess and could probably be greatly simplified
        let mut ts = self.to_toolset()?.to_owned();
        ts.resolve(config).await?;
        trace!("resolved toolset");
        let mut plugins_to_update = HashMap::new();
        for ta in tools {
            if let Some(tv) = &ta.tvr {
                plugins_to_update
                    .entry(ta.ba.clone())
                    .or_insert_with(Vec::new)
                    .push(tv);
            }
        }
        trace!("plugins to update: {plugins_to_update:?}");
        for (ba, versions) in &plugins_to_update {
            let mut tvl = ToolVersionList::new(
                ba.clone(),
                ts.source.clone().unwrap_or(ToolSource::Argument),
            );
            for tv in versions {
                tvl.requests.push((*tv).clone());
            }
            ts.versions.insert(ba.clone(), tvl);
        }
        trace!("resolving toolset 2");
        ts.resolve(config).await?;
        trace!("resolved toolset 2");
        for (ba, versions) in plugins_to_update {
            let mut new = vec![];
            for tr in versions {
                let mut tr = tr.clone();
                if pin {
                    let tv = tr.resolve(config, &Default::default()).await?;
                    if let ToolRequest::Version {
                        version: _version,
                        source,
                        lockfile_scope,
                        options,
                        backend,
                    } = tr
                    {
                        tr = ToolRequest::Version {
                            version: tv.version,
                            source,
                            lockfile_scope,
                            options,
                            backend,
                        };
                    }
                }
                new.push(tr);
            }
            trace!("replacing versions {new:?}");
            self.replace_versions(&ba, new)?;
        }
        trace!("done adding runtimes");

        Ok(())
    }

    /// this is for `mise local|global TOOL` which will display the version instead of setting it
    /// it's only valid to use a single tool in this case
    /// returns "true" if the tool was displayed which means the CLI should exit
    pub fn display_runtime(&self, runtimes: &[ToolArg]) -> jdx_err::Result<bool> {
        // in this situation we just print the current version in the config file
        if runtimes.len() == 1 && runtimes[0].tvr.is_none() {
            let fa = &runtimes[0].ba;
            let tvl = self
                .to_toolset()?
                .versions
                .get(fa)
                .ok_or_else(|| {
                    err!(
                        "no version set for {} in {}",
                        fa.to_string(),
                        display_path(self.get_path())
                    )
                })?
                .requests
                .iter()
                .map(|tvr| tvr.version())
                .collect::<Vec<_>>();
            miseprintln!("{}", tvl.join(" "));
            return Ok(true);
        }
        // check for something like `mise local node python@latest` which is invalid
        if runtimes.iter().any(|r| r.tvr.is_none()) {
            return Err(err!(
                "invalid input, specify a version for each tool. Or just specify one tool to print the current version"
            ));
        }
        Ok(false)
    }
}

/// Starts a new, empty config for `path` without reading it. Nothing is written until the
/// config is saved, so a preview of a new config uses this even where `path` is a dangling
/// link that [`parse_or_init`] refuses.
pub async fn init(path: &Path) -> Result<Arc<dyn ConfigFile>> {
    let settings = IdiomaticVersionFileSettings::current();
    let detection = detect_config_file_with_settings(path, &settings).await;
    match detection {
        ConfigFileDetection::Recognized(ConfigFileType::MiseToml) => {
            Ok(Arc::new(MiseToml::init(path)))
        }
        ConfigFileDetection::Recognized(ConfigFileType::ToolVersions) => {
            Ok(Arc::new(ToolVersions::init(path)))
        }
        ConfigFileDetection::Recognized(ConfigFileType::IdiomaticVersion(backends)) => Ok(
            Arc::new(IdiomaticVersionFile::parse(path.to_path_buf(), backends).await?),
        ),
        detection => Err(detection_error(path, detection)),
    }
}

pub async fn parse_or_init(path: &Path) -> jdx_err::Result<Arc<dyn ConfigFile>> {
    let path = if path.is_dir() {
        path.join(&*env::MISE_DEFAULT_CONFIG_FILENAME)
    } else {
        path.into()
    };
    // A dangling link is not a missing config: starting a new one would create the file the
    // link names, wherever that is. The write checks where a link leads before it follows one.
    if !path.exists() && path.is_symlink() {
        symlink_check_before_write(&path)?;
    }
    let cf = match path.exists() {
        true => parse(&path).await?,
        false => init(&path).await?,
    };
    Ok(cf)
}

/// Refuse a path mise would not read back as a TOML config.
///
/// [`parse_or_init`] gives this check to every caller that goes through a [`ConfigFile`]. Callers
/// that write TOML directly — `mise set` builds a `MiseToml` itself — bypassed it and would happily
/// create a file that config detection then refuses to recognize, or write TOML into a name mise
/// reads as `.tool-versions`. One definition of "a path mise can write TOML to", rather than two
/// that drift apart.
pub async fn ensure_writable_as_toml(path: &Path) -> jdx_err::Result<()> {
    let settings = IdiomaticVersionFileSettings::current();
    match detect_config_file_with_settings(path, &settings).await {
        ConfigFileDetection::Recognized(ConfigFileType::MiseToml) => Ok(()),
        ConfigFileDetection::Recognized(ConfigFileType::ToolVersions) => Err(err!(
            "cannot write TOML to {}: mise reads that name as a .tool-versions file",
            display_path(path)
        )),
        ConfigFileDetection::Recognized(ConfigFileType::IdiomaticVersion(_))
        | ConfigFileDetection::DisabledIdiomatic => Err(idiomatic_version_file_write_error(path)),
        detection => Err(detection_error(path, detection)),
    }
}

/// Lock a config file for a read-modify-write operation, then read its latest contents.
///
/// Callers must keep the returned lock alive until after [`ConfigFile::save`]. Acquiring the
/// lock before re-reading is what prevents two mise processes from both modifying the same stale
/// snapshot and silently overwriting one another's changes.
pub async fn lock_and_parse_or_init(
    path: &Path,
) -> jdx_err::Result<(fslock::LockFile, Arc<dyn ConfigFile>)> {
    lock_and_parse_or_init_with_callback(path, |path| {
        debug!("waiting for config lock on {}", display_path(path));
    })
    .await
}

async fn lock_and_parse_or_init_with_callback<F>(
    path: &Path,
    on_locked: F,
) -> jdx_err::Result<(fslock::LockFile, Arc<dyn ConfigFile>)>
where
    F: Fn(&Path) + 'static,
{
    let lock = crate::lock_file::LockFile::new(&edit_lock_target(path)?)
        .with_callback(on_locked)
        .lock()?;
    let cf = parse_or_init(path).await?;
    Ok((lock, cf))
}

/// [`lock_and_parse_or_init`] for a config that was there before, so one that cannot be read any
/// more is an error.
pub async fn lock_and_parse(path: &Path) -> Result<(fslock::LockFile, Arc<dyn ConfigFile>)> {
    let lock = lock_for_edit(path)?;
    Ok((lock, parse(path).await?))
}

/// The lock of [`lock_and_parse_or_init`], for a command that reads the config in its own way.
/// It has to read the file after this, and hold the lock until it has written it.
pub fn lock_for_edit(path: &Path) -> Result<fslock::LockFile> {
    Ok(lock_all_for_edit([path])?.remove(0))
}

/// [`lock_for_edit`] for a command that edits several files. The locks are taken in the order
/// `mise lock` takes them, and once for files that are links to the same one.
pub fn lock_all_for_edit(
    paths: impl IntoIterator<Item = impl AsRef<Path>>,
) -> Result<Vec<fslock::LockFile>> {
    lock_all_with_lockfiles(paths, BTreeSet::new())
}

/// Like [`lock_all_for_edit`], and takes the locks on `lockfiles` in the same order. These are
/// [`PublicationTargets::lock_paths`](crate::lockfile::transaction::PublicationTargets::lock_paths)
/// and stay as they are: unlike a config, a lockfile that is a link to a missing file is replaced
/// itself.
pub fn lock_all_with_lockfiles(
    configs: impl IntoIterator<Item = impl AsRef<Path>>,
    lockfiles: BTreeSet<PathBuf>,
) -> Result<Vec<fslock::LockFile>> {
    let mut targets = lockfiles;
    for path in configs {
        targets.insert(edit_lock_target(path.as_ref())?);
    }
    targets
        .iter()
        .map(|target| {
            crate::lock_file::LockFile::new(target)
                .with_callback(|l| debug!("waiting for config lock on {}", display_path(l)))
                .lock()
        })
        .collect()
}

/// The file a lock on the config at `path` stands for: the one the atomic writer replaces, so a
/// symlink and its real path cannot produce independent lock identities for the same config file.
fn edit_lock_target(path: &Path) -> Result<PathBuf> {
    file::atomic_write_target(&std::path::absolute(path)?)
}

pub async fn parse(path: &Path) -> Result<Arc<dyn ConfigFile>> {
    let settings = IdiomaticVersionFileSettings::current();
    if let Ok(current_settings) = Settings::try_get()
        && current_settings.paranoid.config()
    {
        trust_check(path)?;
    }
    let detection = detect_config_file_with_settings(path, &settings).await;
    parse_detected(path, detection).await
}

/// Parse a file from a previously computed detection result without repeating discovery.
/// Callers are responsible for applying the appropriate trust policy first.
pub(super) async fn parse_detected(
    path: &Path,
    detection: ConfigFileDetection,
) -> Result<Arc<dyn ConfigFile>> {
    match detection {
        ConfigFileDetection::Recognized(ConfigFileType::MiseToml) => {
            Ok(Arc::new(MiseToml::from_file(path)?))
        }
        ConfigFileDetection::Recognized(ConfigFileType::ToolVersions) => {
            Ok(Arc::new(ToolVersions::from_file(path)?))
        }
        ConfigFileDetection::Recognized(ConfigFileType::IdiomaticVersion(backends)) => Ok(
            Arc::new(IdiomaticVersionFile::parse(path.to_path_buf(), backends).await?),
        ),
        detection => Err(detection_error(path, detection)),
    }
}

/// Whether a tool version string only takes effect once the config is trusted, whichever tool
/// it is for. A config is checked with [`tool_version_requires_trust`], which knows the tool.
///
/// A `path:<dir>` version names a directory that is already on disk, so it needs
/// no install step: its `bin` is put on PATH as soon as the config loads, which
/// would let an untrusted repository shadow any command.
///
/// A `ref:` or `rev:` version (or `ref-`/`rev-`, which `ToolRequest` reads the same way) names
/// any commit the tool's repository serves, and forges serve commits nobody published there:
/// a pull request's head (`refs/pull/1/head`) or, on GitHub, a fork's commit by its id. A
/// shim or the not-found handler builds such a version from source when another version of
/// the tool is installed. `tag:` and `branch:` only name what the repository's maintainers
/// pushed, as a plain version names what they released.
pub fn version_requires_trust(version: &str) -> bool {
    is_path_version(version) || matches!(version.split_once([':', '-']), Some(("ref" | "rev", _)))
}

/// Whether `version` of the tool a config calls `tool` only takes effect once the config is
/// trusted: for any tool (see [`version_requires_trust`]), or because this tool is installed
/// from a git repository, where a version without a prefix is a git ref as well and can name
/// the same commits as a `ref:` one.
pub fn tool_version_requires_trust(tool: &str, version: &str) -> bool {
    version_requires_trust(version)
        || crate::backend::git_refs::names_unpublished_commit(tool, version)
}

/// Whether a tool version is a `path:` version, which safe mode ignores in project config.
pub(crate) fn is_path_version(version: &str) -> bool {
    version.starts_with("path:")
}

/// Whether a `[tools]` key only takes effect once the config is trusted.
///
/// Inline options (`tool[postinstall=...]`) can run code or redirect a backend.
/// An `spm:` package named by the URL of a self-hosted forge makes mise derive
/// that host's API from the name and send it the user's forge token, as an
/// `api_url` option would. An `npm:` tarball or `npm:`/`pipx:` git source on a
/// host other than a public forge gets the user's netrc and git
/// credential-helper logins for that host when mise or git fetches it. An `npm:` git source
/// can name a commit nobody published after its `#`, as a version can.
///
/// The key is checked as `BackendArg` reads it, after `unalias_backend` drops
/// leading `core:` prefixes, so `core:spm:<url>` is the same `spm:` key.
pub fn tool_key_requires_trust(tool: &str) -> bool {
    let tool = crate::backend::unalias_backend(tool.trim());
    tool.contains('[')
        || crate::backend::spm::tool_key_selects_api_host(&tool)
        || crate::backend::url_logins::tool_key_login_url(&tool).is_some()
        || crate::backend::git_refs::key_names_unpublished_commit(&tool)
}

/// Whether a detected config requires trust before tracked loading may parse it.
pub(super) async fn detection_requires_trust(path: &Path, detection: &ConfigFileDetection) -> bool {
    if Settings::safe_mode() {
        return false;
    }
    if Settings::try_get().is_ok_and(|settings| settings.paranoid.config()) {
        return true;
    }
    match detection {
        ConfigFileDetection::Recognized(ConfigFileType::MiseToml) => {
            !MiseToml::path_is_trust_exempt(path)
        }
        ConfigFileDetection::Recognized(ConfigFileType::ToolVersions) => {
            ToolVersions::path_requires_trust(path)
        }
        ConfigFileDetection::Recognized(ConfigFileType::IdiomaticVersion(backends)) => {
            IdiomaticVersionFile::path_requires_trust(path, backends).await
        }
        ConfigFileDetection::DisabledIdiomatic
        | ConfigFileDetection::Unknown
        | ConfigFileDetection::DiscoveryFailed(_) => false,
    }
}

/// Whether the untrusted trust root `root` is one that trusting would change nothing about: it
/// only picks tools, in files that load without trust. `paths` are the config files mise finds,
/// global and system ones aside.
///
/// This deliberately answers for less than what loads without trust. Tasks, task directories,
/// `task_config` and dotenv files each have trust rules of their own, so where one is present
/// nothing is claimed. Nor for what the user ignored, which stays unloaded until trusted, or in
/// safe mode, which loads without trust by leaving things out.
pub async fn root_loads_without_trust(root: &Path, paths: &[PathBuf]) -> bool {
    let current = Settings::get();
    // Paranoid `config` needs trust for every file, so none is read to decide this. Paranoid
    // `env_files` holds back a dotenv file that `env_file` finds until it is approved.
    if Settings::safe_mode()
        || current.paranoid.config()
        || is_ignored(root)
        || (current.paranoid.env_files() && current.env_file.is_some())
    {
        return false;
    }
    let settings = IdiomaticVersionFileSettings::current();
    let mut projects = IndexSet::from([root.to_path_buf()]);
    for path in paths {
        let trust_root = config_trust_root(path);
        if trust_root != root {
            // Another config can name task directories that load here, from a trust root
            // that need not contain this one, such as a parent's `.config/mise`.
            if may_set_task_config(path, &settings).await {
                return false;
            }
            continue;
        }
        if is_ignored(path) || project_is_ignored(path) {
            return false;
        }
        // A nested root such as `.config/mise` shares its project's task directories.
        projects.extend(config_root::nested_root_project(path));
        let detection = detect_config_file_with_settings(path, &settings).await;
        let only_tools = match detection {
            ConfigFileDetection::Recognized(ConfigFileType::MiseToml) => sets_only_tools(path),
            ConfigFileDetection::Recognized(_) => true,
            _ => false,
        };
        if !only_tools || detection_requires_trust(path, &detection).await {
            return false;
        }
    }
    !projects.iter().any(|dir| config::has_default_task_dir(dir))
}

fn read_toml_table(path: &Path) -> Option<toml::Table> {
    toml::from_str(&file::read_config_to_string(path).ok()?).ok()
}

fn sets_only_tools(path: &Path) -> bool {
    read_toml_table(path).is_some_and(|table| {
        table
            .keys()
            .all(|key| matches!(key.as_str(), "tools" | "min_version"))
    })
}

async fn may_set_task_config(path: &Path, settings: &IdiomaticVersionFileSettings) -> bool {
    // by kind, since an overridden config filename need not end in `.toml`
    matches!(
        detect_config_file_with_settings(path, settings).await,
        ConfigFileDetection::Recognized(ConfigFileType::MiseToml)
    ) && read_toml_table(path).is_none_or(|table| table.contains_key("task_config"))
}

/// The trust root `mise trust` and `mise untrust` act on for a path the user named.
///
/// With `env_files` on and `config` off, an env file is its own root so that approving it is
/// bound to its content while config files keep the normal trust root.
pub fn trust_root_for_cli(path: &Path) -> PathBuf {
    if settings::is_loaded() {
        let paranoid = &Settings::get().paranoid;
        if paranoid.env_files() && !paranoid.config() && !looks_like_config_file(path) {
            return path.to_path_buf();
        }
    }
    config_trust_root(path)
}

/// Whether a path the user names is a mise config file, as opposed to an env file or a script.
///
/// Only mise's own config names, global config and the names the user's environment sets
/// count. The names in effect also hold the overrides a project `.miserc.toml` sets without
/// trust, and one that lists `.env` would turn an approval of that file into trust of the whole
/// project. A project also picks the names of its env files, so a name that merely looks like a
/// config (`config.toml`, `secrets.mise.toml`, `x.tool-versions`) does not count either.
///
/// Global config counts where it is, not through a project file that links to it: such a file is
/// named by the project, and as config its trust root would be global config's, the home
/// directory, so approving it would trust every project config there.
fn looks_like_config_file(path: &Path) -> bool {
    path.is_dir()
        || path.file_name().and_then(|name| name.to_str()).is_none()
        || (config::is_global_config(path) && !config::is_project_link_to_global_config(path))
        || config::has_own_config_filename(path)
}

/// The project directory `path` belongs to, whatever paranoid mode makes its trust root: the
/// project a link inside it leads from, or that holds the nested root it is in, else its config
/// root.
pub fn config_project(path: &Path) -> PathBuf {
    config_root::linked_project(path)
        .or_else(|| config_root::nested_root_project(path))
        .unwrap_or_else(|| config_root::config_root(path))
}

/// The paths of the project at `project` with a trust record that approves them as config,
/// whether or not they are still on disk. In paranoid mode each config is its own trust root, so
/// these are the files the user approved there, a config that another branch brings back
/// included. Env file approvals are not trust in a config and are left out.
///
/// A record belongs to the project its own path names, not the one a link now at that path
/// leads to: a config replaced by a link to global config keeps its record in the project, so
/// that record goes with the project's and the file asks again if it comes back. Global config
/// itself, such as a dotfiles checkout the global config dir links to, is left out, also a file
/// there for an environment that is not selected.
pub fn trusted_configs_of_project(project: &Path) -> Vec<PathBuf> {
    let project = record_identity(project);
    // A revision can reappear after an update or a change of branch.
    // Its approval must not outlive an untrust of its owning project.
    let storage = config::conf_d::project_storage(dunce::simplified(&project));
    let snapshots = if storage.is_dir() && !storage.is_symlink() {
        trusted_paths_below(&storage)
    } else {
        vec![]
    };
    trusted_paths_below(&project)
        .into_iter()
        .filter(|path| {
            config_root::project_by_name(path) == project
                && !(config::is_global_config(path)
                    && !config::is_project_link_to_global_config(path))
                && !config::is_global_config_for_any_env(path)
        })
        .chain(snapshots)
        .filter(|path| !TrustRecord::find(path).is_env_file_approval())
        .collect()
}

pub fn config_trust_root(path: &Path) -> PathBuf {
    if settings::is_loaded() && Settings::get().paranoid.config() {
        path.to_path_buf()
    } else {
        config_root::linked_project(path)
            .or_else(|| config::conf_d::project(path))
            .unwrap_or_else(|| config_root::config_root(path))
    }
}

/// Whether the file or its trust root has been trusted.
///
/// Unlike a passing [`trust_check`], this is false for files that merely do
/// not *need* trust (e.g. safe configs loaded without it).
///
/// A config reached through a symlink inside its project is judged by that project alone:
/// trust in what the link leads to, another project or a file approved by content, is not trust
/// in the project that holds the link.
///
/// A nested root of an ignored project is ignored with it, as config discovery leaves it out
/// ([`project_is_ignored`]), so the trust its own directory has, from a trusted monorepo root
/// above it or from CI, does not count. `trusted_config_paths` still does.
pub fn is_path_trusted(path: &Path) -> bool {
    is_trusted_given_link(path, config_root::linked_project(path))
}

/// Whether trust in the config at `path` also covers what else its project holds: task files,
/// the files a config names, and a virtualenv or other directory in it.
///
/// That takes trust in the config's root. A file can also be trusted by itself, as the one
/// `mise set` writes is (see [`trust_after_write`]). That decides about the file alone: it loads
/// as trusted and speaks for nothing beside it.
pub fn vouches_for_project(path: &Path) -> bool {
    is_path_trusted(path)
        && (config::is_global_config(path)
            || is_trusted(&config_trust_root(path))
            || is_trusted_via_config_paths(path))
}

/// [`is_path_trusted`] for `path`, a file the caller knows is a script, such as the one a task
/// runs, which [`config_root::linked_project_of_script`] judges whatever its name.
pub fn is_script_trusted(path: &Path) -> bool {
    is_trusted_given_link(path, config_root::linked_project_of_script(path))
}

/// [`is_path_trusted`] once `linked`, the project a link inside it leads `path` out of, is known.
fn is_trusted_given_link(path: &Path, linked: Option<PathBuf>) -> bool {
    if let Some(project) = linked {
        return is_trusted(&project);
    }
    if project_is_ignored(path) && !is_trusted_via_config_paths(path) {
        return false;
    }
    is_trusted(&config_trust_root(path)) || is_trusted(path)
}

/// Whether mise may put a directory that lives in the project at `dir` first on PATH, such as
/// the `bin` of a virtualenv there. Its files then run in place of system commands, which is
/// what `_.python.venv` and `_.path` in that project's own config need trust for.
///
/// True when a loaded config file rooted at `dir` is trusted, or, outside paranoid mode, when
/// `dir` itself is (`mise trust <dir>`). A trust record of a parent directory does not count: a
/// clone below a trusted project is not that project. What already trusts every config file
/// below a directory, a `trusted_config_paths` entry or a trusted monorepo root, does count,
/// through [`is_trusted`]: the project's own config could then put its files on PATH anyway.
/// A project file linked to global config does not lend it global config's trust. Safe mode
/// trusts no project, so this is false there.
pub fn is_project_dir_trusted(config: &Config, dir: &Path) -> bool {
    if Settings::safe_mode() {
        return false;
    }
    let trusted_config_here = config.config_files.iter().any(|(path, cf)| {
        cf.project_root().as_deref() == Some(dir)
            && !config::is_project_link_to_global_config(path)
            && vouches_for_project(path)
    });
    trusted_config_here || (!Settings::get().paranoid.config() && is_trusted(dir))
}

/// What to run so that [`is_project_dir_trusted`] accepts `dir`, for a warning that names it.
pub fn project_dir_trust_hint(dir: &Path) -> String {
    let shown = display_path(dir);
    if Settings::get().paranoid.config() {
        return format!("trust a mise config file in {shown} with `mise trust <file>`");
    }
    // Another name is quoted for the user's shell.
    if is_plain_in_shells(&shown, cfg!(windows)) {
        return format!("run `mise trust {shown}`");
    }
    match typed_consent::shell_path_argument(dir) {
        Some(quoted) => format!("run `mise trust {quoted}`"),
        None => "run `mise trust .` in that folder".into(),
    }
}

/// Whether no shell reads anything into `path`. A backslash is only a separator on Windows.
fn is_plain_in_shells(path: &str, windows: bool) -> bool {
    (path.chars())
        .all(|c| c.is_alphanumeric() || "/:._-~+@%,".contains(c) || (windows && c == '\\'))
}

static IMPLICITLY_TRUST_ACTIVE_CONFIG: AtomicBool = AtomicBool::new(false);

/// Set when the first word of the command line was taken for a task name, as in `mise build`.
static TASK_SHORTHAND: AtomicBool = AtomicBool::new(false);

/// The roots this command trusted without asking, because it implied trust, each as its record
/// holds it, so taking the trust back does not follow a link put at the path since.
static IMPLICIT_GRANTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

pub fn set_task_shorthand(shorthand: bool) {
    TASK_SHORTHAND.store(shorthand, Ordering::Relaxed);
}

/// Keeps the trust a task shorthand implied: the word named a task, or a command to run.
pub fn confirm_task_shorthand() {
    TASK_SHORTHAND.store(false, Ordering::Relaxed);
}

/// Takes back, when dropped, the trust a task shorthand implied, unless
/// [`confirm_task_shorthand`] was called: the word named no task, as with a mistyped command, or
/// mise failed before it could tell. Trust from before the command stays.
#[must_use]
pub struct ShorthandTrustGuard;

impl Drop for ShorthandTrustGuard {
    fn drop(&mut self) {
        revoke_shorthand_trust();
    }
}

fn revoke_shorthand_trust() {
    if !TASK_SHORTHAND.load(Ordering::Relaxed) {
        return;
    }
    for root in std::mem::take(&mut *IMPLICIT_GRANTS.lock().unwrap()) {
        if let Err(err) = untrust_recorded(&root) {
            warn!("could not untrust {}: {err:#}", display_path(&root));
        }
    }
}

/// Set while `mise trust` resolves the env to find files that need trust. Loading an untrusted
/// config there would run its templates just to look for files. With this set, an untrusted
/// config is skipped like it is for `hook-env`, and nothing prompts.
static STRICT_TRUST: AtomicBool = AtomicBool::new(false);

/// Env files and scripts that paranoid mode skipped as untrusted, with the config that named
/// each. A file the `env_file` setting names has no config.
static UNTRUSTED_ENV_FILES: Mutex<Vec<(PathBuf, Option<PathBuf>)>> = Mutex::new(Vec::new());

/// The mise.toml files this process wrote, such as the one `mise use` or
/// `mise unuse` edited. The lockfiles regenerated after an install include
/// theirs, wherever they live. Each with what was written, until
/// [forget_saved_texts].
static SAVED_CONFIGS: Mutex<Vec<(PathBuf, Option<String>)>> = Mutex::new(Vec::new());

/// Writes `contents` to the mise.toml at `path`, for a caller that holds its lock.
pub(crate) fn save_mise_toml(path: &Path, contents: &str) -> Result<()> {
    symlink_check_before_write(path)?;
    trust_check_before_write(path)?;
    // The trust prompt can wait on the user while the checkout changes, so where the file
    // leads is checked again, and the write goes to the destination that passed.
    let destination = checked_write_destination(path)?;
    if let Some(parent) = destination.parent() {
        file::create_dir_all(parent)?;
    }
    let trusted_before = trusted_before_write(path, &destination);
    file::write_atomic(&destination, contents)?;
    note_saved(path, contents);
    trust_after_write(trusted_before, contents)
}

/// Writes `contents` to the task script or included TOML file of tasks at `path`, for a caller
/// that holds its lock. The file keeps its mode, and gets no trust it did not have: only a
/// record of its old content, as paranoid mode keeps, is renewed.
pub(crate) fn save_task_file(path: &Path, contents: &str) -> Result<()> {
    let destination = checked_write_destination(path)?;
    let trusted_before = (Settings::get().paranoid.config() && is_path_trusted(path))
        .then(|| trusted_before_write(path, &destination));
    file::write_atomic(&destination, contents)?;
    match trusted_before {
        Some(before) => trust_after_write(before, contents),
        None => Ok(()),
    }
}

fn note_saved(path: &Path, contents: &str) {
    let saved = (path.to_path_buf(), Some(contents.to_string()));
    SAVED_CONFIGS.lock().unwrap().push(saved);
}

/// The mise.toml files this process has written so far.
pub fn saved_configs() -> Vec<PathBuf> {
    let saved = SAVED_CONFIGS.lock().unwrap();
    saved.iter().map(|(path, _)| path.clone()).collect()
}

/// What this process last wrote to the mise.toml file at `path`, if it did.
pub(crate) fn last_saved(path: &Path) -> Option<String> {
    let saved = SAVED_CONFIGS.lock().unwrap();
    let (_, contents) = saved.iter().rfind(|(saved, _)| saved == path)?;
    contents.clone()
}

/// For when this process put its files back as they were before it wrote them.
pub(crate) fn forget_saved_texts() {
    for (_, contents) in SAVED_CONFIGS.lock().unwrap().iter_mut() {
        *contents = None;
    }
}

/// Makes untrusted config skip instead of load or prompt, even for `mise trust`.
pub fn require_strict_trust() {
    STRICT_TRUST.store(true, Ordering::Relaxed);
}

/// The env files and scripts skipped as untrusted so far, each with the config that named it.
pub fn untrusted_env_files() -> Vec<(PathBuf, Option<PathBuf>)> {
    UNTRUSTED_ENV_FILES.lock().unwrap().clone()
}

/// Set on a `mise` that acts for someone other than the user who typed it,
/// such as the children the MCP server starts. Such a process trusts nothing
/// on its own: not the config its command would implicitly trust, and not on
/// a `yes` setting. Untrusted config fails with [`UntrustedConfig`] instead,
/// and so do the task files a typed `mise run` would be the consent to run.
/// The variable is inherited, so a `mise` a task starts follows it too.
/// The value `agent` also disables automatic CI trust. Preserve it when
/// setting the marker on a child that always needs explicit trust.
pub const REQUIRE_EXPLICIT_TRUST_ENV: &str = "__MISE_REQUIRE_EXPLICIT_TRUST";

static REQUIRE_EXPLICIT_TRUST: Lazy<bool> =
    Lazy::new(|| std::env::var_os(REQUIRE_EXPLICIT_TRUST_ENV).is_some_and(|v| !v.is_empty()));

/// Agent lookups and the MCP server require prior trust even on a CI runner.
/// Other callers such as `run --at` keep their existing CI trust policy.
pub fn requires_agent_trust() -> bool {
    static AGENT: Lazy<bool> =
        Lazy::new(|| std::env::var_os(REQUIRE_EXPLICIT_TRUST_ENV).is_some_and(|v| v == "agent"));
    *AGENT
}

/// A child must keep the stricter policy when its caller acts for an agent.
pub fn child_trust_marker() -> &'static str {
    if requires_agent_trust() { "agent" } else { "1" }
}

/// Whether this process trusts nothing on its own. See [`REQUIRE_EXPLICIT_TRUST_ENV`].
pub fn requires_explicit_trust() -> bool {
    *REQUIRE_EXPLICIT_TRUST
}

pub fn set_implicitly_trust_active_config(enabled: bool) {
    IMPLICITLY_TRUST_ACTIVE_CONFIG.store(enabled, Ordering::Relaxed);
}

fn implicitly_trusts_active_config() -> bool {
    IMPLICITLY_TRUST_ACTIVE_CONFIG.load(Ordering::Relaxed) && !*REQUIRE_EXPLICIT_TRUST
}

pub fn trust_active_config() -> Result<()> {
    if !implicitly_trusts_active_config() {
        return Ok(());
    }
    let Ok(settings) = Settings::try_get() else {
        return Ok(());
    };
    if settings.paranoid.config() || Settings::safe_mode() {
        return Ok(());
    }
    let mut newly_trusted = false;
    for path in config::load_config_paths(&config::DEFAULT_CONFIG_FILENAMES, false) {
        if config::is_global_config(&path) {
            continue;
        }
        let config_root = config_trust_root(&path);
        if !implicit_trust_may_record(&path, &config_root) {
            continue;
        }
        if !is_trusted(&config_root) {
            trust(&config_root)?;
            granted_by_this_command(&config_root);
            IMPLICIT_GRANTS
                .lock()
                .unwrap()
                .push(record_identity(&config_root));
            newly_trusted = true;
        }
    }
    // The settings snapshot was built before this config was trusted, so it left out the
    // project's `[settings]`.
    if newly_trusted {
        Settings::reload()?;
    }
    Ok(())
}

/// Trusts a config root. The settings snapshot was built without the project's
/// `[settings]` while it was untrusted, so rebuild it to pick them up.
fn trust_and_reload_settings(config_root: &Path) -> jdx_err::Result<()> {
    let was_trusted = is_trusted(config_root);
    trust(config_root)?;
    if !was_trusted {
        granted_by_this_command(config_root);
    }
    if !was_trusted && settings::is_loaded() {
        Settings::reload()?;
    }
    Ok(())
}

/// The config roots this process trusted that were not trusted when it started, resolved.
static GRANTED_BY_THIS_COMMAND: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

fn resolved_root(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Notes that this process trusted `config_root`. Every way a command grants trust on its own
/// comes through here: a command that implies trust, one typed on a terminal, a yes to the
/// prompt, and the `yes` setting.
fn granted_by_this_command(config_root: &Path) {
    granted_resolved_root(resolved_root(config_root));
}

/// [`granted_by_this_command`] for `root`, resolved already, which is not resolved again.
fn granted_resolved_root(root: PathBuf) {
    GRANTED_BY_THIS_COMMAND
        .lock()
        .unwrap()
        .get_or_insert_with(HashSet::new)
        .insert(root);
}

/// Whether this process trusted `config_root`, rather than finding it trusted when it started.
/// A root below a monorepo root that this process trusted counts too: the monorepo root's
/// marker trusts it, so it needs no record of its own, and its trust came from this command
/// just the same. Such a root counts even when it was also trusted on its own before, as the
/// monorepo root's trust would hide that.
fn trusted_by_this_command(config_root: &Path) -> bool {
    let granted = GRANTED_BY_THIS_COMMAND.lock().unwrap();
    let Some(roots) = granted.as_ref() else {
        return false;
    };
    let root = resolved_root(config_root);
    roots.contains(&root)
        || root
            .ancestors()
            .skip(1)
            .any(|dir| roots.contains(dir) && has_monorepo_marker(dir))
}

/// Whether a command that implies trust may record it for `path`. An ignore always wins: the user
/// refused that config, and trust implied by a command neither overrides nor removes the refusal,
/// even where something else (a trusted monorepo root, a file record) already trusts the file.
///
/// Nor may it for a path whose `..` goes up from a link, which [`trust_check`] refuses whatever
/// is trusted: its root is the project above the link, and recording it would let the
/// project's other config load unasked.
fn implicit_trust_may_record(path: &Path, config_root: &Path) -> bool {
    refuse_config_through_parent_dir_out_of_link(path).is_ok()
        && !is_ignored(config_root)
        && !is_ignored(path)
        && !project_is_ignored(path)
}

/// Whether `path` sits in a config root nested in a project (a conf.d folder, `.config/mise`)
/// whose project is ignored. Ignoring a project ignores those roots too, including one that
/// arrives after the ignore.
pub fn project_is_ignored(path: &Path) -> bool {
    config_root::nested_root_project(path).is_some_and(|project| is_ignored(&project))
}

/// [`trust_and_reload_settings`] that takes the record back when the reload fails on the
/// project's own `[settings]`. Every later command would fail on that setting at startup,
/// `mise untrust` too, so a record left behind could not be removed with mise.
fn trust_and_reload_settings_or_roll_back(config_root: &Path) -> jdx_err::Result<()> {
    let was_trusted = is_trusted(config_root);
    trust(config_root)?;
    if !was_trusted {
        granted_by_this_command(config_root);
    }
    if !was_trusted
        && settings::is_loaded()
        && let Err(err) = Settings::reload()
    {
        untrust(config_root)?;
        if let Ok(canonical) = config_root.canonicalize() {
            IS_TRUSTED.lock().unwrap().remove(&canonical);
        }
        return Err(err);
    }
    Ok(())
}

static NEW_TRUST_REFUSED: AtomicUsize = AtomicUsize::new(0);

/// See [`refuse_new_trust`].
pub struct NewTrustRefused(());

impl Drop for NewTrustRefused {
    fn drop(&mut self) {
        NEW_TRUST_REFUSED.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Until the returned guard is dropped, nothing is trusted and nothing is asked: a file that
/// is not trusted already fails to load. For work on another project that nobody ran a
/// command in, such as generating its lockfile, where neither the command typed nor a `yes`
/// setting speaks for that project.
pub fn refuse_new_trust() -> NewTrustRefused {
    NEW_TRUST_REFUSED.fetch_add(1, Ordering::Relaxed);
    NewTrustRefused(())
}

fn new_trust_refused() -> bool {
    NEW_TRUST_REFUSED.load(Ordering::Relaxed) > 0
}

/// Checks whether a config may load, prompting for trust when appropriate.
/// Automatic yes decisions cannot grant trust in paranoid mode.
pub fn trust_check(path: &Path) -> jdx_err::Result<()> {
    trust_check_unless(path, is_path_trusted)
}

/// [`trust_check`] for a use of config `path` that reaches beyond the file itself, such as
/// rendering a task file it names: it asks unless the config [`vouches_for_project`].
pub(crate) fn trust_check_project(path: &Path) -> jdx_err::Result<()> {
    trust_check_unless(path, vouches_for_project)
}

fn trust_check_unless(path: &Path, decided: fn(&Path) -> bool) -> jdx_err::Result<()> {
    // In safe mode, config is inert (no code execution, no env injection — see
    // MISE_SAFE / the `safe` setting), so loading an untrusted config is
    // harmless and no trust is required. `safe` is global-only, so a project
    // config cannot disable it for itself.
    if Settings::safe_mode() {
        return Ok(());
    }
    // Before any trust is consulted or implied: no trust approves such a path.
    refuse_config_through_parent_dir_out_of_link(path)?;
    // Commands that execute project-defined behavior are an explicit signal
    // to trust their active config in normal mode. Persist the decision here
    // so unsafe config can load before the command starts; safe config is
    // persisted by `trust_active_config` after settings initialization.
    // Global config is trusted without a record; its root is the home directory,
    // so a record would trust a project in `~` and clear an ignore for it.
    if implicitly_trusts_active_config()
        && !new_trust_refused()
        && !config::is_global_config(path)
        && !*mise_util::env::IS_CI
        && Settings::try_get().is_ok_and(|settings| !settings.paranoid.config())
    {
        let config_root = config_trust_root(path);
        if implicit_trust_may_record(path, &config_root) {
            if !is_trusted(&config_root) {
                IMPLICIT_GRANTS
                    .lock()
                    .unwrap()
                    .push(record_identity(&config_root));
            }
            trust_and_reload_settings(&config_root)?;
            return Ok(());
        }
    }
    static MUTEX: Mutex<()> = Mutex::new(());
    let _lock = MUTEX.lock().unwrap(); // Prevent multiple checks at once so we don't prompt multiple times for the same path
    let config_root = config_trust_root(path);
    let default_cmd = String::new();
    let args = env::ARGS.read().unwrap();
    // A shim's arguments belong to the tool it stands for, not to mise.
    let cmd = if *env::IS_RUNNING_AS_SHIM {
        default_cmd.as_str()
    } else {
        args.get(1).unwrap_or(&default_cmd).as_str()
    };
    let strict = STRICT_TRUST.load(Ordering::Relaxed);
    // No command is exempt: `mise trust` decides about config without loading it, and the
    // word `trust` in argv says nothing about who is asking (`docker trust …` through a shim).
    if decided(path) || mise_util::testing::in_tests() {
        return Ok(());
    }
    if *REQUIRE_EXPLICIT_TRUST || new_trust_refused() {
        Err(UntrustedConfig(path.into(), Untrusted::NotTrusted))?
    }
    ensure_trust_can_approve(path)?;
    // The prompt hook neither asks nor trusts. The parsed command catches `mise -q hook-env`;
    // argv[1] covers config loaded before the command line is parsed. A mise the shell runs
    // for its own integration, such as the `mise tasks --usage` that completion starts under
    // `run`, or the command-not-found handler, runs unasked too, for a line nobody has
    // entered: there is nobody to prompt, and neither a `--yes` on that line nor the `yes`
    // setting is a decision to trust.
    let prompt_hook = cmd == "hook-env" || typed_consent::is_prompt_hook();
    if !prompt_hook
        && !typed_consent::run_for_shell_integration()
        && !strict
        && !is_ignored(&config_root)
        && !is_ignored(path)
    {
        // A typed command implies trust like the commands above, so an ignored project's
        // nested root is left to the prompt too.
        if implicit_trust_may_record(path, &config_root)
            && typed_consent::trust_typed_command(path, &config_root)?
        {
            return Ok(());
        }
        let ans = if settings::is_loaded()
            && Settings::try_get().is_ok_and(|settings| settings.yes && !settings.paranoid.config())
        {
            Confirmation::Yes
        } else if typed_consent::in_background_job(std::io::stdin()) {
            // Reading the answer would stop this process, and a script that runs `timeout 60
            // mise env` would wait for it without end: `timeout` leaves the foreground group.
            Confirmation::Unavailable
        } else {
            prompt::confirm_with_all(format!(
                "{} config files in {} are not trusted. Trust them?",
                style::eyellow("mise"),
                style::epath(&config_root)
            ))?
        };
        match ans {
            Confirmation::Yes => {
                trust_and_reload_settings(&config_root)?;
                return Ok(());
            }
            // Only a real decline is worth remembering. An ignore marker is
            // sticky and silent, so recording one for an answer nobody gave
            // would stop the config from applying with nothing to explain why.
            Confirmation::No => add_ignored(config_root.to_path_buf())?,
            Confirmation::Unanswered | Confirmation::Unavailable => {}
        }
    }
    Err(UntrustedConfig(path.into(), Untrusted::NotTrusted))?
}

/// Trusts the project of `path`, a file that defines a task, where [`trust_check`] would have
/// trusted it because the command was typed on a terminal, and returns whether it did. A task's
/// config can load without that check, as a `[tasks]`-only `mise.toml` does, and what the task
/// names is then used only once the project is trusted (`Task::is_trusted`). There is no prompt
/// here: everything that would have prompted leaves the project untrusted.
pub(crate) fn trust_typed_task_source(path: &Path) -> jdx_err::Result<bool> {
    let hook_env = !*env::IS_RUNNING_AS_SHIM
        && env::ARGS.read().unwrap().get(1).map(String::as_str) == Some("hook-env");
    if Settings::safe_mode()
        || *REQUIRE_EXPLICIT_TRUST
        || new_trust_refused()
        || STRICT_TRUST.load(Ordering::Relaxed)
        || hook_env
        || mise_util::testing::in_tests()
    {
        return Ok(false);
    }
    let config_root = config_trust_root(path);
    if !implicit_trust_may_record(path, &config_root) {
        return Ok(false);
    }
    typed_consent::trust_typed_command(path, &config_root)
}

/// Fails with [`Untrusted::LinkedInProject`] for a config that paranoid mode reaches through a
/// symlink inside a project. Paranoid mode approves a file by its content, and a link inside a
/// project is that project's to change, so no trust record can approve such a config: loading it
/// and `mise trust` both refuse it.
///
/// In either mode it also fails, with [`Untrusted::ParentDirOutOfLink`], for a path whose `..`
/// goes up from a link: see [`refuse_config_through_parent_dir_out_of_link`].
pub fn ensure_trust_can_approve(path: &Path) -> jdx_err::Result<()> {
    refuse_config_through_parent_dir_out_of_link(path)?;
    refuse_linked_in_project(path, config_root::linked_project_uncached)
}

/// [`ensure_trust_can_approve`] for `path`, a file the caller knows is a script, such as the one
/// a task runs, which [`config_root::linked_project_of_script`] judges whatever its name.
pub fn ensure_script_trust_can_approve(path: &Path) -> jdx_err::Result<()> {
    refuse_linked_in_project(path, config_root::linked_project_of_script)
}

fn refuse_linked_in_project(
    path: &Path,
    linked_project: fn(&Path) -> Option<PathBuf>,
) -> jdx_err::Result<()> {
    if Settings::try_get().is_ok_and(|settings| settings.paranoid.config())
        && let Some(project) = linked_project(path)
    {
        Err(UntrustedConfig(
            path.into(),
            Untrusted::LinkedInProject(project),
        ))?
    }
    Ok(())
}

/// Fails with [`Untrusted::ParentDirOutOfLink`] for a config path, as written, whose `..` goes
/// up from a link (see [`config_root::link_left_through_parent_dir`]). The system opens the file
/// beside where the link leads, while trust would be decided from the components left once the
/// `..` is dropped by name. No record approves it, in either mode, and `trusted_config_paths`
/// does not either.
pub fn refuse_config_through_parent_dir_out_of_link(path: &Path) -> jdx_err::Result<()> {
    if let Some((link, project)) = config_root::link_left_through_parent_dir(path) {
        Err(UntrustedConfig(
            path.into(),
            Untrusted::ParentDirOutOfLink { link, project },
        ))?
    }
    Ok(())
}

/// Whether paranoid mode lets a file named by `env._.file` load.
///
/// Paranoid mode binds trust to content, so approving `mise.toml` must not approve the dotenv,
/// JSON, YAML or TOML file it points at: an edit to that file changes the environment of every
/// command. A file under `trusted_config_paths`, which only global config can set, stays trusted
/// by path.
///
/// An untrusted file is an error, except where untrusted config is being skipped (`hook-env`,
/// run on entering a directory): there it is left out and reported with the skipped configs,
/// so the trusted ones still apply. `Ok(false)` means "do not load it": the file is untrusted
/// and skipped, or it is not there.
pub(crate) fn env_file_trust_check(path: &Path) -> jdx_err::Result<bool> {
    env_file_trust_check_from(path, None)
}

/// [`env_file_trust_check`] for a file that `declared_in` names, so a skipped file is recorded
/// with the config that asked for it.
///
/// In safe mode it refuses every file. Safe mode drops the `_.file` and `_.source` entries of
/// project config before they get here, and callers do not ask about a file the operator named
/// outright, so what is left was found by searching (`env_file`, `find_up`, a glob) and can be a
/// file a repository supplies. Trust does not bring it back, as it does not bring back a
/// trusted project's `[env]`.
pub(crate) fn env_file_trust_check_from(
    path: &Path,
    declared_in: Option<&Path>,
) -> jdx_err::Result<bool> {
    if Settings::safe_mode() {
        debug!(
            "safe mode: not loading env file {}",
            style::display_path_escaped(path)
        );
        return Ok(false);
    }
    named_env_file_trust_check(path, declared_in)
}

/// [`env_file_trust_check_from`] for a file the operator named outright, which safe mode keeps.
/// Paranoid mode still needs it approved.
pub(crate) fn named_env_file_trust_check(
    path: &Path,
    declared_in: Option<&Path>,
) -> jdx_err::Result<bool> {
    if !Settings::try_get().is_ok_and(|settings| settings.paranoid.env_files()) {
        return Ok(true);
    }
    // A file that is not there is not loaded. Returning false rather than true means one that
    // appears before the caller reads it is not loaded unchecked either. Any other failure to
    // resolve it is not proof it is absent, so it must not load unchecked.
    let canonical = match path.canonicalize() {
        Ok(canonical) => canonical,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(err!(
                "cannot check paranoid-mode trust for {}: {err}",
                display_path(path)
            ));
        }
    };
    // An env file is its own trust root, and its trust is always bound to its content, even
    // when the `config` category is off and project config is trusted the normal way.
    if check_trust(path, &canonical, true, TrustAs::EnvFile) {
        return Ok(true);
    }
    if config::skip_untrusted_path(path) {
        let mut files = UNTRUSTED_ENV_FILES.lock().unwrap();
        let entry = (path.to_path_buf(), declared_in.map(Path::to_path_buf));
        if !files.contains(&entry) {
            files.push(entry);
        }
        return Ok(false);
    }
    Err(UntrustedEnvFile(path.into()))?
}

pub fn is_trusted(path: &Path) -> bool {
    is_trusted_with(path, Settings::get().paranoid.config())
}

/// Whether `dir` has a trust record of its own, as `mise trust` there writes. Trust it gets from
/// a trusted directory above it, `trusted_config_paths`, or CI is not counted: those trust every
/// directory below them, so they do not say that `dir` is a project.
pub(crate) fn has_own_trust_record(dir: &Path) -> bool {
    let record = TrustRecord::find(&record_identity(dir));
    record.owned && !record.is_for_file()
}

/// Whether an env file has content-bound trust, which a trusted project config does not give.
pub fn is_env_file_trusted(path: &Path) -> bool {
    match path.canonicalize() {
        Ok(canonical) => check_trust(path, &canonical, true, TrustAs::EnvFile),
        Err(err) => {
            debug!("trust canonicalize: {err}");
            false
        }
    }
}

/// What a trust check approves the file for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TrustAs {
    /// Config, which an approval of the file as an env file does not trust, and which the
    /// process remembers once trusted.
    Config,
    /// An env file, whose trust is bound to its content and checked again on every call, so a
    /// long-lived process (a reload after the file was edited) does not keep accepting changed
    /// contents.
    EnvFile,
}

/// [`is_trusted`] with the trust rules chosen by the caller: `content_bound` ties trust to the
/// file's hash and turns off the shortcuts that trust by path, namely a monorepo marker, a
/// sibling git worktree, and CI.
fn is_trusted_with(path: &Path, content_bound: bool) -> bool {
    match path.canonicalize() {
        Ok(canonical) => check_trust(path, &canonical, content_bound, TrustAs::Config),
        Err(err) => {
            debug!("trust canonicalize: {err}");
            false
        }
    }
}

/// The trust check for `path`, whose canonical form the caller resolved once.
fn check_trust(path: &Path, canonical: &Path, content_bound: bool, kind: TrustAs) -> bool {
    // The `ignored_config_paths` setting is an explicit "never load this
    // config" instruction and is a hard block that takes precedence over
    // everything, including `trusted_config_paths`.
    if is_config_ignored_via_setting(path) {
        return false;
    }
    if kind == TrustAs::Config && IS_TRUSTED.lock().unwrap().contains(canonical) {
        return true;
    }
    let mut record = TrustRecord::find(canonical);
    // A record of a file approval says nothing of a directory that has replaced the file, which
    // is judged as one with no record of its own.
    if record.is_for_file() && canonical.is_dir() {
        record.owned = false;
    }
    // An env file approved as one is approved for that, never as config: the same path can
    // load as config through a link, a directory that replaced it or a filename setting.
    // Only `trusted_config_paths`, which global config sets, trusts it as config, and global
    // config stays trusted where it is: approving it as an env file (through a project `.env`
    // linked to it, or a record an older version wrote) takes nothing from it. Such a file is
    // never remembered as trusted, so the memo above cannot answer for it.
    let env_file_approval = kind == TrustAs::Config && record.is_env_file_approval();
    let trusted = if env_file_approval {
        is_global_config_trusted(path, canonical) || trusted_config_path_matches(canonical)
    } else {
        // `trusted_config_paths` is trusted by configuration and overrides the
        // persisted ignore list (a dismissed trust prompt or `mise trust
        // --ignore`), matching the "still trusted via settings" warnings emitted by
        // `mise trust`. It only ever turns a "not trusted" answer into "trusted",
        // so it is the fallback: matching it canonicalizes every entry, which is a
        // real filesystem call each (slow on autofs/network mounts) and would
        // otherwise be paid on every startup even for configs trusted by record.
        is_trusted_without_config_paths(path, canonical, content_bound, &record)
            || trusted_config_path_matches(canonical)
    };
    // Trust that depends on the file's content is checked again next time: the file can change
    // within one process, and the memo would keep accepting it.
    // Nor is a file approval remembered: a directory can replace the file.
    if trusted
        && kind == TrustAs::Config
        && !env_file_approval
        && !content_bound
        && !record.has_hash()
        && !record.is_for_file()
    {
        add_trusted(canonical.to_path_buf());
    }
    trusted
}

/// Whether the trust root a file belongs to is on the ignore list. `mise trust --ignore` and a
/// declined prompt record the root, so the files in it count as ignored too, ahead of every rule
/// that trusts a file by where it lies (a trusted monorepo root, a sibling git worktree, CI).
/// A directory is a trust root of its own and was looked up by itself.
fn root_is_ignored(path: &Path, canonicalized_path: &Path) -> bool {
    !canonicalized_path.is_dir()
        && (is_persisted_ignored(&config_trust_root(path)) || project_is_ignored(path))
}

/// Whether `path` is trusted as global config, which is trusted by where it is unless its own
/// path is on the ignore list, as [`is_trusted_without_config_paths`] decides it.
fn is_global_config_trusted(path: &Path, canonicalized_path: &Path) -> bool {
    !is_canonical_path_persisted_ignored(canonicalized_path) && config::is_global_config(path)
}

/// The trust rules that need no `trusted_config_paths` lookup.
fn is_trusted_without_config_paths(
    path: &Path,
    canonicalized_path: &Path,
    content_bound: bool,
    record: &TrustRecord,
) -> bool {
    // The persisted ignore list blocks trust only when the path is not trusted
    // via `trusted_config_paths`, which the caller checks afterwards.
    if is_canonical_path_persisted_ignored(canonicalized_path) {
        return false;
    }
    if config::is_global_config(path) {
        return true;
    }
    if !content_bound && root_is_ignored(path, canonicalized_path) {
        return false;
    }
    // The marker trusts descendants by path, so paranoid mode, which binds
    // trust to file contents, ignores it and checks each file's hash below.
    if !content_bound && trusted_monorepo_ancestor(canonicalized_path) {
        return true;
    }
    if content_bound {
        let trusted = record.matches_content(path).unwrap_or_else(|e| {
            warn!("trust_file_hash: {e}");
            false
        });
        if !trusted {
            return false;
        }
    } else if mise_util::testing::in_tests() || (*mise_util::env::IS_CI && !requires_agent_trust())
    {
        return true;
    } else if !record.owned {
        // No direct trust record. A config inside a linked git worktree
        // shares trust with the equivalent path in the repo's main checkout.
        // Not applicable in paranoid mode (excluded above), where trust is
        // tied to file contents that can differ between worktree branches,
        // nor to a main-checkout record with a hash, which approves the
        // content of the file there and not the path.
        //
        // Or the same path was trusted for every checkout of the repository with
        // `mise trust --worktrees`, which is how worktrees of a bare repository,
        // having no main checkout, share trust.
        return crate::git::main_checkout_equivalent(canonicalized_path)
            .is_some_and(|main_path| !has_trust_hash(&main_path) && is_trusted(&main_path))
            || crate::git::repository_path(canonicalized_path)
                .is_some_and(|repo_path| worktrees_trust_path(&repo_path).exists());
    } else if record.has_hash() && !record.matches_content(path).unwrap_or(false) {
        // A record with a hash approves the content of one file, so it stops counting once
        // that content changes, also when the path is loaded as config.
        return false;
    }
    true
}

/// Whether a directory above `canonical` is a trusted monorepo root, which trusts the configs
/// below it. A root is marked with a sidecar of its trust record when trusted. The marker only
/// extends the root's own trust to its descendants, so it counts for nothing unless the root is
/// still trusted itself: trust that ended (`mise trust --ignore`, a `trusted_config_paths` entry
/// removed, a CI run) must not live on in a marker.
///
/// `canonical` has no symlinks, and so neither has any of its ancestors: each one's record name
/// is derived from it as it is, and only a directory that has a marker is checked further.
///
/// The search starts above the root `canonical` belongs to: its parent when it is a directory, a
/// project trusted as one, and its grandparent when it is a file, which lies in its root.
fn trusted_monorepo_ancestor(canonical: &Path) -> bool {
    let own_levels = if canonical.is_dir() { 1 } else { 2 };
    canonical
        .ancestors()
        .skip(own_levels)
        .any(|dir| has_monorepo_marker(dir) && is_trusted_with(dir, false))
}

/// Whether `dir`, resolved, is marked as a monorepo root, under the current record name or an
/// older one.
pub(crate) fn has_monorepo_marker(dir: &Path) -> bool {
    let record = dirs::TRUSTED_CONFIGS.join(record_name(dir));
    with_appended_extension(&record, "monorepo").exists() || has_legacy_monorepo_marker(dir)
}

remove_by!("2027.11.0", "legacy-trust-record-names");

/// Whether `dir` has a monorepo marker beside a record under a name that mise 2026.11.14 and
/// earlier used. Loading the root's config writes the marker under the current name, but settings
/// are read before that, so the first run after an upgrade would otherwise leave out the
/// `[settings]` of a subproject trusted through the root.
fn has_legacy_monorepo_marker(dir: &Path) -> bool {
    legacy_records(&dirs::TRUSTED_CONFIGS, dir)
        .iter()
        .any(|record| with_appended_extension(record, "monorepo").exists())
}

static IS_TRUSTED: Lazy<Mutex<HashSet<PathBuf>>> = Lazy::new(|| Mutex::new(HashSet::new()));
static IS_IGNORED: Lazy<Mutex<HashSet<PathBuf>>> = Lazy::new(|| Mutex::new(HashSet::new()));

fn add_trusted(path: PathBuf) {
    IS_TRUSTED.lock().unwrap().insert(path);
}
pub fn add_ignored(path: PathBuf) -> Result<()> {
    let path = path.canonicalize()?;
    file::create_dir_all(&*dirs::IGNORED_CONFIGS)?;
    file::make_symlink_or_file(&path, &ignore_path(&path))?;
    IS_IGNORED.lock().unwrap().insert(path);
    Ok(())
}
pub fn rm_ignored(path: PathBuf) -> Result<()> {
    // A path that is gone, such as a nested root `mise untrust` found by its record, still has
    // its records removed: they hold it as it was resolved.
    rm_ignored_record(&record_identity(&path))
}

/// [`rm_ignored`] for `identity`, a path resolved already, which is not resolved again.
fn rm_ignored_record(identity: &Path) -> Result<()> {
    for ignore_path in records_of_identity(&dirs::IGNORED_CONFIGS, identity) {
        file::remove_file(&ignore_path)?;
    }
    IS_IGNORED.lock().unwrap().remove(identity);
    Ok(())
}
/// Whether an already-canonicalized path lives under a `trusted_config_paths`
/// entry. Callers with a raw path use [`is_trusted_via_config_paths`], which
/// canonicalizes first.
fn trusted_config_path_matches(canonicalized_path: &Path) -> bool {
    let settings = Settings::get();
    // A canonical path has no symlinks, so an entry written as a prefix of it is a real
    // directory and matches without resolving anything. Only when none does are the entries
    // canonicalized, which costs a filesystem call each.
    settings
        .trusted_config_paths_as_written()
        .any(|p| canonicalized_path.starts_with(p))
        || settings
            .trusted_config_paths()
            .any(|p| canonicalized_path.starts_with(p))
}

/// Whether `path` is trusted purely via the `trusted_config_paths` setting.
///
/// This is the signal that overrides the persisted ignore list (a dismissed
/// trust prompt or `mise trust --ignore`) in both [`is_trusted`] and config
/// discovery. It does not consider global config or per-file trust records.
pub(crate) fn is_trusted_via_config_paths(path: &Path) -> bool {
    // Config discovery calls this, and the initial `Settings` load itself runs
    // config discovery (`load_config_paths`). Reading `trusted_config_paths`
    // before settings are loaded would re-enter `Settings::get()` and recurse,
    // so treat the path as not-yet-trusted until settings exist; discovery runs
    // again once they do.
    if !settings::is_loaded() {
        return false;
    }
    match path.canonicalize() {
        Ok(canonicalized_path) => trusted_config_path_matches(&canonicalized_path),
        Err(_) => false,
    }
}

#[cfg(target_os = "linux")]
use ignore_mounts::leads_into_other_mount;

/// Only Linux has a mount table that names the mounts without touching them.
#[cfg(not(target_os = "linux"))]
fn leads_into_other_mount(_entry: &Path, _candidate: &Path) -> bool {
    false
}

/// Drops what was learned about where `ignored_config_paths` entries lead.
pub(super) fn clear_ignore_walks() {
    #[cfg(target_os = "linux")]
    ignore_mounts::clear_walks();
}

/// Whether `path` sits under one of `ignored`.
///
/// Compared twice: as written, then with both sides canonicalized.
///
/// `Path::starts_with` is component-wise, so the as-written pass already handles
/// separator and case conventions for ordinary input — it is what the
/// directory-level checks in `config` do. The canonical pass is what lets a
/// plainly-written setting value match a candidate that arrives canonicalized:
/// on Windows `canonicalize` yields a `\\?\` verbatim path that no plain prefix
/// matches, and on unix it resolves symlinks. `Settings::trusted_config_paths`
/// canonicalizes its own entries for the same reason.
fn path_is_under_any(path: &Path, ignored: &[PathBuf]) -> bool {
    if ignored.iter().any(|p| path.starts_with(p)) {
        return true;
    }
    let Some(canonical) = file::canonicalize_cached(path) else {
        // Nothing on disk to resolve — the as-written pass above was the only
        // chance to match.
        return false;
    };
    ignored
        .iter()
        // An unresponsive mount must not stall a command run outside it.
        .filter(|p| !leads_into_other_mount(p, &canonical))
        .filter_map(|p| file::canonicalize_cached(p))
        .any(|p| canonical.starts_with(p))
}

/// The longest glob [`compile_path_glob`] accepts, in bytes: what a path can be
/// on Linux. The regex globset generates takes memory in proportion to the
/// pattern before the size limit of the compiled regex can reject it.
const GLOB_MAX_LEN: usize = 4096;
/// The most `{` it accepts. globset recurses once per nested `{…}` while it
/// builds a glob, so a deeply nested pattern overflows the stack. Every `{` is
/// counted rather than the nesting itself: a `}` that is escaped or inside a
/// character class closes nothing, and a depth counter that missed one would
/// let the nesting through.
const GLOB_MAX_BRACES: usize = 64;

/// Compiles a path glob that can come from a file read without trust: a
/// project `.miserc.toml` sets `ignored_config_paths` and the override
/// filenames, which become the config filename patterns.
///
/// `Glob::compile_matcher` panics when the regex it generates is rejected, for
/// nesting too deep or growing too large. `GlobSetBuilder::build` returns that
/// as an error instead.
pub(crate) fn compile_path_glob(pattern: &str) -> Result<GlobSet> {
    if pattern.len() > GLOB_MAX_LEN {
        return Err(err!("the pattern is longer than {GLOB_MAX_LEN} bytes"));
    }
    if pattern.matches('{').count() > GLOB_MAX_BRACES {
        return Err(err!("more than {GLOB_MAX_BRACES} `{{` in the pattern"));
    }
    let glob = GlobBuilder::new(pattern).literal_separator(true).build()?;
    Ok(GlobSetBuilder::new().add(glob).build()?)
}

#[derive(Default)]
struct IgnoredConfigPathMatcher {
    literals: Vec<PathBuf>,
    globs: Vec<GlobSet>,
}

impl IgnoredConfigPathMatcher {
    fn new(paths: &[PathBuf]) -> Self {
        let mut matcher = Self::default();
        for path in paths {
            let pattern = path.to_string_lossy();
            if !pattern.contains(['*', '?', '[', '{']) {
                matcher.literals.push(path.clone());
                continue;
            }
            match compile_path_glob(&pattern) {
                Ok(glob) => matcher.globs.push(glob),
                Err(err) => {
                    warn!("invalid ignored_config_paths glob {pattern}: {err}");
                    matcher.literals.push(path.clone());
                }
            }
        }
        matcher
    }

    /// Matches `path` as written, without resolving symlinks.
    fn is_match_as_written(&self, path: &Path) -> bool {
        self.literals.iter().any(|p| path.starts_with(p))
            || self.globs.iter().any(|glob| glob.is_match(path))
    }

    fn is_match(&self, path: &Path) -> bool {
        path_is_under_any(path, &self.literals)
            || self.globs.iter().any(|glob| glob.is_match(path))
            || file::canonicalize_cached(path)
                .is_some_and(|path| self.globs.iter().any(|glob| glob.is_match(&path)))
    }
}

static IGNORED_CONFIG_PATH_MATCHER: Lazy<IgnoredConfigPathMatcher> =
    Lazy::new(|| IgnoredConfigPathMatcher::new(&env::MISE_IGNORED_CONFIG_PATHS));
static GLOBAL_IGNORED_CONFIG_PATH_MATCHER: Lazy<IgnoredConfigPathMatcher> =
    Lazy::new(|| IgnoredConfigPathMatcher::new(&env::MISE_GLOBAL_IGNORED_CONFIG_PATHS));

tokio::task_local! {
    static GLOBAL_IGNORE_SCOPE: ();
}

/// Runs `future` with `ignored_config_paths` limited to the env var and the
/// system/global miserc files. Tracked configs belong to other projects, so an
/// ignore from the invoking directory's `.miserc.toml` must not hide them from
/// `mise prune` or `mise upgrade` (which would drop versions they still pin).
pub(crate) async fn with_global_ignored_config_paths<T>(
    future: impl std::future::Future<Output = T>,
) -> T {
    GLOBAL_IGNORE_SCOPE.scope((), future).await
}

/// Whether `path` is under an explicitly-configured `ignored_config_paths`
/// (`MISE_IGNORED_CONFIG_PATHS`) entry.
///
/// This is an explicit "never load this config" instruction and is a hard
/// block: it takes precedence over `trusted_config_paths`.
pub(crate) fn is_ignored_via_setting(path: &Path) -> bool {
    if GLOBAL_IGNORE_SCOPE.try_with(|_| ()).is_ok() {
        GLOBAL_IGNORED_CONFIG_PATH_MATCHER.is_match(path)
    } else {
        IGNORED_CONFIG_PATH_MATCHER.is_match(path)
    }
}

/// Tells whether `ignored_config_paths` hides a project's config file, found in
/// `config_dir`, from this run and from a run in `dir`, in that order.
pub(crate) fn ignored_here_and_in(dir: &Path) -> impl Fn(&Path, &Path) -> (bool, bool) {
    let there = IgnoredConfigPathMatcher::new(&env::ignored_config_paths_in(dir));
    move |config_dir, path| {
        let root = config_trust_root(path);
        let paths = [config_dir, root.as_path(), path];
        (
            paths.iter().any(|p| is_ignored_via_setting(p)),
            paths.iter().any(|p| there.is_match(p)),
        )
    }
}

/// Whether the config file at `path`, or its trust root, is ignored by the
/// `ignored_config_paths` setting.
///
/// A global or system config is matched as discovered, not by its symlink
/// target. With `~/.config/mise` symlinked into a project, an entry that
/// ignores the project's copy would otherwise resolve onto the global config
/// too and hide it.
///
/// Only the env var and the system/global miserc files can ignore a global or
/// system config. A project `.miserc.toml` loads without trust, so letting it
/// name that config would drop the global-only settings held there, such as
/// `paranoid` and `safe`.
pub(crate) fn is_config_ignored_via_setting(path: &Path) -> bool {
    let root = config_trust_root(path);
    if !config::is_global_config(path) {
        return is_ignored_via_setting(&root) || is_ignored_via_setting(path);
    }
    let matcher = &*GLOBAL_IGNORED_CONFIG_PATH_MATCHER;
    matcher.is_match_as_written(&root) || matcher.is_match_as_written(path)
}

/// The config path an ignore-list entry records.
///
/// Resolve the entry; do not canonicalize it. mise writes these as symlinks on unix and, since
/// Windows symlinks need a privilege mise does not require, as plain files holding the path there
/// (`file::make_symlink_or_file`). `Path::canonicalize` follows a symlink, so unix happened to come
/// out right — on Windows it returned the entry's own path inside `ignored-configs`, which is never
/// a config path, so the loaded set matched nothing and `mise trust --ignore` had no effect beyond
/// the process that ran it.
///
/// No second `canonicalize` on the result: [`add_ignored`] canonicalizes before writing, so the
/// recorded form already matches what the caller below compares against.
fn ignored_entry_path(entry: &Path) -> Option<PathBuf> {
    file::resolve_symlink(entry).ok().flatten()
}

/// Whether `path` is in the persisted ignore list.
///
/// Entries are recorded when the user answers "No" to a trust prompt or runs
/// `mise trust --ignore`. Unlike [`is_ignored_via_setting`], this only records
/// a dismissed prompt, so it is overridden by `trusted_config_paths` (see
/// [`is_trusted_via_config_paths`]).
pub(crate) fn is_persisted_ignored(path: &Path) -> bool {
    match file::canonicalize_cached(path) {
        Some(path) => is_canonical_path_persisted_ignored(&path),
        None => {
            debug!("is_persisted_ignored: path canonicalize failed");
            true
        }
    }
}

/// [`is_persisted_ignored`] for a path that is already canonical.
pub(crate) fn is_canonical_path_persisted_ignored(path: &Path) -> bool {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if !dirs::IGNORED_CONFIGS.exists() {
            return;
        }
        let mut is_ignored = IS_IGNORED.lock().unwrap();
        for entry in file::ls(&dirs::IGNORED_CONFIGS).unwrap_or_default() {
            if let Some(path) = ignored_entry_path(&entry) {
                is_ignored.insert(path);
            }
        }
    });
    IS_IGNORED.lock().unwrap().contains(path)
}

/// Whether `path` is ignored, by either the `ignored_config_paths` setting or
/// the persisted ignore list. Callers that need to respect the
/// `trusted_config_paths` override use the finer-grained variants directly.
pub(crate) fn is_ignored(path: &Path) -> bool {
    is_ignored_via_setting(path) || is_persisted_ignored(path)
}

pub fn trust(path: &Path) -> Result<()> {
    trust_as(path, TrustAs::Config)
}

/// Approves `path` as an env file, which is never trust in the same path as config, whichever
/// paranoid categories are on.
pub fn trust_env_file(path: &Path) -> Result<()> {
    trust_as(path, TrustAs::EnvFile)
}

/// Records trust in `path` for `kind`. [`trust`] approves an env file too, under only the
/// `env_files` category, when the file is not named like a config.
fn trust_as(path: &Path, kind: TrustAs) -> Result<()> {
    rm_ignored(path.to_path_buf())?;
    let canonicalized_path = path.canonicalize()?;
    // The hash is only read for content-bound trust. Record it for an env file too, which is
    // bound to its content when only the `env_files` category is on. A trust root that is a
    // directory is a config trusted the normal way and has no content to hash.
    let paranoid = &Settings::get().paranoid;
    let env_file = kind == TrustAs::EnvFile
        || (paranoid.env_files()
            && !paranoid.config()
            && path.is_file()
            && !looks_like_config_file(path));
    let hash = if env_file || paranoid.config() || (paranoid.env_files() && path.is_file()) {
        Some(hash_of_regular_file(path)?)
    } else {
        None
    };
    let for_file = canonicalized_path.is_file();
    write_trust_record(&canonicalized_path, hash, env_file, for_file)
}

/// Moves the approval of `old`, the text the file at `path` held, to `new`, the text mise has
/// just written there in its place, as `mise generate tool-stub --lock` does.
///
/// Only a record bound to the hash of `old` is renewed. Trust that is not bound to the content
/// (by path, `trusted_config_paths`, or where the file lies) still holds for `new` without a
/// change, and a file whose old text was not approved is left unapproved. An env file approval
/// is never approval as config, so it is not moved either.
///
/// A compare-and-swap on the record: it is read and its hash replaced with the record lock
/// held, and only the hash of a record that is there is replaced. A record is never created
/// here, so a `mise trust --untrust` that ran since the caller checked the file stays in force.
///
/// The record is looked at once before the lock is taken, and a file with no such approval
/// returns there: taking the lock writes to the state directory, and a file trusted some other
/// way (`trusted_config_paths` with a read-only state directory, say) has nothing to renew and
/// must not fail after the caller has already replaced it.
pub fn renew_content_trust(path: &Path, old: &str, new: &str) -> Result<()> {
    renew_content_trust_locking(path, old, new, lock_trust_records)
}

fn renew_content_trust_locking(
    path: &Path,
    old: &str,
    new: &str,
    lock: impl FnOnce() -> Result<fslock::LockFile>,
) -> Result<()> {
    let canonical = path.canonicalize()?;
    let old = hash::hash_sha256_to_str(old);
    if approval_of(&canonical, &old)?.is_none() {
        return Ok(());
    }
    let _lock = lock()?;
    // Again under the lock: the record may have been removed or replaced since.
    let Some(record) = approval_of(&canonical, &old)? else {
        return Ok(());
    };
    IS_TRUSTED.lock().unwrap().remove(&canonical);
    write_trust_hash(&record.sidecar("hash"), &hash::hash_sha256_to_str(new))?;
    Ok(())
}

/// The trust record of `canonical` when it approves it as config for the content whose sha256
/// is `hash`.
fn approval_of(canonical: &Path, hash: &str) -> Result<Option<TrustRecord>> {
    let record = TrustRecord::find(canonical);
    if !record.has_hash() || record.is_env_file_approval() {
        return Ok(None);
    }
    match std::fs::read_to_string(record.sidecar("hash")) {
        Ok(approved) if approved == hash => Ok(Some(record)),
        Ok(_) => Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err)?,
    }
}

/// Holds the lock every change to a trust record takes: writing one, renewing its hash, and
/// removing it. A change that reads a record before it writes, as a renewal does, then cannot
/// act on a record another process has removed or replaced meanwhile. Kept beside the records
/// rather than among them, so it is never listed as one.
///
/// The lock is not reentrant: nothing that holds it may call another function that takes it.
pub fn lock_trust_records() -> Result<fslock::LockFile> {
    crate::lock_file::LockFile::at(&dirs::STATE.join("trusted-configs.lock")).lock()
}

/// Writes the `.hash` sidecar of a record. A reader without the lock, such as the check
/// [`renew_content_trust`] makes before it takes it, sees the old hash or the new one, never an
/// empty or partial file: the hash goes to a temporary file beside the sidecar, which is then
/// renamed over it. That file is named `.<sidecar>.<random>` (see [`is_trust_hash_in_writing`]),
/// so it is never taken for a record or a sidecar, which are only ever looked up by name. Every
/// caller holds [`lock_trust_records`] for the whole write, so one seen by a holder of the lock
/// is what a crash left behind, which `mise prune --configs` removes.
fn write_trust_hash(sidecar: &Path, hash: &str) -> Result<()> {
    file::write_atomic(sidecar, hash)
}

/// Whether `name`, a file name in the trust directory, is the temporary file
/// [`write_trust_hash`] writes before renaming it over a `.hash` sidecar:
/// `.<record>.hash.<random>`, the random part letters and digits. No record has such a name:
/// one ends in `-` and a hex digest, so its last `.`-separated part has a `-` in it, and a
/// sidecar's stem is a record's name, which does not end in `.hash`.
pub fn is_trust_hash_in_writing(name: &str) -> bool {
    name.strip_prefix('.')
        .and_then(|name| name.rsplit_once('.'))
        .is_some_and(|(sidecar, random)| {
            sidecar.ends_with(".hash")
                && !random.is_empty()
                && random.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

/// Writes the trust record of `canonicalized_path`, resolved already and not resolved again here:
/// bound to the content whose sha256 is `hash` when there is one, else trust by path, and an env
/// file approval when `env_file` is set. `for_file` says the approval is of a file, as the caller
/// found it: what is at the path by now does not decide that.
///
/// A record that already says exactly this is left alone, without taking the record lock: a
/// command that implies trust records it on every run, and must still run where the state
/// directory is read-only, as in a sandbox, once the record is there.
fn write_trust_record(
    canonicalized_path: &Path,
    hash: Option<String>,
    env_file: bool,
    for_file: bool,
) -> Result<()> {
    if is_trust_record_written(canonicalized_path, hash.as_deref(), env_file, for_file) {
        return Ok(());
    }
    let _lock = lock_trust_records()?;
    // Written under the current name: a record under an older name does not say what it approves
    // (see `TrustRecord::is_env_file_approval`), so it is replaced below.
    let hashed_path = dirs::TRUSTED_CONFIGS.join(record_name(canonicalized_path));
    // What this writes decides the next check, which the memo would answer from the old state.
    IS_TRUSTED.lock().unwrap().remove(canonicalized_path);
    file::create_dir_all(hashed_path.parent().unwrap())?;
    // The record is written last, after the sidecars that say what it approves: a write that
    // fails part way leaves no new record, rather than one without its env file marker that
    // would count as trust in the path as config. Snapshot prior sidecar state so any partial
    // update is rolled back on error instead of leaving an existing record out of sync.
    let trust_hash_path = with_appended_extension(&hashed_path, "hash");
    let env_file_path = with_appended_extension(&hashed_path, ENV_FILE_APPROVAL);
    let file_path = with_appended_extension(&hashed_path, FILE_APPROVAL);
    let prior_hash = match std::fs::read(&trust_hash_path) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    let had_env_file = env_file_path.exists();
    let had_file = file_path.exists();
    let mut changed_hash = false;
    let mut changed_env_file = false;
    let mut changed_file = false;

    let write_result: Result<()> = (|| {
        if let Some(hash) = hash {
            write_trust_hash(&trust_hash_path, &hash)?;
            changed_hash = true;
        } else if trust_hash_path.exists() {
            // This is trust by path. A hash left by an approval of a file that was at this path
            // would keep the record bound to that file's content.
            file::remove_file(&trust_hash_path)?;
            changed_hash = true;
        }
        // An env file approval, which `is_trusted` never takes as trust in the path as config.
        if env_file {
            file::write(&env_file_path, "")?;
            changed_env_file = true;
        } else if env_file_path.exists() {
            file::remove_file(&env_file_path)?;
            changed_env_file = true;
        }
        if for_file {
            file::write(&file_path, "")?;
            changed_file = true;
        } else if file_path.exists() {
            file::remove_file(&file_path)?;
            changed_file = true;
        }
        if !record_points_at(&hashed_path, canonicalized_path) {
            file::make_symlink_or_file(canonicalized_path, &hashed_path)?;
        }
        Ok(())
    })();

    if let Err(err) = write_result {
        if changed_hash {
            match prior_hash {
                Some(bytes) => {
                    let _ = file::write_atomic(&trust_hash_path, bytes);
                }
                None => {
                    let _ = std::fs::remove_file(&trust_hash_path);
                }
            }
        }
        if changed_env_file {
            if had_env_file {
                let _ = file::write(&env_file_path, "");
            } else {
                let _ = std::fs::remove_file(&env_file_path);
            }
        }
        if changed_file {
            if had_file {
                let _ = file::write(&file_path, "");
            } else {
                let _ = std::fs::remove_file(&file_path);
            }
        }
        return Err(err);
    }
    remove_by!("2027.11.0", "legacy-trust-record-names");
    for legacy in legacy_records(&dirs::TRUSTED_CONFIGS, canonicalized_path) {
        // The monorepo marker moves to the new record: settings are read before the root's
        // config loads and writes it again.
        let marker = with_appended_extension(&legacy, "monorepo");
        if marker.exists() {
            file::write(with_appended_extension(&hashed_path, "monorepo"), "")?;
        }
        for ext in ["hash", "monorepo", ENV_FILE_APPROVAL, FILE_APPROVAL] {
            let sidecar = with_appended_extension(&legacy, ext);
            if sidecar.exists() {
                file::remove_file(&sidecar)?;
            }
        }
        file::remove_file(&legacy)?;
    }
    Ok(())
}

/// Whether [`write_trust_record`] with these arguments would find nothing to change: the record
/// under the current name points at the path, its sidecars say the same, and no record under an
/// older name is left to migrate. Anything that cannot be read counts as a change.
fn is_trust_record_written(
    canonicalized_path: &Path,
    hash: Option<&str>,
    env_file: bool,
    for_file: bool,
) -> bool {
    let record = dirs::TRUSTED_CONFIGS.join(record_name(canonicalized_path));
    let hash_path = with_appended_extension(&record, "hash");
    let hash_is_written = match hash {
        Some(hash) => std::fs::read_to_string(hash_path).is_ok_and(|written| written == hash),
        None => matches!(hash_path.try_exists(), Ok(false)),
    };
    record_points_at(&record, canonicalized_path)
        && hash_is_written
        && with_appended_extension(&record, ENV_FILE_APPROVAL)
            .try_exists()
            .is_ok_and(|exists| exists == env_file)
        && with_appended_extension(&record, FILE_APPROVAL)
            .try_exists()
            .is_ok_and(|exists| exists == for_file)
        && legacy_records(&dirs::TRUSTED_CONFIGS, canonicalized_path).is_empty()
}

/// The sidecar of a trust record that approves an env file and not a config.
pub const ENV_FILE_APPROVAL: &str = "env-file";

/// The sidecar of a trust record that was written for a file. A directory that has since taken
/// the file's place is not what was approved.
pub const FILE_APPROVAL: &str = "file";

/// Whether the trust record at `identity`, a path as a record holds it, was written for a file,
/// whatever is at that path now.
pub fn is_file_record(identity: &Path) -> bool {
    TrustRecord::find(identity).is_for_file()
}

/// Whether the trust record of `path` approves it as an env file only.
#[cfg(test)]
fn is_env_file_approval(path: &Path) -> bool {
    TrustRecord::find(&record_identity(path)).is_env_file_approval()
}

/// Whether the trust record of `path` is bound to the content of a file.
fn has_trust_hash(path: &Path) -> bool {
    TrustRecord::find(&record_identity(path)).has_hash()
}

/// Records trust for a config file mise has just written for the user, as `mise use` and
/// `mise set` do. The write is a decision about that file, so the record is the file's own: a
/// record for its config root would also cover files in the project that nobody was asked
/// about, such as task files, or a config that only another directory's `.miserc.toml` lists.
/// Only a root that is trusted already keeps being recorded as a whole. Safe mode loads config without a trust decision, so a write
/// there has none to record and leaves trust as it was. Global config is trusted without a
/// record, and its trust root is the home directory: a record for it would trust a project
/// in `~`, and clear a decision to ignore that project.
///
/// `before` is [`trusted_before_write`], taken before the write changed the file, and it decides
/// everything done here: which record is written, for which resolved path. Nothing is resolved
/// again after the write, and nothing is read back from disk: a content-bound record gets the
/// hash of `written`, what the write put in the file. A link or file swapped in during the save
/// therefore gets no trust from it. Trust the record adds is this command's, so a later write in
/// the same root does not count it as trust from before the command and follow a link out of
/// the project. A record that only renews trust from before, as paranoid mode's content-bound
/// one does, is not.
pub fn trust_after_write(before: TrustBeforeWrite, written: &str) -> Result<()> {
    match before.after {
        AfterWrite::Nothing => {}
        // A write through a link that leaves the project was approved by that project's trust,
        // which the guard required before the command. The file it reached belongs to wherever
        // the link leads, and the trust recorded here would go to that place, so no record is
        // added. One the file had already, bound to the content the write replaced, is renewed
        // for the new content.
        AfterWrite::Renew(destination) => renew_trust_record(&destination, written)?,
        AfterWrite::Record {
            record,
            project,
            content_bound,
            for_file,
        } => {
            rm_ignored_record(&project)?;
            rm_ignored_record(&record)?;
            let hash = content_bound.then(|| hash::hash_sha256_to_str(written));
            write_trust_record(&record, hash, false, for_file)?;
            if !before.trusted && record == project {
                granted_resolved_root(record);
            }
        }
    }
    Ok(())
}

/// What [`trusted_before_write`] found before a write, for [`trust_after_write`] to act on.
pub struct TrustBeforeWrite {
    trusted: bool,
    after: AfterWrite,
}

/// The record [`trust_after_write`] writes, decided before the write.
#[derive(Debug, PartialEq)]
enum AfterWrite {
    /// None: safe mode, global config, or a write that leaves its project to a file with no
    /// record to renew.
    Nothing,
    /// Renew the paranoid record of this resolved file outside the project: see
    /// [`renewable_destination`].
    Renew(PathBuf),
    /// Record trust for `record`, resolved: the file the write goes to, or its config root when
    /// that root is trusted already. `project` is the config root, whose ignore the write lifts.
    /// In paranoid mode both are the file, and the record is bound to its content.
    Record {
        record: PathBuf,
        project: PathBuf,
        content_bound: bool,
        /// Whether `record` is the written file rather than its trusted config root.
        for_file: bool,
    },
}

impl TrustBeforeWrite {
    /// Whether the trust [`trust_after_write`] records was there before the write.
    pub fn trusted(&self) -> bool {
        self.trusted
    }

    /// What the write of `path` records trust for, spelled as the caller knows it: the file, or
    /// its config root when that was trusted already. `None` when there is nothing to record.
    pub fn recorded_for(&self, path: &Path) -> Option<PathBuf> {
        match &self.after {
            AfterWrite::Record {
                record, project, ..
            } => Some(if record == project {
                config_trust_root(path)
            } else {
                path.to_path_buf()
            }),
            AfterWrite::Nothing | AfterWrite::Renew(_) => None,
        }
    }
}

/// `destination`, the file a write reaches through a link out of its project, resolved, when
/// paranoid mode's record of that file approves its current content. The record is the user's
/// approval of the file there, and the write would leave it approving content the file no longer
/// has. A record for an env file approves nothing as config, and an ignored file stays ignored,
/// so neither is renewed.
fn renewable_destination(destination: &Path) -> Option<PathBuf> {
    if !Settings::get().paranoid.config() {
        return None;
    }
    let destination = destination.canonicalize().ok()?;
    let record = TrustRecord::find(&destination);
    let approved = !record.is_env_file_approval()
        && record.matches_content(&destination).unwrap_or(false)
        && !is_ignored(&destination);
    approved.then_some(destination)
}

/// Renews the content-bound record of `destination`, the resolved file a write reached, for
/// `written`, the content mise wrote there. Nothing is resolved again: the record is the one
/// [`renewable_destination`] found for that path before the write, so a link changed since
/// cannot move the renewal to another file, and the hash is of what mise wrote, not of what is
/// on disk now, which may have replaced it. A record removed meanwhile is not written again.
fn renew_trust_record(destination: &Path, written: &str) -> Result<()> {
    let _lock = lock_trust_records()?;
    let record = TrustRecord::find(destination);
    if !record.has_hash() {
        return Ok(());
    }
    IS_TRUSTED.lock().unwrap().remove(destination);
    write_trust_hash(&record.sidecar("hash"), &hash::hash_sha256_to_str(written))?;
    Ok(())
}

/// Whether `path` is trusted already, asked before the write. It has to be asked then: in paranoid mode the record is the file's own and bound to its
/// content, so once the write changes the file it no longer counts. The file's trust in paranoid
/// mode is also the trust loading goes by, a linked project's `trusted_config_paths` included.
/// Otherwise the config root's own trust has to be there already: a file's record is not trust
/// in its root. Either way the file has to load as trusted, so a nested root of an ignored
/// project, which its directory's trust does not cover, counts as newly trusted.
///
/// It also decides, before the write, which record [`trust_after_write`] writes and for which
/// resolved path. `destination` is the file [`checked_write_destination`] approved for the
/// write, which is asked about rather than where `path` leads now. The record is that file's
/// own unless its root is trusted already, in which case it is the root's. A write through a link
/// out of the project adds no record and only renews one the destination had: see
/// [`renewable_destination`].
pub fn trusted_before_write(path: &Path, destination: &Path) -> TrustBeforeWrite {
    // Asked of the settings first: `config_trust_root` takes the file as the root in paranoid
    // mode only once they are loaded.
    let content_bound = Settings::get().paranoid.config();
    let config_root = config_trust_root(path);
    let root_trusted = !content_bound && is_trusted(&config_root);
    let trusted = is_path_trusted(path) && (content_bound || root_trusted);
    let after = if Settings::safe_mode() || config::is_global_config_write(path) {
        AfterWrite::Nothing
    } else if write_leaves_its_project(path, destination) {
        renewable_destination(destination).map_or(AfterWrite::Nothing, AfterWrite::Renew)
    } else {
        let record = record_identity(if root_trusted {
            &config_root
        } else {
            destination
        });
        AfterWrite::Record {
            project: if content_bound {
                record.clone()
            } else {
                record_identity(&config_root)
            },
            record,
            content_bound,
            for_file: !root_trusted,
        }
    };
    TrustBeforeWrite { trusted, after }
}

/// Asks for the trust a write needs, before the write.
///
/// The other config files in the config root are asked about as well as the one written.
/// A command that loads the full config (`mise use`) has checked them already, but `mise set`,
/// `mise unset` and `mise tasks add` read only the file they edit, and would otherwise leave a
/// sibling mise refuses to load (`mise.local.toml`, `.config/mise/conf.d/*.toml`, a profile of
/// another `MISE_ENV`) to be found later. Each one that needs trust
/// goes through [`trust_check`], which prompts, or fails without a terminal, like any other
/// untrusted config. So does the file itself, for a writer that edits it as text.
///
/// Global config is trusted without a record, so writing it decides nothing about a project.
pub fn trust_check_before_write(path: &Path) -> Result<()> {
    if Settings::safe_mode() || config::is_global_config_write(path) {
        return Ok(());
    }
    let config_root = config_trust_root(path);
    let mut files = if config_root.as_path() == path {
        IndexSet::new()
    } else {
        config::config_files_in_dir_for_any_env(&config_root)
    };
    files.insert(path.to_path_buf());
    for file in files {
        if file.is_file()
            && !is_config_ignored_via_setting(&file)
            && !is_path_trusted(&file)
            && config_requires_trust(&file)
        {
            trust_check(&file)?;
        }
    }
    Ok(())
}

/// Refuses to write config file `path` through a symlink to a file the user did not choose.
///
/// The symlink is `path` itself, or a directory between the project and `path`, such as a
/// linked `.config` or `.mise`: the lockfile writer checks the same directories.
///
/// A project's links come with its working tree, so in a checkout nobody reviewed their author
/// would choose which file `mise use` or `mise set` replaces: a file elsewhere in the user's
/// home, or a trust record in mise's state directory. A link that stays in the config root is
/// followed. One that leaves it is followed only for global or system config, which the user
/// links into place themselves (a dotfiles checkout), or for a project outside safe mode that
/// was trusted before this command started. A project's link to global config, a link into the
/// state directory, and a link out of the root whose target does not exist are never followed,
/// so a write never creates a file outside the project.
///
/// A writer that asks a question before it writes, such as a trust prompt, checks again with
/// [`checked_write_destination`] after the answer, as the links can change while it waits.
pub fn symlink_check_before_write(path: &Path) -> Result<()> {
    checked_write_destination(path).map(drop)
}

/// Refuse a config that can't be saved, as its folder, or the one it would be created in, is not
/// writable. Saving replaces the file, so its own permissions don't matter.
pub fn permission_check_before_write(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use nix::unistd::{AccessFlags, access};
        let destination = checked_write_destination(path)?;
        let folder = destination.ancestors().skip(1).find(|p| p.is_dir());
        if let Some(folder) = folder
            && let Err(err) = access(folder, AccessFlags::W_OK | AccessFlags::X_OK)
        {
            bail!(
                "cannot write {}: no permission to write in {} ({})",
                display_path(path),
                display_path(folder),
                err.desc()
            );
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Whether `destination` is in mise's state directory, where trust records live. Neither a config
/// write nor a task change goes there, whatever links lead to it.
fn in_state_dir(destination: &Path) -> bool {
    destination.starts_with(file::desymlink_path(&dirs::STATE))
}

/// The project that [`checked_write_destination`] checks a write to `path` against, when a link
/// lies between that project and the file. `abs` is `path` made absolute.
///
/// The project is the one a config in this directory would be found in. A file mise does not
/// look for there, such as `.mise/mise.local.toml`, is its own root by name, which would leave a
/// linked `.mise` out of the directories checked; the config mise reads there, here
/// `.mise/config.toml`, takes it back to the project around it, as for a lockfile. Both are asked
/// and the outermost project wins: a link at the file alone makes that file's own root, `.mise`,
/// its project, and `.mise` may itself be a link out of the project. A root that is a link, such
/// as a `sub` holding `sub/mise.toml`, is checked from the project around it.
fn write_guard_project(path: &Path, abs: &Path) -> Option<PathBuf> {
    [
        config_root::linked_project_uncached(path),
        config_root::linked_lockfile_project(abs),
        config_root::project_around_linked_root(abs),
    ]
    .into_iter()
    .flatten()
    .min_by_key(|project| project.components().count())
}

/// Whether `destination`, the file [`checked_write_destination`] approved for a write to `path`,
/// is outside the project it checked the write against, through a link the project holds. Such a
/// write was approved by that project's trust, and the file it reached belongs to wherever the
/// link leads. A project that cannot be resolved counts as left.
fn write_leaves_its_project(path: &Path, destination: &Path) -> bool {
    let Ok(abs) = path.absolutize() else {
        return true;
    };
    let Some(project) = write_guard_project(path, &abs) else {
        return false;
    };
    !matches!(project.canonicalize(), Ok(project) if destination.starts_with(&project))
}

/// Whether the trust a write to `path` through a link out of its project needs was there before
/// this command: the trust of `linked_project`, the project the write was checked against, or of
/// the config's own trust root when there is none. Trust the command granted itself does not
/// count, and [`granted_by_this_command`] notes it for a trust root, never for a file in one.
fn trusted_before_this_command(path: &Path, linked_project: Option<&Path>) -> bool {
    match linked_project {
        Some(project) => is_trusted(project) && !trusted_by_this_command(project),
        None => vouches_for_project(path) && !trusted_by_this_command(&config_trust_root(path)),
    }
}

/// [`symlink_check_before_write`], returning the file the check approved: `path` in its
/// directory resolved, or the file its link leads to. Writing there rather than to `path` goes to
/// the destination this check saw even if a link changes afterwards. That narrows the window to
/// the write itself but does not close it: mise opens the file by its path, not through a
/// directory it holds open.
pub fn checked_write_destination(path: &Path) -> Result<PathBuf> {
    refuse_parent_dir_out_of_link("write", path)?;
    // The directory is resolved from the absolute path: a bare file name such as `mise.toml`
    // has an empty parent, which does not resolve. A directory the write is about to create is
    // resolved through the part of it that exists, so a link above it is judged where it leads.
    let abs = path.absolutize()?;
    let dir = abs.parent().map(file::desymlink_path);
    let linked_project = write_guard_project(path, &abs);
    let dir_leads_out = linked_project.as_ref().is_some_and(|project| {
        let project = project.canonicalize().ok();
        !matches!((&dir, project), (Some(dir), Some(project)) if dir.starts_with(&project))
    });
    // A directory link that stays in the project can still lead to global config, as a home
    // directory's `.mise` linked to `.config/mise` does, so that case is never waved through,
    // and neither is one that would create a global config file that does not exist yet.
    let to_global = || config::write_reaches_global_config_through_link(&abs);
    // When the state directory is inside the project, a directory link that stays in the project
    // can still lead into it, so no destination there is accepted.
    if !path.is_symlink() && !dir_leads_out && !to_global() {
        let destination = match (dir, abs.file_name()) {
            (Some(dir), Some(name)) => dir.join(name),
            _ => abs.to_path_buf(),
        };
        if in_state_dir(&destination) {
            return Err(err!(
                "refusing to write {} to {}: it is in mise's state directory. Write the config somewhere else, or replace the linked directory with a regular one",
                style::display_path_escaped(path),
                style::display_path_escaped(&destination)
            ));
        }
        return Ok(destination);
    }
    let target = file::atomic_write_target(path)?;
    let through = if path.is_symlink() {
        "its symlink"
    } else {
        "a linked directory"
    };
    let refuse = |why: &str| -> Result<PathBuf> {
        Err(err!(
            "refusing to write {} through {through} to {}: {why}. Write the file it links to directly, or replace the link with a regular file",
            style::display_path_escaped(path),
            style::display_path_escaped(&target)
        ))
    };
    let unresolved = target
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir));
    if unresolved || in_state_dir(&target) {
        return refuse("the target is in mise's state directory or cannot be resolved");
    }
    // Global config's root is the home directory, which holds the project too, so a project's
    // link to global config would pass every check below, and the trust it would need is the
    // home directory's. The project's author chose that link, and `-g` writes the same file.
    if to_global() {
        return refuse(
            "a project's link to global config is not followed. Write global config with `-g`",
        );
    }
    // Below a directory link that leaves the project, the config root and the link's own
    // directory resolve to wherever that link leads, so neither says the target stays.
    let root = config_root::config_root(path).canonicalize().ok();
    let in_root = !dir_leads_out
        && (root.is_some_and(|root| target.starts_with(root))
            || dir.is_some_and(|dir| target.starts_with(dir)));
    if in_root || config::is_global_config_write(path) {
        return Ok(target);
    }
    if !target.exists() {
        return refuse("the link leaves the config's directory and its target does not exist");
    }
    if Settings::safe_mode() {
        return refuse(
            "a link out of the config's directory is only followed for global config, or for a trusted project outside safe mode",
        );
    }
    // Only trust from before the command started covers a link out of the project. Trust the
    // command granted itself, however it was granted, came before anyone looked at where the
    // project's links lead: the prompt names the directory, not the files its links reach.
    // The trust asked for is the project's the path was checked against: when a link leaves it,
    // the config's own root is where the link leads, which may be another project the user
    // trusted, and an untrusted checkout must not write there on that project's trust.
    if trusted_before_this_command(path, linked_project.as_deref()) {
        return Ok(target);
    }
    // Paranoid mode approves a config by its content, which `mise trust` records for each file,
    // not for the directory whose trust is asked here, so only `trusted_config_paths` approves it.
    if let Some(project) = &linked_project
        && Settings::get().paranoid.config()
    {
        return Err(err!(
            "refusing to write {} through {through} to {}: the link leaves the project, and paranoid mode cannot approve it: it approves a file by its content, and a link inside a project is that project's to change. Check where the link leads, add {} to `trusted_config_paths` and run the command again, or replace the link with a regular file",
            style::display_path_escaped(path),
            style::display_path_escaped(&target),
            style::display_path_escaped(project)
        ));
    }
    let project = linked_project.unwrap_or_else(|| config_trust_root(path));
    Err(err!(
        "refusing to write {} through {through} to {}: the link leaves the project, and mise follows such a link only for a project that was trusted before this command. Check where the link leads, run `mise trust` in {} and run the command again, or replace the link with a regular file",
        style::display_path_escaped(path),
        style::display_path_escaped(&target),
        style::display_path_escaped(&project)
    ))
}

/// Refuses to `verb` `path` when a `..` in it goes up from a link (see
/// [`link_left_through_parent_dir`]) or from an existing file, which the system cannot open a
/// path through. Checked on the path as written, before it is made absolute: both would have
/// mise write a different file from the one the system opens for `path`.
pub fn refuse_parent_dir_out_of_link(verb: &str, path: &Path) -> Result<()> {
    if let Some(link) = link_left_through_parent_dir(path)? {
        return Err(err!(
            "refusing to {verb} {}: its `..` goes up from {}, a link, so it names the directory above where that link leads rather than the one it appears to. Use a path without `..`",
            style::display_path_escaped(path),
            style::display_path_escaped(&link)
        ));
    }
    refuse_parent_dir_out_of_file_in(path)
}

/// The link that `path` goes up from with `..`, if any. The system resolves `link/..` to the
/// directory above where the link leads, while [`Absolutize`] drops both by name, so a path such
/// as `linked/../mise.toml` opens one file and would be checked, and written, as another. Windows
/// resolves `..` by name too, and `std::path::absolute` already removes it there.
pub(crate) fn link_left_through_parent_dir(path: &Path) -> Result<Option<PathBuf>> {
    let mut prefix = PathBuf::new();
    for component in std::path::absolute(path)?.components() {
        match component {
            std::path::Component::ParentDir => {
                if config_root::is_link(&prefix) {
                    return Ok(Some(prefix));
                }
                prefix.pop();
            }
            std::path::Component::CurDir => {}
            component => prefix.push(component),
        }
    }
    Ok(None)
}

/// `path` made absolute with each `..` resolved as the system resolves it: a `..` that goes up
/// from a link goes to the directory above where the link leads, not above the link (see
/// [`link_left_through_parent_dir`]). A command that only reads `path` reads the file the system
/// opens for it, the one `cat` would show. A path with no `..` is made absolute by name.
///
/// A `..` after something that is not a directory, such as `file/..` or a link to a file, fails
/// as the system fails to open it, rather than naming the directory that holds the file.
pub fn absolutize_as_opened(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let has_parent_dir = absolute
        .components()
        .any(|component| component == std::path::Component::ParentDir);
    if !has_parent_dir {
        return Ok(path.absolutize()?.to_path_buf());
    }
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::ParentDir => {
                if config_root::is_link(&resolved) {
                    resolved = std::fs::canonicalize(&resolved)?;
                }
                refuse_parent_dir_out_of_file(&resolved, path)?;
                resolved.pop();
            }
            std::path::Component::CurDir => {}
            component => resolved.push(component),
        }
    }
    Ok(resolved)
}

/// Refuses to name `path` when the `..` that follows `dir` in it goes up from an existing file
/// rather than a directory. The system fails to open such a path, so neither a read nor a write
/// gives it the file the components spell with the `..` dropped.
fn refuse_parent_dir_out_of_file(dir: &Path, path: &Path) -> Result<()> {
    if dir.exists() && !dir.is_dir() {
        bail!(
            "{} is not a directory, so {} cannot be opened",
            style::display_path_escaped(dir),
            style::display_path_escaped(path)
        );
    }
    Ok(())
}

/// Refuses `path` when a `..` in it goes up from an existing file, as [`absolutize_as_opened`]
/// refuses to read it. Run by [`refuse_parent_dir_out_of_link`] once no link is left before a
/// `..`, so each directory above one is the one its name gives.
fn refuse_parent_dir_out_of_file_in(path: &Path) -> Result<()> {
    let mut prefix = PathBuf::new();
    for component in std::path::absolute(path)?.components() {
        match component {
            std::path::Component::ParentDir => {
                refuse_parent_dir_out_of_file(&prefix, path)?;
                prefix.pop();
            }
            std::path::Component::CurDir => {}
            component => prefix.push(component),
        }
    }
    Ok(())
}

/// Refuses to write task script `script`, found in a task directory of config root `root`,
/// through a link that leaves the root: the script itself, or a directory between the root and
/// the script. See [`script_check_before_remove`] for the rule. Returns the path to write: the
/// script with the links this check approved resolved, so the write goes where it passed.
pub fn script_check_before_write(script: &Path, root: &Path) -> Result<PathBuf> {
    script_link_check(script, root, true)
}

/// Refuses to remove task script `script`, found in a task directory of config root `root`,
/// through a directory link that leaves the root. Removing a script deletes its own link, not
/// what the link leads to, so only the directories are checked. Returns the path to remove: the
/// script in its directory resolved, so the removal goes to the directory this check approved.
///
/// The rule is [`symlink_check_before_write`]'s: a project's links come with its working tree, so
/// a linked `mise-tasks` would let its author choose which file `mise tasks rm` deletes or
/// `mise tasks add --file` writes. A link that stays in the root is followed. One that leaves it
/// is followed only for global or system config's own tasks, which the user links into place
/// themselves, or for a project outside safe mode that was trusted before this command started,
/// and never to create a file. A script outside the root, which an include named, is the
/// config's choice and is left alone.
pub fn script_check_before_remove(script: &Path, root: &Path) -> Result<PathBuf> {
    script_link_check(script, root, false)
}

/// [`script_check_before_write`] when `follow_own_link` is set, else
/// [`script_check_before_remove`]. Returns the path the change goes to.
fn script_link_check(script: &Path, root: &Path, follow_own_link: bool) -> Result<PathBuf> {
    let script = script.absolutize()?;
    let mut root = root.absolutize()?.into_owned();
    // A conf.d folder, and `.config/mise` with a `mise.toml` of its own, are config roots of
    // their own, but they sit in a project's directory, and a link there is the project's. When
    // the root or a directory above it, up to the project, is a link, the project is the
    // boundary, as it is for the root's trust and lockfile and for config writes.
    if let Some(project) = config_root::linked_project(&root.join("mise.toml")) {
        root = project;
    }
    let (Some(dir), Some(name)) = (script.parent(), script.file_name()) else {
        return Ok(script.into_owned());
    };
    let target = if follow_own_link {
        file::atomic_write_target(&script)?
    } else {
        dir.canonicalize()?.join(name)
    };
    // As for config writes: when the state directory is inside the project, a link that stays in
    // the project can still lead to a trust record.
    if in_state_dir(&target) {
        let verb = if follow_own_link { "write" } else { "remove" };
        return Err(err!(
            "refusing to {verb} task {} at {}: it is in mise's state directory. Replace the linked directory with a regular one",
            style::display_path_escaped(&script),
            style::display_path_escaped(&target)
        ));
    }
    let Ok(below_root) = script.strip_prefix(&root) else {
        return Ok(target);
    };
    if [&*dirs::CONFIG, &*dirs::SYSTEM_CONFIG]
        .into_iter()
        .any(|config_dir| config_dir.absolutize().is_ok_and(|d| script.starts_with(d)))
    {
        return Ok(target);
    }
    let own_link = follow_own_link && script.is_symlink();
    let dir_link = below_root
        .parent()
        .into_iter()
        .flat_map(Path::ancestors)
        .filter(|relative| !relative.as_os_str().is_empty())
        .any(|relative| config_root::is_link(&root.join(relative)));
    if !own_link && !dir_link {
        return Ok(target);
    }
    let (verb, through) = match (follow_own_link, own_link) {
        (false, _) => ("remove", "a linked directory"),
        (true, true) => ("write", "its symlink"),
        (true, false) => ("write", "a linked directory"),
    };
    let refuse = |why: &str| -> Result<PathBuf> {
        Err(err!(
            "refusing to {verb} task {} through {through} to {}: {why}",
            style::display_path_escaped(&script),
            style::display_path_escaped(&target)
        ))
    };
    // A link that stays in the root can still lead into global or system config, as a home
    // directory project's task linked to `.config/mise/config.toml` does. That config loads
    // without trust, and the project's author chose the link, so it is never followed there, as
    // a config write through such a link is not.
    if [&*dirs::CONFIG, &*dirs::SYSTEM_CONFIG]
        .into_iter()
        .any(|config_dir| {
            config_dir
                .canonicalize()
                .is_ok_and(|dir| target.starts_with(dir))
        })
        || config::is_global_config_write(&target)
    {
        return refuse(
            "the link leads into global config, which loads without trust. Edit global config directly",
        );
    }
    if root
        .canonicalize()
        .is_ok_and(|root| target.starts_with(root))
    {
        return Ok(target);
    }
    if target.symlink_metadata().is_err() {
        return refuse(
            "the link leaves the project and its target does not exist. Replace the link with a regular directory",
        );
    }
    if Settings::safe_mode() {
        return refuse(
            "a link out of the project is only followed for global config, or for a trusted project outside safe mode",
        );
    }
    if is_trusted(&root) && !trusted_by_this_command(&root) {
        return Ok(target);
    }
    // Paranoid mode approves a config by its content, which `mise trust` records for each file,
    // not for the directory. It does not load a task reached through a link inside a project
    // either (see `ensure_trust_can_approve`), so only `trusted_config_paths` approves the link.
    if Settings::get().paranoid.config() {
        return refuse(&format!(
            "the link leaves the project, and paranoid mode cannot approve it: it approves a file by its content, and a link inside a project is that project's to change. Replace the link with a regular directory, or add {} to `trusted_config_paths`",
            style::display_path_escaped(&root)
        ));
    }
    refuse(&format!(
        "the link leaves the project, and mise follows such a link only for a project that was trusted before this command. Check where the link leads, run `mise trust` in {} and run the command again, or replace the link",
        style::display_path_escaped(&root)
    ))
}

/// Whether a config file, as it is on disk, loads only once trusted.
pub(crate) fn config_requires_trust(path: &Path) -> bool {
    if config::is_tool_versions_file(path)
        || matches!(
            detect_config_file_type_by_filename(path),
            Some(ConfigFileType::ToolVersions)
        )
    {
        ToolVersions::path_requires_trust(path)
    } else {
        !MiseToml::path_is_trust_exempt(path)
    }
}

/// Synchronizes the derived monorepo marker used to trust descendant configs.
///
/// The marker outlives the run, so it is only written for a root that is
/// trusted: a root that merely loaded is not, since safe mode loads config
/// nobody trusted. CI trusts everything and records nothing, so it leaves the
/// marker alone.
pub(crate) fn set_monorepo_root_marker(path: &Path, enabled: bool) -> Result<()> {
    if *mise_util::env::IS_CI {
        return Ok(());
    }
    let config_root = config_trust_root(path);
    let enabled = enabled && is_trusted(&config_root);
    // The marker is written under the current name, also for a root whose record has an older
    // one; `trusted_monorepo_ancestor` reads an older name's marker only until this runs.
    let hashed_path = dirs::TRUSTED_CONFIGS.join(hashed_path_filename(&config_root));
    let monorepo_marker = with_appended_extension(&hashed_path, "monorepo");
    if enabled && !monorepo_marker.exists() {
        file::create_dir_all(monorepo_marker.parent().unwrap())?;
        file::write(&monorepo_marker, "")?;
    } else if !enabled
        && remove_monorepo_markers(&config_root, &monorepo_marker)?
        && let Ok(config_root) = config_root.canonicalize()
    {
        IS_TRUSTED
            .lock()
            .unwrap()
            .retain(|path| path == &config_root || !path.starts_with(&config_root));
    }
    Ok(())
}

/// Removes `marker`, the current-name monorepo marker of `config_root`, and any marker beside one
/// of its records under an older name, which [`trusted_monorepo_ancestor`] still reads. Returns
/// whether one was removed.
fn remove_monorepo_markers(config_root: &Path, marker: &Path) -> Result<bool> {
    remove_by!("2027.11.0", "legacy-trust-record-names");
    let legacy = legacy_records(&dirs::TRUSTED_CONFIGS, &record_identity(config_root))
        .into_iter()
        .map(|record| with_appended_extension(&record, "monorepo"));
    let mut removed = false;
    for marker in std::iter::once(marker.to_path_buf()).chain(legacy) {
        if marker.exists() {
            file::remove_file(&marker)?;
            removed = true;
        }
    }
    Ok(removed)
}

/// The paths strictly below `dir` that have a trust record, whether or not they are still on
/// disk: a config root that the current checkout lacks keeps its record, and gets it back when
/// another branch brings its config back.
pub fn trusted_paths_below(dir: &Path) -> Vec<PathBuf> {
    let dir = record_identity(dir);
    file::ls(&dirs::TRUSTED_CONFIGS)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|record| record_target(&record))
        .filter(|target| target != &dir && target.starts_with(&dir))
        .collect()
}

pub fn untrust(path: &Path) -> jdx_err::Result<()> {
    untrust_recorded(&record_identity(path))
}

/// Removes the trust and ignore records of `identity`, a path as a record holds it: resolved
/// when it was recorded, and not resolved again here. A recorded path that has since become a
/// link loses its own records this way, while [`untrust`] would resolve the link and remove the
/// records of the file it leads to, which can be another checkout's.
pub fn untrust_recorded(identity: &Path) -> jdx_err::Result<()> {
    for ignore_path in records_of_identity(&dirs::IGNORED_CONFIGS, identity) {
        file::remove_file(&ignore_path)?;
    }
    IS_IGNORED.lock().unwrap().remove(identity);
    let _lock = lock_trust_records()?;
    // The current name also covers sidecars left without a record, such as the monorepo marker
    // of a root trusted through `trusted_config_paths`.
    let current = dirs::TRUSTED_CONFIGS.join(record_name(identity));
    let mut records = records_of_identity(&dirs::TRUSTED_CONFIGS, identity);
    if !records.contains(&current) {
        records.push(current);
    }
    for hashed_path in records {
        if record_points_at(&hashed_path, identity) {
            file::remove_file(&hashed_path)?;
        }
        for ext in ["hash", "monorepo", ENV_FILE_APPROVAL, FILE_APPROVAL] {
            let sidecar = with_appended_extension(&hashed_path, ext);
            if sidecar.exists() {
                file::remove_file(&sidecar)?;
            }
        }
    }
    Ok(())
}

/// Trusts the trust root `path` in every checkout of its git repository: the main checkout and
/// every linked worktree, present and future, including worktrees of a bare repository. Returns
/// the repository's git dir, or None when `path` is not in a checkout of one.
///
/// The record stays in mise's own trust store, keyed by the repository's git dir and the path
/// within a checkout, so it covers that one path in each checkout, as sharing trust with a main
/// checkout does, and never travels with a copy of the repository.
pub fn trust_in_worktrees(path: &Path) -> Result<Option<PathBuf>> {
    let Some(repo_path) = crate::git::repository_path(&path.canonicalize()?) else {
        return Ok(None);
    };
    rm_ignored(path.to_path_buf())?;
    let record = worktrees_trust_path(&repo_path);
    if !record.exists() {
        file::create_dir_all(&*dirs::TRUSTED_CONFIGS)?;
        // Pointing at the repository lets `mise prune --configs` remove the record with it.
        file::make_symlink_or_file(&repo_path.common_dir, &record)?;
    }
    Ok(Some(repo_path.common_dir))
}

/// Removes the record [`trust_in_worktrees`] keeps for `path`. Returns whether there was one.
pub fn untrust_in_worktrees(path: &Path) -> Result<bool> {
    let Some(repo_path) = path
        .canonicalize()
        .ok()
        .and_then(|path| crate::git::repository_path(&path))
    else {
        return Ok(false);
    };
    let record = worktrees_trust_path(&repo_path);
    if record.exists() {
        file::remove_file(&record)?;
        return Ok(true);
    }
    Ok(false)
}

/// Whether `path` is trusted for every checkout of its repository by [`trust_in_worktrees`].
pub fn is_trusted_in_worktrees(path: &Path) -> bool {
    path.canonicalize()
        .ok()
        .and_then(|path| crate::git::repository_path(&path))
        .is_some_and(|repo_path| worktrees_trust_path(&repo_path).exists())
}

/// generates a path like ~/.mise/trusted-configs/worktrees-3e8b8c44c3
///
/// The prefix keeps these apart from the records of single paths, whose names start with the
/// trusted path's parent directory and file name.
///
/// The key joins the two paths with a NUL, which no path contains, rather than hashing them one
/// after the other: `Path` hashes its components without marking where the path ends, so two
/// different splits of the same components would otherwise share one record.
fn worktrees_trust_path(repo_path: &crate::git::RepositoryPath) -> PathBuf {
    let mut key = repo_path.common_dir.as_os_str().to_owned();
    key.push("\0");
    key.push(repo_path.relative.as_os_str());
    dirs::TRUSTED_CONFIGS.join(format!("worktrees-{}", hash_to_str(&key)))
}

/// The trust record for `path`, e.g. `~/.local/state/mise/trusted-configs/dir-file-<sha256>`.
#[cfg(test)]
fn trust_path(path: &Path) -> PathBuf {
    record_path(&dirs::TRUSTED_CONFIGS, path)
}

fn ignore_path(path: &Path) -> PathBuf {
    record_path(&dirs::IGNORED_CONFIGS, path)
}

/// Whether `path` has a trust record of its own: one whose stored target is `path`. A record
/// name is derived from the path, so a file of that name proves nothing until its target is
/// compared.
#[cfg(test)]
fn has_trust_record(path: &Path) -> bool {
    TrustRecord::find(&record_identity(path)).owned
}

/// The file in `dir` that holds the record for `path`: the current name, or an older name whose
/// record points at `path`. `.hash` and `.monorepo` sidecars sit beside the record it returns.
fn record_path(dir: &Path, path: &Path) -> PathBuf {
    RecordLookup::in_dir(dir, &record_identity(path)).path
}

/// Where the record for a path is and whether it is that path's own, looked up once.
struct RecordLookup {
    path: PathBuf,
    /// Whether the record stores the path it is looked up for as its target. A record name is
    /// derived from the path, so a file of that name proves nothing until its target is compared.
    owned: bool,
    /// Whether the record has a name that mise 2026.11.14 and earlier used.
    legacy: bool,
}

impl RecordLookup {
    /// The record in `dir` for `identity`, a path already resolved by [`record_identity`].
    fn in_dir(dir: &Path, identity: &Path) -> Self {
        let current = dir.join(record_name(identity));
        if let Some(target) = record_target(&current) {
            let owned = target == identity;
            return Self {
                path: current,
                owned,
                legacy: false,
            };
        }
        match legacy_records(dir, identity).into_iter().next() {
            Some(path) => Self {
                path,
                owned: true,
                legacy: true,
            },
            None => Self {
                path: current,
                owned: false,
                legacy: false,
            },
        }
    }
}

/// A path's trust record, with the sidecars a trust check reads.
type TrustRecord = RecordLookup;

impl TrustRecord {
    /// The trust record of `identity`, a path already resolved by [`record_identity`].
    fn find(identity: &Path) -> Self {
        Self::in_dir(&dirs::TRUSTED_CONFIGS, identity)
    }

    fn sidecar(&self, ext: &str) -> PathBuf {
        with_appended_extension(&self.path, ext)
    }

    /// Whether the record is bound to the content of a file.
    fn has_hash(&self) -> bool {
        self.owned && self.sidecar("hash").exists()
    }

    /// Whether the record approves its file as an env file only. [`trust`] writes that marker
    /// only together with a hash, so a record without one is not looked at further.
    ///
    /// mise 2026.11.14 and earlier wrote no marker, and recorded an env file approval exactly as
    /// it recorded paranoid trust in a config file: a record with a hash. Such a record under an
    /// old name does not say which one the user approved, so it counts only as the narrower one,
    /// an env file approval. A config trusted that way is asked about again once, and trusting
    /// it moves the record to the current name.
    fn is_env_file_approval(&self) -> bool {
        remove_by!("2027.11.0", "legacy-trust-record-names");
        self.has_hash() && (self.legacy || self.sidecar(ENV_FILE_APPROVAL).exists())
    }

    /// Whether the record was written for a file.
    fn is_for_file(&self) -> bool {
        self.owned && self.sidecar(FILE_APPROVAL).exists()
    }

    /// Whether the record has a hash and `path` still has the content it approved.
    fn matches_content(&self, path: &Path) -> jdx_err::Result<bool> {
        if !self.owned {
            return Ok(false);
        }
        let hash = match std::fs::read_to_string(self.sidecar("hash")) {
            Ok(hash) => hash,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => Err(err)?,
        };
        let current = match hash_of_read_content(path) {
            Some(read) => read,
            None => hash_of_regular_file(path)?,
        };
        Ok(hash == current)
    }
}

/// The sha256 of the file at `path`, read as a config file is: only a regular file, opened
/// without blocking, and no more than [`crate::file::CONFIG_FILE_LIMIT`]. A trust check runs
/// before the file is read for use, where a pipe put in an approved file's place would
/// otherwise hang completion and every other command that only looks at a task.
fn hash_of_regular_file(path: &Path) -> jdx_err::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let file = crate::file::open_regular_file(path)
        .map_err(|err| jdx_err::err!("hashing {}: {err}", display_path(path)))?;
    let mut body = Vec::new();
    file.take(crate::file::CONFIG_FILE_LIMIT + 1)
        .read_to_end(&mut body)?;
    if body.len() as u64 > crate::file::CONFIG_FILE_LIMIT {
        jdx_err::bail!("not hashing {}: it is too large", display_path(path));
    }
    Ok(hex::encode(Sha256::digest(&body)))
}

thread_local! {
    /// The canonical path of a file a caller already read, with the hash of the text it read,
    /// while [`is_path_trusted_for_content`] checks it.
    static READ_CONTENT: std::cell::RefCell<Option<(PathBuf, String)>> =
        const { std::cell::RefCell::new(None) };
}

/// The hash of the text read from `path`, when [`is_path_trusted_for_content`] is checking it.
fn hash_of_read_content(path: &Path) -> Option<String> {
    READ_CONTENT.with(|read| {
        let read = read.borrow();
        let (read_path, hash) = read.as_ref()?;
        (path.canonicalize().ok().as_ref() == Some(read_path)).then(|| hash.clone())
    })
}

/// [`is_path_trusted`] for `content`, the text the caller read from `path` and is about to use.
///
/// Where trust is bound to the file's content (the paranoid `config` category, or a record
/// with a hash), it is judged by the hash of that text instead of the file read again. The file
/// can change between two reads, and then what was checked is not what is used.
pub fn is_path_trusted_for_content(path: &Path, content: &str) -> bool {
    trusted_for_content(path, content, is_path_trusted)
}

/// [`is_path_trusted_for_content`] for `path`, a file the caller knows is a script: see
/// [`is_script_trusted`].
pub fn is_script_trusted_for_content(path: &Path, content: &str) -> bool {
    trusted_for_content(path, content, is_script_trusted)
}

fn trusted_for_content(path: &Path, content: &str, check: fn(&Path) -> bool) -> bool {
    struct Forget;
    impl Drop for Forget {
        fn drop(&mut self) {
            READ_CONTENT.with(|read| read.borrow_mut().take());
        }
    }
    let Ok(canonical) = path.canonicalize() else {
        return false;
    };
    let hash = hash::hash_sha256_to_str(content);
    READ_CONTENT.with(|read| *read.borrow_mut() = Some((canonical, hash)));
    let _forget = Forget;
    check(path)
}

/// The records in `dir` that hold `identity`, a path already resolved, under its current name
/// and under the older names.
fn records_of_identity(dir: &Path, identity: &Path) -> Vec<PathBuf> {
    let current = dir.join(record_name(identity));
    let mut records = vec![];
    if record_points_at(&current, identity) {
        records.push(current);
    }
    records.extend(legacy_records(dir, identity));
    records
}

remove_by!("2027.11.0", "legacy-trust-record-names");

/// Records under the names that mise 2026.11.14 and earlier used, which hash the path with
/// `Hash`. That hash skips separators, so different paths can share a name, and a record found
/// under one counts only when it points at `identity`.
fn legacy_records(dir: &Path, identity: &Path) -> Vec<PathBuf> {
    let hash = hash_to_str(&identity);
    [hash_to_str(&hash), prefixed_record_name(identity, hash)]
        .into_iter()
        .map(|name| dir.join(name))
        .filter(|record| record_points_at(record, identity))
        .collect()
}

/// Whether the record file `record` stores `identity` as its target.
fn record_points_at(record: &Path, identity: &Path) -> bool {
    record_target(record).is_some_and(|target| target == identity)
}

/// The path the record file `record` stores, or `None` when there is no such file. Records are
/// symlinks, read with one call; only something else at that name, such as the plain file holding
/// the path that Windows gets, is read the slower way.
fn record_target(record: &Path) -> Option<PathBuf> {
    match std::fs::read_link(record) {
        Ok(target) => Some(target),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => file::resolve_symlink(record).ok().flatten(),
    }
}

/// The path a record is named for and points at.
fn record_identity(path: &Path) -> PathBuf {
    // canonicalize needs access to every ancestor, which a sandbox can deny (e.g. Codex
    // "workspace write" on Windows), so fall back to the absolute path instead of panicking.
    path.canonicalize()
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Appends an extension to a path without replacing existing dots in the filename.
/// Unlike `Path::with_extension`, this preserves the full filename.
/// e.g. "foo-bar.toml-abc123" + "hash" → "foo-bar.toml-abc123.hash"
///
/// NOTE: This changes the filename convention for .hash and .monorepo files.
/// Existing files from prior versions will not be found, requiring a one-time
/// re-trust of previously trusted configs after upgrade.
pub fn with_appended_extension(path: &Path, ext: &str) -> PathBuf {
    let mut os_string = path.as_os_str().to_owned();
    os_string.push(".");
    os_string.push(ext);
    PathBuf::from(os_string)
}

/// The file name of the trust and ignore records for `path`: the parent and file names, for
/// people reading the directory, then the SHA-256 of the whole path's bytes, which tells apart
/// paths that the readable part does not.
fn hashed_path_filename(path: &Path) -> String {
    record_name(&record_identity(path))
}

/// [`hashed_path_filename`] for a path already resolved by [`record_identity`], which needs no
/// filesystem call.
fn record_name(identity: &Path) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(identity.as_os_str().as_encoded_bytes());
    let hash = digest.iter().map(|b| format!("{b:02x}")).collect();
    prefixed_record_name(identity, hash)
}

fn prefixed_record_name(identity: &Path, hash: String) -> String {
    let trunc_str = |s: &OsStr| s.to_string_lossy().chars().take(20).collect::<String>();
    let parent = identity.parent().and_then(|p| p.file_name()).map(trunc_str);
    let filename = identity.file_name().map(trunc_str);
    [parent, filename, Some(hash)]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("-")
}

pub(crate) fn matching_idiomatic_filenames<'a>(
    path: &Path,
    filenames: impl IntoIterator<Item = &'a str>,
) -> Vec<&'a str> {
    let matches = filenames
        .into_iter()
        .filter(|filename| path.ends_with(filename))
        .collect::<Vec<_>>();
    let max_components = matches
        .iter()
        .map(|filename| Path::new(filename).components().count())
        .max()
        .unwrap_or_default();
    matches
        .into_iter()
        .filter(|filename| Path::new(filename).components().count() == max_components)
        .collect()
}

fn path_matches_registry_idiomatic(path: &Path) -> bool {
    let filenames = REGISTRY
        .values()
        .flat_map(|rt| rt.idiomatic_files.iter().map(|file| file.path));
    !matching_idiomatic_filenames(path, filenames).is_empty()
}

fn registry_tool_matches_idiomatic_path(tool: &str, path: &Path) -> bool {
    REGISTRY.get(tool).is_some_and(|registry_tool| {
        let filenames = registry_tool.idiomatic_files.iter().map(|file| file.path);
        !matching_idiomatic_filenames(path, filenames).is_empty()
    })
}

/// Registry fallback for paths whose matching backends are not enabled and therefore not queried.
fn path_is_disabled_registry_idiomatic(
    path: &Path,
    settings: &IdiomaticVersionFileSettings,
) -> bool {
    path_matches_registry_idiomatic(path)
        && matching_idiomatic_filenames(path, enabled_registry_files(settings)).is_empty()
}

/// The registry tools that can read the version file at `path`, whether or not they are enabled.
pub(crate) fn registry_tools_reading(path: &Path) -> BTreeSet<&'static str> {
    REGISTRY
        .values()
        .filter(|rt| rt.idiomatic_files.iter().any(|f| path.ends_with(f.path)))
        .map(|rt| rt.short)
        .collect()
}

/// Version files to consider for shim registration without starting plugin backends.
pub(crate) fn enabled_registry_files(settings: &IdiomaticVersionFileSettings) -> Vec<&'static str> {
    REGISTRY
        .values()
        .filter(|rt| settings.enable_tools.contains(rt.short))
        .flat_map(|rt| {
            rt.idiomatic_files
                .iter()
                .filter(|file| {
                    !super::idiomatic_version_file_disabled(
                        &settings.disable_files,
                        rt.short,
                        file.path,
                    )
                })
                .map(|file| file.path)
        })
        .collect()
}

enum IdiomaticBackendDetection {
    Recognized(Vec<Arc<dyn Backend>>),
    Disabled,
    NoMatch,
}

async fn detect_idiomatic_backends(
    path: &Path,
    settings: &IdiomaticVersionFileSettings,
) -> Result<IdiomaticBackendDetection> {
    // Idiomatic version files are opt-in per tool. Skipping non-enabled backends is
    // also what keeps `idiomatic_filenames()` from booting a Lua VM for every
    // installed vfox plugin on every invocation just to classify a config path.
    if settings.enable_tools.is_empty() {
        return Ok(IdiomaticBackendDetection::NoMatch);
    }
    let mut first_error = None;
    let mut unseen_tools = settings.enable_tools.clone();
    let mut disabled_filenames = BTreeSet::new();
    let mut backends_by_filename = BTreeMap::<String, Vec<Arc<dyn Backend>>>::new();
    for b in backend::list() {
        if !settings.enable_tools.contains(b.id()) {
            continue;
        }
        unseen_tools.remove(b.id());
        match b.idiomatic_filenames().await {
            Ok(filenames) => {
                for filename in filenames {
                    if super::idiomatic_version_file_disabled(
                        &settings.disable_files,
                        b.id(),
                        &filename,
                    ) {
                        disabled_filenames.insert(filename);
                        continue;
                    }
                    backends_by_filename
                        .entry(filename)
                        .or_default()
                        .push(b.clone());
                }
            }
            Err(err) => {
                debug!("idiomatic_filenames failed for {}: {:?}", b, err);
                if first_error.is_none() {
                    first_error = Some(err.wrap_err(format!(
                        "failed to discover idiomatic filenames for {}",
                        b.id()
                    )));
                }
            }
        }
    }
    let mut seen = HashSet::new();
    let backends =
        matching_idiomatic_filenames(path, backends_by_filename.keys().map(String::as_str))
            .into_iter()
            .flat_map(|filename| backends_by_filename.get(filename).into_iter().flatten())
            .filter(|backend| seen.insert(backend.id().to_string()))
            .cloned()
            .collect::<Vec<_>>();
    if !backends.is_empty() {
        return Ok(IdiomaticBackendDetection::Recognized(backends));
    }
    if let Some(err) = first_error {
        return Err(err);
    }
    if let Some(tool) = unseen_tools
        .into_iter()
        .find(|tool| registry_tool_matches_idiomatic_path(tool, path))
    {
        return Err(err!(
            "enabled idiomatic backend {tool} is not available for discovery"
        ));
    }
    if !matching_idiomatic_filenames(path, disabled_filenames.iter().map(String::as_str)).is_empty()
    {
        return Ok(IdiomaticBackendDetection::Disabled);
    }
    Ok(IdiomaticBackendDetection::NoMatch)
}

/// Detect a config type that is determined solely by its filename.
pub(super) fn detect_config_file_type_by_filename(path: &Path) -> Option<ConfigFileType> {
    let filename = path.file_name().and_then(|f| f.to_str())?;
    if env::MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES
        .as_ref()
        .is_some_and(|filenames| filenames.contains(filename))
        || env::MISE_DEFAULT_TOOL_VERSIONS_FILENAME.as_str() == filename
    {
        return Some(ConfigFileType::ToolVersions);
    }
    if env::MISE_OVERRIDE_CONFIG_FILENAMES.contains(filename)
        || env::MISE_DEFAULT_CONFIG_FILENAME.as_str() == filename
    {
        return Some(ConfigFileType::MiseToml);
    }
    None
}

/// Whether the filename alone marks the file as mise TOML configuration,
/// including names chosen with `MISE_OVERRIDE_CONFIG_FILENAMES`.
pub fn is_mise_toml_filename(path: &Path) -> bool {
    matches!(
        detect_config_file_type_by_filename(path),
        Some(ConfigFileType::MiseToml)
    )
}

/// Whether config loading skips `path` because it is a version file linked to
/// a file of another name, see [`diagnostic::links_to_another_name`]. A
/// version file is a file found under one of `idiomatic_filenames`, or a
/// tool-versions file by name, as loading decides it. Discovery finds everything
/// else under a mise TOML filename, which that rule does not cover.
pub(crate) fn is_skipped_version_file_link(path: &Path, idiomatic_filenames: &[&str]) -> bool {
    // Idiomatic filenames first: `parse_config_file` hands a path that matches
    // one to the idiomatic parser even when a mise TOML filename matches too.
    let is_version_file = idiomatic_filenames.iter().any(|f| path.ends_with(f))
        || matches!(
            detect_config_file_type_by_filename(path),
            Some(ConfigFileType::ToolVersions)
        );
    is_version_file && diagnostic::links_to_another_name(path)
}

/// Detect a config file while preserving disabled and backend-discovery outcomes.
pub(super) async fn detect_config_file_with_settings(
    path: &Path,
    settings: &IdiomaticVersionFileSettings,
) -> ConfigFileDetection {
    if let Some(config_type) = detect_config_file_type_by_filename(path) {
        return ConfigFileDetection::Recognized(config_type);
    }
    let filename = path
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or("mise.toml");

    let registry_idiomatic = path_matches_registry_idiomatic(path);
    match detect_idiomatic_backends(path, settings).await {
        Ok(IdiomaticBackendDetection::Recognized(backends)) => {
            ConfigFileDetection::Recognized(ConfigFileType::IdiomaticVersion(backends))
        }
        Ok(IdiomaticBackendDetection::Disabled) => ConfigFileDetection::DisabledIdiomatic,
        Ok(IdiomaticBackendDetection::NoMatch)
            if path_is_disabled_registry_idiomatic(path, settings) =>
        {
            ConfigFileDetection::DisabledIdiomatic
        }
        Ok(IdiomaticBackendDetection::NoMatch) if registry_idiomatic => {
            ConfigFileDetection::Unknown
        }
        Ok(IdiomaticBackendDetection::NoMatch) if filename.ends_with(".toml") => {
            ConfigFileDetection::Recognized(ConfigFileType::MiseToml)
        }
        Ok(IdiomaticBackendDetection::NoMatch) => ConfigFileDetection::Unknown,
        // An unrelated enabled backend failure must not prevent ordinary TOML parsing.
        Err(_) if filename.ends_with(".toml") && !registry_idiomatic => {
            ConfigFileDetection::Recognized(ConfigFileType::MiseToml)
        }
        Err(err) => ConfigFileDetection::DiscoveryFailed(err.wrap_err(format!(
            "failed to classify config file {}",
            display_path(path)
        ))),
    }
}

impl Display for dyn ConfigFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let toolset = self.to_toolset().unwrap().to_string();
        write!(f, "{}: {toolset}", display_path(self.get_path()))
    }
}

impl PartialEq for dyn ConfigFile {
    fn eq(&self, other: &Self) -> bool {
        self.get_path() == other.get_path()
    }
}

impl Eq for dyn ConfigFile {}

impl Hash for dyn ConfigFile {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.get_path().hash(state);
    }
}

pub use mise_config::task::TaskConfig;

pub use mise_config::tool_config::ToolConfig;

/// Turn the deprecated spellings mise-config's parsers accept into mise's warnings, with the
/// ids, versions and messages mise has always used.
pub(crate) fn register_deprecation_handler() {
    mise_config::deprecation::set_handler(|deprecation| {
        use mise_config::deprecation::Deprecation;
        match deprecation {
            Deprecation::ToolVersionAliases => deprecated!(
                "TOOL_VERSION_ALIASES",
                "tool version aliases should be `alias.<TOOL>.versions.<FROM> = <TO>`, not `alias.<TOOL>.<FROM> = <TO>`"
            ),
        }
    });
}

/// Deliberately not `#[cfg(unix)]` like the module below: the bug these cover is
/// one that only shows up once `canonicalize` rewrites the path, which is the
/// normal case on Windows.
#[cfg(test)]
mod ignored_config_path_tests {
    use super::*;

    /// The setting is written as an ordinary path while the candidate can arrive
    /// canonicalized — `is_trusted` passes one straight in. On Windows that is a
    /// `\\?\` verbatim path; on macOS a tempdir under `/var` resolves to
    /// `/private/var`. Neither matches a plainly-written prefix, so the two sides
    /// have to be resolved together.
    #[test]
    fn plain_entry_matches_canonicalized_candidate() {
        let tmp = tempfile::tempdir().unwrap();
        let ignored_dir = tmp.path().join("cfgdir");
        std::fs::create_dir_all(&ignored_dir).unwrap();
        let cfg = ignored_dir.join("config.toml");
        std::fs::write(&cfg, "").unwrap();

        let ignored = vec![ignored_dir];
        assert!(path_is_under_any(&cfg, &ignored));
        assert!(path_is_under_any(&cfg.canonicalize().unwrap(), &ignored));
    }

    #[test]
    fn sibling_directory_is_not_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let ignored_dir = tmp.path().join("cfgdir");
        let other_dir = tmp.path().join("other");
        std::fs::create_dir_all(&ignored_dir).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();
        let cfg = other_dir.join("config.toml");
        std::fs::write(&cfg, "").unwrap();

        let ignored = vec![ignored_dir];
        assert!(!path_is_under_any(&cfg, &ignored));
        assert!(!path_is_under_any(&cfg.canonicalize().unwrap(), &ignored));
    }

    /// The same defect without leaving unix: an entry that reaches its directory
    /// through a symlink never matches a candidate expressed by its real path.
    ///
    /// This is the case that fails on an ordinary Linux runner. The test above
    /// only bites where the platform rewrites the path on its own — a `\\?\`
    /// prefix on Windows, `/var` → `/private/var` on macOS — so on Linux it
    /// passes with or without the fix.
    #[cfg(unix)]
    #[test]
    fn symlinked_entry_matches_real_candidate() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path().join("target");
        let ignored_link = tmp.path().join("ignored-link");
        std::fs::create_dir_all(&target_dir).unwrap();
        symlink(&target_dir, &ignored_link).unwrap();

        let cfg = target_dir.join("config.toml");
        std::fs::write(&cfg, "").unwrap();

        let ignored = vec![ignored_link];
        // The as-written pass cannot see through the link...
        assert!(!cfg.starts_with(&ignored[0]));
        // ...so only resolving both sides finds the match.
        assert!(path_is_under_any(&cfg, &ignored));
    }

    /// A path that does not exist cannot be canonicalized, so the as-written
    /// comparison is the only one that can match it.
    #[test]
    fn missing_path_still_matches_as_written() {
        let tmp = tempfile::tempdir().unwrap();
        let ignored_dir = tmp.path().join("cfgdir");

        let ignored = vec![ignored_dir.clone()];
        assert!(path_is_under_any(
            &ignored_dir.join("config.toml"),
            &ignored
        ));
        assert!(!path_is_under_any(
            &tmp.path().join("other").join("config.toml"),
            &ignored
        ));
    }

    #[test]
    fn recursive_glob_matches_config_path_but_not_sibling_name() {
        let root = tempfile::tempdir().unwrap();
        let pattern = root.path().join("vendor").join("**").join("mise.toml");
        let matcher = IgnoredConfigPathMatcher::new(&[pattern]);

        assert!(matcher.is_match(&root.path().join("vendor/jj/.config/mise.toml")));
        assert!(!matcher.is_match(&root.path().join("vendor/jj/.config/.mise.toml")));
    }

    #[test]
    fn brace_glob_matches_each_alternative() {
        let root = tempfile::tempdir().unwrap();
        let pattern = root.path().join("{vendor,third_party}/**/mise.toml");
        let matcher = IgnoredConfigPathMatcher::new(&[pattern]);

        assert!(matcher.is_match(&root.path().join("vendor/jj/mise.toml")));
        assert!(matcher.is_match(&root.path().join("third_party/jj/mise.toml")));
        assert!(!matcher.is_match(&root.path().join("src/jj/mise.toml")));
    }

    /// A project `.miserc.toml` supplies these patterns without trust, so one
    /// that globset cannot compile is kept as a literal path instead of taking
    /// the process down.
    #[test]
    fn glob_that_cannot_be_compiled_is_kept_as_a_literal() {
        let nested = |depth: usize| format!("/x/{}b{}", "{a,".repeat(depth), "}".repeat(depth));
        for pattern in [
            // past the regex parser's nesting limit
            nested(125),
            // deep enough to overflow the stack in globset's glob-to-regex pass
            nested(100_000),
            // 1000 levels again, each `{` followed by a `}` that closes nothing
            format!("/x/{}b{}", r"{\}".repeat(1000), "}".repeat(1000)),
            format!("/x/{}b{}", "{[}]".repeat(1000), "}".repeat(1000)),
            // past the size limit of the compiled regex
            format!("/x/{}", "?".repeat(2_000_000)),
        ] {
            let path = PathBuf::from(pattern);
            let matcher = IgnoredConfigPathMatcher::new(std::slice::from_ref(&path));
            assert!(matcher.globs.is_empty());
            assert_eq!(matcher.literals, [path]);
        }
    }

    #[test]
    fn path_glob_at_the_limits_still_compiles() {
        let nested = |depth: usize| format!("{}b{}", "{a,".repeat(depth), "}".repeat(depth));
        assert!(compile_path_glob(&nested(GLOB_MAX_BRACES)).is_ok());
        assert!(compile_path_glob(&nested(GLOB_MAX_BRACES + 1)).is_err());
        assert!(compile_path_glob(&"?".repeat(GLOB_MAX_LEN)).is_ok());
        assert!(compile_path_glob(&"?".repeat(GLOB_MAX_LEN + 1)).is_err());
    }

    #[test]
    fn literal_entries_keep_directory_prefix_behavior() {
        let root = tempfile::tempdir().unwrap();
        let ignored = root.path().join("vendor");
        let matcher = IgnoredConfigPathMatcher::new(&[ignored]);

        assert!(matcher.is_match(&root.path().join("vendor/jj/mise.toml")));
        assert!(!matcher.is_match(&root.path().join("vendor-other/mise.toml")));
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::collections::BTreeSet;

    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn only_windows_has_paths_with_plain_backslashes() {
        for (path, unix, windows) in [
            ("~/p/bat-1.0", true, true),
            (r"C:\p\bat", false, true),
            (r"~/c\d", false, true),
            ("~/a b", false, false),
            ("~/a$b", false, false),
        ] {
            assert_eq!(is_plain_in_shells(path, false), unix, "{path}");
            assert_eq!(is_plain_in_shells(path, true), windows, "{path}");
        }
    }

    #[test]
    fn only_tool_requests_that_take_effect_count_toward_the_bound() {
        let _settings = crate::test::SettingsGuard::lock();
        let files = |sizes: &[(&str, usize)]| {
            sizes
                .iter()
                .map(|(tool, n)| (Arc::new(BackendArg::from(*tool)), vec![(); *n]))
                .collect::<IndexMap<_, _>>()
        };
        let path = Path::new("mise.toml");
        // What each file keeps, and the total.
        let total = |stack: &[&[(&str, usize)]]| {
            let mut effective = EffectiveToolRequests::default();
            let kept = stack
                .iter()
                .map(|file| {
                    if effective.is_full() {
                        return vec![];
                    }
                    let mut tools = files(file);
                    effective.add(path, &mut tools, Vec::len);
                    tools.keys().map(|ba| ba.short.clone()).collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            (kept, effective.count)
        };

        // a project replaces the 600 node versions two parents request
        let parents: &[&[(&str, usize)]] = &[&[("node", 1)], &[("node", 600)], &[("python", 500)]];
        assert_eq!(total(parents).1, 501);
        let at_limit: &[&[(&str, usize)]] = &[&[("node", 600)], &[("python", 400)]];
        assert_eq!(total(at_limit).1, 1000);
        // past the bound the closer files win, and nothing below the bound is kept
        let spread: &[&[(&str, usize)]] = &[
            &[("node", 600)],
            &[("ruby", 1), ("python", 401), ("go", 1)],
            &[("deno", 1)],
        ];
        let (kept, count) = total(spread);
        assert_eq!(count, 601);
        assert_eq!(kept, [vec!["node"], vec!["ruby"], vec![]]);

        let mut effective = EffectiveToolRequests::default();
        let mut lower = files(&[("python", 3), ("node", 2)]);
        effective.add(path, &mut files(&[("node", 1)]), Vec::len);
        effective.add(path, &mut lower, Vec::len);
        assert_eq!(
            lower.keys().map(|ba| ba.short.as_str()).collect::<Vec<_>>(),
            ["python"]
        );
        assert!(effective.named.contains(&BackendArg::from("node")));
    }

    /// The `tool_request_limit` setting moves the bound for a file and for the files together,
    /// and `0` lifts it.
    #[test]
    fn the_tool_request_limit_setting_moves_the_bound() {
        use confique::Layer;
        let _settings = crate::test::SettingsGuard::lock();
        let set_limit = |limit| {
            let mut settings = crate::config::settings::SettingsPartial::empty();
            settings.tool_request_limit = Some(limit);
            Settings::reset(Some(settings));
        };
        let path = Path::new("mise.toml");
        let node = || IndexMap::from([(Arc::new(BackendArg::from("node")), vec![(); 5])]);

        set_limit(4);
        let err = ensure_tool_request_count(path, 5).unwrap_err().to_string();
        assert!(err.contains("may request 4"), "{err}");
        assert!(err.contains("tool_request_limit"), "{err}");
        let mut effective = EffectiveToolRequests::default();
        let mut tools = node();
        effective.add(path, &mut tools, Vec::len);
        assert!(tools.is_empty() && effective.is_full());

        set_limit(-1);
        let err = ensure_tool_request_count(path, 1001)
            .unwrap_err()
            .to_string();
        assert!(err.contains("may request 1000"), "{err}");

        set_limit(0);
        ensure_tool_request_count(path, 1_000_000).unwrap();
        let mut effective = EffectiveToolRequests::default();
        let mut tools = node();
        effective.add(path, &mut tools, Vec::len);
        assert_eq!(tools.len(), 1);
        assert!(!effective.is_full());
    }

    #[tokio::test]
    async fn test_detect_config_file_type() {
        env::set_var("MISE_EXPERIMENTAL", "true");
        backend::load_tools().await.unwrap();
        let settings = IdiomaticVersionFileSettings::default();
        // Idiomatic version files are opt-in; with the default (empty)
        // `idiomatic_version_file_enable_tools` they are classified as disabled.
        for path in [
            "/foo/bar/.nvmrc",
            "/foo/bar/package.json",
            "/foo/bar/rust-toolchain.toml",
        ] {
            assert!(matches!(
                detect_config_file_with_settings(Path::new(path), &settings).await,
                ConfigFileDetection::DisabledIdiomatic
            ));
        }
        assert!(matches!(
            detect_config_file_with_settings(Path::new("/foo/bar/.test-tool-versions"), &settings)
                .await,
            ConfigFileDetection::Recognized(ConfigFileType::ToolVersions)
        ));
        assert!(matches!(
            detect_config_file_with_settings(Path::new("/foo/bar/mise.toml"), &settings).await,
            ConfigFileDetection::Recognized(ConfigFileType::MiseToml)
        ));
    }

    #[test]
    fn a_root_trusted_through_a_monorepo_root_this_command_trusted_is_trusted_by_it() {
        let dir = tempfile::tempdir().unwrap();
        let mono = dir.path().canonicalize().unwrap().join("mono");
        let child = mono.join("packages/app");
        std::fs::create_dir_all(&child).unwrap();
        granted_by_this_command(&mono);
        assert!(trusted_by_this_command(&mono));
        // Without the marker the monorepo root does not trust the child, so neither does this
        // command.
        assert!(!trusted_by_this_command(&child));
        let record = dirs::TRUSTED_CONFIGS.join(record_name(&mono));
        let marker = with_appended_extension(&record, "monorepo");
        file::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, "").unwrap();
        assert!(trusted_by_this_command(&child));
        std::fs::remove_file(&marker).unwrap();
    }

    /// Tests trust every path unless trust is bound to content, so paranoid mode is what leaves
    /// the config untrusted before the write. Its trust root is then the file itself.
    #[test]
    fn trust_recorded_after_a_write_is_this_commands() {
        use confique::Layer;
        let _held = crate::test::SettingsGuard::lock();
        let mut settings = crate::config::settings::SettingsPartial::empty();
        settings.paranoid = Some(mise_settings::Paranoid::all());
        Settings::reset(Some(settings));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("mise.toml");
        std::fs::write(&path, "").unwrap();
        assert!(!is_trusted(&path));
        let root = config_trust_root(&path);
        assert_eq!(root, path);
        let trusted_before = trusted_before_write(&path, &path);
        assert!(!trusted_before.trusted());
        std::fs::write(&path, "[env]\n").unwrap();
        trust_after_write(trusted_before, "[env]\n").unwrap();
        assert!(is_trusted(&root));
        assert!(trusted_by_this_command(&root));
        untrust(&root).unwrap();

        // A file trusted before the write keeps trust from before the command once the write
        // has changed it and renewed its record, so a second write may follow its links too.
        let renewed = dir.path().canonicalize().unwrap().join("renewed.toml");
        std::fs::write(&renewed, "").unwrap();
        trust(&renewed).unwrap();
        let trusted_before = trusted_before_write(&renewed, &renewed);
        assert!(trusted_before.trusted());
        std::fs::write(&renewed, "[env]\n").unwrap();
        assert!(!is_trusted(&renewed));
        trust_after_write(trusted_before, "[env]\n").unwrap();
        assert!(is_trusted(&renewed));
        assert!(!trusted_by_this_command(&renewed));
        untrust(&renewed).unwrap();
        Settings::reset(None);
    }

    #[test]
    fn trust_this_command_granted_a_root_is_not_trust_from_before_for_a_file_in_it() {
        // Tests trust every path, so what is checked is the trust the command granted itself,
        // which is noted for the root and asked for the file that is written.
        let _held = crate::test::SettingsGuard::lock();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("mise.toml");
        std::fs::write(&path, "").unwrap();
        assert_eq!(config_trust_root(&path), root);
        assert!(trusted_before_this_command(&path, None));
        assert!(trusted_before_this_command(&path, Some(&root)));
        granted_by_this_command(&root);
        assert!(!trusted_before_this_command(&path, None));
        assert!(!trusted_before_this_command(&path, Some(&root)));
    }

    #[cfg(unix)]
    #[test]
    fn a_renewed_record_approves_what_mise_wrote_where_the_check_approved() {
        use confique::Layer;
        use std::os::unix::fs::symlink;
        let _held = crate::test::SettingsGuard::lock();
        let mut settings = crate::config::settings::SettingsPartial::empty();
        settings.paranoid = Some(mise_settings::Paranoid::all());
        Settings::reset(Some(settings));
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (proj, other, third) = (base.join("proj"), base.join("other"), base.join("third"));
        for d in [&proj, &other, &third] {
            std::fs::create_dir_all(d).unwrap();
        }
        let destination = other.join("mise.toml");
        let elsewhere = third.join("mise.toml");
        std::fs::write(&destination, "[env]\n").unwrap();
        std::fs::write(&elsewhere, "[env]\n").unwrap();
        trust(&destination).unwrap();
        trust(&elsewhere).unwrap();
        // The project's config is a link to a trusted file of another project.
        let path = proj.join("mise.toml");
        symlink(&destination, &path).unwrap();

        let before = trusted_before_write(&path, &destination);
        assert_eq!(before.after, AfterWrite::Renew(destination.clone()));
        let written = "[env]\nWRITTEN = \"1\"\n";
        std::fs::write(&destination, written).unwrap();
        // Between the write and the renewal the link moves to another trusted file, which
        // changes, and the file the write reached is replaced.
        std::fs::remove_file(&path).unwrap();
        symlink(&elsewhere, &path).unwrap();
        std::fs::write(&elsewhere, "[env]\nPLANTED = \"1\"\n").unwrap();
        std::fs::write(&destination, "[env]\nREPLACED = \"1\"\n").unwrap();
        trust_after_write(before, written).unwrap();

        // Only the record of the file the check approved is renewed, and only for what mise
        // wrote there.
        assert!(!is_trusted(&elsewhere));
        assert!(!is_trusted(&destination));
        std::fs::write(&destination, written).unwrap();
        assert!(is_trusted(&destination));
        untrust(&destination).unwrap();
        untrust(&elsewhere).unwrap();
        Settings::reset(None);
    }

    #[cfg(unix)]
    #[test]
    fn trust_recorded_after_a_write_in_its_project_approves_only_what_mise_wrote_there() {
        use confique::Layer;
        use std::os::unix::fs::symlink;
        let _held = crate::test::SettingsGuard::lock();
        let mut settings = crate::config::settings::SettingsPartial::empty();
        settings.paranoid = Some(mise_settings::Paranoid::all());
        Settings::reset(Some(settings));
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (proj, other) = (base.join("proj"), base.join("other"));
        for d in [&proj, &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        let path = proj.join("mise.toml");
        let planted = other.join("mise.toml");
        std::fs::write(&path, "").unwrap();
        std::fs::write(&planted, "[env]\nPLANTED = \"1\"\n").unwrap();
        let written = "[env]\nWRITTEN = \"1\"\n";

        // Between the write and the record, the config is swapped for a link to another file.
        let destination = checked_write_destination(&path).unwrap();
        let before = trusted_before_write(&path, &destination);
        assert_eq!(
            before.after,
            AfterWrite::Record {
                record: destination.clone(),
                project: destination.clone(),
                content_bound: true,
                for_file: true
            }
        );
        std::fs::write(&destination, written).unwrap();
        std::fs::remove_file(&path).unwrap();
        symlink(&planted, &path).unwrap();
        trust_after_write(before, written).unwrap();
        assert!(!is_trusted(&planted));
        assert!(!is_path_trusted(&path));

        // Between the write and the record, the file the write reached gets other content.
        std::fs::remove_file(&path).unwrap();
        let destination = checked_write_destination(&path).unwrap();
        let before = trusted_before_write(&path, &destination);
        std::fs::write(&destination, written).unwrap();
        std::fs::write(&destination, "[env]\nREPLACED = \"1\"\n").unwrap();
        trust_after_write(before, written).unwrap();
        assert!(!is_trusted(&path));
        std::fs::write(&path, written).unwrap();
        assert!(is_trusted(&path));
        untrust(&path).unwrap();
        Settings::reset(None);

        // Without paranoid mode a trusted project's record stays its own, resolved before the
        // write: a project directory swapped for a link meanwhile does not move it to where
        // that leads.
        let destination = checked_write_destination(&path).unwrap();
        let before = trusted_before_write(&path, &destination);
        let decided = AfterWrite::Record {
            record: proj.clone(),
            project: proj.clone(),
            content_bound: false,
            for_file: false,
        };
        assert_eq!(before.after, decided);
        std::fs::write(&destination, written).unwrap();
        std::fs::rename(&proj, base.join("moved")).unwrap();
        symlink(&other, &proj).unwrap();
        trust_after_write(before, written).unwrap();
        let record = |root: &Path| dirs::TRUSTED_CONFIGS.join(record_name(root));
        assert!(record(&proj).symlink_metadata().is_ok());
        assert!(record(&other).symlink_metadata().is_err());
        std::fs::remove_file(record(&proj)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn lifting_an_ignore_after_a_write_leaves_the_project_a_link_now_leads_to_ignored() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (proj, other) = (base.join("proj"), base.join("other"));
        for d in [&proj, &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        add_ignored(other.clone()).unwrap();
        // The record for `proj` was decided before the write; then `proj` became a link to
        // `other`. Lifting the ignore of `proj` must not resolve it again to `other`'s.
        let identity = record_identity(&proj);
        std::fs::rename(&proj, base.join("moved")).unwrap();
        symlink(&other, &proj).unwrap();
        rm_ignored_record(&identity).unwrap();
        assert!(ignore_path(&other).symlink_metadata().is_ok());
        rm_ignored(other).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_write_goes_to_the_destination_its_check_approved() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().canonicalize().unwrap().join("proj");
        std::fs::create_dir_all(project.join("config")).unwrap();
        std::fs::write(project.join("config/real.toml"), "").unwrap();
        symlink("config/real.toml", project.join("mise.toml")).unwrap();
        // A link that stays in the project: the write goes to the file it leads to, so a link
        // swapped in afterwards is not what it writes through.
        assert_eq!(
            checked_write_destination(&project.join("mise.toml")).unwrap(),
            project.join("config/real.toml")
        );
        // A regular file: its own path, in its directory resolved.
        std::fs::write(project.join("mise.local.toml"), "").unwrap();
        symlink(&project, dir.path().join("alias")).unwrap();
        assert_eq!(
            checked_write_destination(&dir.path().join("alias/mise.local.toml")).unwrap(),
            project.join("mise.local.toml")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_write_does_not_go_up_out_of_a_link() {
        // `linked/..` is the directory above where the link leads, which is where the system
        // opens the file, so checking `mise.toml` in the project instead would approve another file.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let project = root.join("proj");
        std::fs::create_dir_all(project.join("sub")).unwrap();
        std::fs::create_dir_all(root.join("outside/deep/dir")).unwrap();
        std::fs::write(project.join("mise.toml"), "").unwrap();
        std::fs::write(root.join("outside/deep/mise.toml"), "").unwrap();
        std::os::unix::fs::symlink(root.join("outside/deep/dir"), project.join("linked")).unwrap();

        let err = checked_write_destination(&project.join("linked/../mise.toml")).unwrap_err();
        assert!(err.to_string().contains("goes up from"), "{err}");
        let err = checked_write_destination(&project.join("linked/x/../../mise.toml")).unwrap_err();
        assert!(err.to_string().contains("goes up from"), "{err}");
        // A `..` out of a regular directory names the file it appears to.
        assert_eq!(
            checked_write_destination(&project.join("sub/../mise.toml")).unwrap(),
            project.join("mise.toml")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_dot_mise_is_checked_for_a_file_mise_does_not_look_for_there() {
        // `.mise/mise.local.toml` is not a name mise reads in `.mise`, so by its name the file is
        // its own root, and the link `.mise` would be that root rather than a link in the project.
        // Tests trust every project, so the link leads to a file that does not exist yet, which is
        // refused whatever the trust.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let project = root.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(root.join("outside")).unwrap();
        std::fs::write(project.join("mise.toml"), "").unwrap();
        std::os::unix::fs::symlink(root.join("outside"), project.join(".mise")).unwrap();

        let err = checked_write_destination(&project.join(".mise/mise.local.toml")).unwrap_err();
        assert!(err.to_string().contains("refusing to write"), "{err}");
    }

    #[test]
    fn test_unavailable_backend_only_matters_for_matching_registry_path() {
        assert!(registry_tool_matches_idiomatic_path(
            "node",
            Path::new("/foo/package.json")
        ));
        assert!(!registry_tool_matches_idiomatic_path(
            "node",
            Path::new("/foo/.ruby-version")
        ));
        assert!(!registry_tool_matches_idiomatic_path(
            "missing",
            Path::new("/foo/package.json")
        ));
    }

    #[test]
    fn test_registry_idiomatic_file_is_disabled_only_when_all_matches_are_disabled() {
        let path = Path::new("/foo/package.json");
        let mut settings = IdiomaticVersionFileSettings {
            enable_tools: BTreeSet::from(["node".to_string(), "yarn".to_string()]),
            disable_files: BTreeSet::from(["yarn:package.json".to_string()]),
        };
        assert!(!path_is_disabled_registry_idiomatic(path, &settings));

        settings
            .disable_files
            .insert("node:package.json".to_string());
        assert!(path_is_disabled_registry_idiomatic(path, &settings));
    }

    #[test]
    fn test_disabled_nested_registry_idiomatic_falls_back_to_active_shorter_match() {
        let path = Path::new("/foo/.config/goreleaser.yaml");
        let mut settings = IdiomaticVersionFileSettings {
            enable_tools: BTreeSet::from(["goreleaser".to_string()]),
            disable_files: BTreeSet::from(["goreleaser:.config/goreleaser.yaml".to_string()]),
        };
        assert!(!path_is_disabled_registry_idiomatic(path, &settings));

        settings
            .disable_files
            .insert("goreleaser:goreleaser.yaml".to_string());
        assert!(path_is_disabled_registry_idiomatic(path, &settings));
    }

    #[tokio::test]
    async fn test_parse_or_init_rejects_disabled_idiomatic_file() {
        backend::load_tools().await.unwrap();
        let err = parse_or_init(Path::new("package.json"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("cannot update idiomatic version file"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn test_detect_idiomatic_backends_for_enabled_tools() -> Result<()> {
        backend::load_tools().await?;
        let disable_files = BTreeSet::new();
        for (enabled, path) in [
            ("node", "/foo/bar/.nvmrc"),
            ("ruby", "/foo/bar/.ruby-version"),
            ("rust", "/foo/bar/rust-toolchain.toml"),
            ("goreleaser", "/foo/bar/.config/goreleaser.yaml"),
        ] {
            let settings = IdiomaticVersionFileSettings {
                enable_tools: BTreeSet::from([enabled.to_string()]),
                disable_files: disable_files.clone(),
            };
            let backends = match detect_idiomatic_backends(Path::new(path), &settings).await? {
                IdiomaticBackendDetection::Recognized(backends) => backends,
                _ => panic!("{path} should be idiomatic for {enabled}"),
            };
            assert!(backends.iter().any(|b| b.id() == enabled));
            // A file for a non-enabled tool must not match.
            let settings = IdiomaticVersionFileSettings {
                enable_tools: BTreeSet::from(["zig".to_string()]),
                disable_files: disable_files.clone(),
            };
            assert!(matches!(
                detect_idiomatic_backends(Path::new(path), &settings).await?,
                IdiomaticBackendDetection::NoMatch
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_nested_registry_idiomatic_file() -> Result<()> {
        env::set_var("MISE_EXPERIMENTAL", "true");
        backend::load_tools().await?;
        let dir = tempfile::tempdir()?;
        let config_dir = dir.path().join(".config");
        std::fs::create_dir_all(&config_dir)?;
        let path = config_dir.join("goreleaser.yaml");
        file::write(&path, "version: 2\n")?;

        let settings = IdiomaticVersionFileSettings {
            enable_tools: BTreeSet::from(["goreleaser".to_string()]),
            disable_files: BTreeSet::new(),
        };
        let backends = match detect_idiomatic_backends(&path, &settings).await? {
            IdiomaticBackendDetection::Recognized(backends) => backends,
            _ => panic!("goreleaser should be matched from its nested idiomatic path"),
        };
        let tools = IdiomaticVersionFile::parse(path.clone(), backends)
            .await?
            .to_tool_request_set()?
            .into_tools()
            .collect::<Vec<_>>();
        let (_, versions, _) = tools
            .iter()
            .find(|(backend, _, _)| backend.short == "goreleaser")
            .expect("goreleaser should be parsed from its nested idiomatic path");

        assert_eq!(versions[0].version(), "2");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn skipped_version_file_link_is_told_apart_from_mise_toml() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let tool_versions = dir.join(env::MISE_DEFAULT_TOOL_VERSIONS_FILENAME.as_str());
        std::fs::write(dir.join(".foo-version"), "1\n").unwrap();
        std::fs::write(dir.join("mise.toml"), "").unwrap();
        // A plugin may declare an idiomatic filename that ends in `.toml`.
        symlink(dir.join(".foo-version"), dir.join("foo.toml")).unwrap();
        symlink(dir.join(".foo-version"), &tool_versions).unwrap();
        symlink(dir.join("mise.toml"), dir.join(".mise.toml")).unwrap();

        assert!(is_skipped_version_file_link(
            &dir.join("foo.toml"),
            &["foo.toml"]
        ));
        assert!(!is_skipped_version_file_link(&dir.join("foo.toml"), &[]));
        assert!(is_skipped_version_file_link(&tool_versions, &[]));
        assert!(!is_skipped_version_file_link(
            &dir.join(".mise.toml"),
            &["foo.toml"]
        ));
        assert!(!is_skipped_version_file_link(
            &dir.join(".foo-version"),
            &[".foo-version"]
        ));
    }

    #[test]
    fn lock_and_parse_or_init_reads_after_acquiring_lock() -> Result<()> {
        use std::os::unix::fs::symlink;
        use std::sync::mpsc;
        use std::time::Duration;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(backend::load_tools())?;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mise.toml");
        file::write(&path, "[tools]\ndummy = \"1\"\n")?;
        let alias = dir.path().join("linked.toml");
        symlink(&path, &alias)?;

        let target = file::atomic_write_target(&path)?;
        let lock = crate::lock_file::LockFile::new(&target).lock()?;
        let (waiting_tx, waiting_rx) = mpsc::channel();
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let reader = std::thread::spawn(move || -> Result<String> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let (_lock, cf) = runtime
                .block_on(lock_and_parse_or_init_with_callback(&alias, move |_| {
                    waiting_tx.send(()).unwrap()
                }))?;
            acquired_tx.send(()).unwrap();
            cf.dump()
        });

        // The callback proves that the symlink spelling reached the contended lock for the real
        // path. Change the file while the waiter is blocked; it must parse this version only after
        // acquiring the lock.
        waiting_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(
            acquired_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        file::write_atomic(&path, "[tools]\ndummy = \"1\"\ntiny = \"2\"\n")?;
        drop(lock);

        acquired_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let contents = reader.join().unwrap()?;
        assert_eq!(contents, "[tools]\ndummy = \"1\"\ntiny = \"2\"\n");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_lockfile_linked_to_a_missing_file_is_locked_as_its_writer_does() -> Result<()> {
        use crate::lockfile::transaction::PublicationTargets;
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("mise.toml");
        let lockfile = dir.path().join("mise.lock");
        file::write(&config, "")?;
        std::os::unix::fs::symlink("missing.lock", &lockfile)?;
        let lock_paths = PublicationTargets::capture([&lockfile])?.lock_paths();
        let writer = lock_paths.first().unwrap();
        let locks = lock_all_with_lockfiles([&config], lock_paths.clone())?;
        assert_eq!(locks.len(), 2);
        assert!(
            crate::lock_file::LockFile::new(writer)
                .try_lock()?
                .is_none()
        );
        drop(locks);
        assert!(
            crate::lock_file::LockFile::new(writer)
                .try_lock()?
                .is_some()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn lock_all_for_edit_takes_one_lock_for_links_to_one_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let alias = dir.path().join("config.local.toml");
        file::write(&path, "")?;
        std::os::unix::fs::symlink(&path, &alias)?;

        assert_eq!(lock_all_for_edit([&path, &alias, &path])?.len(), 1);
        let held = lock_for_edit(&alias)?;
        let target = edit_lock_target(&path)?;
        assert!(
            crate::lock_file::LockFile::new(&target)
                .try_lock()?
                .is_none()
        );
        drop(held);
        assert!(
            crate::lock_file::LockFile::new(&target)
                .try_lock()?
                .is_some()
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_detect_idiomatic_backends_reports_disabled_match() -> Result<()> {
        backend::load_tools().await?;
        let settings = IdiomaticVersionFileSettings {
            enable_tools: BTreeSet::from(["node".to_string()]),
            disable_files: BTreeSet::from(["node:package.json".to_string()]),
        };

        assert!(matches!(
            detect_idiomatic_backends(Path::new("package.json"), &settings).await?,
            IdiomaticBackendDetection::Disabled
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_path_is_idiomatic_respects_disabled_files() -> Result<()> {
        backend::load_tools().await?;
        let settings = IdiomaticVersionFileSettings {
            enable_tools: BTreeSet::from(["node".to_string(), "pnpm".to_string()]),
            disable_files: BTreeSet::from(["node:package.json".to_string()]),
        };

        let backends = match detect_idiomatic_backends(Path::new("package.json"), &settings).await?
        {
            IdiomaticBackendDetection::Recognized(backends) => backends,
            _ => panic!("package.json should remain idiomatic for package managers"),
        };

        assert!(!backends.iter().any(|backend| backend.id() == "node"));
        assert!(backends.iter().any(|backend| backend.id() == "pnpm"));
        Ok(())
    }

    #[test]
    fn test_with_appended_extension() {
        let path = Path::new("/tmp/trusted/infra-mise.toml-a1b2c3d4e5f67890");
        let result = with_appended_extension(path, "hash");
        assert_eq!(
            result,
            Path::new("/tmp/trusted/infra-mise.toml-a1b2c3d4e5f67890.hash")
        );

        let result2 = with_appended_extension(path, "monorepo");
        assert_eq!(
            result2,
            Path::new("/tmp/trusted/infra-mise.toml-a1b2c3d4e5f67890.monorepo")
        );
    }
}

/// Deliberately not `#[cfg(unix)]` like the module above: Windows is the platform these are about.
/// The entry there is a plain file rather than a symlink, and reading it as one is the whole
/// defect — gated out, these would have passed by never being compiled. Same reasoning as
/// [`ignored_config_path_tests`].
#[cfg(test)]
mod ignore_entry_tests {
    use super::*;

    /// The entry goes in through `file::make_symlink_or_file`, the writer [`add_ignored`] uses, so
    /// each platform is exercised in the form it actually writes: a symlink on unix, a plain file
    /// holding the path on Windows.
    #[test]
    fn an_ignore_entry_resolves_to_the_config_it_records() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let store = tmp.path().join("ignored-configs");
        std::fs::create_dir_all(&store).unwrap();
        let entry = store.join("project-abc123");
        file::make_symlink_or_file(&project, &entry).unwrap();

        let resolved = ignored_entry_path(&entry).expect("an entry mise wrote has to resolve");

        assert_eq!(
            resolved, project,
            "it has to be the config that was ignored"
        );
        // And explicitly not the entry: `entry.canonicalize()` returned this on Windows, where the
        // entry is a plain file, which is why nothing ever matched the ignore list there.
        assert_ne!(resolved, entry, "never the entry's own path");
    }

    #[test]
    fn an_entry_mise_did_not_write_resolves_to_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("ignored-configs");
        let stray = store.join("a-directory");
        std::fs::create_dir_all(&stray).unwrap();

        assert_eq!(ignored_entry_path(&stray), None);
        assert_eq!(ignored_entry_path(&store.join("not-there")), None);
    }
}

#[cfg(test)]
mod env_file_trust_tests {
    use super::*;

    fn paranoid_on(_held: &crate::test::SettingsGuard) {
        use confique::Layer;
        let mut settings = crate::config::settings::SettingsPartial::empty();
        settings.paranoid = Some(mise_settings::Paranoid::all());
        Settings::reset(Some(settings));
    }

    fn is_untrusted(path: &Path) -> bool {
        matches!(
            env_file_trust_check(path)
                .unwrap_err()
                .downcast_ref::<crate::errors::Error>(),
            Some(UntrustedEnvFile(_))
        )
    }

    /// The first passing check memoizes the path in `IS_TRUSTED`. A long-lived process that reloads
    /// after the file was edited must still compare the content hash, not the memo.
    #[test]
    fn an_edited_file_needs_new_trust_even_after_a_passing_check() {
        let held = crate::test::SettingsGuard::lock();
        paranoid_on(&held);
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".env");
        std::fs::write(&path, "A=1\n").unwrap();

        assert!(is_untrusted(&path));
        trust(&path).unwrap();
        assert!(env_file_trust_check(&path).unwrap());
        assert!(env_file_trust_check(&path).unwrap());

        std::fs::write(&path, "A=2\n").unwrap();
        assert!(is_untrusted(&path));

        trust(&path).unwrap();
        assert!(env_file_trust_check(&path).unwrap());
    }

    /// Trust of a single written file is not memoized: a directory can replace the file.
    #[test]
    fn a_file_approval_is_not_remembered() {
        let _held = crate::test::SettingsGuard::lock();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("mise.toml");
        std::fs::write(&path, "[env]\nA = '1'\n").unwrap();

        trust(&path).unwrap();
        assert!(is_trusted(&path));
        assert!(
            !IS_TRUSTED
                .lock()
                .unwrap()
                .contains(&path.canonicalize().unwrap())
        );
        untrust(&path).unwrap();
    }

    /// Config trust bound to the content is not memoized either: the check after an edit
    /// compares the hash again.
    #[test]
    fn an_edited_config_needs_new_trust_even_after_a_passing_check() {
        let held = crate::test::SettingsGuard::lock();
        paranoid_on(&held);
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("mise.toml");
        std::fs::write(&path, "[env]\nA = '1'\n").unwrap();

        trust(&path).unwrap();
        assert!(is_trusted(&path));
        assert!(is_trusted(&path));

        std::fs::write(&path, "[env]\nA = '2'\n").unwrap();
        assert!(!is_trusted(&path));
    }

    /// A caller that read a file judges the text it read, not the file read again: the file can
    /// change in between, and then the check would pass for text that is not the one used.
    #[test]
    fn trust_bound_to_content_is_judged_for_the_text_read() {
        let held = crate::test::SettingsGuard::lock();
        paranoid_on(&held);
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("build.sh");
        let approved = "#!/bin/sh\n#USAGE flag \"--release\"\n";
        let swapped = "#!/bin/sh\n#USAGE include file=\"/etc/passwd\"\n";
        std::fs::write(&path, approved).unwrap();
        trust(&path).unwrap();

        assert!(is_path_trusted_for_content(&path, approved));
        assert!(!is_path_trusted_for_content(&path, swapped));
        // the file has changed since it was read, and the text read is what is judged
        std::fs::write(&path, swapped).unwrap();
        assert!(!is_path_trusted(&path));
        assert!(is_path_trusted_for_content(&path, approved));
        // and the text is forgotten after the check
        assert!(!is_path_trusted(&path));
    }

    #[test]
    fn a_missing_file_is_not_loaded() {
        let held = crate::test::SettingsGuard::lock();
        paranoid_on(&held);
        let tmp = tempfile::tempdir().unwrap();
        assert!(!env_file_trust_check(&tmp.path().join(".env")).unwrap());
    }

    /// A path that cannot be resolved for a reason other than being absent is not shown to be
    /// absent, so it fails instead of loading unchecked.
    #[cfg(unix)]
    #[test]
    fn a_path_that_cannot_be_resolved_fails_closed() {
        use std::os::unix::ffi::OsStrExt;
        let held = crate::test::SettingsGuard::lock();
        paranoid_on(&held);
        let path = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/nul\0byte/.env"));
        let err = env_file_trust_check(path).unwrap_err();
        assert!(err.to_string().contains("cannot check paranoid-mode trust"));
    }

    /// Only `env_files` makes env file trust matter, and with it on alone the trust is still bound
    /// to content.
    #[test]
    fn only_the_env_files_category_gates_env_files() {
        use confique::Layer;
        use mise_settings::{Paranoid, ParanoidCategory};
        let _held = crate::test::SettingsGuard::lock();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".env");
        std::fs::write(&path, "A=1\n").unwrap();
        let select = |paranoid: Paranoid| {
            let mut settings = crate::config::settings::SettingsPartial::empty();
            settings.paranoid = Some(paranoid);
            Settings::reset(Some(settings));
        };
        for category in [
            ParanoidCategory::Config,
            ParanoidCategory::Plugins,
            ParanoidCategory::Provenance,
        ] {
            select(Paranoid::only([category]));
            assert!(env_file_trust_check(&path).unwrap(), "{category}");
        }
        select(Paranoid::only([ParanoidCategory::EnvFiles]));
        assert!(is_untrusted(&path));
        trust(&path).unwrap();
        assert!(env_file_trust_check(&path).unwrap());
        std::fs::write(&path, "A=2\n").unwrap();
        assert!(is_untrusted(&path));
    }

    /// With only `env_files` on, approving an env file is not trust in the same path as config,
    /// in this run or a later one, and trusting that path the normal way replaces the approval.
    #[test]
    fn an_approved_env_file_is_not_config_trust() {
        use confique::Layer;
        use mise_settings::{Paranoid, ParanoidCategory};
        let _held = crate::test::SettingsGuard::lock();
        let mut settings = crate::config::settings::SettingsPartial::empty();
        settings.paranoid = Some(Paranoid::only([ParanoidCategory::EnvFiles]));
        Settings::reset(Some(settings));
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".env");
        std::fs::write(&path, "A=1\n").unwrap();

        trust(&path).unwrap();
        assert!(env_file_trust_check(&path).unwrap());
        assert!(!is_trusted(&path));
        Settings::reset(None);
        assert!(!is_trusted(&path));

        // A config named by its file name is approved as config.
        let config = tmp.path().join("mise.toml");
        std::fs::write(&config, "").unwrap();
        let mut settings = crate::config::settings::SettingsPartial::empty();
        settings.paranoid = Some(Paranoid::only([ParanoidCategory::EnvFiles]));
        Settings::reset(Some(settings));
        trust(&config).unwrap();
        assert!(!is_env_file_approval(&config));

        // A directory that replaced the file is trusted by path once the user trusts it.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        trust(&path).unwrap();
        assert!(!is_env_file_approval(&path));
        assert!(!has_trust_hash(&path));
        untrust(&path).unwrap();
        untrust(&config).unwrap();
    }

    /// With both categories on, an env file `mise trust` approves for an env directive is still
    /// not trust in the same path as config.
    #[test]
    fn an_env_file_approval_is_not_config_trust_in_full_paranoid_mode() {
        use confique::Layer;
        use mise_settings::Paranoid;
        let _held = crate::test::SettingsGuard::lock();
        let mut settings = crate::config::settings::SettingsPartial::empty();
        settings.paranoid = Some(Paranoid::all());
        Settings::reset(Some(settings));
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("env.toml");
        std::fs::write(&path, "A = 1\n").unwrap();

        trust_env_file(&path).unwrap();
        assert!(env_file_trust_check(&path).unwrap());
        assert!(!is_trusted(&path));

        // Trusting the path as config replaces the approval.
        trust(&path).unwrap();
        assert!(is_trusted(&path));
        untrust(&path).unwrap();
        Settings::reset(None);
    }

    /// `generate tool-stub --lock` moves a stub's approval to the text it wrote, but only an
    /// approval that is still there and still names the text it checked.
    #[test]
    fn a_renewal_moves_only_the_approval_that_is_still_there() {
        let held = crate::test::SettingsGuard::lock();
        paranoid_on(&held);
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("stub");
        std::fs::write(&path, "version = \"1\"\n").unwrap();
        trust(&path).unwrap();

        renew_content_trust(&path, "version = \"1\"\n", "version = \"2\"\n").unwrap();
        assert!(is_path_trusted_for_content(&path, "version = \"2\"\n"));
        assert!(!is_path_trusted_for_content(&path, "version = \"1\"\n"));

        // from text that is not the approved one, nothing moves
        renew_content_trust(&path, "version = \"1\"\n", "version = \"3\"\n").unwrap();
        assert!(is_path_trusted_for_content(&path, "version = \"2\"\n"));
        assert!(!is_path_trusted_for_content(&path, "version = \"3\"\n"));

        // an approval revoked after the caller checked the file stays revoked
        untrust(&path).unwrap();
        renew_content_trust(&path, "version = \"2\"\n", "version = \"3\"\n").unwrap();
        assert!(!has_trust_record(&path));
        assert!(!has_trust_hash(&path));
        assert!(!is_path_trusted_for_content(&path, "version = \"3\"\n"));
        Settings::reset(None);
    }

    /// [`write_trust_record`] leaves a record alone, and the lock untaken, only when the write
    /// would change nothing.
    #[test]
    fn a_trust_record_counts_as_written_only_when_nothing_would_change() {
        let _held = crate::test::SettingsGuard::lock();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("mise.toml");
        std::fs::write(&path, "").unwrap();
        let canonical = path.canonicalize().unwrap();
        let hash = hash::hash_sha256_to_str("");

        assert!(!is_trust_record_written(&canonical, None, false, true));
        trust(&path).unwrap();
        assert!(is_trust_record_written(&canonical, None, false, true));
        // a record that would have to say more
        assert!(!is_trust_record_written(
            &canonical,
            Some(&hash),
            false,
            true
        ));
        assert!(!is_trust_record_written(&canonical, None, true, true));

        // a hash left behind, which trust by path removes
        std::fs::write(TrustRecord::find(&canonical).sidecar("hash"), &hash).unwrap();
        assert!(!is_trust_record_written(&canonical, None, false, true));
        assert!(is_trust_record_written(
            &canonical,
            Some(&hash),
            false,
            true
        ));
        assert!(!is_trust_record_written(
            &canonical,
            Some("other"),
            false,
            true
        ));
        trust(&path).unwrap();
        assert!(is_trust_record_written(&canonical, None, false, true));

        untrust(&path).unwrap();
        assert!(!is_trust_record_written(&canonical, None, false, true));
        Settings::reset(None);
    }

    /// Every writer of a `.hash` sidecar replaces it whole, through a temporary file it renames
    /// over the sidecar, so a reader without the lock never sees it empty or cut short, and no
    /// temporary file is left among the records.
    #[test]
    fn a_hash_sidecar_is_replaced_whole_with_nothing_left_beside_it() {
        let held = crate::test::SettingsGuard::lock();
        paranoid_on(&held);
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("stub");
        let v1 = "version = \"1\"\n";
        let v2 = "version = \"2\"\n";
        let v3 = "version = \"3\"\n";
        std::fs::write(&path, v1).unwrap();
        let canonical = path.canonicalize().unwrap();
        let sidecar = TrustRecord::find(&canonical).sidecar("hash");
        // a longer hash at the sidecar, which a write in place that did not truncate would
        // leave a tail of
        std::fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        std::fs::write(&sidecar, "f".repeat(200)).unwrap();
        let left_beside = || {
            let prefix = format!(".{}.", sidecar.file_name().unwrap().to_string_lossy());
            file::ls(&dirs::TRUSTED_CONFIGS)
                .unwrap()
                .into_iter()
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with(&prefix))
                })
                .collect::<Vec<_>>()
        };
        let hash_of = |content: &str| hash::hash_sha256_to_str(content);

        trust(&path).unwrap(); // write_trust_record
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), hash_of(v1));
        assert_eq!(left_beside(), Vec::<PathBuf>::new());

        renew_content_trust(&path, v1, v2).unwrap();
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), hash_of(v2));
        assert_eq!(left_beside(), Vec::<PathBuf>::new());

        renew_trust_record(&canonical, v3).unwrap();
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), hash_of(v3));
        assert_eq!(left_beside(), Vec::<PathBuf>::new());

        untrust(&path).unwrap();
        Settings::reset(None);
    }

    #[cfg(unix)]
    #[test]
    fn write_trust_record_propagates_unreadable_prior_hash_without_deleting_it() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::Uid::effective().is_root() {
            return; // root reads mode-000 files anyway
        }
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("mise.toml");
        std::fs::write(&path, "").unwrap();
        let canonical = path.canonicalize().unwrap();
        let record = TrustRecord::find(&canonical);
        let hash_path = record.sidecar("hash");
        let env_file_path = record.sidecar(ENV_FILE_APPROVAL);
        std::fs::create_dir_all(hash_path.parent().unwrap()).unwrap();
        std::fs::write(&hash_path, "existing-hash").unwrap();
        std::fs::set_permissions(&hash_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Force a later sidecar write to fail if write_trust_record didn't stop at snapshot.
        std::fs::create_dir(&env_file_path).unwrap();

        let result = write_trust_record(&canonical, Some("new-hash".into()), true, true);
        std::fs::set_permissions(&hash_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let _ = std::fs::remove_dir(&env_file_path);

        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(&hash_path).unwrap(),
            "existing-hash"
        );
        let _ = std::fs::remove_file(&hash_path);
        let _ = untrust(&path);
    }

    /// A stub with no content-bound approval has nothing to renew, so the renewal does not
    /// take the lock, which writes to the state directory: one that is read-only does not fail
    /// a `--lock` that has already rewritten the stub.
    #[cfg(unix)]
    #[test]
    fn a_renewal_with_nothing_to_renew_does_not_need_a_writable_state_dir() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::Uid::effective().is_root() {
            return; // root writes to a read-only directory anyway
        }
        let held = crate::test::SettingsGuard::lock();
        paranoid_on(&held);
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o555)).unwrap();
        let lock = || crate::lock_file::LockFile::at(&state.join("trusted-configs.lock")).lock();
        let path = tmp.path().join("stub");
        std::fs::write(&path, "version = \"1\"\n").unwrap();

        // no record at all, as for a stub `trusted_config_paths` trusts
        renew_content_trust_locking(&path, "version = \"1\"\n", "version = \"2\"\n", lock).unwrap();
        assert!(!has_trust_record(&path));

        // a record bound to other text
        trust(&path).unwrap();
        renew_content_trust_locking(&path, "version = \"0\"\n", "version = \"2\"\n", lock).unwrap();
        assert!(is_path_trusted_for_content(&path, "version = \"1\"\n"));

        // control: an approval to renew takes the lock, which this directory refuses
        assert!(
            renew_content_trust_locking(&path, "version = \"1\"\n", "version = \"2\"\n", lock)
                .is_err()
        );
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
        untrust(&path).unwrap();
        Settings::reset(None);
    }

    #[test]
    fn outside_paranoid_mode_every_file_loads() {
        let _held = crate::test::SettingsGuard::lock();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".env");
        std::fs::write(&path, "A=1\n").unwrap();
        assert!(env_file_trust_check(&path).unwrap());
    }
}

#[cfg(test)]
mod hashed_path_filename_tests {
    use super::*;

    #[test]
    fn survives_uncanonicalizable_path() {
        // canonicalize fails for a missing path, as it does when a sandbox denies access
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("nope").join("mise.toml");
        assert!(missing.canonicalize().is_err());
        let name = hashed_path_filename(&missing);
        assert!(name.starts_with("nope-mise.toml-"), "{name}");
        assert_eq!(name, hashed_path_filename(&missing));

        // a relative path must hash like its absolute form, not as written
        let relative = Path::new("mise-nonexistent-dir").join("mise.toml");
        assert!(relative.canonicalize().is_err());
        let absolute = std::path::absolute(&relative).unwrap();
        assert_eq!(
            hashed_path_filename(&relative),
            hashed_path_filename(&absolute)
        );
    }

    /// Two env files whose paths differ only in where the separators are.
    fn files_that_differ_in_separators() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("platform/deploy/staging/api/.env");
        let b = tmp.path().join("plat/formdeploys/taging/api/.env");
        for path in [&a, &b] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "A=1\n").unwrap();
        }
        // `Path`'s `Hash` skips separators, so these share the name older versions gave a record.
        let legacy_name = |p: &Path| {
            let identity = record_identity(p);
            prefixed_record_name(&identity, hash_to_str(&identity))
        };
        assert_eq!(legacy_name(&a), legacy_name(&b));
        (tmp, a, b)
    }

    #[test]
    fn a_record_of_another_path_is_not_trust() {
        let (_tmp, a, b) = files_that_differ_in_separators();
        assert_ne!(hashed_path_filename(&a), hashed_path_filename(&b));
        trust(&a).unwrap();
        assert!(has_trust_record(&a));
        assert!(!has_trust_record(&b));
        untrust(&a).unwrap();
        assert!(!has_trust_record(&a));
    }

    #[test]
    fn a_record_under_the_old_name_counts_only_for_its_target() {
        let (_tmp, a, b) = files_that_differ_in_separators();
        let identity = record_identity(&a);
        let legacy =
            dirs::TRUSTED_CONFIGS.join(prefixed_record_name(&identity, hash_to_str(&identity)));
        file::create_dir_all(&*dirs::TRUSTED_CONFIGS).unwrap();
        file::make_symlink_or_file(&identity, &legacy).unwrap();
        assert!(has_trust_record(&a));
        assert!(!has_trust_record(&b));
        // Re-trusting the other path leaves the old record alone and writes its own.
        trust(&b).unwrap();
        assert!(has_trust_record(&a));
        assert!(has_trust_record(&b));
        untrust(&a).unwrap();
        assert!(!legacy.exists());
        assert!(!has_trust_record(&a));
        assert!(has_trust_record(&b));
        untrust(&b).unwrap();
    }

    /// mise 2026.11.14 and earlier wrote an env file approval as a record with a hash and no
    /// marker, just as it wrote paranoid trust in a config. Such a record approves an env file,
    /// never config, until the user trusts the path again.
    #[test]
    fn a_hashed_record_under_the_old_name_is_not_config_trust() {
        use confique::Layer;
        use mise_settings::{Paranoid, ParanoidCategory};
        let _held = crate::test::SettingsGuard::lock();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("mise.toml");
        std::fs::write(&path, "[env]\nA = \"1\"\n").unwrap();
        let identity = record_identity(&path);
        let legacy =
            dirs::TRUSTED_CONFIGS.join(prefixed_record_name(&identity, hash_to_str(&identity)));
        file::create_dir_all(&*dirs::TRUSTED_CONFIGS).unwrap();
        file::make_symlink_or_file(&identity, &legacy).unwrap();

        // Without a hash the old record is trust by path, as before.
        assert!(!is_env_file_approval(&path));

        file::write(
            with_appended_extension(&legacy, "hash"),
            hash::file_hash_sha256(&path, None).unwrap(),
        )
        .unwrap();
        assert!(is_env_file_approval(&path));
        // Tests trust every config that has no env file approval, so this fails only on it.
        assert!(!is_trusted(&path));
        let mut settings = crate::config::settings::SettingsPartial::empty();
        settings.paranoid = Some(Paranoid::only([ParanoidCategory::EnvFiles]));
        Settings::reset(Some(settings));
        assert!(env_file_trust_check(&path).unwrap());
        Settings::reset(None);

        // Trusting the path again replaces the old record with one under the current name.
        trust(&path).unwrap();
        assert!(!legacy.exists());
        assert!(!with_appended_extension(&legacy, "hash").exists());
        assert!(
            dirs::TRUSTED_CONFIGS
                .join(hashed_path_filename(&path))
                .exists()
        );
        assert!(!is_env_file_approval(&path));
        assert!(is_trusted(&path));
        untrust(&path).unwrap();
    }

    #[test]
    fn trusting_a_path_keeps_the_ignore_of_another() {
        let (_tmp, a, b) = files_that_differ_in_separators();
        let identity = record_identity(&b);
        let legacy =
            dirs::IGNORED_CONFIGS.join(prefixed_record_name(&identity, hash_to_str(&identity)));
        file::create_dir_all(&*dirs::IGNORED_CONFIGS).unwrap();
        file::make_symlink_or_file(&identity, &legacy).unwrap();
        trust(&a).unwrap();
        assert_eq!(file::resolve_symlink(&legacy).unwrap(), Some(identity));
        rm_ignored(b.clone()).unwrap();
        assert!(!legacy.exists());
        untrust(&a).unwrap();
    }

    #[test]
    fn an_ignored_subproject_stays_ignored_under_a_trusted_root() {
        let tmp = tempfile::tempdir().unwrap();
        let mono = tmp.path().canonicalize().unwrap().join("mono");
        let sub = mono.join("apps/sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(mono.join("mise.toml"), "monorepo_root = true\n").unwrap();
        std::fs::write(sub.join("mise.toml"), "").unwrap();
        let config = sub.join("mise.toml");
        trust(&mono).unwrap();
        file::write(with_appended_extension(&trust_path(&mono), "monorepo"), "").unwrap();
        add_ignored(sub.clone()).unwrap();

        // The ignore of the subproject's root covers its config file, ahead of the trusted
        // monorepo root above it.
        assert!(!is_trusted_with(&config, false));
        assert!(!is_path_trusted(&config));
        // A command that implies trust records none for it, so the ignore is not removed.
        assert!(!implicit_trust_may_record(
            &config,
            &config_trust_root(&config)
        ));

        rm_ignored(sub).unwrap();
        untrust(&mono).unwrap();
    }

    /// A nested root of an ignored project, also one that arrives after the ignore, is not
    /// trusted through its own directory, which a trusted monorepo root above it (or, here, the
    /// test run) would trust.
    #[test]
    fn a_nested_root_of_an_ignored_project_is_not_trusted() {
        let tmp = tempfile::tempdir().unwrap();
        let mono = tmp.path().canonicalize().unwrap().join("mono");
        let sub = mono.join("apps/sub");
        let late = sub.join(".mise/conf.d/late");
        std::fs::create_dir_all(&late).unwrap();
        std::fs::write(mono.join("mise.toml"), "monorepo_root = true\n").unwrap();
        std::fs::write(sub.join("mise.toml"), "").unwrap();
        trust(&mono).unwrap();
        file::write(with_appended_extension(&trust_path(&mono), "monorepo"), "").unwrap();
        add_ignored(sub.clone()).unwrap();
        let config = late.join("mise.toml");
        std::fs::write(&config, "").unwrap();

        assert!(is_trusted(&config_trust_root(&config)));
        assert!(!is_path_trusted(&config));

        rm_ignored(sub).unwrap();
        assert!(is_path_trusted(&config));
        untrust(&mono).unwrap();
    }

    #[test]
    fn a_monorepo_marker_under_the_old_name_trusts_the_subprojects() {
        let tmp = tempfile::tempdir().unwrap();
        let mono = tmp.path().canonicalize().unwrap().join("mono");
        let sub = mono.join("apps/sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(mono.join("mise.toml"), "monorepo_root = true\n").unwrap();
        std::fs::write(sub.join("mise.toml"), "[settings]\njobs = 3\n").unwrap();
        let config = sub.join("mise.toml");

        // What mise 2026.11.14 left behind: the root's record and marker under the old name,
        // and nothing under the current one. Settings are read before the root's config loads
        // and rewrites the marker, so the old marker has to count on its own.
        let identity = record_identity(&mono);
        let legacy =
            dirs::TRUSTED_CONFIGS.join(prefixed_record_name(&identity, hash_to_str(&identity)));
        file::create_dir_all(&*dirs::TRUSTED_CONFIGS).unwrap();
        file::make_symlink_or_file(&identity, &legacy).unwrap();
        file::write(with_appended_extension(&legacy, "monorepo"), "").unwrap();
        let current = with_appended_extension(
            &dirs::TRUSTED_CONFIGS.join(hashed_path_filename(&mono)),
            "monorepo",
        );
        assert!(!current.exists());

        // Tests trust every config without a marker, so the lookup is asserted directly.
        let canonical = config.canonicalize().unwrap();
        assert!(trusted_monorepo_ancestor(&canonical));
        assert!(is_trusted_with(&config, false));
        assert!(is_path_trusted(&config));

        // A root that stops being a monorepo loses the old-name marker too, so it no longer
        // trusts the subprojects.
        assert!(remove_monorepo_markers(&mono, &current).unwrap());
        assert!(!with_appended_extension(&legacy, "monorepo").exists());
        assert!(!trusted_monorepo_ancestor(&canonical));
        assert!(!remove_monorepo_markers(&mono, &current).unwrap());

        untrust(&mono).unwrap();
    }

    /// A project directory trusted as a whole, as a config linked into it is, looks for the
    /// monorepo root from its parent: a project right below the root is still in it.
    #[test]
    fn a_project_directory_right_below_a_monorepo_root_is_in_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mono = tmp.path().canonicalize().unwrap().join("mono");
        let app = mono.join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(mono.join("mise.toml"), "monorepo_root = true\n").unwrap();
        trust(&mono).unwrap();
        let marker =
            with_appended_extension(&dirs::TRUSTED_CONFIGS.join(record_name(&mono)), "monorepo");
        file::write(&marker, "").unwrap();

        assert!(trusted_monorepo_ancestor(&app));
        assert!(!trusted_monorepo_ancestor(&mono));
        // A file is looked up from above its own directory, the root it lies in.
        std::fs::write(mono.join("mise.local.toml"), "").unwrap();
        assert!(!trusted_monorepo_ancestor(&mono.join("mise.local.toml")));
        assert!(trusted_monorepo_ancestor(&app.join("mise.toml")));

        file::remove_file(&marker).unwrap();
        untrust(&mono).unwrap();
    }

    /// A task script is written where the check followed its links to, so a link that changes
    /// after the check cannot send the write elsewhere.
    #[cfg(unix)]
    #[test]
    fn a_task_script_write_goes_to_the_destination_the_check_approved() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().canonicalize().unwrap().join("project");
        std::fs::create_dir_all(project.join("real")).unwrap();
        std::os::unix::fs::symlink("real", project.join("mise-tasks")).unwrap();
        let destination =
            script_check_before_write(&project.join("mise-tasks/new"), &project).unwrap();
        assert_eq!(destination, project.join("real/new"));
    }

    /// `.config/mise` holding a `mise.toml` is a config root of its own, but a link at it is the
    /// project's, so it does not take the root, and a task written there, out of the project.
    #[cfg(unix)]
    #[test]
    fn a_task_root_that_is_itself_a_link_out_of_the_project_is_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let project = base.join("project");
        let outside = base.join("outside/mise");
        std::fs::create_dir_all(outside.join("tasks")).unwrap();
        std::fs::write(outside.join("mise.toml"), "").unwrap();
        std::fs::create_dir_all(project.join(".config")).unwrap();
        std::os::unix::fs::symlink(&outside, project.join(".config/mise")).unwrap();
        let root = project.join(".config/mise");
        assert_eq!(config_root::config_root(&root.join("mise.toml")), root);
        let err = script_check_before_write(&root.join("tasks/new"), &root).unwrap_err();
        assert!(
            format!("{err:#}").contains("through a linked directory"),
            "{err:#}"
        );
        assert!(script_check_before_remove(&root.join("tasks/new"), &root).is_err());
    }

    #[test]
    fn worktrees_trust_records_do_not_depend_on_where_the_paths_split() {
        use crate::git::RepositoryPath;
        let record = |common: &str, relative: &str| {
            worktrees_trust_path(&RepositoryPath {
                common_dir: PathBuf::from(common),
                relative: PathBuf::from(relative),
            })
        };
        assert_ne!(record("/a/b", "c"), record("/a", "b/c"));
        assert_ne!(record("/a/b", ""), record("/a", "b"));
        assert_eq!(record("/a", "b/c"), record("/a", "b/c"));
    }

    /// A `..` that goes up from a link resolves beside where the link leads, as `cat` would
    /// open it; one with no link before it, and a path with no `..`, keep their names.
    #[cfg(unix)]
    #[test]
    fn a_parent_dir_out_of_a_link_resolves_to_the_file_the_system_opens() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        std::fs::create_dir_all(root.join("outside/deep/dir/sub")).unwrap();
        std::fs::create_dir_all(root.join("proj/plain")).unwrap();
        std::os::unix::fs::symlink(root.join("outside/deep/dir"), root.join("proj/linked"))
            .unwrap();
        let proj = root.join("proj");
        let opened = |path: &str| absolutize_as_opened(&proj.join(path)).unwrap();
        assert_eq!(
            opened("linked/../mise.toml"),
            root.join("outside/deep/mise.toml")
        );
        assert_eq!(
            opened("linked/sub/../../mise.toml"),
            root.join("outside/deep/mise.toml")
        );
        assert_eq!(
            opened("linked/sub/../mise.toml"),
            proj.join("linked/mise.toml")
        );
        assert_eq!(opened("plain/../mise.toml"), proj.join("mise.toml"));
        assert_eq!(opened("linked/mise.toml"), proj.join("linked/mise.toml"));

        // the system cannot go up from a file, through a link to one or not
        std::fs::write(root.join("outside/deep/file.toml"), "").unwrap();
        std::fs::write(proj.join("plain/file.toml"), "").unwrap();
        std::os::unix::fs::symlink(root.join("outside/deep/file.toml"), proj.join("file-link"))
            .unwrap();
        for path in ["file-link/../mise.toml", "plain/file.toml/../mise.toml"] {
            let err = absolutize_as_opened(&proj.join(path)).unwrap_err();
            assert!(
                err.to_string().contains("is not a directory"),
                "{path}: {err}"
            );
        }
        // and a write refuses the same path through a plain file, while a `..` after a
        // directory or a missing name is still fine
        let err = refuse_parent_dir_out_of_link("write", &proj.join("plain/file.toml/../x.toml"))
            .unwrap_err();
        assert!(err.to_string().contains("is not a directory"), "{err}");
        refuse_parent_dir_out_of_link("write", &proj.join("plain/../x.toml")).unwrap();
        refuse_parent_dir_out_of_link("write", &proj.join("missing/../x.toml")).unwrap();
    }
}
