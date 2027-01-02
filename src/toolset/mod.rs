use crate::args::BackendArg;
use crate::backend::Backend;
use crate::config::settings::{Settings, SettingsExt, SettingsStatusMissingTools};
use crate::config::tracking::Tracker;
use crate::config::{Config, ReadProblem, tracked_needs};
use crate::daemons::glue::DaemonSetExt;
use crate::env::TERM_WIDTH;
use crate::errors::Error;
use crate::file::display_path;
use crate::lockfile::{Lockfile, lockfile_path_for_config};
use crate::registry::REGISTRY;
use crate::runtime_symlinks::is_runtime_symlink;
use crate::{backend, parallel};
pub use builder::{ConfigScope, PROJECT_TOOLS_ONLY_ENV, ProjectToolsOnly, ToolsetBuilder};
use console::truncate_str;
pub use flake_layer::{FlakeEnv, FlakePosition};
use helpers::TVTuple;
use indexmap::{IndexMap, IndexSet};
use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail};
use outdated_info::OutdatedInfo;
pub use outdated_info::is_outdated_version;
use petgraph::Direction;
use petgraph::graphmap::DiGraphMap;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::{Debug, Display, Formatter};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
};
use tokio::sync::OnceCell;

pub use install_options::{InstallOptions, SettledVersions};
pub(crate) use lock_entries::missing_platform;
pub use running::RunningProcess;
pub(crate) use running::{hides_processes, processes_running_in};
pub use tool_deps::{ensure_compatible_install_requests, tool_key};
pub use tool_request::{ToolRequest, validate_installable_version};
pub(crate) use tool_request::{record_safe_mode_credential_hosts, with_safe_mode_tool_scope};
pub(crate) use tool_request_set::configured_options_for_runtime_request;
pub use tool_request_set::{
    ToolRequestSet, ToolRequestSetBuilder, apply_config_options_to_runtime_arg, tool_env_var_name,
    tool_env_vars, tool_from_env_var_name,
};
pub use tool_source::ToolSource;
pub use tool_version::{ResolveOptions, ToolVersion};
pub(crate) use tool_version::{lock_query, reset_install_path_cache};
pub use tool_version::{names_a_release, resolve_sub_base};
pub(crate) use tool_version_list::ToolVersionList;
pub use tool_version_options::{
    CoreToolOptions, EPHEMERAL_OPT_KEYS, RawBackendOptions, ResolvedToolOptions, ToolOptionSource,
    ToolOptions, ToolVersionOptions, parse_toml_keeping_float_spelling, parse_tool_options,
    redact_tool_options, scalar_value_to_string, try_parse_tool_options,
};
pub(crate) use tool_version_options::{fill_registry_defaults, without_credential_opts};
pub(crate) use toolset_env::FullEnv;
pub use toolset_env::SplitEnv;
pub(crate) use toolset_env::path_without_tools;

#[cfg(any(all(nix_store, target_os = "macos"), all(test, unix)))]
pub mod apple_git;
mod builder;
pub mod certificates;
pub mod env_cache;
pub(crate) mod flake_layer;
pub(crate) mod fonts;
mod helpers;
mod install_options;
pub mod install_state;
mod lock_entries;
pub(crate) mod nixpkgs_env;
pub mod outdated_info;
pub(crate) mod platform_options;
mod running;
mod tool_deps;
pub(crate) mod tool_request;
mod tool_request_set;
mod tool_source;
mod tool_version;
mod tool_version_list;
mod tool_version_options;
mod toolset_env;
mod toolset_install;
mod toolset_paths;

pub(crate) use toolset_install::{install_resolve_options, installed_version_to_keep};

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ToolInfo {
    pub version: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub(crate) enum ToolInfos {
    Single(ToolInfo),
    Multiple(Vec<ToolInfo>),
}

/// a toolset is a collection of tools for various plugins
///
/// one example is a .tool-versions file
/// the idea is that we start with an empty toolset, then
/// merge in other toolsets from various sources
#[derive(Default, Clone)]
pub struct Toolset {
    pub versions: IndexMap<Arc<BackendArg>, ToolVersionList>,
    pub source: Option<ToolSource>,
    /// Original declarations for tools whose active requests were replaced by an environment override.
    pre_env_requests: tool_request_set::RuntimeOptionCandidates,
    /// See [`Toolset::take_options_from`]. Behind a pointer because only `mise use --path` has
    /// it, while a nested task run holds many toolsets on a stack that is nearly full.
    unloaded: Option<Arc<UnloadedEntries>>,
    tera_ctx: OnceCell<tera::Context>,
    /// The selected flake development shell. Its position says which layers it
    /// is above.
    pub flake: Option<Arc<FlakeEnv>>,
    /// Tools that only global or system config declares were left out.
    pub project_tools_only: bool,
    /// How long looking up the versions took, until an install counts it.
    /// Shared by the copies, so that only one install does.
    lookup: Arc<Mutex<Duration>>,
}

impl Toolset {
    /// The flake shell when it is the top layer, selected for this command.
    pub fn explicit_flake(&self) -> Option<&Arc<FlakeEnv>> {
        self.flake.as_ref().filter(|flake| flake.is_explicit())
    }

    /// Whether a tool's `bin` is not hidden by the flake shell's: a tool below a
    /// shell that has the command is neither run nor installed for it.
    pub fn not_hidden_by_flake(&self, bin: &str) -> impl Fn(&ToolVersion) -> bool + use<> {
        let flake = self.flake.clone().filter(|flake| flake.provides(bin));
        move |tv| {
            flake
                .as_ref()
                .is_none_or(|flake| !flake.is_above(tv.request.source()))
        }
    }

    /// The flake shell when it is the base of the project's environment.
    fn project_flake(&self) -> Option<&Arc<FlakeEnv>> {
        self.flake.as_ref().filter(|flake| !flake.is_explicit())
    }
}

/// Entries of a config file that is not loaded, whose options late requests take.
struct UnloadedEntries {
    requests: tool_request_set::RuntimeOptionCandidates,
    /// The config of the project they belong to, when one has a `postinstall` hook.
    /// See [`Toolset::hook_view`].
    hook_view: Option<Arc<Config>>,
}

impl Debug for Toolset {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        // Only show the active requests, not the declarations shadowed by an override.
        f.debug_struct("Toolset")
            .field("versions", &self.versions)
            .field("source", &self.source)
            .field("tera_ctx", &self.tera_ctx)
            .field("flake", &self.flake.as_ref().map(|layer| layer.root()))
            .finish()
    }
}

/// Which versions `Toolset::list_outdated_versions_selecting` looks up.
/// What a check for newer versions found.
#[derive(Debug, Default)]
pub struct OutdatedVersions {
    pub outdated: Vec<OutdatedInfo>,
    /// The tool versions whose check failed, already reported with a warning.
    /// A check that failed found nothing, so an empty `outdated` does not mean
    /// these are up to date.
    pub unchecked: Vec<String>,
    /// The tools of `unchecked`, by their short names.
    pub unchecked_tools: BTreeSet<String>,
}

impl OutdatedVersions {
    pub fn extend(&mut self, other: OutdatedVersions) {
        self.outdated.extend(other.outdated);
        self.unchecked.extend(other.unchecked);
        self.unchecked_tools.extend(other.unchecked_tools);
    }

    /// A warning naming the unchecked tool versions, if there are any. A tool
    /// that failed more than one lookup is named once.
    pub fn warn_unchecked(&self) {
        let unchecked = self.unchecked.iter().unique().collect::<Vec<_>>();
        if !unchecked.is_empty() {
            warn!(
                "Could not check {} for updates: {}",
                if unchecked.len() == 1 {
                    "1 tool".to_string()
                } else {
                    format!("{} tools", unchecked.len())
                },
                unchecked.iter().join(", ")
            );
        }
    }
}

pub struct OutdatedSelection<'a> {
    pub filter_tools: Option<&'a [crate::args::ToolArg]>,
    pub exclude_tools: Option<&'a [crate::args::ToolArg]>,
    /// The tools the command names. A named tool is bumped even when it sets
    /// `bump = false`, whether or not `filter_tools` narrows the lookup to it.
    pub named_tools: Option<&'a [crate::args::ToolArg]>,
    pub show_progress: bool,
    pub select: &'a dyn Fn(&ToolVersion) -> bool,
}

impl Toolset {
    pub fn new(source: ToolSource) -> Self {
        Self {
            source: Some(source),
            ..Default::default()
        }
    }

    pub fn add_version(&mut self, tvr: ToolRequest) {
        let ba = tvr.ba();
        if self.is_disabled(ba) {
            return;
        }
        let tvl = self
            .versions
            .entry(tvr.ba().clone())
            .or_insert_with(|| ToolVersionList::new(ba.clone(), self.source.clone().unwrap()));
        tvl.requests.push(tvr);
    }

    /// Give late requests for the tools of `requests` the options of those entries rather
    /// than the ones of this toolset. For `mise use --path`, which rewrites a file that may
    /// not be loaded from the current directory. The active versions stay as they are.
    /// `hook_view` is the config that `postinstall` hooks of those tools run with.
    pub fn take_options_from(&mut self, requests: &ToolRequestSet, hook_view: Option<Arc<Config>>) {
        self.unloaded = Some(Arc::new(UnloadedEntries {
            requests: requests
                .iter()
                .map(|(ba, requests, _)| (ba.clone(), requests.clone()))
                .collect(),
            hook_view,
        }));
    }

    /// The config the `postinstall` hook of `ba` runs with, when that is not the config of the
    /// current directory: a hook from another project's file must not see the env and tools of
    /// this one, nor miss its own.
    pub(crate) fn hook_view(&self, ba: &BackendArg) -> Option<&Arc<Config>> {
        let unloaded = self.unloaded.as_ref()?;
        unloaded
            .hook_view
            .as_ref()
            .filter(|_| unloaded.requests.contains_key(ba))
    }

    /// Keeps only the tools `keep` accepts, as if the others had never been requested.
    pub(crate) fn retain_tools(&mut self, keep: impl Fn(&BackendArg) -> bool) {
        self.versions.retain(|ba, _| keep(ba));
        self.pre_env_requests.retain(|ba, _| keep(ba));
        self.tera_ctx = OnceCell::new();
    }

    pub(crate) fn merge(&mut self, other: Toolset) {
        let mut versions = other.versions;
        for (plugin, tvl) in self.versions.clone() {
            if !versions.contains_key(&plugin) {
                versions.insert(plugin, tvl);
            }
        }
        versions.retain(|_, tvl| !self.is_disabled(&tvl.backend));
        self.versions = versions;
        self.source = other.source;
    }

    #[async_backtrace::framed]
    pub async fn resolve(&mut self, config: &Arc<Config>) -> jdx_err::Result<()> {
        self.resolve_with_opts(config, &Default::default()).await
    }

    #[async_backtrace::framed]
    pub async fn resolve_with_opts(
        &mut self,
        config: &Arc<Config>,
        opts: &ResolveOptions,
    ) -> jdx_err::Result<()> {
        self.resolve_with_progress(config, opts, false).await
    }

    pub(crate) async fn resolve_with_progress(
        &mut self,
        config: &Arc<Config>,
        opts: &ResolveOptions,
        show_progress: bool,
    ) -> jdx_err::Result<()> {
        let started = Instant::now();
        let mut progress = show_progress
            .then(|| {
                // A lazy tool left for its first run is not looked up, so listing
                // it would only suggest work that does not happen.
                crate::ui::install_progress::resolution_progress(
                    self.versions
                        .iter()
                        .filter(|(_, tvl)| !tvl.defers_resolution(opts))
                        .map(|(ba, _)| (ba.short.clone(), ba.short.clone())),
                )
            })
            .flatten();
        self.list_missing_plugins();
        let begun = crate::install_layout::resolver::enabled()
            .then(|| crate::install_layout::snapshots::begin(config))
            .flatten();
        let versions = self
            .versions
            .clone()
            .into_iter()
            .map(|(ba, tvl)| {
                let reporter = progress.as_ref().and_then(|p| p.start_tool(&ba.short));
                (config.clone(), ba, tvl, opts.clone(), reporter)
            })
            .collect::<Vec<_>>();
        let tvls = parallel::parallel(
            versions,
            |(config, ba, mut tvl, opts, reporter)| async move {
                // Boxed: the scope holds its future twice over, and resolving a
                // tool is a large one.
                let result = crate::ui::resolve_progress::scope(
                    reporter.as_ref().map(|p| p.reporter()),
                    Box::pin(tvl.resolve(&config, &opts)),
                )
                .await;
                // A tool whose `os` excludes this host is never installed or
                // used here, so the lockfile holding nothing for it is no
                // problem worth a warning or a failed progress row.
                let os_excluded =
                    !tvl.requests.is_empty() && tvl.requests.iter().all(|r| !r.is_os_supported());
                let ignorable = |err: &jdx_err::Report| {
                    Error::is_not_in_lockfile(err) && (!opts.warn_not_in_lockfile || os_excluded)
                };
                if let Some(reporter) = reporter {
                    let failure = result
                        .as_ref()
                        .err()
                        .filter(|e| !(os_excluded && Error::is_not_in_lockfile(e)))
                        .map(|e| e.to_string());
                    reporter.complete(failure.as_deref());
                }
                if let Err(err) = result {
                    if Error::is_required_channel_resolution_err(&err) {
                        return Err(err);
                    }
                    // A tracked project's failure is counted into the scan's
                    // summary instead of warned about on its own.
                    if ignorable(&err)
                        || crate::config::count_quiet_tracked_problem(resolution_problem(&err))
                    {
                        debug!("Failed to resolve tool version list for {ba}: {err}");
                    } else {
                        // warn_once: a command may resolve the same toolset more than
                        // once, and repeating an identical failure adds no information.
                        warn_once!("Failed to resolve tool version list for {ba}: {err}");
                    }
                }
                Ok((ba, tvl))
            },
        )
        .await?;
        self.versions = tvls.into_iter().collect();
        *self.lookup.lock().unwrap() += started.elapsed();
        if let Some(begun) = begun {
            crate::install_layout::snapshots::observe(config, &self.versions, begun);
        }
        if let Some(progress) = progress.as_mut() {
            progress.finish(vec![]);
        }
        Ok(())
    }

    pub fn list_missing_plugins(&self) -> Vec<String> {
        self.versions
            .iter()
            .filter(|(_, tvl)| {
                tvl.versions
                    .first()
                    .map(|tv| tv.request.is_os_supported())
                    .unwrap_or_default()
            })
            .map(|(ba, _)| ba)
            .flat_map(|ba| ba.backend())
            .filter(|b| b.plugin().is_some_and(|p| !p.is_installed()))
            .map(|p| p.id().into())
            .collect()
    }

    /// Lists missing install markers without invoking backend-specific checks.
    pub async fn list_missing_versions(&self, config: &Arc<Config>) -> Vec<ToolVersion> {
        trace!("list_missing_versions");
        measure!("toolset::list_missing_versions", {
            self.list_current_versions()
                .into_iter()
                .filter_map(|(backend, tv)| {
                    (!backend.is_version_installed(config, &tv, true)).then_some(tv)
                })
                .collect()
        })
    }

    /// Lists versions whose complete backend-managed install state is unsatisfied.
    pub async fn list_missing_versions_for_install(
        &self,
        config: &Arc<Config>,
    ) -> Vec<ToolVersion> {
        self.list_missing_versions_checking(config, |_| true).await
    }

    /// Lists missing versions, running backend-specific satisfaction checks
    /// only for the versions `full_check` selects. The others use the cheap
    /// install-marker check, because backend checks can spawn processes
    /// (e.g. rustup) and would otherwise run on every shim call for tools
    /// that are not going to be installed.
    pub(crate) async fn list_missing_versions_checking(
        &self,
        config: &Arc<Config>,
        full_check: impl Fn(&ToolVersion) -> bool,
    ) -> Vec<ToolVersion> {
        trace!("list_missing_versions_for_install");
        measure!("toolset::list_missing_versions_for_install", {
            let versions = self
                .list_current_versions()
                .into_iter()
                .map(|(backend, tv)| {
                    let full = full_check(&tv);
                    (backend, tv, full)
                })
                .collect::<Vec<_>>();
            let parallel_versions = versions
                .clone()
                .into_iter()
                .map(|(backend, tv, full)| (config.clone(), backend, tv, full))
                .collect::<Vec<_>>();
            match parallel::parallel(
                parallel_versions,
                |(config, backend, tv, full)| async move {
                    Ok((!is_version_satisfied(&config, &backend, &tv, full).await).then_some(tv))
                },
            )
            .await
            {
                Ok(missing) => missing.into_iter().flatten().collect(),
                Err(err) => {
                    warn!("Error checking missing tool versions: {err:#}");
                    let mut missing = vec![];
                    for (backend, tv, full) in versions {
                        if !is_version_satisfied(config, &backend, &tv, full).await {
                            missing.push(tv);
                        }
                    }
                    missing
                }
            }
        })
    }

    /// Make `tv` the only version of its tool.
    pub(crate) fn select_only(&mut self, tv: &ToolVersion) {
        let ba = tv.request.ba().clone();
        self.versions
            .retain(|other, _| !crate::install_context::backend_args_match(other, &ba));
        let mut versions = ToolVersionList::new(ba.clone(), tv.request.source().clone());
        versions.requests.push(tv.request.clone());
        versions.versions.push(tv.clone());
        self.versions.insert(ba, versions);
    }

    pub async fn list_installed_versions(&self, _config: &Arc<Config>) -> Result<Vec<TVTuple>> {
        self.installed_versions_of(self.list_backends_for_installed_version_listing())
    }

    /// The installed versions of tools that the tool or backend filter settings exclude, which
    /// [`Self::list_installed_versions`] leaves out. Only shim rebuilding wants them: the shims
    /// directory is shared with every process, filtered or not.
    pub(crate) fn list_installed_versions_excluded_by_settings(&self) -> Result<Vec<TVTuple>> {
        self.installed_versions_of(backend::list_installed_excluded_by_settings())
    }

    fn installed_versions_of(&self, backends: backend::BackendList) -> Result<Vec<TVTuple>> {
        // Surface an unreadable installs dir as an error rather than as an empty
        // list. Shim rebuilding derives its desired set from this and deletes
        // every shim it cannot account for, so "scan failed" must not be
        // indistinguishable from "nothing is installed". (A missing installs dir
        // is not an error — that is genuinely empty.)
        install_state::try_list_tools()?;
        let current_versions: HashMap<(PathBuf, String), TVTuple> = self
            .list_current_versions()
            .into_iter()
            .map(|(p, tv)| {
                (
                    (p.ba().installs_path().to_path_buf(), tv.tv_pathname()),
                    (p.clone(), tv),
                )
            })
            .collect();
        let current_versions = Arc::new(current_versions);
        let mut versions = vec![];
        for b in backends {
            for v in b.list_installed_versions() {
                // A configured version stands for the listed one only when it is that
                // very installation: with the identity layout the same version name can
                // be an installation the configuration no longer asks for (another
                // backend or options).
                let same_installation = |p: &Arc<dyn Backend>, tv: &ToolVersion| {
                    // A configured replacement for a disabled backend can look for the
                    // bins elsewhere, so it does not stand for the recorded install.
                    let replaced = p.get_type() != b.get_type()
                        && backend::is_disabled_backend_type(&b.get_type());
                    !replaced
                        && crate::install_layout::resolver::physical_dir(b.ba(), &v)
                            .is_none_or(|dir| tv.install_path() == dir)
                };
                if let Some((p, tv)) =
                    current_versions.get(&(b.ba().installs_path().to_path_buf(), v.clone()))
                    && same_installation(p, tv)
                {
                    versions.push((p.clone(), tv.clone()));
                } else {
                    // The version string came from an on-disk install directory,
                    // so it's already concrete — don't call `.resolve()`, which
                    // would hit the network and can fail (e.g. a stale install
                    // dir literally named `latest` would re-query the registry).
                    // A single bad install also shouldn't abort the whole listing,
                    // so warn and skip on per-tool failures.
                    match ToolRequest::new(b.ba().clone(), &v, ToolSource::Unknown) {
                        Ok(req) => {
                            // Use `request.version()`, not the raw dir name `v`:
                            // for ref-type dirs (e.g. `ref-main`) `ToolRequest::new`
                            // normalizes to `ref:main`, and `ToolVersion.version`
                            // must match `tv.request.version()` to stay consistent
                            // with the old `.resolve()` path.
                            let version = req.version();
                            let mut tv = ToolVersion::new(req, version);
                            // The name came from a version link or a receipt, so the
                            // installation it stands for is known exactly; it cannot
                            // be recomputed from the request, which carries no options.
                            tv.install_path =
                                crate::install_layout::resolver::physical_dir(b.ba(), &v);
                            versions.push((b.clone(), tv));
                        }
                        Err(e) => warn!("Error listing {}@{}: {:#}", b.id(), v, e),
                    }
                }
            }
            // Variants of one version (different install options) share a version
            // name and at most one of them has the version link, so they are listed
            // from their receipts. Everything that removes or retains installs works
            // from this inventory.
            for (name, dir) in crate::install_layout::resolver::installs_of(b.ba()) {
                let covered = versions
                    .iter()
                    .any(|(vb, tv)| vb.ba() == b.ba() && tv.install_path() == dir);
                if covered {
                    continue;
                }
                match ToolRequest::new(b.ba().clone(), &name, ToolSource::Unknown) {
                    Ok(req) => {
                        let version = req.version();
                        let mut tv = ToolVersion::new(req, version);
                        tv.install_path = Some(dir);
                        versions.push((b.clone(), tv));
                    }
                    Err(e) => warn!("Error listing {}@{}: {:#}", b.id(), name, e),
                }
            }
        }
        Ok(versions)
    }

    pub(crate) fn list_cached_and_current_backends(&self) -> backend::BackendList {
        // Backends with explicit tool options intentionally bypass the global
        // backend cache. Prefer current toolset backends so same-process
        // rebuilds keep configured options like bin_path and asset_pattern.
        self.list_current_versions()
            .into_iter()
            .map(|(backend, _)| backend)
            .chain(backend::list())
            .unique_by(|backend| backend.ba().installs_path().to_path_buf())
            .collect()
    }

    fn list_backends_for_installed_version_listing(&self) -> backend::BackendList {
        // Path-based deduping is correct for install-dir rebuilds, but installed
        // versions are keyed by backend short name in install_state. vfox file://
        // plugins create a generated plugin backend and a file-url backend with
        // the same install path, and the file-url backend owns the versions.
        self.list_cached_and_current_backends()
            .into_iter()
            .chain(backend::list())
            // A preference may point a shorthand at another installation
            // (jq -> nix:jq). Still enumerate the directory jq owned before
            // that choice, without changing normal backend resolution.
            .flat_map(|current| {
                let ba = current.ba();
                let recorded = if ba.install_short() != ba.short {
                    install_state::get_tool(&ba.short)
                        .filter(|tool| tool.full.is_some())
                        .and_then(|mut tool| {
                            tool.explicit_backend = true;
                            backend::arg_to_backend(tool.into())
                        })
                        .filter(|b| !backend::is_disabled_backend_type(&b.get_type()))
                } else {
                    None
                };
                std::iter::once(current).chain(recorded)
            })
            .unique_by(|backend| backend.ba().install_short().to_owned())
            .collect()
    }

    pub(crate) fn list_current_requests(&self) -> Vec<&ToolRequest> {
        self.versions
            .values()
            .flat_map(|tvl| &tvl.requests)
            .collect()
    }

    /// Whether any configured tool is declared `lazy = true`. Such a tool installs the
    /// first time one of its bootstrap shims runs, so environments mise builds for this
    /// toolset have to make those shims reachable behind the real tool paths. Safe mode
    /// ignores the declarations of project config (see [`ToolRequest::provides_lazy_bins`]).
    pub fn has_lazy_declarations(&self) -> bool {
        self.list_current_requests()
            .iter()
            .any(|request| request.provides_lazy_bins())
    }

    pub fn list_versions_by_plugin(&self) -> Vec<(Arc<dyn Backend>, &ToolVersionList)> {
        self.versions
            .iter()
            .flat_map(|(ba, tvl)| jdx_err::Ok((ba.backend()?, tvl)))
            .collect()
    }

    pub fn list_current_versions(&self) -> Vec<(Arc<dyn Backend>, ToolVersion)> {
        trace!("list_current_versions");
        self.list_versions_by_plugin()
            .iter()
            .flat_map(|(p, tvl)| {
                // Projects of a monorepo can give one name several backends.
                let several = tvl.requests.iter().any(|tr| tr.ba().project().is_some());
                tvl.os_supported_versions().map(move |tv| {
                    let own = several.then(|| tv.backend().ok()).flatten();
                    (own.unwrap_or_else(|| p.clone()), tv.clone())
                })
            })
            .collect()
    }

    pub async fn list_all_versions(
        &self,
        config: &Arc<Config>,
    ) -> Result<Vec<(Arc<dyn Backend>, ToolVersion)>> {
        use itertools::Itertools;
        let versions = self
            .list_current_versions()
            .into_iter()
            .chain(self.list_installed_versions(config).await?)
            // Variants of one version are separate installations.
            .unique_by(|(ba, tv)| {
                (
                    ba.clone(),
                    tv.tv_pathname().to_string(),
                    crate::install_layout::resolver::dir_name_of(&tv.install_path()),
                )
            })
            .collect();
        Ok(versions)
    }

    pub fn list_current_installed_versions(
        &self,
        config: &Arc<Config>,
    ) -> Vec<(Arc<dyn Backend>, ToolVersion)> {
        self.list_current_versions()
            .into_iter()
            .filter(|(p, tv)| p.is_version_installed(config, tv, true))
            .collect()
    }

    pub async fn list_outdated_versions(
        &self,
        config: &Arc<Config>,
        bump: bool,
        opts: &ResolveOptions,
    ) -> OutdatedVersions {
        self.list_outdated_versions_filtered(config, bump, opts, None, None)
            .await
    }

    pub async fn list_outdated_versions_filtered(
        &self,
        config: &Arc<Config>,
        bump: bool,
        opts: &ResolveOptions,
        filter_tools: Option<&[crate::args::ToolArg]>,
        exclude_tools: Option<&[crate::args::ToolArg]>,
    ) -> OutdatedVersions {
        self.list_outdated_versions_with_progress(
            config,
            bump,
            opts,
            filter_tools,
            exclude_tools,
            false,
        )
        .await
    }

    pub async fn list_outdated_versions_with_progress(
        &self,
        config: &Arc<Config>,
        bump: bool,
        opts: &ResolveOptions,
        filter_tools: Option<&[crate::args::ToolArg]>,
        exclude_tools: Option<&[crate::args::ToolArg]>,
        show_progress: bool,
    ) -> OutdatedVersions {
        self.list_outdated_versions_selecting(
            config,
            bump,
            opts,
            OutdatedSelection {
                filter_tools,
                exclude_tools,
                named_tools: filter_tools,
                show_progress,
                select: &|_| true,
            },
        )
        .await
    }

    /// Like `list_outdated_versions_with_progress`, but only looks up the
    /// versions `select` accepts, so a caller that will discard a request
    /// does not pay for resolving its latest version.
    pub async fn list_outdated_versions_selecting(
        &self,
        config: &Arc<Config>,
        bump: bool,
        opts: &ResolveOptions,
        selection: OutdatedSelection<'_>,
    ) -> OutdatedVersions {
        let OutdatedSelection {
            filter_tools,
            exclude_tools,
            named_tools,
            show_progress,
            select,
        } = selection;
        let list_versions = if opts.inactive {
            match self.list_all_versions(config).await {
                Ok(v) => v,
                Err(err) => {
                    warn!("Failed to list all versions: {err:#}");
                    vec![]
                }
            }
        } else {
            self.list_current_versions()
        };
        let versions = list_versions
            .into_iter()
            // Filter to only check specified tools if provided
            .filter(|(_, tv)| {
                // Exclude tools if specified
                if let Some(exclude) = exclude_tools
                    && exclude.iter().any(|t| t.ba.as_ref() == tv.ba())
                {
                    return false;
                }
                // Include only specified tools if provided
                if let Some(tools) = filter_tools
                    && !tools.iter().any(|t| t.ba.as_ref() == tv.ba())
                {
                    return false;
                }
                select(tv)
            })
            .map(|(t, tv)| {
                // `bump = false` keeps a tool out of a sweep. Naming the tool asks for it.
                let named =
                    named_tools.is_some_and(|tools| tools.iter().any(|t| t.ba.as_ref() == tv.ba()));
                let tool_bump = bump && (named || tv.request.options().bump_enabled());
                (config.clone(), t, tv, tool_bump, opts.clone())
            })
            .collect::<Vec<_>>();
        let mut progress = show_progress
            .then(|| {
                crate::ui::install_progress::resolution_progress(
                    versions
                        .iter()
                        .map(|(_, _, tv, _, _)| (tv.to_string(), tv.to_string())),
                )
            })
            .flatten();
        let versions = versions
            .into_iter()
            .map(|args| {
                let reporter = progress
                    .as_ref()
                    .and_then(|p| p.start_tool(&args.2.to_string()));
                (args, reporter)
            })
            .collect();
        let outdated = parallel::parallel(
            versions,
            |((config, t, tv, bump, opts), reporter)| async move {
                let mut error = None;
                let result = crate::ui::resolve_progress::scope(
                    reporter.as_ref().map(|p| p.reporter()),
                    async {
                        let mut outdated = Vec::new();
                        match t.outdated_info(&config, &tv, bump, &opts).await {
                            Ok(Some(oi)) => {
                                if !outdated.contains(&oi) {
                                    outdated.push(oi);
                                }
                            }
                            Ok(None) => {}
                            Err(e) => {
                                error = Some(e.to_string());
                                warn!("Error getting outdated info for {tv}: {e:#}");
                            }
                        }
                        if let Some(symlink_path) = t.symlink_path(&tv)
                            && !is_runtime_symlink(&symlink_path)
                        {
                            trace!("skipping symlinked version {tv}");
                            // do not consider symlinked versions to be outdated
                            return Ok(outdated);
                        }
                        if t.uses_custom_outdated_info() {
                            return Ok(outdated);
                        }
                        match OutdatedInfo::resolve(&config, tv.clone(), bump, &opts).await {
                            Ok(Some(oi)) => {
                                if !outdated.contains(&oi) {
                                    outdated.push(oi);
                                }
                            }
                            Ok(None) => {}
                            Err(e) => {
                                error = Some(e.to_string());
                                warn!("Error getting latest version for {tv}: {e:#}");
                            }
                        }
                        Ok(outdated)
                    },
                )
                .await;
                if let Some(reporter) = reporter {
                    reporter.complete(error.as_deref());
                }
                let failed = error.map(|_| (tv.to_string(), tv.ba().short.clone()));
                result.map(|outdated| (outdated, failed))
            },
        )
        .await
        .unwrap_or_else(|e| {
            warn!("Error in parallel outdated version check: {e:#}");
            vec![]
        });
        if let Some(progress) = progress.as_mut() {
            progress.finish(vec![]);
        }
        let mut versions = OutdatedVersions::default();
        for (outdated, unchecked) in outdated {
            versions.outdated.extend(outdated);
            if let Some((version, tool)) = unchecked {
                versions.unchecked.push(version);
                versions.unchecked_tools.insert(tool);
            }
        }
        versions
    }

    pub(crate) fn build_tools_tera_map(&self, config: &Arc<Config>) -> HashMap<String, ToolInfos> {
        let mut tools_map: HashMap<String, Vec<ToolInfo>> = HashMap::new();
        for (_, tv) in self.list_current_installed_versions(config) {
            let tool_name = tv.ba().tool_name.clone();
            let short = tv.ba().short.clone();
            let info = ToolInfo {
                version: tv.version.clone(),
                path: tv.install_path().to_string_lossy().to_string(),
            };
            tools_map
                .entry(tool_name.clone())
                .or_default()
                .push(info.clone());
            if short != tool_name {
                tools_map.entry(short).or_default().push(info);
            }
        }
        tools_map
            .into_iter()
            .map(|(k, v)| {
                let infos = if v.len() == 1 {
                    ToolInfos::Single(v.into_iter().next().unwrap())
                } else {
                    ToolInfos::Multiple(v)
                };
                (k, infos)
            })
            .collect()
    }

    pub async fn tera_ctx(&self, config: &Arc<Config>) -> Result<&tera::Context> {
        self.tera_ctx
            .get_or_try_init(async || {
                let env = self.full_env(config).await?;
                let mut ctx = self.tera_ctx_without_env(config);
                ctx.insert("env", &env);
                Ok(ctx)
            })
            .await
    }

    /// [`Self::tera_ctx`] for a caller that has the env the templates read. Building one here
    /// would evaluate the `tools = true` entries of `[env]` once more.
    pub(crate) fn tera_ctx_without_env(&self, config: &Arc<Config>) -> tera::Context {
        let mut ctx = config.tera_ctx.clone();
        ctx.insert("tools", &self.build_tools_tera_map(config));
        ctx
    }

    /// Sort installed tools so that tools with `overrides` in the registry
    /// appear before the tools they override. e.g., npm overrides node so that
    /// the explicitly-installed npm binary is found before node's bundled npm.
    pub(crate) fn sort_by_overrides(
        installed: &mut Vec<(Arc<dyn Backend>, ToolVersion)>,
    ) -> Result<()> {
        let mut graph = DiGraphMap::<&str, ()>::new();

        // Collect unique IDs to build the graph (deduplicates multi-version tools)
        let unique_ids: HashSet<String> =
            installed.iter().map(|(b, _)| b.id().to_string()).collect();
        let unique_ids: Vec<String> = unique_ids.into_iter().collect();

        let mut original_index: HashMap<&str, usize> = HashMap::new();
        for (i, (b, _)) in installed.iter().enumerate() {
            let id = b.id();
            original_index.entry(id).or_insert(i);
        }

        for id in &unique_ids {
            graph.add_node(id.as_str());
        }

        for id in &unique_ids {
            let id_str = id.as_str();
            if let Some(tool) = REGISTRY.get(id_str) {
                for overridden in tool.overrides {
                    // Edge: id -> overridden (overrider -> overridden)
                    // Only add edge if overridden tool is also in the list
                    if graph.contains_node(overridden) {
                        graph.add_edge(id_str, overridden, ());
                    }
                }
            }
        }

        if graph.edge_count() == 0 {
            return Ok(());
        }

        // Priority = min(priority, priority_of_dependencies)
        let mut priorities: HashMap<&str, usize> = original_index.clone();
        let mut changed = true;
        while changed {
            changed = false;
            for (overrider, overridden, _) in graph.all_edges() {
                let p_overridden = *priorities.get(overridden).unwrap_or(&usize::MAX);
                let p_overrider = *priorities.get(overrider).unwrap_or(&usize::MAX);
                if p_overridden < p_overrider {
                    priorities.insert(overrider, p_overridden);
                    changed = true;
                }
            }
        }

        // Topological Sort with Priority Queue
        let mut in_degree: HashMap<&str, usize> = graph
            .nodes()
            .map(|node| {
                (
                    node,
                    graph.neighbors_directed(node, Direction::Incoming).count(),
                )
            })
            .collect();

        let mut pq = BinaryHeap::new();
        for (&node, &deg) in &in_degree {
            if deg == 0 {
                let p = priorities[node];
                let idx = original_index[node];
                pq.push(Reverse((p, idx, node)));
            }
        }

        let mut sorted_ids: Vec<&str> = Vec::with_capacity(graph.node_count());
        while let Some(Reverse((_, _, id))) = pq.pop() {
            sorted_ids.push(id);

            for neighbor in graph.neighbors(id) {
                if let Some(deg) = in_degree.get_mut(neighbor) {
                    *deg -= 1;
                    if *deg == 0 {
                        let p = priorities[neighbor];
                        let idx = original_index[neighbor];
                        pq.push(Reverse((p, idx, neighbor)));
                    }
                }
            }
        }

        if sorted_ids.len() != graph.node_count() {
            bail!("Cycle detected in tool overrides");
        }

        let order: HashMap<&str, usize> = sorted_ids
            .iter()
            .enumerate()
            .map(|(i, &id)| (id, i))
            .collect();
        installed.sort_by_cached_key(|(b, _)| order.get(b.id()).copied().unwrap_or(usize::MAX));

        Ok(())
    }

    pub async fn which(
        &self,
        config: &Arc<Config>,
        bin_name: &str,
    ) -> Option<(Arc<dyn Backend>, ToolVersion)> {
        let not_hidden = self.not_hidden_by_flake(bin_name);
        let mut installed = self.list_current_installed_versions(config);
        installed.retain(|(_, tv)| not_hidden(tv));
        Self::sort_by_overrides(&mut installed).unwrap();
        for (p, tv) in installed {
            match Box::pin(p.which(config, &tv, bin_name)).await {
                Ok(Some(_bin)) => return Some((p, tv)),
                Ok(None) => {}
                Err(e) => {
                    debug!("Error running which: {:#}", e);
                }
            }
        }
        None
    }

    pub(crate) async fn which_bin(&self, config: &Arc<Config>, bin_name: &str) -> Option<PathBuf> {
        let mut installed = self.list_current_installed_versions(config);
        Self::sort_by_overrides(&mut installed).unwrap();
        for (p, tv) in installed {
            if let Ok(Some(bin)) = Box::pin(p.which(config, &tv, bin_name)).await {
                return Some(bin);
            }
        }
        None
    }

    /// [`Self::which_bin`] narrowed to a path the OS can spawn, for
    /// [`Backend::spawn_program`] and [`Backend::spawnable_dependency`]. `which_bin` itself
    /// is untouched because `mise which`, shim dispatch and auto-install all depend on its
    /// answer.
    pub(crate) async fn which_bin_spawnable(
        &self,
        config: &Arc<Config>,
        bin_name: &str,
    ) -> Option<PathBuf> {
        let mut installed = self.list_current_installed_versions(config);
        Self::sort_by_overrides(&mut installed).unwrap();
        for (p, tv) in installed {
            if let Ok(Some(bin)) = Box::pin(p.which_spawnable(config, &tv, bin_name)).await {
                return Some(bin);
            }
        }
        None
    }

    pub async fn list_rtvs_with_bin(
        &self,
        config: &Arc<Config>,
        bin_name: &str,
    ) -> Result<Vec<ToolVersion>> {
        let mut rtvs = vec![];
        for (p, tv) in self.list_installed_versions(config).await? {
            match p.which(config, &tv, bin_name).await {
                Ok(Some(_bin)) => rtvs.push(tv),
                Ok(None) => {}
                Err(e) => {
                    warn!("Error running which: {:#}", e);
                }
            }
        }
        Ok(rtvs)
    }

    pub async fn notify_if_versions_missing(&self, config: &Arc<Config>) {
        let missing_versions = self.list_missing_versions(config).await;
        self.notify_missing_versions(missing_versions);
    }

    pub fn notify_missing_versions(&self, missing_versions: Vec<ToolVersion>) {
        if Settings::get().status.missing_tools() == SettingsStatusMissingTools::Never {
            return;
        }
        let mut missing = vec![];
        for tv in missing_versions.into_iter() {
            // A missing lazy tool is the intended state until one of its commands is invoked.
            if tv.request.options().lazy == Some(true) {
                continue;
            }
            if Settings::get().status.missing_tools() == SettingsStatusMissingTools::Always {
                missing.push(tv);
                continue;
            }
            if let Ok(backend) = tv.backend() {
                let installed = backend.list_installed_versions();
                if !installed.is_empty() {
                    missing.push(tv);
                }
            }
        }
        if missing.is_empty() || *crate::env::__MISE_SHIM {
            return;
        }
        let versions = missing
            .iter()
            .map(|tv| tv.style())
            .collect::<Vec<_>>()
            .join(" ");
        if crate::env::should_truncate() {
            warn!(
                "missing: {}",
                truncate_str(&versions, *TERM_WIDTH - 14, "…"),
            );
        } else {
            warn!("missing: {versions}");
        }
    }

    pub(crate) fn is_disabled(&self, ba: &BackendArg) -> bool {
        let settings = Settings::get();
        let enable_tools = settings.enable_tools();
        let disable_tools = settings.disable_tools();
        !ba.is_os_supported()
            || !tool_enabled_for_backend(enable_tools.as_ref(), &disable_tools, ba)
    }
}

/// Check tool filters against a backend request, allowing configured tool aliases
/// to select or exclude requests keyed by their fully-qualified backend IDs.
pub(crate) fn tool_enabled_for_backend(
    enable_tools: Option<&BTreeSet<String>>,
    disable_tools: &BTreeSet<String>,
    ba: &BackendArg,
) -> bool {
    tool_enabled_for_backend_in(
        Config::maybe_get().as_deref(),
        enable_tools,
        disable_tools,
        ba,
    )
}

/// Like [`tool_enabled_for_backend`], for callers that hold the config being loaded, which is
/// not yet the published one.
pub(crate) fn tool_enabled_for_backend_in(
    config: Option<&Config>,
    enable_tools: Option<&BTreeSet<String>>,
    disable_tools: &BTreeSet<String>,
    ba: &BackendArg,
) -> bool {
    let tool_alias_matches = |names: &BTreeSet<String>| tool_alias_matches(config, names, ba);
    match enable_tools {
        // The allowlist remains authoritative; disable_tools is intentionally
        // ignored when enable_tools is configured.
        Some(enable_tools) => enable_tools.contains(&ba.short) || tool_alias_matches(enable_tools),
        None => !disable_tools.contains(&ba.short) && !tool_alias_matches(disable_tools),
    }
}

fn tool_alias_matches(config: Option<&Config>, names: &BTreeSet<String>, ba: &BackendArg) -> bool {
    let Some(config) = config else {
        return false;
    };
    // Only names that are configured aliases need resolving, and the request's own
    // backend is resolved once rather than per name.
    let mut targets = names
        .iter()
        .filter_map(|name| config.all_aliases.get(name)?.backend.as_deref())
        .peekable();
    if targets.peek().is_none() {
        return false;
    }
    let full = ba.full_without_opts();
    targets.any(|backend| BackendArg::from(backend).full_without_opts() == full)
}

impl Display for Toolset {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        let plugins = &self
            .versions
            .iter()
            .map(|(_, v)| v.requests.iter().map(|tvr| tvr.to_string()).join(" "))
            .collect_vec();
        write!(f, "{}", plugins.join(", "))
    }
}

impl From<ToolRequestSet> for Toolset {
    fn from(trs: ToolRequestSet) -> Self {
        let mut ts = Toolset::default();
        for (ba, versions, source) in trs.into_tools() {
            ts.source = Some(source.clone());
            let mut tvl = ToolVersionList::new(ba.clone(), source);
            for tr in versions {
                tvl.requests.push(tr);
            }
            ts.versions.insert(ba, tvl);
        }
        ts
    }
}

/// Tool versions that some tracked file still needs, keyed by
/// (short_name, tv_pathname) and mapped to the files that need them.
///
/// `mise prune` and `mise upgrade` only ask whether a key is present. The paths
/// exist so `mise prune --dry-run` can say *which* config keeps a version
/// alive, since the decision to remove one is otherwise made by absence and
/// leaves nothing to point at (discussion #9045).
pub type NeededVersions = HashMap<(String, String), BTreeSet<PathBuf>>;

/// The key a tool version is retained or pruned by.
///
/// A legacy install is `(install_short, version)`. An identity-layout installation is
/// keyed by its directory alone, with an empty tool name, so that a request
/// spelled `age` and one spelled `aqua:FiloSottile/age` protect the same
/// installation, and two variants of one version are two keys.
pub fn needed_key(tv: &ToolVersion) -> (String, String) {
    match crate::install_layout::resolver::dir_name_of(&tv.install_path()) {
        Some(dir) => (String::new(), dir),
        None => (tv.ba().install_short().to_owned(), tv.tv_pathname()),
    }
}

/// Like tracked configs, but ignores lockfile pins
/// for the provided config paths. With `defer_missing_lazy`, lazy tools that are
/// not installed stay unresolved: there is nothing of theirs to keep or remove.
pub async fn get_versions_needed_by_tracked_configs_excluding_locks(
    config: &Arc<Config>,
    use_locked_version: bool,
    offline: bool,
    exclude_locked_config_paths: &HashSet<PathBuf>,
    defer_missing_lazy: bool,
) -> Result<NeededVersions> {
    let NeededByConfigs {
        mut needed,
        remembered,
        unknown,
    } = get_versions_needed_by_tracked_configs_with_progress(
        config,
        use_locked_version,
        offline,
        exclude_locked_config_paths,
        defer_missing_lazy,
        None,
    )
    .await?;
    report_unknown_needs(&unknown);
    add_remembered(&mut needed, remembered);
    Ok(needed)
}

/// What tracked configs need now, and what is only known from an earlier read of them.
struct NeededByConfigs {
    needed: NeededVersions,
    remembered: RememberedVersions,
    /// Configs that mise neither warned about nor remembers anything of, so that what they
    /// need goes unprotected.
    unknown: Vec<(PathBuf, ReadProblem)>,
}

/// Versions that a tracked config needed when mise last read it, by the same key as
/// [`NeededVersions`], and why that config does not say so now.
type RememberedVersions = HashMap<(String, String), BTreeMap<PathBuf, ReadProblem>>;

fn add_remembered(needed: &mut NeededVersions, remembered: RememberedVersions) {
    for (key, sources) in remembered {
        needed.entry(key).or_default().extend(sources.into_keys());
    }
}

fn remember(
    keys: BTreeSet<(String, String)>,
    path: &Path,
    problem: &ReadProblem,
    remembered: &mut RememberedVersions,
) {
    for key in keys {
        remembered
            .entry(key)
            .or_default()
            .insert(path.to_path_buf(), problem.clone());
    }
}

fn resolution_problem(err: &jdx_err::Report) -> &'static str {
    for cause in err.chain() {
        if let Some(feature) = cause.downcast_ref::<mise_settings::ExperimentalDisabled>() {
            return if feature.0 == mise_config::experimental::GITHUB_WORKFLOW_ARTIFACTS.what {
                "experimental workflow artifacts disabled"
            } else {
                "experimental feature disabled"
            };
        }
    }
    "tool version resolution failed"
}

/// Says that versions which these configs need can go, before they do.
fn report_unknown_needs(unknown: &[(PathBuf, ReadProblem)]) {
    const SHOWN: usize = 10;
    let mut shown = vec![];
    for (path, problem) in unknown {
        let config = format!("{} ({problem})", display_path(path));
        debug!("it is not known what {config} needs");
        if !crate::config::count_quiet_tracked_problem("required versions unknown") {
            shown.push(config);
        }
    }
    if shown.is_empty() {
        return;
    }
    let more = shown.len().saturating_sub(SHOWN);
    shown.truncate(SHOWN);
    if more > 0 {
        shown.push(format!("{more} more (listed with --verbose)"));
    }
    warn!(
        "tool versions needed by configs that mise cannot read are not protected: {}",
        shown.join(", ")
    );
}

/// Adds what the loaded configs need to what is remembered of them, for when one of them
/// cannot be read. Called after a command that installs tools. Only a scan of all tracked
/// configs drops something again.
pub(crate) async fn remember_needs_of_loaded_configs(config: &Arc<Config>) {
    if Settings::safe_mode() {
        return;
    }
    // This looks at one config at a time, so it must not replace what the command noted of
    // the whole project.
    let _suspended = crate::install_layout::snapshots::suspend();
    let files = &config.config_files;
    let stale_locks = HashSet::new();
    let mut scan = NeedsScan::new(config, files, true, true, &stale_locks, false);
    scan.ask_remotes = false;
    // Installing a tool must not run the templates of `task_config`. The tools of the task
    // files it may name are then recorded by the next scan of all tracked configs.
    scan.with_task_includes = !files.values().any(|cf| {
        let task_config = cf.task_config();
        [&task_config.includes, &task_config.excludes]
            .into_iter()
            .flatten()
            .flatten()
            .any(|pattern| crate::tera::contains_template_syntax(pattern))
    });
    // The command has reported what is wrong with its own configs.
    crate::config::with_quiet_tracked_config_errors(async {
        for (path, cf) in files {
            match scan.read(path, cf).await {
                Ok((needed, _)) => tracked_needs::add(path, needed.into_keys().collect()),
                Err(err) => debug!("not remembering what {} needs: {err:#}", display_path(path)),
            }
        }
    })
    .await;
}

/// Like [`get_versions_needed_by_tracked_configs_excluding_locks`], reporting
/// each tracked config to `progress` as it is resolved.
async fn get_versions_needed_by_tracked_configs_with_progress(
    config: &Arc<Config>,
    use_locked_version: bool,
    offline: bool,
    exclude_locked_config_paths: &HashSet<PathBuf>,
    defer_missing_lazy: bool,
    progress: Option<&dyn crate::ui::progress_report::SingleReport>,
) -> Result<NeededByConfigs> {
    // `mise prune` should keep versions pinned by lockfiles. `mise upgrade`
    // also protects lockfiles for other tracked projects, but excludes configs
    // it just upgraded so stale locks there do not keep the old version alive.
    // Prune also passes offline=true: it only protects installed versions, so
    // remote resolution can never affect the outcome and just adds latency.
    let tracked = config.get_tracked_config_files_and_unread().await?;
    tracked_needs::clean();
    let mut scan = NeedsScan::new(
        config,
        &tracked.files,
        use_locked_version,
        offline,
        exclude_locked_config_paths,
        defer_missing_lazy,
    );
    let mut needed = NeededVersions::new();
    let mut remembered = RememberedVersions::new();
    for (done, (path, cf)) in tracked.files.iter().enumerate() {
        // Without the animated display each message is a separate log line, so
        // a long list of configs would flood CI logs and piped output.
        if let Some(progress) = progress.filter(|_| {
            crate::ui::multi_progress_report::MultiProgressReport::get().use_tty_install_output()
        }) {
            progress.set_message(format!(
                "{}/{} {}",
                done + 1,
                tracked.files.len(),
                display_path(path)
            ));
        }
        let (needs, problem) = scan.read(path, cf).await?;
        let problem = tracked.unread.get(path).cloned().or(problem);
        let earlier = scan.note(path, &needs, problem.is_none());
        if let Some(problem) = &problem {
            remember(earlier, path, problem, &mut remembered);
        }
        for (key, sources) in needs {
            needed.entry(key).or_default().extend(sources);
        }
    }
    let mut unknown = vec![];
    for (path, problem) in &tracked.unread {
        if tracked.files.contains_key(path) {
            continue;
        }
        match tracked_needs::of_unread(path) {
            Some(keys) => remember(keys, path, problem, &mut remembered),
            // Loading the others has reported what is wrong with them.
            None if matches!(problem, ReadProblem::Untrusted | ReadProblem::Inaccessible) => {
                unknown.push((path.clone(), problem.clone()));
            }
            None => {}
        }
    }
    keep_daemon_provider_tools(config, offline, &mut needed).await?;
    Ok(NeededByConfigs {
        needed,
        remembered,
        unknown,
    })
}

/// The directory name and checksum of each installation of one backend and version.
type InstallsMatching = Vec<(String, Option<String>)>;

/// Works out which versions configs need, one config at a time.
struct NeedsScan<'a> {
    config: &'a Arc<Config>,
    projects: crate::config::TrackedProjects<'a>,
    workspace_graphs: crate::config::WorkspaceGraphCache,
    /// Many projects lock the same versions, and each lookup reads the install catalogs.
    installs_matching: HashMap<(String, String), InstallsMatching>,
    /// Every receipt in the install store, read once a config declares a plugin.
    recorded_installs: Option<Vec<crate::install_layout::resolver::RecordedInstall>>,
    use_locked_version: bool,
    offline: bool,
    exclude_locked_config_paths: &'a HashSet<PathBuf>,
    excluded_lockfiles: HashSet<PathBuf>,
    monorepo_root: Option<PathBuf>,
    defer_missing_lazy: bool,
    /// Whether the remote of a rolling channel may be asked for its head, even if `offline`.
    ask_remotes: bool,
    /// Whether to read the task files that `task_config.includes` names.
    with_task_includes: bool,
}

impl<'a> NeedsScan<'a> {
    fn new(
        config: &'a Arc<Config>,
        files: &'a crate::config::ConfigMap,
        use_locked_version: bool,
        offline: bool,
        exclude_locked_config_paths: &'a HashSet<PathBuf>,
        defer_missing_lazy: bool,
    ) -> Self {
        // Configs in one directory (`conf.d/*.toml`, `config.local.toml`) share a lockfile, so
        // excluding a config's lock must exclude the file, not just the config's own path.
        // A unified monorepo lock also records pins of roots that are not checked out, so a
        // config under the monorepo root only excludes its own read, never the shared file.
        let monorepo_root = config.monorepo_lockfile_root();
        let excluded_lockfiles = exclude_locked_config_paths
            .iter()
            .filter(|path| {
                monorepo_root
                    .as_ref()
                    .is_none_or(|root| !path.starts_with(root))
            })
            .map(|path| lockfile_path_for_config(path, None).0)
            .collect();
        Self {
            config,
            projects: crate::config::TrackedProjects::new(files),
            workspace_graphs: crate::config::WorkspaceGraphCache::new(),
            installs_matching: HashMap::new(),
            recorded_installs: None,
            use_locked_version,
            offline,
            exclude_locked_config_paths,
            excluded_lockfiles,
            monorepo_root,
            defer_missing_lazy,
            ask_remotes: true,
            with_task_includes: true,
        }
    }

    fn lockfile_of(&self, config: &Path) -> PathBuf {
        lockfile_path_for_config(config, self.monorepo_root.as_deref()).0
    }

    /// Remembers what [`Self::read`] found for the config at `path`. Returns what it needed
    /// before and may still need.
    fn note(
        &self,
        path: &Path,
        needed: &NeededVersions,
        complete: bool,
    ) -> BTreeSet<(String, String)> {
        // Safe mode reads configs without trust, and a read without the lockfile is not
        // what the project uses.
        let save = !Settings::safe_mode()
            && !self.exclude_locked_config_paths.contains(path)
            && !self.excluded_lockfiles.contains(&self.lockfile_of(path));
        tracked_needs::note_read(path, needed.keys().cloned().collect(), complete, save)
    }

    /// The versions that the config at `path` needs, and why there may be more of them.
    async fn read(
        &mut self,
        path: &Path,
        cf: &Arc<dyn crate::config::config_file::ConfigFile>,
    ) -> Result<(NeededVersions, Option<ReadProblem>)> {
        let config = self.config;
        let offline = self.offline;
        let reported = crate::config::tracked_problems_reported();
        let mut needed = NeededVersions::new();
        let mut problem = cf
            .unknown_field()
            .map(|field| ReadProblem::UnknownField(field.to_string()));
        keep_declared_plugin_installs(cf, path, &mut self.recorded_installs, &mut needed);
        let use_locked_version =
            self.use_locked_version && !self.exclude_locked_config_paths.contains(path);
        let opts = ResolveOptions {
            use_locked_version,
            offline,
            defer_missing_lazy_tools: self.defer_missing_lazy,
            defer_missing_lazy_online: self.defer_missing_lazy,
            ..Default::default()
        };
        let lockfile_path = self.lockfile_of(path);
        if use_locked_version
            && Settings::get().lockfile_enabled()
            && !self.excluded_lockfiles.contains(&lockfile_path)
        {
            match Lockfile::read(&lockfile_path) {
                Ok(lockfile) => {
                    for (short, tools) in lockfile.tools() {
                        for tool in tools {
                            let version = tool.version.replace([':', '/'], "-");
                            needed
                                .entry((short.clone(), version.clone()))
                                .or_default()
                                .insert(lockfile_path.clone());
                            // Identity-layout installations the entry names: those of its
                            // backend and version, narrowed to the pinned artifact when the
                            // entry carries a checksum for this platform.
                            let backend_name = tool
                                .backend
                                .clone()
                                .unwrap_or_else(|| BackendArg::from(short).full_without_opts());
                            let backend_name =
                                backend::canonical_backend_full(&backend_name).into_owned();
                            let pinned = tool
                                .platforms
                                .get(&crate::platform::Platform::current().to_key())
                                .and_then(|p| p.checksum.clone());
                            let installs = self
                                .installs_matching
                                .entry((backend_name.clone(), tool.version.clone()))
                                .or_insert_with(|| {
                                    crate::install_layout::resolver::installs_matching(
                                        &backend_name,
                                        &tool.version,
                                    )
                                });
                            for (dir, checksum) in installs.iter().cloned() {
                                if pinned.is_none() || checksum == pinned {
                                    needed
                                        .entry((String::new(), dir))
                                        .or_default()
                                        .insert(lockfile_path.clone());
                                }
                            }
                            if let Some(backend) = &tool.backend {
                                needed
                                    .entry((backend.clone(), version))
                                    .or_default()
                                    .insert(lockfile_path.clone());
                            }
                        }
                    }
                }
                Err(err) => {
                    crate::config::tracked_warn!(
                        "error loading tracked lockfile {}: {err:#}",
                        lockfile_path.display()
                    );
                    problem.get_or_insert(ReadProblem::Lockfile);
                }
            }
        }
        // The identity layout snapshots what a config's templated versions render
        // to where the project is used; a global prune cannot render them the way
        // the project does, so it reads the snapshot. With no current snapshot it
        // keeps every installation of those tools until the project is used again.
        let templated =
            crate::install_layout::resolver::enabled() && cf.has_templated_tool_versions();
        let requests = if templated {
            cf.to_tool_request_set_skipping_templated()
        } else {
            cf.to_tool_request_set()
        };
        // A tool version that no longer parses is skipped like a config that no
        // longer parses, so one broken project does not stop the whole prune.
        let project = self.projects.around(cf);
        let keep_templated = |short: &str, needed: &mut NeededVersions| {
            for ba in crate::config::templated_backends(config, &project, cf, short) {
                keep_every_installation(&ba, path, needed);
            }
        };
        let mut requests = match requests {
            Ok(requests) => {
                crate::config::route_project_tool_aliases(config, &project, cf, requests)
            }
            // A template that cannot render here (a fragment's `vars` are not the ones of the
            // directory prune runs in) must not hide the tools the file declares outright:
            // they stay, and so does every installation of the tools whose version it is.
            Err(err) => match cf.to_tool_request_set_skipping_templated() {
                Ok(requests) => {
                    crate::config::report_tracked_config_error(path, &err);
                    for short in cf.templated_tool_backends() {
                        keep_templated(&short, &mut needed);
                    }
                    crate::config::route_project_tool_aliases(config, &project, cf, requests)
                }
                Err(_) => {
                    crate::config::report_tracked_config_error(path, &err);
                    problem.get_or_insert(ReadProblem::Tools);
                    return Ok((needed, problem));
                }
            },
        };
        if templated {
            let current = crate::install_layout::snapshots::current(path, &cf.source());
            for request in current.requests {
                requests.add_version(request, &cf.source());
            }
            if current.keep_all {
                for short in cf.templated_tool_backends() {
                    keep_templated(&short, &mut needed);
                }
            }
            for short in &current.keep_tools {
                keep_templated(short, &mut needed);
            }
        }
        let files = [(path.to_path_buf(), cf.clone())].into_iter().collect();
        // As with a tool version that no longer parses, daemons that no longer load,
        // such as ones selecting a removed provider, are that project's problem.
        if let Err(err) = crate::daemons::glue::load_among(&files, &config.config_files)
            .and_then(|daemons| daemons.add_tool_requests(&mut requests))
        {
            crate::config::report_tracked_config_error(path, &err);
        }
        // Tools scoped to a task are still referenced by the config.
        let (task_requests, task_templated) = crate::config::task_tool_requests(
            config,
            &project,
            cf,
            &mut self.workspace_graphs,
            self.with_task_includes,
        );
        for tvr in task_requests {
            requests.add_version(tvr, &cf.source());
        }
        for short in &task_templated {
            keep_templated(short, &mut needed);
        }
        let mut ts = Toolset::from(requests);
        ts.resolve_with_opts(config, &opts).await?;
        let options = CollectOptions {
            offline,
            ask_remotes: self.ask_remotes,
        };
        collect_needed_versions(config, &ts, options, path, &mut needed).await?;
        // Whatever failed to load, such as a task file, may need versions as well.
        if crate::config::tracked_problems_reported() != reported {
            problem.get_or_insert(ReadProblem::Tools);
        }
        Ok((needed, problem))
    }
}

/// A shared server in global `[daemon_providers]` runs a tool that is in no
/// `[tools]` table, and the projects selecting the server don't request it either.
async fn keep_daemon_provider_tools(
    config: &Arc<Config>,
    offline: bool,
    needed: &mut NeededVersions,
) -> Result<()> {
    let files: crate::config::ConfigMap = config
        .config_files
        .iter()
        .filter(|(path, _)| crate::config::is_global_config(path))
        .map(|(path, cf)| (path.clone(), cf.clone()))
        .collect();
    let names: IndexSet<String> = files
        .values()
        .flat_map(|cf| cf.daemon_providers().into_keys())
        .collect();
    let files = crate::daemons::glue::view_map(&files);
    // One at a time, so an invalid provider doesn't leave the others unprotected.
    for name in names {
        let selected = std::iter::once(name.clone()).collect();
        let result: Result<Vec<_>> = async {
            let providers = crate::daemons::providers::load_selected(&files, Some(&selected))?;
            let mut resolved = vec![];
            for provider in providers.values() {
                let daemon = provider.daemon()?;
                if daemon.tool.is_none() {
                    continue;
                }
                // The provider installs and starts its tool against its own
                // configuration, so a project's aliases don't change which version it needs.
                resolved.push((
                    provider.source.clone(),
                    crate::daemons::glue::resolve_provider_tool(&name, &provider.source, &daemon)
                        .await?,
                ));
            }
            Ok(resolved)
        }
        .await;
        match result {
            // Collecting is not isolated: an error here means the inventory is
            // incomplete, and prune must not remove anything on that basis.
            Ok(resolved) => {
                for (source, (provider_config, ts)) in resolved {
                    let options = CollectOptions::new(offline);
                    collect_needed_versions(&provider_config, &ts, options, &source, needed)
                        .await?;
                }
            }
            Err(err) => crate::config::report_tracked_problem(&format!(
                "error loading daemon provider {name}: {err:#}"
            )),
        }
    }
    Ok(())
}

/// Get all tool versions that are needed by tracked tool stub files.
/// Stubs are tracked in ~/.local/state/mise/tracked-stubs when they are
/// executed. Returns (short_name, tv_pathname) pairs like
/// [`get_versions_needed_by_tracked_configs_excluding_locks`] so `mise prune` and
/// `mise upgrade` do not delete versions still referenced by a stub.
pub async fn get_versions_needed_by_tracked_stubs(config: &Arc<Config>) -> Result<NeededVersions> {
    let mut needed = NeededVersions::new();
    // Like prune's tracked-config resolution, only installed versions need
    // protecting, so resolve offline to avoid pointless remote lookups.
    let opts = ResolveOptions {
        use_locked_version: true,
        offline: true,
        ..Default::default()
    };
    for path in Tracker::list_all_stubs()? {
        // A stub that no longer parses protects nothing, but shouldn't fail
        // the whole prune either — it may simply have been repurposed.
        let stub = match crate::tool_stub::ToolStubFile::from_file(&path) {
            Ok(stub) => stub,
            Err(err) => {
                crate::config::tracked_warn!(
                    "error loading tracked tool stub {}: {err:#}",
                    display_path(&path)
                );
                continue;
            }
        };
        let tr = match stub.to_tool_request(&path) {
            Ok(tr) => tr,
            Err(err) => {
                crate::config::tracked_warn!(
                    "error resolving tracked tool stub {}: {err:#}",
                    display_path(&path)
                );
                continue;
            }
        };
        let mut ts = Toolset::new(ToolSource::ToolStub(path.clone()));
        ts.add_version(tr);
        if let Err(err) = ts.resolve_with_opts(config, &opts).await {
            crate::config::tracked_warn!(
                "error resolving tracked tool stub version {}: {err:#}",
                display_path(&path)
            );
            // Which version it runs is unknown, so none of the tool's versions may go.
            for ba in ts.versions.keys() {
                keep_every_installation(ba, &path, &mut needed);
            }
            continue;
        }
        collect_needed_versions(config, &ts, CollectOptions::new(true), &path, &mut needed).await?;
    }
    Ok(needed)
}

pub async fn prunable_tools(
    config: &Arc<Config>,
    tools: Vec<&BackendArg>,
    scope: PruneScope,
) -> Result<Vec<(Arc<dyn Backend>, ToolVersion)>> {
    #[allow(unused_mut)]
    let mut to_delete = prunable_tools_with_sources(config, tools, scope, None)
        .await?
        .to_delete;
    #[cfg(all(nix_platform, not(nix_store)))]
    keep_nix_installs(&mut to_delete);
    Ok(to_delete)
}

/// A build without the Nix backend can't retire a Nix install's private
/// prefix, so pruning keeps those installs and removes the rest. Removing
/// one by name, as `mise uninstall` does, still refuses. Returns the kept
/// versions.
#[cfg(all(nix_platform, not(nix_store)))]
pub fn keep_nix_installs(to_delete: &mut Vec<(Arc<dyn Backend>, ToolVersion)>) -> Vec<ToolVersion> {
    let mut kept = vec![];
    to_delete.retain(|(backend, tv)| {
        let nix = backend.get_type() == crate::backend::backend_type::BackendType::Nix;
        if nix {
            kept.push(tv.clone());
        }
        !nix
    });
    kept
}

/// Which install directories pruning may remove versions from.
///
/// Configured shared directories are never pruned: mise only reads them. The
/// system installs directory is pruned only when asked, because the configs
/// that keep a version are the ones this user has loaded, and other users of
/// the machine may need versions that none of them names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PruneScope {
    /// The user's own installs directory.
    User,
    /// The system installs directory.
    System,
    /// Both, for removing the versions an upgrade replaced wherever they were.
    UserAndSystem,
}

impl PruneScope {
    fn includes(self, path: &Path) -> bool {
        use crate::env::InstallPathCategory::{Local, System};
        matches!(
            (self, crate::env::install_path_category(path)),
            (Self::User | Self::UserAndSystem, Local)
                | (Self::System | Self::UserAndSystem, System)
        )
    }

    /// The installations of a listed version that this scope may remove.
    fn installs_of(self, tv: ToolVersion, system_installs: &Path) -> Vec<ToolVersion> {
        let mut installs = vec![];
        if self != Self::User
            && let Some(copy) = system_copy_of(&tv, system_installs)
        {
            installs.push(copy);
        }
        if self.includes(&tv.install_path()) {
            installs.push(tv);
        }
        installs
    }
}

/// The system installation of a listed version whose `install_path` is the
/// user's own copy. The listing merges a version installed in both the user and
/// the system installs directories into one entry for the user's copy, so
/// whatever works on system installations finds the other copy here.
///
/// `mise install --system` always writes `<tool>/<version>`, even where the
/// user's own copy is in the identity layout. A runtime link such as
/// `<tool>/20 -> ./20.0.0` is not an installation of its own.
pub(crate) fn system_copy_of(tv: &ToolVersion, system_installs: &Path) -> Option<ToolVersion> {
    let install_path = tv.install_path();
    if crate::env::install_path_category(&install_path) != crate::env::InstallPathCategory::Local {
        return None;
    }
    let path = system_installs
        .join(tv.ba().tool_dir_name())
        .join(tv.tv_pathname());
    (path != install_path && std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir())).then(
        || {
            let mut copy = tv.clone();
            copy.install_path = Some(path);
            copy
        },
    )
}

/// The installations of `listed`, with the system copies that the listing leaves out.
fn with_system_copies<'a>(
    listed: impl Iterator<Item = &'a ToolVersion>,
    system_installs: &Path,
) -> Vec<ToolVersion> {
    listed
        .flat_map(|tv| [Some(tv.clone()), system_copy_of(tv, system_installs)])
        .flatten()
        .collect()
}

/// The outcome of deciding which installed versions are unused.
pub struct PrunableTools {
    /// Versions that nothing tracked or running needs.
    pub to_delete: Vec<(Arc<dyn Backend>, ToolVersion)>,
    /// What the tracked configs and stubs still need, and the files that need it.
    pub needed: NeededVersions,
    /// Versions no tracked config or stub needs, kept because processes are
    /// still running from them.
    pub running: Vec<(ToolVersion, Vec<RunningProcess>)>,
    /// Versions kept only because a config that cannot be read now, or not with certainty,
    /// needed them when mise last read it.
    pub remembered: Vec<(ToolVersion, BTreeMap<PathBuf, ReadProblem>)>,
}

/// Like [`prunable_tools`], but also returns why the other versions are kept:
/// what the tracked configs and stubs still need, and which versions running
/// processes hold. Pruning removes what none of them named, so the versions
/// that were kept — and what kept them — are the only evidence available for
/// explaining a removal. `progress` reports the scan of tracked configs.
pub async fn prunable_tools_with_sources(
    config: &Arc<Config>,
    tools: Vec<&BackendArg>,
    scope: PruneScope,
    progress: Option<&dyn crate::ui::progress_report::SingleReport>,
) -> Result<PrunableTools> {
    find_prunable_tools(config, tools, scope, progress, None).await
}

/// Warns if one of the installations in `paths` could be pruned, were it not for
/// processes that are hidden from mise.
pub(crate) async fn warn_if_hidden_processes_keep(
    config: &Arc<Config>,
    paths: &HashSet<PathBuf>,
) -> Result<()> {
    let scope = PruneScope::UserAndSystem;
    find_prunable_tools(config, vec![], scope, None, Some(paths)).await?;
    Ok(())
}

/// `only` limits the candidates to the installations at these paths.
async fn find_prunable_tools(
    config: &Arc<Config>,
    tools: Vec<&BackendArg>,
    scope: PruneScope,
    progress: Option<&dyn crate::ui::progress_report::SingleReport>,
    only: Option<&HashSet<PathBuf>>,
) -> Result<PrunableTools> {
    // Resolving the toolset of this directory inspects it from the environment
    // prune runs in; it must not replace what the project's snapshots say.
    let _suspended = crate::install_layout::snapshots::suspend();
    if let Some(progress) = progress {
        progress.set_message("resolving tools for this directory".into());
    }
    // Only installed versions can be pruned, so a remote version list cannot change
    // the result, and looking one up for each missing tool stalls on a slow network.
    let ts = ToolsetBuilder::new()
        .with_resolve_options(ResolveOptions {
            offline: true,
            ..Default::default()
        })
        .build(config)
        .await?;
    if let Some(progress) = progress {
        progress.set_message("listing installed versions".into());
    }
    let system_installs = Settings::get().system_installs_dir().to_path_buf();
    // Keyed by install path as well, because a version can be installed in both
    // the user and the system installs directories.
    let listed = ts.list_installed_versions(config).await?;
    // Every installation, also outside this scope, so the ones that stay for any reason can
    // keep the runtime they are bound to (see `keep_bound_runtimes_of_kept`).
    let mut installed = with_system_copies(listed.iter().map(|(_, tv)| tv), &system_installs);
    let unlisted = unlisted_installs(&listed);
    let superseded = (unlisted.iter())
        .map(|install| install.tv.install_path())
        .collect::<HashSet<_>>();
    installed.extend(unlisted.iter().map(|install| install.tv.clone()));
    let mut to_delete = listed
        .into_iter()
        .flat_map(|(p, tv)| {
            // A system copy is keyed like the version it was found beside. In the
            // identity layout the user's copy is keyed by its own directory, which
            // the system copy's `<tool>/<version>` name would never match.
            let key = needed_key(&tv);
            scope
                .installs_of(tv, &system_installs)
                .into_iter()
                .map(move |tv| ((key.clone(), tv.install_path()), (p.clone(), tv)))
        })
        .collect::<PruneCandidates>();

    if !tools.is_empty() {
        to_delete.retain(|_, (_, tv)| tools.contains(&tv.ba()));
    }
    // An installation its tool no longer uses is also named by what it was requested as.
    to_delete.extend(
        unlisted
            .into_iter()
            .filter(|install| {
                scope.includes(&install.tv.install_path())
                    && install.is_abandoned()
                    && !is_excluded_from_pruning(&install.requested)
                    && (tools.is_empty()
                        || tools.contains(&install.tv.ba())
                        || tools.contains(&&install.requested))
            })
            .map(|UnlistedInstall { backend, tv, .. }| {
                ((needed_key(&tv), tv.install_path()), (backend, tv))
            }),
    );
    if let Some(only) = only {
        to_delete.retain(|(_, path), _| only.contains(path));
    }

    // Tools the user excluded from pruning are never candidates.
    to_delete.retain(|_, (_, tv)| !is_excluded_from_pruning(tv.ba()));

    // Remove versions that are still needed by tracked configs
    let NeededByConfigs {
        mut needed,
        remembered: remembered_keys,
        unknown,
    } = get_versions_needed_by_tracked_configs_with_progress(
        config,
        true,
        true,
        &HashSet::new(),
        false,
        progress,
    )
    .await?;

    // Remove versions that are still needed by tracked tool stubs
    for (key, sources) in get_versions_needed_by_tracked_stubs(config).await? {
        needed.entry(key).or_default().extend(sources);
    }

    // A system copy found beside several identity-layout variants of one version
    // is listed once per variant, under each variant's key. It is one
    // installation: needed when any of them is, and kept once, so the running
    // processes below are checked against it once.
    let mut keys_by_path: BTreeMap<PathBuf, BTreeSet<(String, String)>> = BTreeMap::new();
    for ((key, path), (_, tv)) in &to_delete {
        let keys = keys_by_path.entry(path.clone()).or_default();
        keys.insert(key.clone());
        keys.insert(needed_key(tv));
    }
    let mut seen = HashSet::new();
    to_delete.retain(|(_, path), _| {
        seen.insert(path.clone())
            && !keys_by_path[path]
                .iter()
                .any(|key| needed.contains_key(key))
    });
    let mut remembered = vec![];
    to_delete.retain(|(_, path), (_, tv)| {
        let sources = keys_by_path[path]
            .iter()
            .filter_map(|key| remembered_keys.get(key))
            .flatten()
            .map(|(path, problem)| (path.clone(), problem.clone()))
            .collect::<BTreeMap<_, _>>();
        let keep = !sources.is_empty();
        if keep {
            remembered.push((tv.clone(), sources));
        }
        !keep
    });
    add_remembered(&mut needed, remembered_keys);

    // Safe mode left out a task file or a config include, so the tools it names are missing
    // from `needed`, and any candidate may be one of them.
    if let Some(skipped) = crate::config::safe_mode_skipped_source()
        && !to_delete.is_empty()
    {
        warn!(
            "not pruning: safe mode (MISE_SAFE=1) skipped {skipped}, so the tools it needs are unknown"
        );
        to_delete.clear();
    }

    // A process started before its version stopped being needed may still be
    // running from it. Removing the version would delete files from under it.
    if let Some(progress) = progress {
        progress.set_message("checking running processes".into());
    }
    let candidates = to_delete.values().map(|(_, tv)| tv).collect::<Vec<_>>();
    let running::Running {
        mut processes,
        incomplete,
    } = running::processes_running_from(&candidates);
    let mut running = vec![];
    to_delete.retain(|_, (_, tv)| match processes.remove(&tv.install_path()) {
        Some(procs) => {
            running.push((tv.clone(), procs));
            false
        }
        None => true,
    });
    if incomplete && !to_delete.is_empty() {
        warn!(
            "not pruning: some of your running processes are hidden from mise, for example by a sandbox or container, so any version may still be in use"
        );
        to_delete.clear();
    }

    // A system installation that needs sudo is removed by the privileged helper,
    // which cannot remove every one; that one is left for its owner. This comes
    // last, so only a version that would have been pruned is warned about.
    #[cfg(unix)]
    to_delete.retain(|_, (_, tv)| {
        let path = tv.install_path();
        let kept = crate::env::install_path_category(&path) == crate::env::InstallPathCategory::System
            && crate::tool_purgatory::needs_sudo_to_remove(&path)
            && !crate::system_install::can_remove(&path);
        if kept {
            warn!(
                "not pruning {}: it is an identity-layout installation; remove it as the user that installed it",
                display_path(&path)
            );
        }
        !kept
    });

    keep_bound_runtimes_of_kept(&installed, &mut to_delete, &mut needed)?;
    keep_superseded_runtimes_of_kept(&installed, &superseded, &mut to_delete, &mut needed)?;
    keep_released_env_pythons(&mut to_delete, &mut needed)?;
    if !to_delete.is_empty() {
        report_unknown_needs(&unknown);
    }

    Ok(PrunableTools {
        to_delete: to_delete.into_values().collect(),
        needed,
        running,
        remembered,
    })
}

/// An identity-layout installation that no installed tool lists, because the tool it was
/// installed for resolves to another backend now: the registry moved it, or the plugin that
/// provided it was uninstalled.
struct UnlistedInstall {
    backend: Arc<dyn Backend>,
    tv: ToolVersion,
    /// The tool it was requested as, which `tv` does not say: `tv` names the backend the
    /// installation came from.
    requested: BackendArg,
}

impl UnlistedInstall {
    /// Whether it is unlisted because its tool changed backends, and not because a setting
    /// hides the tool or its backend, or because the tool does not resolve at all. In those
    /// cases a config that still uses it could not be seen to.
    fn is_abandoned(&self) -> bool {
        let settings = Settings::get();
        let enable_tools = settings.enable_tools();
        let disable_tools = settings.disable_tools();
        // A config or stub can name the backend the installation came from as well. One that
        // `enable_tools` leaves out is skipped when their needs are read, so what it uses is
        // unknown and stays.
        [&self.requested, self.tv.ba()]
            .into_iter()
            .all(|ba| tool_enabled_for_backend(enable_tools.as_ref(), &disable_tools, ba))
            && !backend::is_disabled_backend_type(&self.backend.get_type())
            && self.requested.backend().is_ok()
    }
}

/// The installations in the user's store that are not among `listed`.
fn unlisted_installs(listed: &[TVTuple]) -> Vec<UnlistedInstall> {
    use crate::install_layout::resolver;
    let listed = listed
        .iter()
        .map(|(_, tv)| tv.install_path())
        .filter(|path| resolver::is_primary_install(path))
        .filter_map(|path| resolver::dir_name_of(&path))
        .collect::<HashSet<_>>();
    resolver::recorded_installs()
        .into_iter()
        .filter(|install| {
            resolver::dir_name_of(&install.dir).is_some_and(|name| !listed.contains(&name))
        })
        .filter_map(|install| {
            // Named by its backend, so that nothing the tool resolves to now is meant.
            let ba = BackendArg::recorded(install.backend.clone(), install.backend.clone());
            let requested = install
                .requested_as
                .map_or_else(|| ba.clone(), BackendArg::from);
            // A plugin is found by the name the tool was requested as, and removing the
            // installation runs the plugin's uninstall hook.
            let backend = backend::backend_for_removal(&requested.short, &install.backend)?;
            let request = ToolRequest::new(Arc::new(ba), &install.name, ToolSource::Unknown)
                .inspect_err(|err| warn!("Error listing {}: {err:#}", display_path(&install.dir)))
                .ok()?;
            let version = request.version();
            let mut tv = ToolVersion::new(request, version);
            tv.install_path = Some(install.dir);
            Some(UnlistedInstall {
                backend,
                tv,
                requested,
            })
        })
        .collect()
}

/// Keep what the plugins that the tracked config `cf` declares installed. Its project gets
/// those tools from the plugin, while the directory prune runs in, which does not have the
/// declaration, can resolve them to another backend.
fn keep_declared_plugin_installs(
    cf: &Arc<dyn crate::config::config_file::ConfigFile>,
    source: &Path,
    recorded: &mut Option<Vec<crate::install_layout::resolver::RecordedInstall>>,
    needed: &mut NeededVersions,
) {
    use crate::backend::backend_type::BackendType;
    use crate::install_layout::resolver;
    // A source that does not render here leaves the names unknown.
    let declared = match cf.plugins() {
        Ok(plugins) if plugins.is_empty() => return,
        Ok(plugins) => Some(plugins),
        Err(_) => None,
    };
    for install in recorded.get_or_insert_with(resolver::recorded_installs) {
        // `asdf:jq` and `vfox:jq` come from the plugin `jq`, `one:tool` from the plugin `one`.
        let plugin = match install.backend.split_once(':') {
            Some(("asdf" | "vfox", name)) => name,
            Some((name, _)) if BackendType::guess(&install.backend) == BackendType::Unknown => name,
            _ => continue,
        };
        let short = install.requested_as.as_deref().unwrap_or(&install.backend);
        let is_declared = declared.as_ref().is_none_or(|plugins| {
            plugins.keys().any(|key| {
                let name = crate::plugins::PluginType::plugin_entry_name(key);
                name == plugin || name == short
            })
        });
        // One that its tool still lists is kept or pruned by version, like any other.
        if is_declared
            && !resolver::installs_from(&BackendArg::from(short), &install.backend)
            && let Some(dir) = resolver::dir_name_of(&install.dir)
        {
            needed
                .entry((String::new(), dir))
                .or_default()
                .insert(source.to_path_buf());
        }
    }
}

/// Installations prune may remove, keyed by their retention key and install path.
type PruneCandidates = BTreeMap<((String, String), PathBuf), (Arc<dyn Backend>, ToolVersion)>;

/// An `npm:` installation that prune keeps for any reason — a tracked config, a
/// stub, `prune.exclude`, a tool not named on the command line, a running process
/// — still runs on the Node its launchers name, so that Node is kept too. The same
/// goes for a `gem:` installation and its Ruby. Runs last because only then is it
/// known which installations stay.
fn keep_bound_runtimes_of_kept(
    installed: &[ToolVersion],
    to_delete: &mut PruneCandidates,
    needed: &mut NeededVersions,
) -> Result<()> {
    let deleting = to_delete
        .keys()
        .map(|(_, path)| path.clone())
        .collect::<HashSet<_>>();
    let mut kept_runtimes = NeededVersions::new();
    for tv in installed {
        let path = tv.install_path();
        if !deleting.contains(&path) {
            keep_bound_node(tv, &path, &mut kept_runtimes)?;
            keep_bound_ruby(tv, &path, &mut kept_runtimes)?;
        }
    }
    if kept_runtimes.is_empty() {
        return Ok(());
    }
    to_delete.retain(|(key, _), (_, tv)| {
        !kept_runtimes.contains_key(key) && !kept_runtimes.contains_key(&needed_key(tv))
    });
    for (key, sources) in kept_runtimes {
        needed.entry(key).or_default().extend(sources);
    }
    Ok(())
}

/// Keep the Pythons and Rubies among `superseded`, which come from a backend their tool
/// no longer resolves to, that an environment or gem staying for any reason runs on.
/// Installing the tool again would use its current backend and not bring this one back.
fn keep_superseded_runtimes_of_kept(
    installed: &[ToolVersion],
    superseded: &HashSet<PathBuf>,
    to_delete: &mut PruneCandidates,
    needed: &mut NeededVersions,
) -> Result<()> {
    use crate::backend::backend_type::BackendType;
    if !to_delete.keys().any(|(_, path)| superseded.contains(path)) {
        return Ok(());
    }
    let deleting = to_delete
        .keys()
        .map(|(_, path)| path.clone())
        .collect::<HashSet<_>>();
    let runtimes = EnvRuntimes::of(
        (installed.iter())
            .filter(|tv| matches!(tv.ba().backend_type(), BackendType::Pipx | BackendType::Gem))
            .map(|tv| tv.install_path())
            .filter(|path| !deleting.contains(path)),
    )?;
    to_delete.retain(|(key, path), (_, tv)| {
        if !superseded.contains(path) {
            return true;
        }
        let Some(env) = runtimes.env_running_on(key, tv) else {
            return true;
        };
        needed
            .entry(needed_key(tv))
            .or_default()
            .insert(env.to_path_buf());
        false
    });
    Ok(())
}

/// Marks a `needed` entry that names, in place of a version, the directory of a
/// replaced environment whose Python was not kept. No tool has this name.
const RELEASED_ENV: &str = "released-env:";

/// A replaced environment can still survive prune: a lockfile or another config
/// keeps it, `prune.exclude` or a running process spares it, or only other tools
/// or the other installs directory were pruned. Keep the Python it runs on then.
fn keep_released_env_pythons(
    to_delete: &mut PruneCandidates,
    needed: &mut NeededVersions,
) -> Result<()> {
    // The identity layout also lists an environment through a link to it.
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let deleting = to_delete
        .keys()
        .map(|(_, path)| canonical(path))
        .collect::<HashSet<_>>();
    let pythons = EnvRuntimes::of(surviving_released_envs(needed, &deleting))?;
    to_delete.retain(|(key, _), (_, tv)| {
        let Some(env) = pythons.env_running_on(key, tv) else {
            return true;
        };
        needed
            .entry(needed_key(tv))
            .or_default()
            .insert(env.to_path_buf());
        false
    });
    Ok(())
}

/// For a caller that removes only `removing`: mark as needed the Pythons among
/// them that a replaced environment outside that list still runs on.
pub fn need_released_env_pythons(
    removing: &[ToolVersion],
    needed: &mut NeededVersions,
) -> Result<()> {
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let deleting = removing
        .iter()
        .map(|tv| canonical(&tv.install_path()))
        .collect::<HashSet<_>>();
    let pythons = EnvRuntimes::of(surviving_released_envs(needed, &deleting))?;
    for tv in removing {
        if let Some(env) = pythons.env_running_on(&needed_key(tv), tv) {
            needed
                .entry(needed_key(tv))
                .or_default()
                .insert(env.to_path_buf());
        }
    }
    Ok(())
}

/// For a caller that removes only `removing`: mark as needed the Rubies among them
/// that a `gem:` tool in `installed` still runs on, unless that tool goes as well.
pub fn need_rubies_of_gems(
    installed: &[ToolVersion],
    removing: &[ToolVersion],
    needed: &mut NeededVersions,
) -> Result<()> {
    let going = removing
        .iter()
        .filter(|tv| !needed.contains_key(&needed_key(tv)))
        .map(|tv| tv.install_path())
        .collect::<HashSet<_>>();
    let system_installs = Settings::get().system_installs_dir().to_path_buf();
    let rubies = EnvRuntimes::of(
        with_system_copies(installed.iter(), &system_installs)
            .iter()
            .filter(|tv| tv.ba().backend_type() == crate::backend::backend_type::BackendType::Gem)
            .map(|tv| tv.install_path())
            .filter(|path| !going.contains(path)),
    )?;
    let ruby = BackendArg::from("ruby");
    for tv in removing.iter().filter(|tv| *tv.ba() == ruby) {
        if let Some(gem) = rubies.env_running_on(&needed_key(tv), tv) {
            needed
                .entry(needed_key(tv))
                .or_default()
                .insert(gem.to_path_buf());
        }
    }
    Ok(())
}

/// Whether `tv` is a package that runs on another tool, so that it has to be removed before
/// that. Any other tool can be what one runs on, whatever it is called.
pub fn runs_on_another_tool(tv: &ToolVersion) -> bool {
    use crate::backend::backend_type::BackendType;
    matches!(
        tv.ba().backend_type(),
        BackendType::Pipx | BackendType::Gem | BackendType::Npm
    )
}

/// Whether environments or gems may run on `tv`.
pub fn is_env_runtime(tv: &ToolVersion) -> bool {
    may_be_runtime(tv, "python") || may_be_runtime(tv, "ruby")
}

/// Whether `tv` is, or may be, an installation of the tool `runtime`, going by what its
/// name resolves to (`python`, `asdf:python`, an alias of either). One from a backend that
/// its tool no longer resolves to can have been that under any name, so it always counts.
fn may_be_runtime(tv: &ToolVersion, runtime: &str) -> bool {
    if runs_on_another_tool(tv) {
        return false;
    }
    let ba = tv.ba();
    *ba == BackendArg::from(runtime)
        || ba.is_recorded()
        || (ba.full_without_opts().split_once(':')).is_some_and(|(_, name)| name == runtime)
}

/// The replaced environments in `needed` that are not among `deleting`.
fn surviving_released_envs(needed: &NeededVersions, deleting: &HashSet<PathBuf>) -> Vec<PathBuf> {
    needed
        .keys()
        .filter(|(short, _)| short == RELEASED_ENV)
        .map(|(_, dir)| PathBuf::from(dir))
        .filter(|dir| !deleting.contains(&dir.canonicalize().unwrap_or_else(|_| dir.clone())))
        .collect()
}

/// Drop from `to_delete` the Pythons and Rubies that installs staying after all run on:
/// ones the user declined to remove, or that the caller left out of the list.
pub fn keep_runtimes_of_kept(
    kept: &[ToolVersion],
    to_delete: &mut Vec<(Arc<dyn Backend>, ToolVersion)>,
) -> Result<()> {
    let pythons = EnvRuntimes::of(kept.iter().map(|tv| tv.install_path()))?;
    to_delete.retain(|(_, tv)| {
        let Some(env) = pythons.env_running_on(&needed_key(tv), tv) else {
            return true;
        };
        info!("keeping {}: {} runs on it", tv.style(), display_path(env));
        false
    });
    Ok(())
}

/// The install paths among `candidates` that the environment or gem `env` runs on.
pub fn runtimes_run_by<'a>(
    env: &ToolVersion,
    candidates: impl IntoIterator<Item = &'a ToolVersion>,
) -> Result<Vec<PathBuf>> {
    let pythons = EnvRuntimes::of([env.install_path()])?;
    Ok(candidates
        .into_iter()
        .filter(|tv| pythons.env_running_on(&needed_key(tv), tv).is_some())
        .map(|tv| tv.install_path())
        .collect())
}

/// Whether an environment or gem that is installed at this moment runs on `tv`. Reads the
/// installs directories instead of the cached listing, which another process or a hook can
/// have outdated.
pub fn runs_an_installed_env(tv: &ToolVersion) -> Result<bool> {
    let own_path = tv.install_path();
    let mut envs = crate::install_layout::resolver::installations()
        .into_iter()
        .map(|installation| installation.dir)
        .collect::<Vec<_>>();
    // `dir_subdirs` takes a directory that cannot be reached for a missing one.
    let subdirs = |dir: &Path| -> Result<BTreeSet<String>> {
        dir.try_exists()
            .wrap_err_with(|| format!("failed to read {}", display_path(dir)))?;
        crate::file::dir_subdirs(dir)
    };
    let store = &*crate::dirs::INSTALL_STORE;
    // By default the tools' own directories are in it as well.
    envs.extend(
        subdirs(store)?
            .into_iter()
            .filter(|name| crate::install_layout::resolver::has_hash_suffix(name))
            .map(|name| store.join(name)),
    );
    let system_installs = Settings::get().system_installs_dir().to_path_buf();
    for root in [crate::dirs::INSTALLS.to_path_buf(), system_installs] {
        for tool in subdirs(&root)? {
            let tool = root.join(tool);
            let versions = subdirs(&tool)?;
            envs.extend(versions.into_iter().map(|version| tool.join(version)));
        }
    }
    // Neither it nor a directory around it is an environment that runs on it.
    let runtimes = EnvRuntimes::of(envs.into_iter().filter(|env| !own_path.starts_with(env)))?;
    Ok(runtimes.env_running_on(&needed_key(tv), tv).is_some())
}

/// The mise Pythons and Rubies that a set of `pipx:`/`pypi:` environments and `gem:`
/// installs run on.
struct EnvRuntimes {
    /// The ones their receipts name.
    receipts: Vec<EnvPython>,
    /// Each environment with a virtualenv's interpreter, fully resolved. A
    /// later patch release can move it away from the receipt's Python. For a gem,
    /// the Ruby its executables run.
    venvs: Vec<(PathBuf, PathBuf)>,
    /// One whose interpreter cannot be told, so it may run on any Python.
    unknown: Option<PathBuf>,
    /// One that may run on any Ruby, likewise.
    unknown_ruby: Option<PathBuf>,
}

struct EnvPython {
    env: PathBuf,
    key: (String, String),
    /// The interpreter as the receipt names it, and fully resolved: a
    /// virtualenv's `python` is a link into a mise installation.
    interpreters: Vec<PathBuf>,
}

impl EnvRuntimes {
    fn of(envs: impl IntoIterator<Item = PathBuf>) -> Result<Self> {
        let python_ba = BackendArg::from("python");
        let system_installs = Settings::get().system_installs_dir().to_path_buf();
        let python_roots = [
            python_ba.installs_path().to_path_buf(),
            system_installs.join(python_ba.tool_dir_name()),
        ];
        let mut receipts = vec![];
        let mut venvs = vec![];
        let mut unknown = None;
        let mut unknown_ruby = None;
        for env in envs {
            match crate::backend::gem::bound_ruby(&env) {
                Ok(Some(ruby)) => {
                    if let Ok(ruby) = ruby.canonicalize() {
                        venvs.push((env.clone(), ruby));
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    debug!("{err:#}; keeping every Ruby for {}", display_path(&env));
                    unknown_ruby = Some(env.clone());
                }
            }
            // A broken receipt must not stop removals that are not of a Python.
            let mut read = || -> Result<()> {
                for python in crate::backend::pipx::venv_interpreters(&env)? {
                    if let Ok(python) = python.canonicalize() {
                        venvs.push((env.clone(), python));
                    }
                }
                let (ReceiptRuntime::Python(key)
                | ReceiptRuntime::Other {
                    installed: Some(key),
                    ..
                }) = receipt_python_key(&env, &python_ba, &python_roots)?
                else {
                    return Ok(());
                };
                let receipt = env.join(".mise-uv/python.json");
                let contents = crate::file::read_to_string(&receipt)?;
                let (interpreter, _) = selected_python_receipt(&contents, &receipt)?;
                receipts.push(EnvPython {
                    env: env.clone(),
                    key,
                    interpreters: [
                        Some(resolve_receipt_python(&interpreter)),
                        interpreter.canonicalize().ok(),
                    ]
                    .into_iter()
                    .flatten()
                    .collect(),
                });
                Ok(())
            };
            if let Err(err) = read() {
                debug!("{err:#}; keeping every Python for {}", display_path(&env));
                unknown = Some(env);
            }
        }
        Ok(Self {
            receipts,
            venvs,
            unknown,
            unknown_ruby,
        })
    }

    /// The environment that runs on the installation `tv`, listed under `key`.
    fn env_running_on(&self, key: &(String, String), tv: &ToolVersion) -> Option<&Path> {
        let own_key = needed_key(tv);
        let path = tv.install_path();
        let store = path.parent()?;
        let canonical_store = store.canonicalize().ok();
        let linked = path.canonicalize().ok().and_then(|path| {
            self.venvs
                .iter()
                .find(|(_, python)| python.starts_with(&path))
        });
        if let Some((env, _)) = linked {
            return Some(env);
        }
        self.receipts
            .iter()
            .find(|python| {
                // A tool/version key names both the user's and the system's
                // copy, so the interpreter has to be in this one's directory.
                // An identity key is a directory name of its own.
                (python.key == *key || python.key == own_key)
                    && (python.key.0.is_empty()
                        || python.interpreters.iter().any(|interpreter| {
                            interpreter.starts_with(store)
                                || canonical_store
                                    .as_ref()
                                    .is_some_and(|store| interpreter.starts_with(store))
                        }))
            })
            .map(|python| python.env.as_path())
            .or_else(|| {
                self.unknown
                    .as_deref()
                    .filter(|_| may_be_runtime(tv, "python"))
            })
            .or_else(|| {
                self.unknown_ruby
                    .as_deref()
                    .filter(|_| may_be_runtime(tv, "ruby"))
            })
    }
}

async fn is_version_satisfied(
    config: &Arc<Config>,
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    full_check: bool,
) -> bool {
    if full_check {
        backend
            .is_install_satisfied_or_false(config, tv, true)
            .await
    } else {
        backend.is_version_installed(config, tv, true)
    }
}

/// Keep every installed version of a tool for `source`, for a config whose
/// templated versions of it cannot be told apart.
fn keep_every_installation(ba: &BackendArg, source: &Path, needed: &mut NeededVersions) {
    if let Some(backend) = backend::get(ba) {
        for v in backend.list_installed_versions() {
            needed
                .entry((backend.ba().install_short().to_owned(), v))
                .or_default()
                .insert(source.to_path_buf());
        }
    }
    for (_, dir) in crate::install_layout::resolver::installs_of(ba) {
        if let Some(dir) = crate::install_layout::resolver::dir_name_of(&dir) {
            needed
                .entry((String::new(), dir))
                .or_default()
                .insert(source.to_path_buf());
        }
    }
    if ba.backend_type() == crate::backend::backend_type::BackendType::Pipx
        && let Err(err) = keep_environment_pythons(ba, source, needed)
    {
        // The environments stay, but which Python they run on is unknown, so
        // keep every Python rather than risk removing the one in use.
        warn!("{err:#}; keeping every Python installation");
        keep_every_installation(&BackendArg::from("python"), source, needed);
    }
}

/// Keep the Pythons that every environment of a `pipx:`/`pypi:` tool depends on:
/// the one its receipt names and the ones its virtualenv links lead to now.
/// `keep_every_installation` keeps the environments but never reaches
/// `keep_uv_python_variants`.
fn keep_environment_pythons(
    ba: &BackendArg,
    source: &Path,
    needed: &mut NeededVersions,
) -> Result<()> {
    let python_ba = BackendArg::from("python");
    let system_installs = Settings::get().system_installs_dir().to_path_buf();
    let python_roots = [
        python_ba.installs_path().to_path_buf(),
        system_installs.join(python_ba.tool_dir_name()),
    ];
    let mut dirs: Vec<_> = crate::install_layout::resolver::installs_of(ba)
        .into_iter()
        .map(|(_, dir)| dir)
        .collect();
    // The default layout stores environments under `<tool>/<version>`, which
    // `installs_of` does not enumerate. The listing names one copy of a version
    // installed both for the user and for the system, so read each directory.
    if let Some(backend) = backend::get(ba) {
        let roots = [
            ba.installs_path().to_path_buf(),
            system_installs.join(ba.tool_dir_name()),
        ];
        dirs.extend(
            backend
                .list_installed_versions()
                .into_iter()
                .flat_map(|version| roots.iter().map(move |root| root.join(&version))),
        );
    }
    dirs.sort();
    dirs.dedup();
    for dir in dirs {
        match receipt_python_key(&dir, &python_ba, &python_roots)? {
            // Without a `python` selector the receipt can name a mise Python
            // under any identity. An interpreter from outside mise leaves no
            // mise runtime to keep.
            ReceiptRuntime::Python(key)
            | ReceiptRuntime::Other {
                installed: Some(key),
                ..
            } => {
                needed.entry(key).or_default().insert(source.to_path_buf());
            }
            ReceiptRuntime::None
            | ReceiptRuntime::Other {
                installed: None, ..
            } => {}
        }
        // A later patch release moves the minor version link a virtualenv goes
        // through, away from the Python the receipt recorded.
        let identity_installs = crate::install_layout::resolver::installs_of(&python_ba);
        for python in crate::backend::pipx::venv_interpreters(&dir)? {
            if let Some(install) =
                receipt_python_containing(&python, &identity_installs, &python_roots)
            {
                let key = receipt_install_key(install, &python_ba, &python)?;
                needed.entry(key).or_default().insert(source.to_path_buf());
            }
        }
    }
    Ok(())
}

/// Whether `ba` is one of the tools named in `prune.exclude`.
pub fn is_excluded_from_pruning(ba: &BackendArg) -> bool {
    is_named_in(&Settings::get().prune.exclude, ba)
}

/// A short name and its full backend name are the same tool.
fn is_named_in(names: &std::collections::BTreeSet<String>, ba: &BackendArg) -> bool {
    names.iter().any(|name| {
        let named = BackendArg::from(name.as_str());
        named == *ba || named.full_without_opts() == ba.full_without_opts()
    })
}

/// A `pipx:`/`pypi:` install made from a uv lock is named by a digest that includes
/// the Python it was built with, and that Python comes from the directory the
/// toolset is resolved in. A global tool therefore resolves to a different
/// directory per project, so keep the installs of the same version built with
/// any other Python as well, unless the one this config resolves to replaces
/// them (see [`UvReplacement`]).
fn keep_uv_python_variants(
    tv: &ToolVersion,
    source: &Path,
    needed: &mut NeededVersions,
) -> Result<()> {
    // A selected runtime can be temporarily unavailable after its lock pin
    // advances. Keep existing receipt-backed environments in that case rather
    // than skipping their runtime closure solely because resolution did not
    // populate `uv_python` yet.
    if tv.uv_install_identity().is_none() && !crate::backend::pipx::has_selected_python(tv)? {
        return Ok(());
    }
    let prefix = format!("{}~uv~", tv.logical_pathname());
    let Ok(backend) = tv.backend() else {
        return Ok(());
    };
    // Graph locks also write receipts for system and non-core interpreters.
    // Only an explicit selector owns a mise Python runtime that must be
    // retained through the receipt closure below.
    let selected_python = crate::backend::pipx::has_selected_python(tv)?;
    let replacement = UvReplacement::of(tv, selected_python);
    let replaced = |dir: &Path| replacement.as_ref().is_some_and(|r| r.replaces(dir));
    // The listing names one copy of a version installed both for the user and
    // for the system, so look in each directory.
    let system_installs = Settings::get().system_installs_dir().to_path_buf();
    let roots = [
        tv.ba().installs_path().to_path_buf(),
        system_installs.join(tv.ba().tool_dir_name()),
    ];
    for v in backend.list_installed_versions() {
        if !v.starts_with(&prefix) {
            continue;
        }
        let mut dirs = roots
            .iter()
            .map(|root| root.join(&v))
            .filter(|dir| dir.is_dir())
            .peekable();
        if dirs.peek().is_some() && dirs.all(|dir| replaced(&dir)) {
            continue;
        }
        needed
            .entry((tv.ba().short.to_string(), v))
            .or_default()
            .insert(source.to_path_buf());
    }
    // A retained variant may have been built before its selector's lock entry
    // advanced. Its receipt is authoritative for the runtime closure of that
    // existing environment, so retain that exact Python as well. Do not merely
    // retain the version string: identity-layout installations are pruned by
    // their physical directory, while legacy installations use the tool/version
    // key. A receipt that cannot be mapped safely aborts pruning rather than
    // leaving a retained environment with a deleted interpreter.
    let python_ba = BackendArg::from("python");
    // A system environment's receipt names a system interpreter, which has the
    // same tool/version key as the user's copy.
    let python_roots = [
        python_ba.installs_path().to_path_buf(),
        system_installs.join(python_ba.tool_dir_name()),
    ];
    if selected_python {
        let mut variant_dirs: Vec<_> = crate::install_layout::resolver::installs_of(tv.ba())
            .into_iter()
            .map(|(_, dir)| dir)
            .collect();
        // The default layout stores environments under `<tool>/<version>`, which
        // `installs_of` intentionally does not enumerate. Include those retained
        // variants so an older receipt can keep its exact interpreter alive too.
        variant_dirs.extend(
            backend
                .list_installed_versions()
                .into_iter()
                .filter(|version| version.starts_with(&prefix))
                .flat_map(|version| roots.iter().map(move |root| root.join(&version))),
        );
        variant_dirs.sort();
        variant_dirs.dedup();
        for dir in variant_dirs {
            if replaced(&dir) {
                // Its Python is kept only if prune keeps it after all.
                needed
                    .entry((RELEASED_ENV.to_string(), dir.to_string_lossy().into_owned()))
                    .or_default()
                    .insert(source.to_path_buf());
                continue;
            }
            match receipt_python_key(&dir, &python_ba, &python_roots)? {
                ReceiptRuntime::Python(key) => {
                    needed.entry(key).or_default().insert(source.to_path_buf());
                }
                ReceiptRuntime::None => {}
                ReceiptRuntime::Other { receipt, .. } => {
                    // An administrator may have built the system copy with an
                    // interpreter from outside mise, under a config other than
                    // this user's; it owns no mise runtime to keep. In the user's
                    // own directory a selector records a mise Python, so
                    // anything else means the receipt cannot be trusted.
                    if crate::env::install_path_category(&dir)
                        == crate::env::InstallPathCategory::System
                    {
                        continue;
                    }
                    bail!(
                        "cannot safely prune: Python receipt {} does not name a mise core Python runtime",
                        receipt.display()
                    );
                }
            }
        }
    }
    for (name, dir) in crate::install_layout::resolver::installs_of(tv.ba()) {
        if name.starts_with(&prefix)
            && !replaced(&dir)
            && let Some(dir) = crate::install_layout::resolver::dir_name_of(&dir)
        {
            needed
                .entry((String::new(), dir))
                .or_default()
                .insert(source.to_path_buf());
        }
    }
    Ok(())
}

/// The installed environment a config resolves a `pipx:`/`pypi:` tool to, which
/// makes other environments of the same version unused.
///
/// With a `python` option the request alone decides the interpreter, so every
/// other environment was built for something the config no longer asks for.
/// Without one the interpreter comes from the directory mise runs in, so only
/// environments built with the same Python, with other options or another
/// dependency graph, are replaced.
struct UvReplacement {
    dir: PathBuf,
    /// The interpreter identity an environment must have been built with to be
    /// replaced; `None` when the `python` option makes it irrelevant.
    python: Option<String>,
}

impl UvReplacement {
    /// `None` when nothing may be replaced: the environment the config resolves
    /// to is unknown or not installed, so another one may be all that works, or
    /// the tool is excluded from pruning and its environments need their Pythons.
    fn of(tv: &ToolVersion, selected_python: bool) -> Option<Self> {
        tv.uv_install_identity()?;
        let (_, python) = tv.uv_python.as_ref()?;
        let dir = tv.install_path();
        if !dir.is_dir() || tv.is_incomplete_at(&dir) || is_excluded_from_pruning(tv.ba()) {
            return None;
        }
        Some(Self {
            dir,
            python: (!selected_python).then(|| python.clone()),
        })
    }

    fn replaces(&self, dir: &Path) -> bool {
        // The system copy of the same environment has the same directory name.
        if dir.file_name() == self.dir.file_name() {
            return false;
        }
        self.python.as_ref().is_none_or(|python| {
            crate::file::read_to_string(dir.join(".mise-uv/python.json"))
                .ok()
                .and_then(|contents| serde_json::from_str::<(PathBuf, String)>(&contents).ok())
                .is_some_and(|(_, built_with)| built_with == *python)
        })
    }
}

/// What the Python receipt of a `pipx:`/`pypi:` environment names.
enum ReceiptRuntime {
    /// The environment has no receipt, so it owns no private runtime.
    None,
    /// The receipt does not identify a mise core Python. Its interpreter may
    /// still sit in a mise Python installation, whose key is `installed`.
    Other {
        receipt: PathBuf,
        installed: Option<(String, String)>,
    },
    /// The key of the mise Python installation the receipt names.
    Python((String, String)),
}

/// Map the Python receipt of the environment in `dir` to the key of the
/// installation that keeps its interpreter, as `needed` names it. A receipt that
/// cannot be read or mapped is an error rather than a guess.
fn receipt_python_key(
    dir: &Path,
    python_ba: &BackendArg,
    python_roots: &[PathBuf],
) -> Result<ReceiptRuntime> {
    let receipt = dir.join(".mise-uv/python.json");
    let contents = match crate::file::read_to_string(&receipt) {
        Ok(contents) => contents,
        // Older non-selector variants have no interpreter receipt and do not own
        // a private runtime.
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(ReceiptRuntime::None);
        }
        Err(err) => {
            return Err(err).wrap_err_with(|| {
                format!(
                    "cannot safely prune: failed to read Python receipt {}",
                    receipt.display()
                )
            });
        }
    };
    let (python, version) = selected_python_receipt(&contents, &receipt)?;
    let identity_installs = crate::install_layout::resolver::installs_of(python_ba);
    let key = |install| receipt_install_key(install, python_ba, &receipt);
    let Some(version) = version else {
        let installed = receipt_python_containing(&python, &identity_installs, python_roots)
            .map(key)
            .transpose()?;
        return Ok(ReceiptRuntime::Other { receipt, installed });
    };
    let Some(install) = receipt_python_install(&python, &version, &identity_installs, python_roots)
    else {
        bail!(
            "cannot safely prune: Python receipt {} points to an unknown mise Python installation {}",
            receipt.display(),
            python.display()
        );
    };
    Ok(ReceiptRuntime::Python(key(install)?))
}

/// The `needed` key of the Python installation that `from`, a receipt or a
/// virtualenv interpreter, maps to.
fn receipt_install_key(
    install: ReceiptPython,
    python_ba: &BackendArg,
    from: &Path,
) -> Result<(String, String)> {
    match install {
        ReceiptPython::Identity(python_dir) => {
            let Some(dir_name) = crate::install_layout::resolver::dir_name_of(&python_dir) else {
                bail!(
                    "cannot safely prune: {} points to an unkeyable identity installation {}",
                    from.display(),
                    python_dir.display()
                );
            };
            Ok((String::new(), dir_name))
        }
        ReceiptPython::Legacy(name) => Ok((python_ba.short.to_string(), name)),
    }
}

/// The mise installation holding a receipt's interpreter, for a receipt that
/// records no version. The interpreter may itself be a link into one, as in a
/// virtualenv, so its fully resolved path is tried too.
fn receipt_python_containing(
    python: &Path,
    identity_installs: &[(String, PathBuf)],
    legacy_roots: &[PathBuf],
) -> Option<ReceiptPython> {
    [
        Some(resolve_receipt_python(python)),
        python.canonicalize().ok(),
    ]
    .into_iter()
    .flatten()
    .find_map(|resolved| {
        identity_installs
            .iter()
            .find(|(_, dir)| receipt_python_in_dir(python, &resolved, dir))
            .map(|(_, dir)| ReceiptPython::Identity(dir.clone()))
            .or_else(|| {
                legacy_roots
                    .iter()
                    .find_map(|root| receipt_legacy_install_name(&resolved, root))
                    .map(ReceiptPython::Legacy)
            })
    })
    // Fully resolved only: a virtualenv's own interpreter is inside an installation too.
    .or_else(|| {
        crate::install_layout::resolver::install_containing(&python.canonicalize().ok()?)
            .map(ReceiptPython::Identity)
    })
}

/// Whether a receipt's interpreter lives in `dir`. A path that only matches once the
/// symlinks in it are followed counts only for the install the identity names: the
/// live `python/3.14` link may since have moved on to a newer patch release.
fn receipt_python_in_dir(python: &Path, resolved: &Path, dir: &Path) -> bool {
    python.starts_with(dir)
        || resolved.starts_with(dir)
        || dir
            .canonicalize()
            .is_ok_and(|dir| resolved.starts_with(dir))
}

fn resolve_receipt_python(python: &Path) -> PathBuf {
    match (
        python.parent().and_then(|p| p.canonicalize().ok()),
        python.file_name(),
    ) {
        (Some(dir), Some(name)) => dir.join(name),
        _ => python.to_path_buf(),
    }
}

/// The mise installation a receipt's runtime belongs to (a selected Python, the Node an
/// `npm:` tool is bound to, or the Ruby of a `gem:` tool).
#[derive(Debug, PartialEq)]
enum ReceiptPython {
    /// An identity-layout installation directory.
    Identity(PathBuf),
    /// A legacy `python/<name>` installation.
    Legacy(String),
}

/// Map a receipt's interpreter to the installation that keeps it working.
///
/// The receipt may reach the interpreter through a minor-version symlink
/// (`python/3.14 -> ./3.14.9`), and the data dir may itself be a symlink, so both spellings
/// are compared. The recorded `version` is preferred, but the link can lag the identity (it had
/// not moved yet when the environment was built), so otherwise whatever the interpreter
/// resolves into is retained.
fn receipt_python_install(
    python: &Path,
    version: &str,
    identity_installs: &[(String, PathBuf)],
    legacy_roots: &[PathBuf],
) -> Option<ReceiptPython> {
    let resolved = resolve_receipt_python(python);
    let in_dir = |dir: &Path| receipt_python_in_dir(python, &resolved, dir);
    let identity = identity_installs
        .iter()
        .find(|(name, dir)| python.starts_with(dir) || (name == version && in_dir(dir)))
        .or_else(|| identity_installs.iter().find(|(_, dir)| in_dir(dir)));
    if let Some((_, dir)) = identity {
        return Some(ReceiptPython::Identity(dir.clone()));
    }
    if legacy_roots.iter().any(|root| in_dir(&root.join(version))) {
        return Some(ReceiptPython::Legacy(version.to_string()));
    }
    legacy_roots
        .iter()
        .find_map(|root| receipt_legacy_install_name(&resolved, root))
        .map(ReceiptPython::Legacy)
        // The runtime came from a backend its tool no longer resolves to.
        .or_else(|| {
            [python, &resolved]
                .into_iter()
                .find_map(crate::install_layout::resolver::install_containing)
                .map(ReceiptPython::Identity)
        })
}

/// The legacy installation directory (`python/<version>`) that `python` resolves into, for a
/// receipt whose recorded version no longer names the directory its path leads to.
fn receipt_legacy_install_name(resolved: &Path, installs: &Path) -> Option<String> {
    let root = installs
        .canonicalize()
        .unwrap_or_else(|_| installs.to_path_buf());
    let name = resolved.strip_prefix(&root).ok()?.components().next()?;
    let name = name.as_os_str().to_str()?;
    root.join(name).is_dir().then(|| name.to_string())
}

/// An `npm:` tool with a `node` option runs the Node it was installed with, which can be
/// older than the one its request resolves to now. Keep that one until the tool is
/// reinstalled and bound to another.
fn keep_bound_node(tv: &ToolVersion, source: &Path, needed: &mut NeededVersions) -> Result<()> {
    if tv.ba().backend_type() != crate::backend::backend_type::BackendType::Npm {
        return Ok(());
    }
    let node_ba = BackendArg::from("node");
    let system_installs = Settings::get().system_installs_dir().to_path_buf();
    let identity_installs = crate::install_layout::resolver::installs_of(&node_ba);
    let roots = [
        node_ba.installs_path().to_path_buf(),
        system_installs.join(node_ba.tool_dir_name()),
    ];
    // Prune keeps this version's user and system copies under one key, and each copy's
    // launchers name the Node it was bound to, so keep the Node of every copy.
    let install_path = tv.install_path();
    let mut copies = vec![install_path.clone()];
    // System installs use `<tool>/<version>` even when the user copy has an identity
    // directory, so name the system copy the way `system_copy_of` does.
    let system_copy = system_installs
        .join(tv.ba().tool_dir_name())
        .join(tv.tv_pathname());
    if system_copy != install_path {
        copies.push(system_copy);
    }
    for copy in copies {
        // Launchers name the bound Node directly, so prune must not guess when the record
        // of which one cannot be read: deleting that Node would break the tool.
        let Some(bound) =
            crate::backend::npm::BoundNode::read(&copy).wrap_err("cannot safely prune")?
        else {
            continue;
        };
        let key =
            match receipt_python_install(&bound.node, &bound.version, &identity_installs, &roots) {
                Some(ReceiptPython::Identity(dir)) => {
                    let Some(dir_name) = crate::install_layout::resolver::dir_name_of(&dir) else {
                        bail!(
                            "cannot safely prune: {} is bound to an unkeyable Node installation {}",
                            tv.ba().short,
                            dir.display()
                        );
                    };
                    (String::new(), dir_name)
                }
                Some(ReceiptPython::Legacy(name)) => (node_ba.short.to_string(), name),
                // A Node that is gone, or outside mise's installs, has nothing left to keep.
                None => continue,
            };
        needed.entry(key).or_default().insert(source.to_path_buf());
    }
    Ok(())
}

/// A `gem:` tool runs the Ruby it was installed with, which can be of another minor
/// version than the one in use now. Keep that Ruby until the gem is reinstalled.
fn keep_bound_ruby(tv: &ToolVersion, source: &Path, needed: &mut NeededVersions) -> Result<()> {
    if tv.ba().backend_type() != crate::backend::backend_type::BackendType::Gem {
        return Ok(());
    }
    let ruby_ba = BackendArg::from("ruby");
    let ruby = match crate::backend::gem::bound_ruby(&tv.install_path()) {
        Ok(Some(ruby)) => ruby,
        Ok(None) => return Ok(()),
        Err(err) => {
            warn!("{err:#}; keeping every Ruby installation");
            keep_every_installation(&ruby_ba, source, needed);
            return Ok(());
        }
    };
    let system_installs = Settings::get().system_installs_dir().to_path_buf();
    let roots = [
        ruby_ba.installs_path().to_path_buf(),
        system_installs.join(ruby_ba.tool_dir_name()),
    ];
    let identity_installs = crate::install_layout::resolver::installs_of(&ruby_ba);
    // A Ruby that is gone, or outside mise's installs, has nothing left to keep.
    if let Some(install) = receipt_python_containing(&ruby, &identity_installs, &roots) {
        let key = receipt_install_key(install, &ruby_ba, &ruby)?;
        needed.entry(key).or_default().insert(source.to_path_buf());
    }
    Ok(())
}

/// The interpreter a receipt records, with its version when the receipt
/// identifies a mise core Python.
fn selected_python_receipt(contents: &str, receipt: &Path) -> Result<(PathBuf, Option<String>)> {
    let (python, identity) =
        serde_json::from_str::<(PathBuf, String)>(contents).wrap_err_with(|| {
            format!(
                "cannot safely prune: invalid Python receipt {}",
                receipt.display()
            )
        })?;
    let mut parts = identity.splitn(4, ':');
    let (Some("core"), Some("python"), Some(version), Some(_runtime_identity)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Ok((python, None));
    };
    Ok((python, Some(version.to_string())))
}

/// What a rolling `latest` points at on its remote, asked once per source for
/// the life of the process. A scan visits every tracked config, and an
/// unreachable remote would otherwise cost a timeout for each one, so a failed
/// lookup is remembered too.
async fn rolling_head(config: &Arc<Config>, backend: &Arc<dyn Backend>) -> Option<String> {
    // Not remembered: the network may only be off for the deferred cleanup.
    if Settings::get().offline() {
        return None;
    }
    static HEADS: std::sync::Mutex<BTreeMap<String, Option<String>>> =
        std::sync::Mutex::new(BTreeMap::new());
    // Keyed by the full source, since two projects can alias different
    // remotes to one short name.
    let key = backend.ba().full();
    if let Some(head) = HEADS.lock().unwrap().get(&key) {
        return head.clone();
    }
    let head = backend
        .resolve_channel_version(config, "latest")
        .await
        .ok()
        .flatten();
    HEADS.lock().unwrap().insert(key, head.clone());
    head
}

#[derive(Clone, Copy)]
struct CollectOptions {
    offline: bool,
    /// See [`NeedsScan::ask_remotes`].
    ask_remotes: bool,
}

impl CollectOptions {
    fn new(offline: bool) -> Self {
        Self {
            offline,
            ask_remotes: true,
        }
    }
}

async fn collect_needed_versions(
    config: &Arc<Config>,
    ts: &Toolset,
    options: CollectOptions,
    source: &Path,
    needed: &mut NeededVersions,
) -> Result<()> {
    let offline = options.offline;
    // Which version a request that did not resolve stands for is unknown, so none of the
    // tool's versions may go.
    for (ba, tvl) in &ts.versions {
        if tvl.versions.len() < tvl.requests.len() {
            keep_every_installation(ba, source, needed);
        }
    }
    for (_, tv) in ts.list_current_versions() {
        needed
            .entry(needed_key(&tv))
            .or_default()
            .insert(source.to_path_buf());
        keep_uv_python_variants(&tv, source, needed)?;
        keep_bound_node(&tv, source, needed)?;
        for runtime in
            crate::install_context::install_dependency_declarations(&tv.request).versioned()
        {
            let runtime = ToolVersion::resolve(
                config,
                runtime.clone(),
                &ResolveOptions {
                    offline: true,
                    ..Default::default()
                },
            )
            .await
            .wrap_err_with(|| {
                format!(
                    "cannot safely prune while resolving selected runtime for {}",
                    tv.style()
                )
            })?;
            needed
                .entry(needed_key(&runtime))
                .or_default()
                .insert(source.to_path_buf());
        }
        // A rolling channel (an unpinned git source's HEAD) that stayed the
        // literal `latest` matches no installed commit. Ask the remote what it
        // points at now, and keep that commit when it is installed. Without an
        // answer, or when it is not installed, keep every installation of the
        // tool rather than risk removing the one in use.
        if offline
            && tv.version == "latest"
            && let Ok(backend) = tv.backend()
            && backend.is_rolling_channel("latest")
        {
            let head = if options.ask_remotes {
                rolling_head(config, &backend).await
            } else {
                None
            };
            let mut current = tv.clone();
            let installed = head.is_some_and(|head| {
                current.version = head;
                current.install_path().exists()
            });
            if installed {
                needed
                    .entry(needed_key(&current))
                    .or_default()
                    .insert(source.to_path_buf());
            } else {
                keep_every_installation(tv.ba(), source, needed);
            }
        }
        // Offline can't resolve `sub-N:latest` to a concrete version
        // (no remote latest available). Conservatively protect every
        // installed version of this backend so we don't delete the
        // active one.
        if offline
            && let crate::toolset::ToolRequest::Sub { orig_version, .. } = &tv.request
            && orig_version == "latest"
            && let Ok(backend) = tv.backend()
        {
            let short = tv.ba().install_short().to_owned();
            for v in backend.list_installed_versions() {
                needed
                    .entry((short.clone(), v))
                    .or_default()
                    .insert(source.to_path_buf());
            }
            // Every identity-layout installation of the tool, every variant.
            for (_, dir) in crate::install_layout::resolver::installs_of(tv.ba()) {
                if let Some(dir) = crate::install_layout::resolver::dir_name_of(&dir) {
                    needed
                        .entry((String::new(), dir))
                        .or_default()
                        .insert(source.to_path_buf());
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::BackendArg;
    use crate::backend::arg_to_backend;
    use crate::toolset::{ToolRequest, ToolSource, ToolVersion};

    #[test]
    fn tracked_resolution_cause_omits_the_project_and_raw_error() {
        let err = jdx_err::Report::new(mise_settings::ExperimentalDisabled(
            mise_config::experimental::GITHUB_WORKFLOW_ARTIFACTS
                .what
                .to_owned(),
        ))
        .wrap_err("private project");
        assert_eq!(
            resolution_problem(&err),
            "experimental workflow artifacts disabled"
        );
        assert_eq!(
            resolution_problem(&jdx_err::err!("private error")),
            "tool version resolution failed"
        );
    }

    #[test]
    fn test_prune_exclude_matches_short_and_full_names() {
        let names = ["node", "aqua:BurntSushi/ripgrep"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(is_named_in(&names, &BackendArg::from("node")));
        assert!(is_named_in(&names, &BackendArg::from("core:node")));
        assert!(is_named_in(
            &names,
            &BackendArg::from("aqua:BurntSushi/ripgrep")
        ));
        assert!(is_named_in(&names, &BackendArg::from("ripgrep")));
        assert!(!is_named_in(&names, &BackendArg::from("python")));
        assert!(!is_named_in(&names, &BackendArg::from("aqua:junegunn/fzf")));
        // A different short name and stored inline options reach the comparison of
        // full backend names, which must ignore the options.
        let aliased = BackendArg::new(
            "ripgrep".into(),
            Some("aqua:BurntSushi/ripgrep[bin=rg]".into()),
        );
        assert!(is_named_in(&names, &aliased));
        // Inline options do not make it another tool.
        assert!(is_named_in(
            &names,
            &BackendArg::from("aqua:BurntSushi/ripgrep[bin=rg]")
        ));
        assert!(is_named_in(&names, &BackendArg::from("ripgrep[bin=rg]")));
    }

    #[test]
    fn selected_python_receipt_preserves_its_runtime_after_lock_advance() {
        let receipt = Path::new("/data/installs/pypi:demo/demo~uv~old/.mise-uv/python.json");
        let (python, version) = selected_python_receipt(
            r#"["/data/installs/python/3.11.9/bin/python","core:python:3.11.9:old-runtime"]"#,
            receipt,
        )
        .unwrap();
        assert_eq!(
            python,
            PathBuf::from("/data/installs/python/3.11.9/bin/python")
        );
        assert_eq!(version.as_deref(), Some("3.11.9"));
    }

    #[test]
    fn selected_python_receipt_fails_closed_when_malformed_and_names_no_foreign_python() {
        let receipt = Path::new("/data/installs/pypi:demo/demo/.mise-uv/python.json");
        let invalid_json = selected_python_receipt("not json", receipt).unwrap_err();
        assert!(invalid_json.to_string().contains("invalid Python receipt"));

        // The caller decides: a foreign interpreter is expected in a system copy
        // and fails closed in the user's own directory.
        let (_, foreign_version) = selected_python_receipt(
            r#"["/usr/bin/python3","system:python:3.12:system"]"#,
            receipt,
        )
        .unwrap();
        assert_eq!(foreign_version, None);
    }

    #[cfg(unix)]
    #[test]
    fn receipt_python_install_keeps_what_a_lagging_link_resolves_into() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("python");
        std::fs::create_dir_all(root.join("3.14.8/bin")).unwrap();
        std::fs::create_dir_all(root.join("hash-3149/bin")).unwrap();
        std::os::unix::fs::symlink("./3.14.8", root.join("3.14")).unwrap();
        let python = root.join("3.14/bin/python");

        // Legacy layout: the receipt records 3.14.7, but the link leads into 3.14.8.
        assert_eq!(
            receipt_python_install(&python, "3.14.7", &[], std::slice::from_ref(&root)),
            Some(ReceiptPython::Legacy("3.14.8".into()))
        );
        // Identity layout: the installation the link resolves into is kept, not an
        // unrelated one.
        std::fs::remove_file(root.join("3.14")).unwrap();
        std::os::unix::fs::symlink("./hash-3149", root.join("3.14")).unwrap();
        let installs = vec![
            ("3.14.8".to_string(), root.join("3.14.8")),
            ("3.14.9".to_string(), root.join("hash-3149")),
        ];
        assert_eq!(
            receipt_python_install(&python, "3.14.7", &installs, std::slice::from_ref(&root)),
            Some(ReceiptPython::Identity(root.join("hash-3149")))
        );
        // An interpreter outside every mise installation still fails closed.
        let elsewhere = tmp.path().join("other/bin/python");
        assert_eq!(
            receipt_python_install(&elsewhere, "3.14.7", &installs, std::slice::from_ref(&root)),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn receipt_python_install_finds_a_system_interpreter() {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user/python");
        let system = tmp.path().join("system/python");
        std::fs::create_dir_all(user.join("3.13.1/bin")).unwrap();
        std::fs::create_dir_all(system.join("3.12.4/bin")).unwrap();
        let roots = [user, system.clone()];

        // A system environment's receipt names the system copy, which has the
        // same tool/version key as a user copy would.
        assert_eq!(
            receipt_python_install(&system.join("3.12.4/bin/python"), "3.12.4", &[], &roots),
            Some(ReceiptPython::Legacy("3.12.4".into()))
        );
        assert_eq!(
            receipt_python_install(&system.join("3.12.4/bin/python"), "3.12", &[], &roots),
            Some(ReceiptPython::Legacy("3.12.4".into()))
        );
        assert_eq!(
            receipt_python_install(&tmp.path().join("other/bin/python"), "3.12.4", &[], &roots),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn receipt_legacy_install_name_follows_the_link_to_the_current_install() {
        let tmp = tempfile::tempdir().unwrap();
        let installs = tmp.path().join("python");
        std::fs::create_dir_all(installs.join("3.14.8/bin")).unwrap();
        std::os::unix::fs::symlink("./3.14.8", installs.join("3.14")).unwrap();
        let resolved = resolve_receipt_python(&installs.join("3.14/bin/python"));
        assert_eq!(
            receipt_legacy_install_name(&resolved, &installs).as_deref(),
            Some("3.14.8")
        );
        let elsewhere = tmp.path().join("other/bin/python");
        assert_eq!(receipt_legacy_install_name(&elsewhere, &installs), None);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_receipt_python_follows_the_minor_version_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let concrete = tmp.path().join("python/3.14.9");
        std::fs::create_dir_all(concrete.join("bin")).unwrap();
        std::os::unix::fs::symlink("./3.14.9", tmp.path().join("python/3.14")).unwrap();
        let resolved = resolve_receipt_python(&tmp.path().join("python/3.14/bin/python"));
        assert_eq!(
            resolved,
            concrete.canonicalize().unwrap().join("bin/python")
        );
        // A symlinked data dir still matches the install dir spelled through it.
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(tmp.path(), &link).unwrap();
        let python = link.join("python/3.14/bin/python");
        let resolved = resolve_receipt_python(&python);
        assert!(receipt_python_in_dir(
            &python,
            &resolved,
            &link.join("python/3.14.9")
        ));
        assert!(!receipt_python_in_dir(
            &python,
            &resolved,
            &link.join("python/3.13.1")
        ));
        // Once `python/3.14` has moved on to a newer patch, a receipt that names 3.14.9
        // through it must not match the install the link now points at.
        std::fs::create_dir_all(tmp.path().join("python/3.14.10/bin")).unwrap();
        std::fs::remove_file(tmp.path().join("python/3.14")).unwrap();
        std::os::unix::fs::symlink("./3.14.10", tmp.path().join("python/3.14")).unwrap();
        let python = tmp.path().join("python/3.14/bin/python");
        let resolved = resolve_receipt_python(&python);
        assert!(!receipt_python_in_dir(&python, &resolved, &concrete));
        // A path that does not exist is left alone rather than failing.
        let missing = tmp.path().join("nope/bin/python");
        assert_eq!(resolve_receipt_python(&missing), missing);
    }

    #[tokio::test]
    async fn test_sort_by_overrides() {
        crate::toolset::install_state::init().await.unwrap();
        let node = arg_to_backend(BackendArg::from("node")).unwrap();
        let npm = arg_to_backend(BackendArg::from("npm")).unwrap();
        let jc = arg_to_backend(BackendArg::from("jc")).unwrap();
        let jq = arg_to_backend(BackendArg::from("jq")).unwrap();

        let mk_tv = |backend: Arc<dyn Backend>, version: &str| {
            let ba = backend.ba().clone();
            let req = ToolRequest::System {
                backend: ba,
                source: ToolSource::Argument,
                lockfile_scope: Default::default(),
                options: Default::default(),
            };
            ToolVersion::new(req, version.into())
        };

        let tv_node = mk_tv(node.clone(), "20.0.0");
        let tv_npm = mk_tv(npm.clone(), "10.2.5");
        let tv_jc = mk_tv(jc.clone(), "1.0.0");
        let tv_jq = mk_tv(jq.clone(), "1.0.0");

        let mut input = vec![
            (node.clone(), tv_node.clone()),
            (jc.clone(), tv_jc.clone()),
            (jq.clone(), tv_jq.clone()),
            (npm.clone(), tv_npm.clone()),
        ];
        Toolset::sort_by_overrides(&mut input).unwrap();
        let ids: Vec<&str> = input.iter().map(|(b, _)| b.id()).collect();
        assert_eq!(ids, vec!["npm", "node", "jc", "jq"]);

        let mut input = vec![
            (node.clone(), tv_node.clone()),
            (jq.clone(), tv_jq.clone()),
            (npm.clone(), tv_npm.clone()),
            (jc.clone(), tv_jc.clone()),
        ];
        Toolset::sort_by_overrides(&mut input).unwrap();
        let ids: Vec<&str> = input.iter().map(|(b, _)| b.id()).collect();
        assert_eq!(ids, vec!["npm", "node", "jq", "jc"]);

        let mut input = vec![
            (jc.clone(), tv_jc.clone()),
            (npm.clone(), tv_npm.clone()),
            (jq.clone(), tv_jq.clone()),
            (node.clone(), tv_node.clone()),
        ];
        Toolset::sort_by_overrides(&mut input).unwrap();
        let ids: Vec<&str> = input.iter().map(|(b, _)| b.id()).collect();
        assert_eq!(ids, vec!["jc", "npm", "jq", "node"]);

        // Test with multiple versions of the same tool
        let tv_node_18 = mk_tv(node.clone(), "18.0.0");
        let tv_node_20 = mk_tv(node.clone(), "20.0.0");
        let tv_npm_9 = mk_tv(npm.clone(), "9.0.0");

        let mut input = vec![
            (node.clone(), tv_node_20.clone()),
            (node.clone(), tv_node_18.clone()),
            (jc.clone(), tv_jc.clone()),
            (npm.clone(), tv_npm_9.clone()),
            (npm.clone(), tv_npm.clone()),
        ];
        Toolset::sort_by_overrides(&mut input).unwrap();

        // npm should come before node (due to override)
        // Multiple versions of same tool should maintain original order
        let result: Vec<(&str, &str)> = input
            .iter()
            .map(|(b, tv)| (b.id(), tv.version.as_str()))
            .collect();
        assert_eq!(
            result,
            vec![
                ("npm", "9.0.0"),
                ("npm", "10.2.5"),
                ("node", "20.0.0"),
                ("node", "18.0.0"),
                ("jc", "1.0.0"),
            ]
        );
    }
}
