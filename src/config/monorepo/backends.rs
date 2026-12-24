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
use crate::toolset::{ResolveOptions, ToolRequest, ToolRequestSet, ToolVersion};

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
                Some(project_tools(root, &files)?)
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

/// Say that `request` gets the backend `used` instead of its own, and why.
pub fn warn_other_backend_used(
    request: &ToolRequest,
    version: &str,
    used: &BackendArg,
    shared: &SharedPlace,
) {
    let short = &request.ba().short;
    let wanted = request.ba().stored_full();
    let project = match request.ba().project() {
        Some(project) => display_path(project.root()),
        None => request.source().to_string(),
    };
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

/// The lockfile that the tools of `request` are written to, if one is in use.
fn lockfile_of(config: &Config, request: &ToolRequest) -> Option<PathBuf> {
    if !Settings::get().lockfile_enabled() {
        return None;
    }
    let (path, _) = lockfile::lockfile_path_for_tool_source(config, request.source())?;
    (config.lockfile_creation_enabled() || path.exists()).then_some(path)
}

struct Candidate {
    request: ToolRequest,
    /// `None` when the request could not be resolved, which installing it reports.
    tv: Option<ToolVersion>,
}

impl Candidate {
    async fn new(config: &Arc<Config>, request: ToolRequest) -> Self {
        let options = ResolveOptions::without_lockfile_warnings();
        let tv = match request.resolve(config, &options).await {
            Ok(tv) => Some(tv),
            Err(err) => {
                debug!("comparing the backends of {request}: {err:#}");
                None
            }
        };
        Self { request, tv }
    }

    fn rank(&self, preference: &BackendPreference) -> u8 {
        self.tv.as_ref().map_or(u8::MAX, |tv| {
            preference.rank(tv.ba(), &tv.version, tv.resolved_from_lockfile())
        })
    }

    /// What this and `other` share, when they are one version from two backends.
    fn shares_with(&self, config: &Config, other: &Self) -> Option<SharedPlace> {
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
        if let Some(path) = lockfile_of(config, &self.request)
            && lockfile_of(config, &other.request)
                .is_some_and(|other| lockfile::same_file_path(&path, &other))
        {
            return Some(SharedPlace::Lockfile(path));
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
    /// backend resolves it.
    pub async fn settle_backends(&mut self, config: &Arc<Config>) -> Result<()> {
        if !self.has_other_backends() {
            return Ok(());
        }
        let preference = BackendPreference::load(config).await?;
        for requests in self.tool_request_set.tools.values_mut() {
            if requests.iter().all(|r| r.ba().project().is_none()) {
                continue;
            }
            let mut candidates = vec![];
            for request in requests.drain(..) {
                candidates.push(Candidate::new(config, request).await);
            }
            for request in settle(config, &preference, candidates) {
                if !requests.iter().any(|other| same_install(other, &request)) {
                    requests.push(request);
                }
            }
        }
        Ok(())
    }
}

/// The requests of `candidates`, which are for one tool name, in their order.
fn settle(
    config: &Config,
    preference: &BackendPreference,
    candidates: Vec<Candidate>,
) -> Vec<ToolRequest> {
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by_key(|&i| candidates[i].rank(preference));
    let mut kept: Vec<usize> = vec![];
    let mut backends: Vec<Option<Arc<BackendArg>>> = vec![None; candidates.len()];
    for i in order {
        let candidate = &candidates[i];
        let clash = kept.iter().find_map(|&other| {
            let other = &candidates[other];
            Some((other.tv.as_ref()?, candidate.shares_with(config, other)?))
        });
        if let Some((used, shared)) = clash {
            warn_other_backend_used(&candidate.request, &used.version, used.ba(), &shared);
            backends[i] = Some(Arc::clone(used.request.ba()));
            continue;
        }
        kept.push(i);
        // A lockfile entry already decided on another backend than the project does.
        if let Some(tv) = &candidate.tv
            && tv.resolved_from_lockfile()
            && tv.ba().stored_full() != candidate.request.ba().stored_full()
            && let Some(path) = lockfile_of(config, &candidate.request)
        {
            let shared = SharedPlace::Lockfile(path);
            warn_other_backend_used(&candidate.request, &tv.version, tv.ba(), &shared);
            backends[i] = Some(Arc::clone(tv.request.ba()));
        }
    }
    candidates
        .into_iter()
        .zip(backends)
        .map(|(candidate, backend)| match backend {
            Some(backend) => candidate.request.on_backend(backend),
            None => candidate.request,
        })
        .collect()
}
