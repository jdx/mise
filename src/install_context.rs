use std::path::PathBuf;
use std::sync::Arc;

use indexmap::IndexSet;
use jdx_err::{Result, WrapErr, bail, err};
use jiff::Timestamp;
use tokio::sync::OnceCell;

use crate::args::BackendArg;
use crate::ui::progress_report::SingleReport;
use crate::{
    config::{Config, Settings},
    toolset::{ResolveOptions, ToolRequest, ToolRequestSet, ToolVersion, Toolset},
};

/// The normalized dependency declarations that apply while installing one tool.
///
/// Backend/plugin dependencies (including optional and recursive dependencies) and
/// direct per-tool `depends` entries share one ordered, deduplicated collection.
/// Matching uses `BackendArg::all_fulls`, just like install scheduling, so aliases
/// and explicit backend identities select the same configured tools.
#[derive(Debug, Default)]
pub struct InstallDependencyDeclarations {
    dependencies: IndexSet<BackendArg>,
    /// Dependencies that belong to this consumer rather than to the active
    /// toolset. They retain their own request (and therefore lockfile source)
    /// instead of borrowing a visible tool with the same backend.
    versioned: IndexSet<ToolRequest>,
    metadata_error: Option<String>,
}

impl InstallDependencyDeclarations {
    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = &BackendArg> {
        self.dependencies.iter()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.dependencies.is_empty() && self.versioned.is_empty()
    }

    pub fn matches(&self, candidate: &BackendArg) -> bool {
        self.dependencies
            .iter()
            .any(|dependency| backend_args_match(dependency, candidate))
    }

    fn matches_backend(&self, candidate: &BackendArg) -> bool {
        self.matches(candidate)
            || self
                .versioned
                .iter()
                .any(|dependency| backend_args_match(dependency.ba(), candidate))
    }

    pub(crate) fn matches_request(&self, candidate: &ToolRequest) -> bool {
        self.versioned.iter().any(|dependency| {
            backend_args_match(dependency.ba(), candidate.ba())
                && dependency.version() == candidate.version()
                && dependency.source() == candidate.source()
                && dependency.lockfile_scope() == candidate.lockfile_scope()
        }) || self.matches(candidate.ba())
    }

    pub(crate) fn versioned(&self) -> impl Iterator<Item = &ToolRequest> {
        self.versioned.iter()
    }

    pub(crate) fn validate(&self) -> Result<()> {
        match &self.metadata_error {
            Some(err) => Err(err!(err.clone())),
            None => Ok(()),
        }
    }

    fn insert(&mut self, target: &BackendArg, dependency: BackendArg) {
        if backend_args_match(target, &dependency)
            || self
                .dependencies
                .iter()
                .any(|existing| backend_args_match(existing, &dependency))
        {
            return;
        }
        self.dependencies.insert(dependency);
    }

    fn insert_versioned(&mut self, target: &BackendArg, dependency: ToolRequest) {
        if backend_args_match(target, dependency.ba()) {
            return;
        }
        self.dependencies.shift_remove(dependency.ba().as_ref());
        self.versioned.insert(dependency);
    }

    fn matching_requests(&self, requests: &ToolRequestSet) -> ToolRequestSet {
        let mut result: ToolRequestSet = requests
            .iter()
            .filter(|(ba, ..)| self.matches(ba))
            .map(|(ba, requests, source)| (ba.clone(), requests.clone(), source.clone()))
            .collect();
        for request in &self.versioned {
            result.add_version(request.clone(), request.source());
        }
        result
    }
}

pub(crate) fn backend_args_match(left: &BackendArg, right: &BackendArg) -> bool {
    let left = left.all_fulls();
    let right = right.all_fulls();
    left.iter().any(|identity| right.contains(identity))
}

/// Compute all install-time dependency declarations for a request.
///
/// The returned collection always includes direct user declarations. A backend
/// metadata error is retained so strict consumers can propagate it while the install
/// graph can preserve its historical behavior of ignoring that error.
pub fn install_dependency_declarations(request: &ToolRequest) -> InstallDependencyDeclarations {
    let mut declarations = InstallDependencyDeclarations::default();
    match request
        .backend()
        .and_then(|backend| backend.get_all_dependencies_for(&request.options(), true))
    {
        Ok(dependencies) => {
            for dependency in dependencies {
                declarations.insert(request.ba(), dependency);
            }
        }
        Err(err) => declarations.metadata_error = Some(format!("{err:#}")),
    }

    if let Some(dependencies) = request.options().core.depends {
        for raw in dependencies {
            let dependency = BackendArg::from(raw.as_str());
            declarations.insert(request.ba(), dependency);
        }
    }
    match crate::backend::selected_runtime_dependency(request) {
        Ok(Some(runtime)) => declarations.insert_versioned(request.ba(), runtime),
        Ok(None) => {}
        Err(err) => declarations.metadata_error = Some(format!("{err:#}")),
    }
    declarations
}

/// The configured and offline-resolved view of one tool's install dependencies.
#[derive(Debug)]
pub struct InstallDependencyContext {
    pub(crate) declarations: InstallDependencyDeclarations,
    pub(crate) requests: ToolRequestSet,
    pub(crate) toolset: Toolset,
    pub(crate) paths: Vec<std::path::PathBuf>,
}

impl InstallDependencyContext {
    async fn resolve(
        config: &Arc<Config>,
        request: &ToolRequest,
        dependency_override: Option<&ToolVersion>,
        // Publish the dependencies' links, also those in these tool dirs.
        publish_links_in: Option<&[PathBuf]>,
    ) -> Result<Self> {
        let declarations = install_dependency_declarations(request);
        declarations.validate()?;
        let mut requests = declarations.matching_requests(config.get_tool_request_set().await?);
        if let Some(selected) = dependency_override {
            requests
                .tools
                .retain(|ba, _| !backend_args_match(ba, selected.ba()));
        }
        let mut toolset: Toolset = requests.clone().into();
        let resolve_options = ResolveOptions {
            offline: true,
            ..Default::default()
        };
        for (dependency, versions) in &mut toolset.versions {
            versions
                .resolve(config, &resolve_options)
                .await
                .wrap_err_with(|| {
                    format!(
                        "failed to resolve configured install dependency '{}' for '{}'",
                        dependency, request
                    )
                })?;
        }
        if let Some(selected) = dependency_override {
            // Resolved already, and not by the request that config has for it.
            requests.add_version(selected.request.clone(), selected.request.source());
            toolset.select_only(selected);
        }
        for (backend, dependency) in toolset.list_current_versions() {
            let selected = declarations
                .versioned()
                .find(|selected| *selected == &dependency.request);
            if let Some(selected) = selected {
                let runtime = selected.ba().short.clone();
                let expected = BackendArg::from(runtime.as_str());
                if dependency.ba().full_without_opts() != expected.full_without_opts() {
                    bail!(
                        "selected {runtime} dependency for '{}' is locked to backend '{}', expected '{}'",
                        request,
                        dependency.ba().full_without_opts(),
                        expected.full_without_opts()
                    );
                }
                let locked = config.invocation_locked_for_request(request, Settings::get().locked)
                    || request.tool_config_locked(config, true);
                // `mise lock` records the Python a pipx tool selects; the Node an npm tool
                // selects is not locked yet, so it resolves like any other request.
                if runtime == "python" && locked && !dependency.resolved_from_lockfile() {
                    bail!(
                        "selected Python dependency '{}' is missing from this lockfile; run `mise lock`",
                        dependency.request
                    );
                }
            }
            if !backend.is_version_installed(config, &dependency, true) {
                let unresolved = !dependency.resolved_from_lockfile()
                    && match &dependency.request {
                        ToolRequest::Prefix { .. } | ToolRequest::Sub { .. } => true,
                        ToolRequest::Version { version, .. } => {
                            version == "latest" || backend.is_rolling_channel(version)
                        }
                        ToolRequest::Ref { .. }
                        | ToolRequest::Path { .. }
                        | ToolRequest::System { .. } => false,
                    };
                if unresolved {
                    bail!(
                        "failed to resolve configured install dependency '{}' for '{}' while offline",
                        dependency.request,
                        request
                    );
                }
                bail!(
                    "tool '{}' requires configured install dependency '{}', but its selected version is not installed\n\
                     hint: Run `mise install {}` before installing '{}'. Remove the dependency from configuration to allow the install hook to rely on system PATH instead.",
                    request,
                    dependency.request,
                    dependency.request,
                    request,
                );
            }
        }
        // All scheduled prerequisites have finished. Repair their links before
        // computing PATH, including on a retry where only the dependent is
        // missing. Read-only consumers of this context (e.g. lock) skip this.
        if let Some(named) = publish_links_in {
            for (_, dependency) in toolset.list_current_versions() {
                crate::runtime_symlinks::publish_dependency_links(config, &dependency, named)
                    .wrap_err_with(|| {
                        format!("failed to publish runtime links for {dependency}")
                    })?;
            }
        }
        let paths = toolset.list_paths_strict(config, request).await?;
        let context = Self {
            declarations,
            requests,
            toolset,
            paths,
        };
        debug_assert_eq!(context.requests.tools.len(), context.toolset.versions.len());
        debug_assert!(
            context
                .toolset
                .versions
                .keys()
                .all(|backend| context.declarations.matches_backend(backend))
        );
        Ok(context)
    }
}

pub struct InstallContext {
    pub config: Arc<Config>,
    pub ts: Arc<Toolset>,
    pub pr: Arc<dyn SingleReport>,
    pub force: bool,
    pub dry_run: bool,
    /// The user explicitly approved install-time prompts for this invocation.
    pub explicit_yes: bool,
    /// require lockfile URLs to be present; fail if not
    pub locked: bool,
    /// `--verify`: check an installed version's files against the digest
    /// mise.lock records, as the `verify_installs` setting does.
    pub verify: bool,
    pub before_date: Option<Timestamp>,
    /// Do not touch an installed version that could not be put back if the new install
    /// fails. For a reinstall that the user did not ask for.
    pub keep_unless_replaced: bool,
    /// Install with this version of a dependency, also in the tool's hooks, instead of the
    /// one the config selects.
    pub dependency_override: Option<ToolVersion>,
    /// The dirs of the tools this command installs into an installs root that it names, as
    /// `mise install --shared` does. Their version links are its to change.
    pub named_tool_dirs: Arc<[PathBuf]>,
    /// One install context belongs to exactly one tool request, so this cache is
    /// intentionally unkeyed. Every caller must use that same request.
    pub dependency_context: OnceCell<InstallDependencyContext>,
}

impl InstallContext {
    /// Prepare a real install, after dry-run and already-installed checks.
    pub(crate) async fn prepare_install_dependencies(
        &mut self,
        request: &ToolRequest,
    ) -> Result<()> {
        // pipx can resolve the interpreter before checking whether an install
        // is needed. That lookup was read-only and cached paths without links.
        // Rebuild the context now so the installer and its hooks see the links.
        self.dependency_context.take();
        self.dependency_context
            .get_or_try_init(|| {
                InstallDependencyContext::resolve(
                    &self.config,
                    request,
                    self.dependency_override.as_ref(),
                    Some(&self.named_tool_dirs),
                )
            })
            .await?;
        Ok(())
    }

    /// Resolve the dependency context for this install's single tool request.
    pub(crate) async fn dependency_context(
        &self,
        request: &ToolRequest,
    ) -> Result<&InstallDependencyContext> {
        self.dependency_context
            .get_or_try_init(|| {
                InstallDependencyContext::resolve(
                    &self.config,
                    request,
                    self.dependency_override.as_ref(),
                    None,
                )
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toolset::{ToolSource, parse_tool_options};

    fn request(tool: &str, options: &str) -> ToolRequest {
        ToolRequest::new_with_options(
            Arc::new(BackendArg::from(tool)),
            "1.0.0",
            parse_tool_options(options),
            ToolSource::Argument,
        )
        .unwrap()
    }

    fn names(declarations: &InstallDependencyDeclarations) -> Vec<String> {
        declarations.iter().map(|ba| ba.short.clone()).collect()
    }

    #[test]
    fn pipx_selected_python_is_a_source_owned_versioned_dependency() {
        let request = request("pypi:demo", r#"python = "3.12""#);
        let declarations = install_dependency_declarations(&request);
        declarations.validate().unwrap();
        assert!(!declarations.matches(&BackendArg::from("python")));
        let dependencies = declarations.versioned().collect::<Vec<_>>();
        assert_eq!(dependencies.len(), 1);
        assert_eq!(dependencies[0].ba().short, "python");
        assert_eq!(dependencies[0].version(), "3.12");
        assert_eq!(dependencies[0].source(), request.source());
    }

    #[tokio::test]
    async fn backend_dependencies_include_required_optional_and_recursive_collection() {
        let _config = Config::get().await.unwrap();
        let declarations = install_dependency_declarations(&request("cargo:eza", ""));
        declarations.validate().unwrap();
        let names = names(&declarations);
        assert!(names.iter().any(|i| i == "rust"));
        assert!(names.iter().any(|i| i == "cargo-binstall"));
        assert!(names.iter().any(|i| i == "sccache"));
    }

    #[tokio::test]
    async fn pipx_semantic_uv_options_select_uv_dependency() {
        let _config = Config::get().await.unwrap();
        let declarations =
            install_dependency_declarations(&request("pipx:black", r#"with=["click"]"#));
        declarations.validate().unwrap();
        assert_eq!(names(&declarations), vec!["uv", "python"]);
    }

    #[tokio::test]
    async fn per_tool_dependencies_are_included() {
        let _config = Config::get().await.unwrap();
        let declarations = install_dependency_declarations(&request(
            "http:example",
            r#"depends=["node","python"]"#,
        ));
        declarations.validate().unwrap();
        assert_eq!(names(&declarations), vec!["node", "python"]);
    }

    #[tokio::test]
    async fn backend_and_per_tool_dependencies_are_unioned_deterministically() {
        let _config = Config::get().await.unwrap();
        let declarations = install_dependency_declarations(&request(
            "cargo:eza",
            r#"depends=["python","rust","python"]"#,
        ));
        declarations.validate().unwrap();
        assert_eq!(
            names(&declarations),
            vec!["rust", "cargo-binstall", "sccache", "python"]
        );
    }

    #[tokio::test]
    async fn aliases_and_full_backend_identities_are_deduplicated() {
        let _config = Config::get().await.unwrap();
        let declarations = install_dependency_declarations(&request(
            "http:example",
            r#"depends=["nodejs","node","core:node"]"#,
        ));
        declarations.validate().unwrap();
        assert_eq!(names(&declarations), vec!["node"]);
        assert!(declarations.matches(&BackendArg::from("core:node")));
    }

    #[tokio::test]
    async fn self_dependencies_are_removed_across_aliases() {
        let _config = Config::get().await.unwrap();
        let declarations = install_dependency_declarations(&request(
            "cargo:cargo-binstall",
            r#"depends=["cargo-binstall","cargo:cargo-binstall"]"#,
        ));
        declarations.validate().unwrap();
        assert!(!declarations.matches(&BackendArg::from("cargo-binstall")));
        assert_eq!(names(&declarations), vec!["rust", "sccache"]);
    }

    #[tokio::test]
    async fn metadata_errors_preserve_direct_dependencies() {
        let _config = Config::get().await.unwrap();
        let declarations =
            install_dependency_declarations(&request("unknown:example", r#"depends=["node"]"#));
        assert!(declarations.validate().is_err());
        assert_eq!(names(&declarations), vec!["node"]);
    }
}
