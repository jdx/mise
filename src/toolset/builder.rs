use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use crate::daemons::glue::DaemonSetExt;
use itertools::Itertools;
use jdx_err::Result;

use crate::args::{BackendArg, ToolArg};
use crate::config::config_file::EffectiveToolRequests;
use crate::config::{Config, ConfigMap};
use crate::env_diff::EnvMap;
use crate::errors::Error;
use crate::toolset::tool_request::LockfileScope;
use crate::toolset::tool_request_set::{
    RenderableTools, configured_options_for_runtime_request, postinstall_tool_request,
};
use crate::toolset::{ResolveOptions, ToolRequest, ToolSource, Toolset, tool_from_env_var_name};
use crate::{config, env};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ConfigScope {
    /// Include tools from all config files
    #[default]
    All,
    /// Only include tools from local (non-global) config files
    LocalOnly,
    /// Only include tools from the global config file
    GlobalOnly,
    /// Only include tools from the system config file
    SystemOnly,
}

pub use mise_util::env::PROJECT_TOOLS_ONLY_ENV;

/// Whether to leave out tools that only global or system config declares.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProjectToolsOnly {
    /// As the task this process runs inside does, if any.
    #[default]
    Inherit,
    /// As `task_config.project_tools_only` says in the closest project config that sets it.
    FromConfig,
    Off,
}

#[derive(Debug, Default)]
pub struct ToolsetBuilder {
    args: Vec<ToolArg>,
    scope: ConfigScope,
    project_tools_only: ProjectToolsOnly,
    default_to_latest: bool,
    resolve_options: ResolveOptions,
    resolution_progress: bool,
    config_files: Option<ConfigMap>,
    warn_overridden_lockfiles: bool,
    skip_runtime_env: bool,
    args_are_task_tools: bool,
    enclosing_task_tools: bool,
    /// The args that came from the enclosing task rather than the command line.
    inherited_task_tools: Vec<ToolArg>,
    task_tools_lockfile_owner: Option<(ToolSource, Vec<ToolArg>)>,
    daemons_config: Option<Arc<Config>>,
    left_out_daemons: BTreeSet<(PathBuf, String)>,
    skip_unrenderable: bool,
}

impl ToolsetBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_args(mut self, args: &[ToolArg]) -> Self {
        self.args = args.to_vec();
        self
    }

    pub fn with_default_to_latest(mut self, default_to_latest: bool) -> Self {
        self.default_to_latest = default_to_latest;
        self
    }

    pub fn with_scope(mut self, scope: ConfigScope) -> Self {
        self.scope = scope;
        self
    }

    pub fn with_project_tools_only(mut self, project_tools_only: ProjectToolsOnly) -> Self {
        self.project_tools_only = project_tools_only;
        self
    }

    /// The args are a task's tools (and `mise run --tool`), which the task
    /// itself declares. A task tool that no config lists is still pinned by the
    /// lockfile, so its version and dependency graph are read from it, as
    /// installing the task's tools does. Without this, installing used the
    /// lock and running did not, and the two named different install dirs.
    pub fn with_task_tool_args(mut self) -> Self {
        self.args_are_task_tools = true;
        self
    }

    /// For `mise x` and `mise env`: when a project-only task runs them, they also take the
    /// tools that task declares. Without this, a tool the task declares that global config
    /// lists too would be left out with the rest of global config.
    pub fn with_enclosing_task_tools(mut self) -> Self {
        self.enclosing_task_tools = true;
        self
    }

    /// The config that declares the task. Its lockfile pins the task's tools,
    /// including for a monorepo subproject whose config is not in
    /// `config.config_files`, which the default lookup would not read. It
    /// applies only to the args equal to one of `task_tools`, the tools the task
    /// declares; other args, such as `mise run --tool`, keep the default lookup.
    pub fn with_task_tool_lockfile_owner(
        mut self,
        owner: ToolSource,
        task_tools: &[ToolArg],
    ) -> Self {
        self.task_tools_lockfile_owner = Some((owner, task_tools.to_vec()));
        self
    }

    /// Leave out tool versions selected by the environment (`MISE_*_VERSION`),
    /// keeping only what the config files request.
    pub fn without_runtime_env(mut self) -> Self {
        self.skip_runtime_env = true;
        self
    }

    pub fn with_resolution_progress(mut self, enabled: bool) -> Self {
        self.resolution_progress = enabled;
        self
    }

    pub fn with_resolve_options(mut self, resolve_options: ResolveOptions) -> Self {
        self.resolve_options = resolve_options;
        self
    }

    /// For commands that run a tool rather than manage versions (shims, `mise x`,
    /// `mise env`): under `prefer_offline`, skip remote version lookups for lazy tools
    /// that are not installed. Installing one resolves it with the install options.
    pub fn with_deferred_lazy_resolution(mut self) -> Self {
        self.resolve_options.defer_missing_lazy_tools = true;
        self
    }

    /// For `auto_update`: the tool being updated resolves in full, while lazy tools
    /// that are not installed stay unresolved, online or not, so one update does not
    /// wait on remote version lookups for every other missing lazy tool.
    pub fn with_deferred_lazy_resolution_online(mut self) -> Self {
        self.resolve_options.defer_missing_lazy_tools = true;
        self.resolve_options.defer_missing_lazy_online = true;
        self
    }

    pub fn with_overridden_lockfile_warnings(mut self) -> Self {
        self.warn_overridden_lockfiles = true;
        self
    }

    /// Leave out the tools whose entry in a config file does not render, instead of failing.
    pub(crate) fn skipping_unrenderable(mut self) -> Self {
        self.skip_unrenderable = true;
        self
    }

    /// Use custom config files instead of config.config_files
    pub fn with_config_files(mut self, config_files: ConfigMap) -> Self {
        self.config_files = Some(config_files);
        self
    }

    /// Take daemon tools from another project's view of its daemons.
    pub(crate) fn with_daemons_from(mut self, config: Arc<Config>) -> Self {
        self.daemons_config = Some(config);
        self
    }

    /// Take no tools from these daemons, by declaring root and name.
    pub(crate) fn without_daemons(mut self, daemons: BTreeSet<(PathBuf, String)>) -> Self {
        self.left_out_daemons = daemons;
        self
    }

    /// Build a toolset from configuration, environment, and arguments without resolving versions.
    pub fn build_unresolved(self, config: &Arc<Config>) -> Result<Toolset> {
        let mut toolset = Toolset {
            ..Default::default()
        };
        toolset.project_tools_only = self.only_project_tools(config);
        self.load_config_files(config, &mut toolset)?;
        self.load_runtime_overrides(&mut toolset, env::vars_safe().collect())?;
        Ok(toolset)
    }

    /// A shim passes the task's tools to `mise x` as its args, so an arg equal to one of
    /// them is still the task's. An arg that names another version replaces the task's.
    fn add_enclosing_task_tools(&mut self, tools: Vec<ToolArg>) {
        let (same, added): (Vec<_>, Vec<_>) = tools
            .into_iter()
            .filter(|tool| {
                self.args.contains(tool) || !self.args.iter().any(|arg| arg.ba == tool.ba)
            })
            .partition(|tool| self.args.contains(tool));
        self.args.extend(added.iter().cloned());
        self.inherited_task_tools = same.into_iter().chain(added).collect();
    }

    pub async fn build(mut self, config: &Arc<Config>) -> Result<Toolset> {
        let mut toolset = Toolset {
            ..Default::default()
        };
        let runtime_env: EnvMap = env::vars_safe().collect();
        toolset.project_tools_only = self.only_project_tools(config);
        if self.enclosing_task_tools && toolset.project_tools_only {
            self.add_enclosing_task_tools(crate::shims::task_tool_args_from_env()?);
        }
        measure!("toolset_builder::build::load_config_files", {
            self.load_config_files(config, &mut toolset)?;
        });
        self.load_runtime_overrides(&mut toolset, runtime_env.clone())?;
        measure!("toolset_builder::build::resolve", {
            let result = toolset
                .resolve_with_progress(config, &self.resolve_options, self.resolution_progress)
                .await;
            if let Err(err) = result {
                if Error::is_argument_err(&err) || Error::is_required_channel_resolution_err(&err) {
                    return Err(err);
                }
                warn!("failed to resolve toolset: {err}");
            } else if self.warn_overridden_lockfiles && self.resolve_options.use_locked_version {
                self.warn_overridden_lockfiles(config, &toolset);
            }
        });
        self.apply_postinstall_install_path(&mut toolset, &runtime_env)?;

        time!("toolset::builder::build");
        Ok(toolset)
    }

    fn only_project_tools(&self, config: &Config) -> bool {
        if self.scope != ConfigScope::All {
            return false;
        }
        match self.project_tools_only {
            ProjectToolsOnly::Off => false,
            ProjectToolsOnly::Inherit => env::var_os(PROJECT_TOOLS_ONLY_ENV).is_some(),
            // highest precedence first
            ProjectToolsOnly::FromConfig => self
                .config_files
                .as_ref()
                .unwrap_or(&config.config_files)
                .values()
                .filter(|cf| !config::is_global_config(cf.get_path()))
                .find_map(|cf| cf.task_config().project_tools_only)
                .unwrap_or(false),
        }
    }

    fn load_config_files(&self, config: &Arc<Config>, ts: &mut Toolset) -> jdx_err::Result<()> {
        let config_files = self.config_files.as_ref().unwrap_or(&config.config_files);

        // highest priority first, so only the requests that take effect count
        let mut effective = EffectiveToolRequests::default();
        let mut per_file = Vec::with_capacity(config_files.len());
        let mut renderable = self.skip_unrenderable.then(RenderableTools::default);
        for cf in config_files.values() {
            let is_global = config::is_global_config(cf.get_path());
            if ts.project_tools_only && is_global {
                continue;
            }
            match self.scope {
                ConfigScope::GlobalOnly if !is_global => continue,
                ConfigScope::LocalOnly if is_global => continue,
                ConfigScope::SystemOnly if !config::is_system_config(cf.get_path()) => continue,
                _ => {}
            }
            if effective.is_full() {
                effective.skip(cf.get_path());
                continue;
            }
            let mut cf_ts = match &mut renderable {
                Some(renderable) => renderable.requests_of(cf.as_ref()).into(),
                None => cf.to_toolset()?,
            };
            effective.add(cf.get_path(), &mut cf_ts.versions, |tvl| tvl.requests.len());
            per_file.push(cf_ts);
        }
        for cf_ts in per_file.into_iter().rev() {
            ts.merge(cf_ts);
        }
        let scoped_files = config_files
            .iter()
            .filter(|(_, cf)| match self.scope {
                ConfigScope::All => {
                    !ts.project_tools_only || !config::is_global_config(cf.get_path())
                }
                ConfigScope::LocalOnly => !config::is_global_config(cf.get_path()),
                ConfigScope::GlobalOnly => config::is_global_config(cf.get_path()),
                ConfigScope::SystemOnly => config::is_system_config(cf.get_path()),
            })
            .map(|(path, cf)| (path.clone(), cf.clone()))
            .collect();
        let scoped_daemons;
        let owner = self
            .daemons_config
            .as_ref()
            .or(self.config_files.is_none().then_some(config));
        let daemons = if let Some(owner) = owner
            && matches!(self.scope, ConfigScope::All)
            && !ts.project_tools_only
        {
            owner.daemons()?
        } else {
            // A restricted task that uses another project's daemons takes the ones that
            // project declares, not those of its global config.
            let (files, all_files) = match &self.daemons_config {
                Some(view) if ts.project_tools_only => (
                    view.config_files
                        .iter()
                        .filter(|(_, cf)| !config::is_global_config(cf.get_path()))
                        .map(|(path, cf)| (path.clone(), cf.clone()))
                        .collect(),
                    &view.config_files,
                ),
                _ => (scoped_files, &config.config_files),
            };
            scoped_daemons = crate::daemons::glue::load_among_excluding(
                &files,
                all_files,
                &self.left_out_daemons,
            )?;
            &scoped_daemons
        };
        if !daemons.daemons.values().any(|daemon| daemon.tool.is_some()) {
            return Ok(());
        }
        let mut requests = crate::toolset::ToolRequestSet::new();
        for versions in ts.versions.values() {
            for request in &versions.requests {
                requests.add_version(request.clone(), request.source());
            }
        }
        daemons.add_tool_requests(&mut requests)?;
        ts.merge(requests.into_toolset());
        Ok(())
    }

    fn load_runtime_overrides(&self, ts: &mut Toolset, env: EnvMap) -> jdx_err::Result<()> {
        measure!("toolset_builder::build::load_runtime_env", {
            self.load_runtime_env(ts, env)?;
        });
        measure!("toolset_builder::build::load_runtime_args", {
            self.load_runtime_args(ts)?;
        });
        Ok(())
    }

    fn load_runtime_env(&self, ts: &mut Toolset, env: EnvMap) -> jdx_err::Result<()> {
        if self.scope == ConfigScope::LocalOnly || self.skip_runtime_env {
            // LocalOnly excludes env-based tool versions (MISE_*_VERSION).
            return Ok(());
        }
        let postinstall = postinstall_tool_request(&env)?.map(|(mut request, source)| {
            if let Some(config_options) = ts
                .versions
                .get(request.ba())
                .and_then(|tvl| configured_options_for_runtime_request(&tvl.requests, &request))
            {
                request.apply_config_options(config_options);
            }
            (request, source)
        });
        for (k, v) in env {
            if let Some(tool_name) = tool_from_env_var_name(&k) {
                let ba: Arc<BackendArg> = Arc::new(tool_name.as_str().into());
                // The variable picks a version of a declared tool; it declares none.
                if ts.project_tools_only
                    && !ts.versions.contains_key(&ba)
                    && !self.args.iter().any(|arg| arg.ba == ba)
                {
                    continue;
                }
                let source = ToolSource::Environment(k, v.clone());
                let mut env_ts = Toolset::new(source.clone());
                for v in v.split_whitespace() {
                    let mut tvr = ToolRequest::new(ba.clone(), v, source.clone())?;
                    // Match CLI version overrides: keep matching configured tool options.
                    if let Some(options) = ts
                        .versions
                        .get(&ba)
                        .and_then(|tvl| configured_options_for_runtime_request(&tvl.requests, &tvr))
                    {
                        tvr.apply_config_options(options);
                    }
                    env_ts.add_version(tvr);
                }
                Self::merge_runtime_env(ts, env_ts);
            }
        }
        if let Some((request, source)) = postinstall {
            let mut postinstall_ts = Toolset::new(source);
            postinstall_ts.add_version(request);
            Self::merge_runtime_env(ts, postinstall_ts);
        }
        Ok(())
    }

    fn merge_runtime_env(ts: &mut Toolset, incoming: Toolset) {
        for ba in incoming.versions.keys() {
            if let Some(declared) = ts.versions.get(ba) {
                ts.pre_env_requests
                    .entry(ba.clone())
                    .or_insert_with(|| declared.requests.clone());
            }
        }
        ts.merge(incoming);
    }

    /// A postinstall hook may invoke mise again before its outer installation
    /// has finished. Preserve the outer tool's exact destination so that
    /// nested invocation uses it rather than resolving a second install path.
    fn apply_postinstall_install_path(&self, ts: &mut Toolset, env: &EnvMap) -> Result<()> {
        if self.scope == ConfigScope::LocalOnly {
            return Ok(());
        }
        let Some((request, _)) = postinstall_tool_request(env)? else {
            return Ok(());
        };
        let Some(path) = env.get("MISE_TOOL_INSTALL_PATH") else {
            return Ok(());
        };
        let Some(tvl) = ts.versions.get_mut(request.ba()) else {
            return Ok(());
        };
        for tv in &mut tvl.versions {
            if tv.version == request.version() {
                tv.install_path = Some(path.into());
                tv.install_path_is_exact = true;
            }
        }
        Ok(())
    }

    fn warn_overridden_lockfiles(&self, config: &Config, ts: &Toolset) {
        let config_files = self.config_files.as_ref().unwrap_or(&config.config_files);
        for arg in &self.args {
            let Some(tvl) = ts.versions.get(&arg.ba) else {
                continue;
            };
            for effective in &tvl.requests {
                let Some(owner) = effective.lockfile_source() else {
                    continue;
                };
                let Some(path) = owner.path() else {
                    continue;
                };
                // Toolset resolution can warn about a failed list and still return Ok.
                let Some(resolved) = tvl.versions.iter().find(|version| {
                    version.request.version() == effective.version()
                        && version.request.options() == effective.options()
                }) else {
                    continue;
                };
                if resolved.resolved_from_lockfile() {
                    continue;
                }
                for cf in config_files
                    .values()
                    .skip_while(|cf| cf.get_path() != path)
                    .skip(1)
                {
                    let has_match = (|| -> Result<bool> {
                        let configured = cf.to_tool_request_set()?;
                        let Some(requests) = configured.tools.get(&arg.ba) else {
                            return Ok(false);
                        };
                        let mut request = match &arg.tvr {
                            Some(request) => request.clone(),
                            None => ToolRequest::new(
                                arg.ba.clone(),
                                &effective.version(),
                                ToolSource::Argument,
                            )?,
                        };
                        if let Some(options) =
                            configured_options_for_runtime_request(requests, &request)
                        {
                            request.apply_config_options(options);
                        }
                        request.set_lockfile_scope(LockfileScope::Source(cf.source()));
                        match request.lockfile_resolve(config) {
                            Ok(pin) => Ok(pin.is_some()),
                            Err(err)
                                if err
                                    .downcast_ref::<crate::lockfile::AmbiguousRequestBinding>()
                                    .is_some() =>
                            {
                                Ok(true)
                            }
                            Err(err) => Err(err),
                        }
                    })();
                    match has_match {
                        Ok(true) => warn!(
                            "Ignoring lockfile pins for {} from {} because {} overrides that tool and has no matching lock entry",
                            effective,
                            cf.source(),
                            owner
                        ),
                        Ok(false) => {}
                        Err(err) => debug!(
                            "could not inspect overridden lockfile pins for {} from {}: {err:#}",
                            effective,
                            cf.source()
                        ),
                    }
                }
            }
        }
    }

    fn load_runtime_args(&self, ts: &mut Toolset) -> jdx_err::Result<()> {
        for (_, args) in self.args.iter().into_group_map_by(|arg| arg.ba.clone()) {
            let mut arg_ts = Toolset::new(ToolSource::Argument);
            let configured = ts
                .versions
                .get(&args[0].ba)
                .map(|tvl| tvl.requests.clone())
                .unwrap_or_default();
            let apply_arg_options = |mut tvr: ToolRequest, arg: &ToolArg| {
                tvr.reapply_alias_options();
                if let Some(config_options) = configured_options_for_runtime_request(
                    ts.pre_env_requests.get(&arg.ba).unwrap_or(&configured),
                    &tvr,
                ) {
                    tvr.apply_config_options(config_options);
                }
                if self.resolve_options.use_locked_version {
                    let scope = match configured.iter().find(|request| request.is_os_supported()) {
                        // A task declares its own tools, so a pin may live in the
                        // task's lockfile even when another config lists the same
                        // tool at a different version; reading only that config's
                        // lockfile would not find it. `mise x tool@1` is not declared
                        // by anything and keeps the owner scope below.
                        _ if self.args_are_task_tools
                            || self.inherited_task_tools.contains(arg) =>
                        {
                            match &self.task_tools_lockfile_owner {
                                Some((owner, tools)) if tools.contains(arg) => {
                                    LockfileScope::Source(owner.clone())
                                }
                                _ => LockfileScope::Default,
                            }
                        }
                        Some(configured) if configured.source().path().is_some() => {
                            LockfileScope::Source(configured.source().clone())
                        }
                        // Environment overrides retain their existing lookup policy.
                        Some(_) => LockfileScope::Default,
                        None => LockfileScope::NoOwner,
                    };
                    tvr.set_lockfile_scope(scope);
                }
                tvr
            };
            for arg in args {
                if let Some(tvr) = &arg.tvr {
                    let tvr = apply_arg_options(tvr.clone(), arg);
                    arg_ts.add_version(tvr);
                } else if self.default_to_latest {
                    // this logic is required for `mise x` because with that specific command mise
                    // should default to installing the "latest" version if no version is specified
                    // in mise.toml

                    // determine if we already have some active version in config
                    let current_active = ts
                        .list_current_requests()
                        .into_iter()
                        .filter(|tvr| tvr.is_os_supported())
                        .find(|tvr| tvr.ba() == &arg.ba);

                    if let Some(current_active) = current_active {
                        // active version, so don't set "latest"
                        let tvr = ToolRequest::new(
                            arg.ba.clone(),
                            &current_active.version(),
                            ToolSource::Argument,
                        )?;
                        let tvr = apply_arg_options(tvr, arg);
                        arg_ts.add_version(tvr);
                    } else {
                        // no active version, so use "latest"
                        let tvr = ToolRequest::new(arg.ba.clone(), "latest", ToolSource::Argument)?;
                        let tvr = apply_arg_options(tvr, arg);
                        arg_ts.add_version(tvr);
                    }
                }
            }
            ts.merge(arg_ts);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::toolset::{ToolVersion, parse_tool_options};

    #[test]
    fn postinstall_runtime_uses_the_outer_install_path() {
        let ba = Arc::new(BackendArg::from("dummy"));
        let request = ToolRequest::new(ba.clone(), "2.0.0", ToolSource::Unknown).unwrap();
        let mut ts = Toolset::new(ToolSource::Unknown);
        ts.add_version(request.clone());
        ts.versions
            .get_mut(&ba)
            .unwrap()
            .versions
            .push(ToolVersion::new(request, "2.0.0".into()));
        let env = EnvMap::from_iter([
            ("MISE_TOOL_INSTALL_PATH".into(), "/tmp/dummy".into()),
            ("MISE_TOOL_NAME".into(), "dummy".into()),
            (env::MISE_TOOL_VERSION_ENV_VAR.into(), "2.0.0".into()),
        ]);

        ToolsetBuilder::new()
            .apply_postinstall_install_path(&mut ts, &env)
            .unwrap();

        let tv = &ts.versions.get(&ba).unwrap().versions[0];
        assert_eq!(tv.install_path(), Path::new("/tmp/dummy"));
        assert!(tv.install_path_is_exact);
    }

    #[tokio::test]
    async fn test_postinstall_request_preserves_configured_options() {
        crate::toolset::install_state::init().await.unwrap();
        let ba = Arc::new(BackendArg::from("dummy"));
        let configured = ToolRequest::new_with_options(
            ba.clone(),
            "1.0.0",
            parse_tool_options(r#"selected="configured""#),
            ToolSource::Unknown,
        )
        .unwrap();
        let mut ts = Toolset::new(ToolSource::Unknown);
        ts.add_version(configured);
        let env = EnvMap::from_iter([
            ("MISE_TOOL_INSTALL_PATH".into(), "/tmp/dummy".into()),
            ("MISE_TOOL_NAME".into(), "dummy".into()),
            (env::MISE_TOOL_VERSION_ENV_VAR.into(), "2.0.0".into()),
        ]);

        ToolsetBuilder::new()
            .load_runtime_env(&mut ts, env)
            .unwrap();

        let request = &ts.versions.get(&ba).unwrap().requests[0];
        assert_eq!(request.version(), "2.0.0");
        assert_eq!(request.options().get("selected"), Some("configured"));
    }

    #[tokio::test]
    async fn runtime_args_use_platform_supported_version_and_lockfile_owner() {
        crate::toolset::install_state::init().await.unwrap();
        let ba = Arc::new(BackendArg::from("dummy"));
        let inactive_os = match crate::platform::OS.as_str() {
            "linux" => "macos",
            _ => "linux",
        };
        let mut inactive_options = parse_tool_options(r#"selected="inactive""#);
        inactive_options.core.os = Some(vec![inactive_os.to_string()]);
        let active_source = ToolSource::MiseTomlDaemon("/project/mise.toml".into());
        let inactive = ToolRequest::new_with_options(
            ba.clone(),
            "1.0.0",
            inactive_options,
            ToolSource::MiseToml("/project/child/mise.toml".into()),
        )
        .unwrap();
        let active = ToolRequest::new_with_options(
            ba.clone(),
            "2.0.0",
            parse_tool_options(r#"selected="active""#),
            active_source.clone(),
        )
        .unwrap();
        for argument in ["dummy", "dummy@2.0.0"] {
            for include_active in [true, false] {
                let mut toolset = Toolset::new(ToolSource::Unknown);
                toolset.add_version(inactive.clone());
                if include_active {
                    toolset.add_version(active.clone());
                }
                ToolsetBuilder::new()
                    .with_args(&[argument.parse().unwrap()])
                    .with_default_to_latest(true)
                    .load_runtime_overrides(&mut toolset, EnvMap::new())
                    .unwrap();

                let requests = &toolset.versions.get(&ba).unwrap().requests;
                assert_eq!(requests.len(), 1);
                if include_active {
                    assert_eq!(requests[0].version(), "2.0.0");
                    assert_eq!(requests[0].options().get("selected"), Some("active"));
                    assert_eq!(requests[0].lockfile_source(), Some(&active_source));
                } else {
                    assert_eq!(requests[0].lockfile_source(), None);
                    assert_eq!(requests[0].options().get("selected"), None);
                }
            }
        }
    }

    #[tokio::test]
    async fn test_runtime_arg_preserves_request_options_with_matching_config() {
        crate::toolset::install_state::init().await.unwrap();
        let ba = Arc::new(BackendArg::from("dummy"));
        let configured = ToolRequest::new_with_options(
            ba.clone(),
            "1.0.0",
            parse_tool_options(r#"selected="config""#),
            ToolSource::Unknown,
        )
        .unwrap();
        let mut toolset = Toolset::new(ToolSource::Unknown);
        toolset.add_version(configured);

        let mut arg = "dummy[inline_only=inline]@1.0.0"
            .parse::<ToolArg>()
            .unwrap();
        arg.tvr = Some(
            ToolRequest::new_with_options(
                arg.ba.clone(),
                "1.0.0",
                parse_tool_options(r#"request_only="request""#),
                ToolSource::Argument,
            )
            .unwrap(),
        );
        ToolsetBuilder::new()
            .with_args(&[arg])
            .load_runtime_overrides(&mut toolset, EnvMap::new())
            .unwrap();

        let requests = &toolset.versions.get(&ba).unwrap().requests;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].options().get("selected"), Some("config"));
        assert_eq!(requests[0].options().get("request_only"), Some("request"));
        assert_eq!(requests[0].options().get("inline_only"), Some("inline"));
    }

    #[tokio::test]
    async fn runtime_args_keep_provenance_and_scope_lockfile_reads() {
        crate::toolset::install_state::init().await.unwrap();
        let source = ToolSource::MiseToml("/project/mise.toml".into());
        for (argument, expected_version) in [("dummy@2", "2"), ("dummy", "latest")] {
            for use_locked_version in [true, false] {
                let ba = Arc::new(BackendArg::from("dummy"));
                let mut ts = Toolset::new(source.clone());
                ts.add_version(ToolRequest::new(ba.clone(), "latest", source.clone()).unwrap());
                ToolsetBuilder::new()
                    .with_args(&[argument.parse().unwrap()])
                    .with_default_to_latest(true)
                    .with_resolve_options(ResolveOptions {
                        use_locked_version,
                        ..Default::default()
                    })
                    .load_runtime_overrides(&mut ts, EnvMap::new())
                    .unwrap();
                let tvl = ts.versions.get(&ba).unwrap();
                assert_eq!(tvl.requests[0].version(), expected_version);
                assert_eq!(tvl.source, ToolSource::Argument);
                assert_eq!(tvl.requests[0].source(), &ToolSource::Argument);
                assert_eq!(
                    tvl.requests[0].lockfile_scope(),
                    &if use_locked_version {
                        LockfileScope::Source(source.clone())
                    } else {
                        LockfileScope::Default
                    }
                );
            }
        }
    }

    #[tokio::test]
    async fn runtime_args_without_config_do_not_borrow_stale_pins() {
        crate::toolset::install_state::init().await.unwrap();
        let ba = Arc::new(BackendArg::from("dummy"));
        let direct = ToolRequest::new(ba.clone(), "1", ToolSource::Argument).unwrap();
        assert_eq!(direct.lockfile_scope(), &LockfileScope::Default);

        let mut ts = Toolset::default();
        ToolsetBuilder::new()
            .with_args(&["dummy@1".parse().unwrap()])
            .load_runtime_overrides(&mut ts, EnvMap::new())
            .unwrap();
        let request = &ts.versions[&ba].requests[0];
        assert_eq!(request.source(), &ToolSource::Argument);
        assert_eq!(request.lockfile_source(), None);

        // A task's own tools are pinned by the lockfile even when no config lists them.
        let mut ts = Toolset::default();
        ToolsetBuilder::new()
            .with_args(&["dummy@1".parse().unwrap()])
            .with_task_tool_args()
            .load_runtime_overrides(&mut ts, EnvMap::new())
            .unwrap();
        assert_eq!(
            ts.versions[&ba].requests[0].lockfile_source(),
            Some(&ToolSource::Argument)
        );

        // ...and when another config lists the same tool at another version.
        let parent = ToolSource::MiseToml("/parent/mise.toml".into());
        let mut ts = Toolset::new(parent.clone());
        ts.add_version(ToolRequest::new(ba.clone(), "2", parent.clone()).unwrap());
        ToolsetBuilder::new()
            .with_args(&["dummy@1".parse().unwrap()])
            .with_task_tool_args()
            .load_runtime_overrides(&mut ts, EnvMap::new())
            .unwrap();
        let task_request = ts.versions[&ba]
            .requests
            .iter()
            .find(|request| request.version() == "1")
            .unwrap();
        assert_eq!(task_request.lockfile_scope(), &LockfileScope::Default);

        // A monorepo task reads the lockfile of the config that declares it.
        let owner = ToolSource::MiseToml("/sub/mise.toml".into());
        let mut ts = Toolset::default();
        ToolsetBuilder::new()
            .with_args(&["dummy@1".parse().unwrap()])
            .with_task_tool_args()
            .with_task_tool_lockfile_owner(owner.clone(), &["dummy@1".parse().unwrap()])
            .load_runtime_overrides(&mut ts, EnvMap::new())
            .unwrap();
        assert_eq!(ts.versions[&ba].requests[0].lockfile_source(), Some(&owner));

        // ...nor does a `--tool` argument for a tool the task declares at another version.
        let mut ts = Toolset::default();
        ToolsetBuilder::new()
            .with_args(&["dummy@1".parse().unwrap(), "dummy@3".parse().unwrap()])
            .with_task_tool_args()
            .with_task_tool_lockfile_owner(owner.clone(), &["dummy@1".parse().unwrap()])
            .load_runtime_overrides(&mut ts, EnvMap::new())
            .unwrap();
        let sources = |version: &str| {
            ts.versions[&ba]
                .requests
                .iter()
                .find(|request| request.version() == version)
                .unwrap()
                .lockfile_source()
                .cloned()
        };
        assert_eq!(sources("1"), Some(owner.clone()));
        assert_eq!(sources("3"), Some(ToolSource::Argument));

        // ...but a `--tool` argument that the task does not declare does not.
        let mut ts = Toolset::default();
        ToolsetBuilder::new()
            .with_args(&["dummy@1".parse().unwrap()])
            .with_task_tool_args()
            .with_task_tool_lockfile_owner(owner, &[])
            .load_runtime_overrides(&mut ts, EnvMap::new())
            .unwrap();
        assert_eq!(
            ts.versions[&ba].requests[0].lockfile_source(),
            Some(&ToolSource::Argument)
        );

        // A tool inherited from the enclosing task keeps the task's lookup when the
        // command also names a tool of its own.
        let mut ts = Toolset::default();
        let mut builder = ToolsetBuilder::new().with_args(&["other@1".parse().unwrap()]);
        builder.add_enclosing_task_tools(vec!["dummy@1".parse().unwrap()]);
        builder
            .load_runtime_overrides(&mut ts, EnvMap::new())
            .unwrap();
        assert_eq!(
            ts.versions[&ba].requests[0].lockfile_scope(),
            &LockfileScope::Default
        );

        // A shim names the task's tools itself; they are still the task's.
        let task_tool: ToolArg = "dummy@1".parse().unwrap();
        let mut builder = ToolsetBuilder::new().with_args(std::slice::from_ref(&task_tool));
        builder.add_enclosing_task_tools(vec![task_tool.clone()]);
        assert_eq!(builder.args, vec![task_tool.clone()]);
        assert_eq!(builder.inherited_task_tools, vec![task_tool.clone()]);

        // ...but another version of one is the command's own.
        let mut builder = ToolsetBuilder::new().with_args(&["dummy@3".parse().unwrap()]);
        builder.add_enclosing_task_tools(vec![task_tool]);
        assert_eq!(builder.args.len(), 1);
        assert!(builder.inherited_task_tools.is_empty());

        let source = ToolSource::Environment("MISE_DUMMY_VERSION".into(), "2".into());
        let mut ts = Toolset::new(source.clone());
        ts.add_version(ToolRequest::new(ba.clone(), "2", source).unwrap());
        ToolsetBuilder::new()
            .with_args(&["dummy@1".parse().unwrap()])
            .load_runtime_overrides(&mut ts, EnvMap::new())
            .unwrap();
        assert_eq!(
            ts.versions[&ba].requests[0].lockfile_scope(),
            &LockfileScope::Default
        );
    }
}
