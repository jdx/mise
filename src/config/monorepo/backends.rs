//! Projects of a monorepo that give one tool name different backends.
//!
//! Two backends can provide the same version of a tool only where each has a place of
//! its own. The legacy install layout has one directory for `kit@1.0.0`, and a lockfile
//! has one entry for it. One backend is used there for every project, with a warning,
//! since the other project would otherwise run the wrong backend's tool unnoticed.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use eyre::Result;

use super::{MonorepoUnion, load_config_hierarchy, project_tools, same_install};
use crate::args::{BackendArg, ProjectTools};
use crate::config::config_file::ConfigFile;
use crate::config::filenames::load_idiomatic_filenames;
use crate::config::{Config, Settings};
use crate::file::display_path;
use crate::install_layout::resolver;
use crate::lockfile;
use crate::toolset::{ResolveOptions, ToolRequest, ToolRequestSet, ToolSource, ToolVersion};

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

/// The lockfile that the tools of `source` are written to, if one is in use.
fn lockfile_of(config: &Config, source: &ToolSource) -> Option<PathBuf> {
    if !Settings::get().lockfile_enabled() {
        return None;
    }
    let (path, _) = lockfile::lockfile_path_for_tool_source(config, source)?;
    (config.lockfile_creation_enabled() || path.exists()).then_some(path)
}

struct Candidate {
    request: ToolRequest,
    /// Where a config asks for the tool, which for a version named on the command line
    /// is not the source of `request`.
    configured: ToolSource,
    /// The lockfile that would hold it.
    lockfile: Option<PathBuf>,
    /// `None` when the request could not be resolved, which installing it reports.
    tv: Option<ToolVersion>,
}

impl Candidate {
    async fn new(
        config: &Arc<Config>,
        request: ToolRequest,
        configured: ToolSource,
        options: &ResolveOptions,
    ) -> Self {
        let tv = match request.resolve(config, options).await {
            Ok(tv) => Some(tv),
            Err(err) => {
                debug!("comparing the backends of {request}: {err:#}");
                None
            }
        };
        Self {
            lockfile: lockfile_of(config, &configured),
            configured,
            request,
            tv,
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
    /// Whether a project gives a tool another backend than the config of the directory
    /// mise runs in does.
    pub fn has_other_backends(&self) -> bool {
        self.tool_request_set
            .tools
            .values()
            .flatten()
            .any(|request| request.ba().project().is_some())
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
    /// warning. Plugins have to be installed first, since a version is compared as its
    /// backend resolves it with `options`, which are those that installing it uses.
    pub async fn settle_backends(
        &mut self,
        config: &Arc<Config>,
        options: &ResolveOptions,
    ) -> Result<()> {
        if !self.has_other_backends() {
            return Ok(());
        }
        let preference = BackendPreference::load(config).await?;
        self.unsettled = Some(self.tool_request_set.clone());
        for requests in self.tool_request_set.tools.values_mut() {
            if requests.iter().all(|r| r.ba().project().is_none()) {
                continue;
            }
            let mut candidates = vec![];
            for request in requests.drain(..) {
                let source = request.source().clone();
                candidates.push(Candidate::new(config, request, source, options).await);
            }
            push_unique(requests, settle(&preference, candidates));
        }
        Ok(())
    }

    /// `requests`, with each version named on the command line, as in `kit@1.0.0`, from
    /// the backend of every project that asks for the tool.
    pub async fn named_in_projects(
        &self,
        config: &Arc<Config>,
        requests: Vec<ToolRequest>,
        options: &ResolveOptions,
    ) -> Result<Vec<ToolRequest>> {
        let Some(configured) = &self.unsettled else {
            return Ok(requests);
        };
        let preference = BackendPreference::load(config).await?;
        let mut named = vec![];
        for request in requests {
            let configured = configured.tools.get(request.ba());
            let configured = configured.map(Vec::as_slice).unwrap_or_default();
            if *request.source() != ToolSource::Argument
                || configured.iter().all(|r| r.ba().project().is_none())
            {
                named.push(request);
                continue;
            }
            let mut candidates: Vec<Candidate> = vec![];
            for asked in configured {
                let request = match asked.ba().project() {
                    Some(project) => request.clone().in_project(project),
                    None => request.clone(),
                };
                if !candidates
                    .iter()
                    .any(|c| same_install(&c.request, &request))
                {
                    candidates.push(
                        Candidate::new(config, request, asked.source().clone(), options).await,
                    );
                }
            }
            push_unique(&mut named, settle(&preference, candidates));
        }
        Ok(named)
    }
}

fn push_unique(requests: &mut Vec<ToolRequest>, more: Vec<ToolRequest>) {
    for request in more {
        if !requests.iter().any(|other| same_install(other, &request)) {
            requests.push(request);
        }
    }
}

/// The requests of `candidates`, which are for one tool name, in their order.
fn settle(preference: &BackendPreference, candidates: Vec<Candidate>) -> Vec<ToolRequest> {
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by_key(|&i| candidates[i].rank(preference));
    let mut kept: Vec<usize> = vec![];
    let mut providers: Vec<Option<ToolRequest>> = vec![None; candidates.len()];
    for i in order {
        let candidate = &candidates[i];
        let clash = kept.iter().find_map(|&other| {
            let other = &candidates[other];
            Some((other.tv.as_ref()?, candidate.shares_with(other)?))
        });
        if let Some((used, shared)) = clash {
            candidate.warn(used, &shared);
            providers[i] = Some(used.request.clone());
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
            providers[i] = Some(tv.request.clone());
        }
    }
    candidates
        .into_iter()
        .zip(providers)
        .map(|(candidate, provider)| match provider {
            Some(provider) => candidate.request.provided_by(&provider),
            None => candidate.request,
        })
        .collect()
}
