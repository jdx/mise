//! Projects of a monorepo that give one tool name different backends.
//!
//! Two backends can provide the same version of a tool only where each has a place of
//! its own. The legacy install layout has one directory for `kit@1.0.0`, and a lockfile
//! has one entry for it. One backend is used there for every project, with a warning,
//! since the other project would otherwise run the wrong backend's tool unnoticed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eyre::Result;

use super::{
    MonorepoUnion, UniqueRequests, load_config_hierarchy, lockfile_of, project_tools, same_install,
};
use crate::args::{BackendArg, ProjectTools};
use crate::config::Config;
use crate::config::config_file::ConfigFile;
use crate::config::filenames::load_idiomatic_filenames;
use crate::file::display_path;
use crate::install_layout::resolver;
use crate::lockfile;
use crate::plugins::PluginType;
use crate::toolset::{
    ResolveOptions, SettledVersions, ToolRequest, ToolRequestSet, ToolSource, ToolVersion, Toolset,
    configured_options_for_runtime_request, install_resolve_options,
};

/// What two backends would share if both provided one version of a tool.
pub enum SharedPlace {
    InstallDir,
    Lockfile(PathBuf),
}

/// Which backend provides a tool version where only one can. In order: the one a
/// lockfile records, the one the monorepo root chooses, and the first one asked for.
/// None of them depends on the directory mise runs in.
pub struct BackendPreference {
    root: Option<Arc<ProjectTools>>,
}

impl BackendPreference {
    pub async fn load(config: &Config) -> Result<Self> {
        let root = match config.monorepo_root() {
            Some(root) => {
                let files = load_config_hierarchy(&root, &load_idiomatic_filenames().await).await?;
                Some(project_tools(config, root, &files)?)
            }
            None => None,
        };
        Ok(Self { root })
    }

    /// Lower is preferred. A stable sort keeps the order of equals.
    pub fn rank(&self, backend: &BackendArg, version: &str, locked: bool) -> u8 {
        let chosen_by_root = || {
            self.root.as_ref().is_some_and(|root| {
                BackendArg::from(&backend.short)
                    .in_project(root, version)
                    .full_without_opts()
                    == backend.full_without_opts()
            })
        };
        match locked {
            true => 0,
            false if chosen_by_root() => 1,
            false => 2,
        }
    }
}

/// Say that a tool that `source` asks for gets the backend `used` instead of its own,
/// `wanted`, and why.
pub fn warn_other_backend_used(
    wanted: &BackendArg,
    source: &ToolSource,
    version: &str,
    used: &BackendArg,
    shared: &SharedPlace,
) {
    let short = &wanted.short;
    let project = match wanted.project() {
        Some(project) => display_path(project.root()),
        None => source.to_string(),
    };
    let wanted = wanted.stored_full();
    let (reason, remedy) = match shared {
        SharedPlace::InstallDir if resolver::enabled() => (
            "they would share one install directory".to_string(),
            String::new(),
        ),
        SharedPlace::InstallDir => (
            "they would share one install directory".to_string(),
            "set `install_layout = \"identity\"` (experimental), or ".to_string(),
        ),
        SharedPlace::Lockfile(path) => (
            format!(
                "{} has one backend for each version of a tool",
                display_path(path)
            ),
            String::new(),
        ),
    };
    warn_once!(
        "{short}@{version} comes from {used} for every project, not from {wanted} as {project} \
         chooses: {reason}. To use both, {remedy}name the tool `{wanted}` in `[tools]` there",
        used = used.stored_full(),
    );
}

struct Resolver<'a> {
    config: &'a Arc<Config>,
    options: &'a ResolveOptions,
    /// Whether the version is installed next, which can fetch the version list again.
    installing: bool,
}

impl Resolver<'_> {
    async fn resolve(&self, request: &ToolRequest) -> Option<ToolVersion> {
        let options = match request.backend() {
            Ok(backend) if self.installing => {
                install_resolve_options(self.config, request, &backend, self.options)
            }
            _ => self.options.clone(),
        };
        match request.resolve(self.config, &options).await {
            Ok(tv) => Some(tv),
            Err(err) => {
                debug!("comparing the backends of {request}: {err:#}");
                None
            }
        }
    }
}

struct Candidate {
    request: ToolRequest,
    /// Where a config asks for the tool, which for a version named on the command line
    /// is not the source of `request`.
    configured: ToolSource,
    /// The lockfile that would hold it.
    lockfile: Option<PathBuf>,
    /// `None` when the request could not be resolved, which installing it reports, or is
    /// for other platforms than this one, where it shares nothing.
    tv: Option<ToolVersion>,
}

impl Candidate {
    async fn new(resolver: &Resolver<'_>, request: ToolRequest, configured: ToolSource) -> Self {
        let tv = match request.is_os_supported() {
            true => resolver.resolve(&request).await,
            false => None,
        };
        Self {
            lockfile: lockfile_of(resolver.config, &configured),
            configured,
            tv,
            request,
        }
    }

    fn warn(&self, used: &ToolVersion, shared: &SharedPlace) {
        let wanted = self.request.ba();
        warn_other_backend_used(wanted, &self.configured, &used.version, used.ba(), shared);
    }

    fn rank(&self, preference: &BackendPreference) -> u8 {
        self.tv.as_ref().map_or(u8::MAX, |tv| {
            preference.rank(tv.ba(), &tv.version, tv.resolved_from_lockfile())
        })
    }

    /// What this and `other` share, when they are one version from two backends.
    fn shares_with(&self, other: &Self) -> Option<SharedPlace> {
        let (a, b) = (self.tv.as_ref()?, other.tv.as_ref()?);
        let installed = |tv: &ToolVersion| {
            !matches!(
                tv.request,
                ToolRequest::Path { .. } | ToolRequest::System { .. }
            )
        };
        if a.version != b.version
            || a.ba().full_without_opts() == b.ba().full_without_opts()
            || !installed(a)
            || !installed(b)
        {
            return None;
        }
        if let (Some(path), Some(other)) = (&self.lockfile, &other.lockfile)
            && lockfile::same_file_path(path, other)
        {
            return Some(SharedPlace::Lockfile(path.clone()));
        }
        let own_dirs = resolver::governs(a) && resolver::governs(b);
        (!own_dirs && a.ba().installs_path() == b.ba().installs_path())
            .then_some(SharedPlace::InstallDir)
    }
}

impl MonorepoUnion {
    /// The requests with each install once. Projects that ask for the same thing share its
    /// install, unless their lockfiles pin different versions of it.
    pub fn installs(&self, config: &Config) -> ToolRequestSet {
        let mut installs = self.tool_request_set.clone();
        for requests in installs.tools.values_mut().filter(|r| r.len() > 1) {
            let mut kept: Vec<(ToolRequest, String)> = vec![];
            for request in requests.drain(..) {
                let version = match request.lockfile_resolve(config) {
                    Ok(Some(locked)) => locked.version,
                    _ => request.version(),
                };
                if !(kept.iter())
                    .any(|(other, locked)| *locked == version && same_install(other, &request))
                {
                    kept.push((request, version));
                }
            }
            requests.extend(kept.into_iter().map(|(request, _)| request));
        }
        installs
    }

    /// Whether a project gives a tool another backend than the config of the directory
    /// mise runs in does.
    pub fn has_other_backends(&self) -> bool {
        [&self.tool_request_set, &self.root_requests]
            .into_iter()
            .flat_map(|requests| requests.tools.values())
            .flatten()
            .any(|request| request.ba().project().is_some())
    }

    /// Install the plugins that the projects declare. A plugin is installed once for all of
    /// them, so where two declare another source for one name, say which is used.
    pub async fn ensure_plugins_installed(
        &self,
        config: &Arc<Config>,
        dry_run: bool,
    ) -> Result<()> {
        let used: HashMap<&str, &str> = (self.repo_urls.iter())
            .map(|(key, url)| (PluginType::from_plugin_entry(key, url).1, url.as_str()))
            .collect();
        for project in &self.projects {
            for (key, url) in project.plugins() {
                let (_, name) = PluginType::from_plugin_entry(key, url);
                if let Some(used) = used.get(name)
                    && *used != url
                {
                    warn_once!(
                        "plugin {name} comes from {used} for every project, not from {url} as {} \
                         chooses: a plugin is installed once for each name. To use both, give \
                         one of them another name in `[plugins]`",
                        display_path(project.root()),
                    );
                }
            }
        }
        Toolset::ensure_config_plugins_installed_from_urls(config, &self.repo_urls, dry_run)
            .await?;
        Ok(())
    }

    /// The tools of the config file `cf`, as the closest project to it resolves them.
    pub fn tool_requests_of(&self, cf: &dyn ConfigFile) -> Result<ToolRequestSet> {
        let depth = |root: &Path| root.components().count();
        let project = self
            .projects
            .iter()
            .filter(|project| cf.get_path().starts_with(project.root()))
            .max_by_key(|project| depth(project.root()))
            .filter(|_| self.has_other_backends());
        match project {
            Some(project) => Ok(project
                .scope(|| cf.to_tool_request_set())?
                .in_project(project)),
            None => cf.to_tool_request_set(),
        }
    }

    /// Give every request a backend that can provide it: where two backends would share
    /// an install directory or a lockfile entry, all but one of them give way, with a
    /// warning. Plugins have to be installed first, since a version is compared as
    /// installing it with `options` resolves it.
    pub async fn settle_backends(
        &mut self,
        config: &Arc<Config>,
        options: &ResolveOptions,
    ) -> Result<()> {
        self.settle_requests(config, options, true).await
    }

    /// [`Self::settle_backends`], where a command that is not `installing` keeps to the
    /// version lists it has.
    pub(super) async fn settle_requests(
        &mut self,
        config: &Arc<Config>,
        options: &ResolveOptions,
        installing: bool,
    ) -> Result<()> {
        if !self.has_other_backends() {
            return Ok(());
        }
        let preference = BackendPreference::load(config).await?;
        let resolver = Resolver {
            config,
            options,
            installing,
        };
        self.unsettled = Some(self.tool_request_set.clone());
        let mut unique = UniqueRequests::by_lockfile(config);
        for (ba, requests) in &mut self.tool_request_set.tools {
            // Installed with these, so they have a say, but nothing here asks for them.
            let beside = (self.root_requests.tools.get(ba)).map_or(&[][..], Vec::as_slice);
            let own = requests.len();
            if (requests.iter().chain(beside)).all(|r| r.ba().project().is_none()) {
                continue;
            }
            let mut candidates = vec![];
            for request in requests.drain(..).chain(beside.iter().cloned()) {
                let source = request.source().clone();
                candidates.push(Candidate::new(&resolver, request, source).await);
            }
            let mut settled = settle(&resolver, &preference, candidates, &mut self.settled).await;
            settled.truncate(own);
            for request in settled {
                if unique.is_new(requests, &request) {
                    requests.push(request);
                }
            }
        }
        Ok(())
    }

    /// The version that each request compared by [`Self::settle_backends`] or
    /// [`Self::named_in_projects`] is to be installed at.
    pub fn settled_versions(&self) -> SettledVersions {
        self.settled.clone()
    }

    /// `requests`, with each version named on the command line, as in `kit@1.0.0`, from
    /// the backend of every project that asks for the tool.
    pub async fn named_in_projects(
        &mut self,
        config: &Arc<Config>,
        requests: Vec<ToolRequest>,
        options: &ResolveOptions,
    ) -> Result<Vec<ToolRequest>> {
        let Some(configured) = &self.unsettled else {
            return Ok(requests);
        };
        let preference = BackendPreference::load(config).await?;
        let resolver = Resolver {
            config,
            options,
            installing: true,
        };
        let mut named = vec![];
        for request in requests {
            let configured = configured.tools.get(request.ba());
            let configured = configured.map(Vec::as_slice).unwrap_or_default();
            // Those for other platforms count only where naming the tool overrides them all.
            let here = |r: &&ToolRequest| r.is_os_supported();
            let any_here = configured.iter().any(|r| here(&r));
            let configured = (configured.iter())
                .filter(|r| !any_here || here(r))
                .collect::<Vec<_>>();
            if *request.source() != ToolSource::Argument
                || configured.iter().all(|r| r.ba().project().is_none())
            {
                named.push(request);
                continue;
            }
            let mut candidates: Vec<Candidate> = vec![];
            for asked in configured.iter() {
                let mut request = request.clone();
                if let Some(project) = asked.ba().project() {
                    request = request.in_project(project);
                    let own = configured.iter().copied().filter(|r| {
                        (r.ba().project()).is_some_and(|other| Arc::ptr_eq(other, project))
                    });
                    if let Some(options) = configured_options_for_runtime_request(own, &request) {
                        request.apply_config_options(options);
                    }
                }
                if !candidates
                    .iter()
                    .any(|c| same_install(&c.request, &request))
                {
                    let source = asked.source().clone();
                    candidates.push(Candidate::new(&resolver, request, source).await);
                }
            }
            for request in settle(&resolver, &preference, candidates, &mut self.settled).await {
                if !named.iter().any(|other| same_install(other, &request)) {
                    named.push(request);
                }
            }
        }
        Ok(named)
    }
}

/// The requests of `candidates`, which are for one tool name, in their order.
async fn settle(
    resolver: &Resolver<'_>,
    preference: &BackendPreference,
    candidates: Vec<Candidate>,
    settled: &mut SettledVersions,
) -> Vec<ToolRequest> {
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by_key(|&i| candidates[i].rank(preference));
    let mut kept: Vec<usize> = vec![];
    // What provides a candidate that gives way, and the version it does so at.
    let mut providers: Vec<Option<(ToolRequest, String)>> = vec![None; candidates.len()];
    for i in order {
        let candidate = &candidates[i];
        let clash = kept.iter().find_map(|&other| {
            let other = &candidates[other];
            Some((other.tv.as_ref()?, candidate.shares_with(other)?))
        });
        if let Some((used, shared)) = clash {
            candidate.warn(used, &shared);
            providers[i] = Some((used.request.clone(), used.version.clone()));
            continue;
        }
        kept.push(i);
        // A lockfile entry already decided on another backend than the project does.
        if let Some(tv) = &candidate.tv
            && tv.resolved_from_lockfile()
            && tv.ba().stored_full() != candidate.request.ba().stored_full()
            && let Some(path) = &candidate.lockfile
        {
            let shared = SharedPlace::Lockfile(path.clone());
            candidate.warn(tv, &shared);
            providers[i] = Some((tv.request.clone(), tv.version.clone()));
        }
    }
    let mut requests = vec![];
    for (candidate, provider) in candidates.into_iter().zip(providers) {
        let Some((provider, version)) = provider else {
            if let Some(tv) = &candidate.tv {
                settled.insert(&candidate.request, &tv.version);
            }
            requests.push(candidate.request);
            continue;
        };
        let request = candidate.request.provided_by(&provider);
        // `latest` or a prefix can be another version of the other backend.
        let request = match resolver.resolve(&request).await {
            Some(tv) if tv.version == version => request,
            _ => request.at_version(&version),
        };
        settled.insert(&request, &version);
        requests.push(request);
    }
    requests
}
