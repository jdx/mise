use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use jdx_err::{Result, bail};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::cmd::CmdLineRunner;
use crate::config::config_file::ConfigFile;
use crate::config::{Config, Settings, SettingsExt};
use crate::errors::ProcessError;
use crate::task::monorepo_scope;
use crate::toolset::Toolset;
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::ui::progress_report::SingleReport;
use crate::ui::style;

type StepOutput = (DepsStepResult, Vec<PathBuf>);
type JobOutput = Result<(String, DepsStepResult, Vec<PathBuf>), (String, jdx_err::Report)>;

#[derive(Debug)]
struct ScopedDepsProvider {
    inner: Box<dyn DepsProvider>,
    id: String,
    depends: Vec<String>,
    scope: String,
    scoped_ids: HashSet<String>,
    fallback_ids: HashSet<String>,
    qualified_fallback_ids: HashMap<String, String>,
}

impl ScopedDepsProvider {
    fn new(
        inner: Box<dyn DepsProvider>,
        id: String,
        scope: &str,
        scoped_ids: &HashSet<String>,
        fallback_ids: &HashSet<String>,
        qualified_fallback_ids: &HashMap<String, String>,
    ) -> Self {
        let depends = inner
            .depends()
            .into_iter()
            .map(|dep| {
                if dep.starts_with("//") {
                    if scoped_ids.contains(&dep) {
                        dep
                    } else if let Some(fallback_id) = qualified_fallback_ids.get(&dep) {
                        fallback_id.clone()
                    } else {
                        dep
                    }
                } else {
                    let scoped_dep = format!("{scope}:{dep}");
                    if scoped_ids.contains(&scoped_dep) || !fallback_ids.contains(&dep) {
                        scoped_dep
                    } else {
                        dep
                    }
                }
            })
            .collect();
        Self {
            inner,
            id,
            depends,
            scope: scope.to_string(),
            scoped_ids: scoped_ids.clone(),
            fallback_ids: fallback_ids.clone(),
            qualified_fallback_ids: qualified_fallback_ids.clone(),
        }
    }
}

impl DepsProvider for ScopedDepsProvider {
    fn base(&self) -> &super::providers::ProviderBase {
        self.inner.base()
    }

    fn rendered(&self, effective_env: &BTreeMap<String, String>) -> Result<Box<dyn DepsProvider>> {
        Ok(Box::new(Self::new(
            self.inner.rendered(effective_env)?,
            self.id.clone(),
            &self.scope,
            &self.scoped_ids,
            &self.fallback_ids,
            &self.qualified_fallback_ids,
        )))
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn sources(&self) -> Vec<PathBuf> {
        self.inner.sources()
    }

    fn outputs(&self) -> Vec<PathBuf> {
        self.inner.outputs()
    }

    fn optional_outputs(&self) -> Vec<PathBuf> {
        self.inner.optional_outputs()
    }

    fn runtimes(&self) -> Vec<&'static str> {
        self.inner.runtimes()
    }

    fn install_command(&self) -> Result<super::DepsCommand> {
        self.inner.install_command()
    }

    fn applicability(&self) -> super::DepsProviderApplicability {
        self.inner.applicability()
    }

    fn is_auto(&self) -> bool {
        self.inner.is_auto()
    }

    fn depends(&self) -> Vec<String> {
        self.depends.clone()
    }

    fn add_command(&self, packages: &[&str], dev: bool) -> Result<super::DepsCommand> {
        self.inner.add_command(packages, dev)
    }

    fn remove_command(&self, packages: &[&str]) -> Result<super::DepsCommand> {
        self.inner.remove_command(packages)
    }
}

use super::DepsProviderApplicability::Applicable;
use super::deps_ordering::DepsOrdering;
use super::providers::{
    AubeDepsProvider, BunDepsProvider, BundlerDepsProvider, ComposerDepsProvider,
    CustomDepsProvider, DartDepsProvider, DenoDepsProvider, GitSubmoduleDepsProvider,
    GoDepsProvider, NpmDepsProvider, PipDepsProvider, PnpmDepsProvider, PoetryDepsProvider,
    UvDepsProvider, YarnDepsProvider,
};
use super::rule::BUILTIN_PROVIDERS;
use super::runtimes;
use super::state::{self, DepsState};
use super::{DepsProvider, DepsProviderApplicability, FreshnessResult};

/// Options for running deps steps
#[derive(Debug, Default)]
pub struct DepsOptions {
    /// Only check if deps install is needed, don't run commands
    pub dry_run: bool,
    /// Force run all deps steps even if outputs are fresh
    pub force: bool,
    /// Run specific deps rule(s) only
    pub only: Option<Vec<String>>,
    /// Skip specific deps rule(s)
    pub skip: Vec<String>,
    /// Environment variables to pass to deps commands (e.g., toolset PATH)
    pub env: BTreeMap<String, String>,
    /// Environment variables explicitly removed by config directives
    pub env_remove: BTreeSet<String>,
    /// If true, only run providers with auto=true
    pub auto_only: bool,
    /// Set once any `skip_if` is run, so a caller can tell even when the run fails
    pub asked_skip_if: Arc<AtomicBool>,
}

/// Result of a deps step
#[derive(Debug)]
pub enum DepsStepResult {
    /// Step ran successfully
    Ran(String),
    /// Step would have run (dry-run mode), with reason why it's stale
    WouldRun(String, String),
    /// Step was skipped because outputs are fresh
    Fresh(String),
    /// Step was skipped by user request
    Skipped(String),
    /// Step failed
    Failed(String),
}

/// Result of running all deps steps
#[derive(Debug)]
pub struct DepsResult {
    pub steps: Vec<DepsStepResult>,
}

/// A deps job ready to be executed
struct DepsJob {
    id: String,
    cmd: super::DepsCommand,
    command_hash: String,
    runtimes: BTreeMap<String, String>,
    outputs: Vec<PathBuf>,
    depends: Vec<String>,
    timeout: Option<std::time::Duration>,
    /// A `skip_if` check still to be asked, once the providers this one depends
    /// on have run.
    check: Option<SkipIf>,
}

/// A provider's `skip_if` command, ready to run
struct SkipIf {
    command: String,
    cmd: super::DepsCommand,
}

impl DepsResult {
    /// Returns true if any steps ran or would have run
    pub fn had_work(&self) -> bool {
        self.steps
            .iter()
            .any(|s| matches!(s, DepsStepResult::Ran(_) | DepsStepResult::WouldRun(_, _)))
    }
}

/// A provider rendered for one environment, under its own id
pub(crate) struct RenderedProvider<'a> {
    id: &'a str,
    rendered: Box<dyn DepsProvider>,
}

/// Engine that discovers and runs deps providers
pub struct DepsEngine {
    providers: Vec<Box<dyn DepsProvider>>,
}

impl DepsEngine {
    /// Create a new DepsEngine, discovering all configured providers.
    pub fn new(config: &Config) -> Result<Self> {
        let providers = Self::discover_providers(config)?;
        // Inactive-only config is diagnostic state and cannot run.
        if providers
            .iter()
            .any(|provider| matches!(provider.applicability(), Applicable))
        {
            Settings::get().ensure_experimental(mise_config::experimental::DEPS.what)?;
        }
        Ok(Self { providers })
    }

    /// Create an engine containing providers from every explicit monorepo config root.
    ///
    /// Provider IDs are qualified with their config root (for example,
    /// `//apps/api:uv`) so the same provider name can be used in multiple roots.
    pub fn new_monorepo(
        config: &Config,
        config_files: impl IntoIterator<Item = Arc<dyn ConfigFile>>,
    ) -> Result<Self> {
        Self::new_monorepo_with_fallback(config, config_files, &HashSet::new(), &HashMap::new())
    }

    fn new_monorepo_with_fallback(
        config: &Config,
        config_files: impl IntoIterator<Item = Arc<dyn ConfigFile>>,
        fallback_ids: &HashSet<String>,
        qualified_fallback_ids: &HashMap<String, String>,
    ) -> Result<Self> {
        let monorepo_root = config
            .monorepo_root()
            .ok_or_else(|| jdx_err::err!("no config file in scope sets monorepo_root = true"))?;
        let mut scoped_providers: Vec<(Box<dyn DepsProvider>, String, String)> = vec![];
        let mut provider_indices: HashMap<String, usize> = HashMap::new();
        let config_files: Vec<_> = config_files
            .into_iter()
            .map(|cf| {
                let deps_config = cf.deps_config()?;
                Ok((cf, deps_config))
            })
            .collect::<Result<_>>()?;
        let mut disabled_by_root: HashMap<PathBuf, HashSet<String>> = HashMap::new();

        // Layered config files share one provider namespace at each config root.
        // Collect disables first so their behavior does not depend on file order.
        for (cf, deps_config) in &config_files {
            let Some(config_project_root) = cf.project_root() else {
                continue;
            };
            if !config_project_root.starts_with(&monorepo_root) {
                continue;
            }
            if let Some(deps_config) = deps_config {
                disabled_by_root
                    .entry(cf.config_root())
                    .or_default()
                    .extend(deps_config.disable.iter().cloned());
            }
        }

        for (cf, deps_config) in config_files {
            let Some(config_project_root) = cf.project_root() else {
                continue;
            };
            if !config_project_root.starts_with(&monorepo_root) {
                continue;
            }
            let Some(deps_config) = deps_config else {
                continue;
            };

            let config_root = cf.config_root();
            let Some(scope) = monorepo_scope(&monorepo_root, &config_root) else {
                continue;
            };

            for (id, provider_config) in &deps_config.providers {
                if disabled_by_root
                    .get(&config_root)
                    .is_some_and(|disabled| disabled.contains(id))
                {
                    continue;
                }

                let scoped_id = format!("{scope}:{id}");
                if let Some(provider) =
                    Self::build_provider(id, &config_root, provider_config.clone())
                {
                    if let Some(index) = provider_indices.get(&scoped_id).copied() {
                        // Before inactive providers were retained, layered
                        // discovery selected the first applicable definition.
                        // Preserve that precedence while retaining the
                        // highest-precedence inactive definition only when no
                        // applicable definition exists.
                        if !matches!(scoped_providers[index].0.applicability(), Applicable)
                            && matches!(provider.applicability(), Applicable)
                        {
                            scoped_providers[index] = (provider, scoped_id, scope.clone());
                        }
                    } else {
                        provider_indices.insert(scoped_id.clone(), scoped_providers.len());
                        scoped_providers.push((provider, scoped_id, scope.clone()));
                    }
                }
            }
        }

        let applicable_ids = scoped_providers
            .iter()
            .filter(|(provider, _, _)| matches!(provider.applicability(), Applicable))
            .map(|(_, scoped_id, _)| scoped_id.clone())
            .collect();
        let providers: Vec<Box<dyn DepsProvider>> = scoped_providers
            .into_iter()
            .map(|(provider, scoped_id, scope)| {
                Box::new(ScopedDepsProvider::new(
                    provider,
                    scoped_id,
                    &scope,
                    &applicable_ids,
                    fallback_ids,
                    qualified_fallback_ids,
                )) as Box<dyn DepsProvider>
            })
            .collect();
        if providers
            .iter()
            .any(|provider| matches!(provider.applicability(), Applicable))
        {
            Settings::get().ensure_experimental(mise_config::experimental::DEPS.what)?;
        }
        Ok(Self { providers })
    }

    /// Create a monorepo engine for task execution while preserving providers
    /// from the current project plus global and system configuration.
    pub fn new_task_monorepo(
        config: &Config,
        config_files: impl IntoIterator<Item = Arc<dyn ConfigFile>>,
    ) -> Result<Self> {
        let mut providers = Self::discover_providers(config)?;
        let fallback_ids = providers
            .iter()
            .filter(|provider| matches!(provider.applicability(), Applicable))
            .map(|provider| provider.id().to_string())
            .collect();
        let monorepo_root = config
            .monorepo_root()
            .ok_or_else(|| jdx_err::err!("no config file in scope sets monorepo_root = true"))?;
        let qualified_fallback_ids = config
            .project_root
            .as_deref()
            .and_then(|project_root| {
                let scope = monorepo_scope(&monorepo_root, project_root)?;
                Some(
                    providers
                        .iter()
                        .filter(|provider| matches!(provider.applicability(), Applicable))
                        .filter(|provider| provider.base().project_root.as_path() == project_root)
                        .map(|provider| {
                            (
                                format!("{scope}:{}", provider.id()),
                                provider.id().to_string(),
                            )
                        })
                        .collect(),
                )
            })
            .unwrap_or_default();
        let mut engine = Self::new_monorepo_with_fallback(
            config,
            config_files,
            &fallback_ids,
            &qualified_fallback_ids,
        )?;
        providers.append(&mut engine.providers);
        if providers
            .iter()
            .any(|provider| matches!(provider.applicability(), Applicable))
        {
            Settings::get().ensure_experimental(mise_config::experimental::DEPS.what)?;
        }
        Ok(Self { providers })
    }

    /// Discover all configured deps providers for the current project.
    ///
    /// Each config file's deps providers are scoped to that config file's directory.
    /// For example, a `[deps.pnpm]` defined in the root `mise.toml` only applies when
    /// running from the root directory, not from subdirectories.
    fn discover_providers(config: &Config) -> Result<Vec<Box<dyn DepsProvider>>> {
        let project_root = config
            .project_root
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        let mut providers: Vec<Box<dyn DepsProvider>> = vec![];
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut disabled: Vec<String> = vec![];

        // Process each config file's deps config independently, using that
        // config file's directory as the project root for its providers.
        // Only include config files that belong to the current project root
        // (skip config files outside the current project root, e.g. from parent directories).
        for cf in config.config_files.values() {
            let Some(deps_config) = cf.deps_config()? else {
                continue;
            };

            // Skip config files from parent directories - deps providers
            // should only run from the directory where they are defined.
            // Global/system configs (project_root() == None) are always included.
            if let Some(cf_project_root) = cf.project_root()
                && cf_project_root != project_root
            {
                continue;
            }

            // Collect disable list scoped to this project root
            disabled.extend(deps_config.disable.iter().cloned());

            let config_root = cf.config_root();

            for (id, provider_config) in &deps_config.providers {
                // Skip duplicate provider IDs (first config file wins)
                if !seen_ids.insert(id.clone()) {
                    continue;
                }

                if let Some(provider) =
                    Self::build_provider(id, &config_root, provider_config.clone())
                {
                    providers.push(provider);
                }
            }
        }

        // Filter disabled providers
        providers.retain(|p| !disabled.iter().any(|i| i == p.id()));

        Ok(providers)
    }

    /// Build a provider from its ID, config root, and configuration
    pub(super) fn build_provider(
        id: &str,
        config_root: &Path,
        provider_config: super::rule::DepsProviderConfig,
    ) -> Option<Box<dyn DepsProvider>> {
        if BUILTIN_PROVIDERS.contains(&id) {
            match id {
                "npm" => Some(Box::new(NpmDepsProvider::new(config_root, provider_config))),
                "yarn" => Some(Box::new(YarnDepsProvider::new(
                    config_root,
                    provider_config,
                ))),
                "pnpm" => Some(Box::new(PnpmDepsProvider::new(
                    config_root,
                    provider_config,
                ))),
                "bun" => Some(Box::new(BunDepsProvider::new(config_root, provider_config))),
                "aube" => Some(Box::new(AubeDepsProvider::new(
                    config_root,
                    provider_config,
                ))),
                "deno" => Some(Box::new(DenoDepsProvider::new(
                    config_root,
                    provider_config,
                ))),
                "go" => Some(Box::new(GoDepsProvider::new(config_root, provider_config))),
                "pip" => Some(Box::new(PipDepsProvider::new(config_root, provider_config))),
                "poetry" => Some(Box::new(PoetryDepsProvider::new(
                    config_root,
                    provider_config,
                ))),
                "uv" => Some(Box::new(UvDepsProvider::new(config_root, provider_config))),
                "bundler" => Some(Box::new(BundlerDepsProvider::new(
                    config_root,
                    provider_config,
                ))),
                "composer" => Some(Box::new(ComposerDepsProvider::new(
                    config_root,
                    provider_config,
                ))),
                "dart" => Some(Box::new(DartDepsProvider::new(
                    "dart",
                    config_root,
                    provider_config,
                ))),
                "flutter" => Some(Box::new(DartDepsProvider::new(
                    "flutter",
                    config_root,
                    provider_config,
                ))),
                "git-submodule" => Some(Box::new(GitSubmoduleDepsProvider::new(
                    config_root,
                    provider_config,
                ))),
                _ => None,
            }
        } else {
            if provider_config.upgrade.is_some() && provider_config.run.is_none() {
                return None;
            }
            Some(Box::new(CustomDepsProvider::new(
                id.to_string(),
                provider_config,
                config_root,
            )))
        }
    }

    /// List all discovered providers, including inactive providers.
    pub fn list_providers(&self) -> Vec<&dyn DepsProvider> {
        self.providers.iter().map(|p| p.as_ref()).collect()
    }

    /// Dry runs and `--explain` install no tools, but a real run may before it
    /// asks `skip_if`. Call this when a preview asked one.
    pub async fn warn_if_skip_if_lacks_tools(&self, config: &Arc<Config>, ts: &Toolset) {
        if !ts.list_missing_versions(config).await.is_empty() {
            warn!(
                "some tools are not installed, so a skip_if check may answer differently once \
                 they are"
            );
        }
    }

    /// Find a specific provider by ID
    pub fn find_provider(&self, id: &str) -> Option<&dyn DepsProvider> {
        self.providers
            .iter()
            .find(|p| p.id() == id)
            .map(|p| p.as_ref())
    }

    /// Check freshness for a specific provider (public API for --explain). The
    /// caller renders it, once, for `effective_env`.
    pub async fn check_provider_freshness(
        &self,
        provider: &dyn DepsProvider,
        effective_env: &BTreeMap<String, String>,
        env_remove: &BTreeSet<String>,
    ) -> Result<FreshnessResult> {
        if provider.skip_if().is_some() {
            let check = Self::skip_if_command(provider)?;
            let timeout = provider.timeout();
            return Self::check_skip_if(provider.id(), &check, timeout, effective_env, env_remove)
                .await;
        }
        let cmd = provider.install_command()?;
        let command_hash = cmd.freshness_hash();
        let runtimes = runtimes::resolve(&provider.runtimes(), effective_env, &cmd);
        self.check_freshness(provider, &command_hash, &runtimes)
    }

    /// The provider's `skip_if` command, with the shell and directory of its `run`.
    fn skip_if_command(provider: &dyn DepsProvider) -> Result<SkipIf> {
        let base = provider.base();
        let command = provider.skip_if().unwrap_or_default();
        if command.trim().is_empty() {
            bail!(
                "deps provider '{}' skip_if must not be empty",
                provider.id()
            );
        }
        let cmd = super::DepsCommand::from_string(command, &base.project_root, &base.config)?;
        Ok(SkipIf {
            command: command.to_string(),
            cmd,
        })
    }

    /// Ask a `skip_if` command whether there is anything to do.
    ///
    /// Exit 0 is fresh and any other exit status is stale, like the condition of a shell
    /// `if`. A command that cannot start, times out, is interrupted or ends on a signal
    /// is an error: none of those says whether the work is already done. It runs with the
    /// environment and timeout of the provider's `run`, with no stdin and no output.
    async fn check_skip_if(
        id: &str,
        check: &SkipIf,
        timeout: Option<std::time::Duration>,
        effective_env: &BTreeMap<String, String>,
        env_remove: &BTreeSet<String>,
    ) -> Result<FreshnessResult> {
        // The null streams come last: `optimize_inline` resets stdio. `never_raw` keeps the
        // `raw` setting from handing the check mise's own terminal.
        let runner = Self::command_runner(&check.cmd, effective_env, env_remove, timeout)?
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .never_raw();
        let failed = || format!("deps provider '{id}' skip_if failed: {:?}", check.command);
        match runner.execute_async().await {
            Ok(()) => Ok(FreshnessResult::SkipIfMet),
            // A shell reports a child ended by Ctrl-C as 130; `run` must not follow.
            Err(err)
                if ProcessError::is_sigint(&err)
                    || ProcessError::get_exit_status(&err) == Some(130) =>
            {
                Err(err.wrap_err(format!("{} (interrupted)", failed())))
            }
            Err(err) if ProcessError::get_exit_status(&err).is_some() => Ok(
                FreshnessResult::Stale("skip_if condition not met".to_string()),
            ),
            Err(err) => Err(err.wrap_err(failed())),
        }
    }

    /// The auto-enabled providers [`Self::check_staleness`] checks, each
    /// rendered once for `effective_env`. A provider that fails to render is
    /// left out, as the check would skip it. Rendering can run a template's
    /// `exec`, so callers render once and pass the result to each step.
    pub(crate) fn render_auto_providers(
        &self,
        effective_env: &BTreeMap<String, String>,
    ) -> Vec<RenderedProvider<'_>> {
        self.providers
            .iter()
            .filter(|p| p.is_auto())
            .filter(|p| matches!(p.applicability(), Applicable))
            // Only a `skip_if` command can say whether its provider is stale, and the
            // prompt does not run one.
            .filter(|p| p.skip_if().is_none())
            .filter_map(|p| {
                let rendered = p.rendered(effective_env).ok()?;
                Some(RenderedProvider {
                    id: p.id(),
                    rendered,
                })
            })
            .collect()
    }

    /// The sources of `providers`: every source path, and the glob patterns
    /// among them.
    pub(crate) fn auto_sources(providers: &[RenderedProvider<'_>]) -> (Vec<PathBuf>, Vec<String>) {
        let mut sources = vec![];
        let mut globs = vec![];
        for provider in providers {
            sources.extend(provider.rendered.sources());
            globs.extend(provider.rendered.base().source_globs());
        }
        (sources, globs)
    }

    /// Check which of `providers` have stale outputs (without running)
    /// Returns the IDs and reasons of stale providers
    pub(crate) fn check_staleness<'a>(
        &self,
        providers: &[RenderedProvider<'a>],
        effective_env: &BTreeMap<String, String>,
    ) -> Vec<(&'a str, String)> {
        providers
            .iter()
            .filter_map(|provider| {
                let rendered = provider.rendered.as_ref();
                let result = rendered.install_command().and_then(|cmd| {
                    let command_hash = cmd.freshness_hash();
                    let runtimes = runtimes::resolve(&rendered.runtimes(), effective_env, &cmd);
                    self.check_freshness(rendered, &command_hash, &runtimes)
                });
                match result {
                    Ok(r) if !r.is_fresh() => Some((provider.id, r.reason().to_string())),
                    _ => None,
                }
            })
            .collect()
    }

    /// Reject explicitly selected providers that cannot run.
    pub fn validate_selection(&self, only: Option<&[String]>, skip: &[String]) -> Result<()> {
        Self::validate_provider_selection(&self.providers, only, skip)
    }

    fn validate_provider_selection(
        providers: &[Box<dyn DepsProvider>],
        only: Option<&[String]>,
        skip: &[String],
    ) -> Result<()> {
        let Some(only) = only else {
            return Ok(());
        };
        for id in only {
            if skip.contains(id) {
                continue;
            }
            let Some(provider) = providers.iter().find(|provider| provider.id() == id) else {
                continue;
            };
            if let DepsProviderApplicability::Inactive(reason) = provider.applicability() {
                bail!("provider '{}' is inactive: {reason}", provider.id());
            }
        }
        Ok(())
    }

    /// Run all stale deps steps, respecting dependency ordering
    pub async fn run(&self, opts: DepsOptions) -> Result<DepsResult> {
        let mut results = vec![];

        Self::validate_provider_selection(&self.providers, opts.only.as_deref(), &opts.skip)?;

        let is_selected = |provider: &dyn DepsProvider| {
            (!opts.auto_only || provider.is_auto())
                && !opts.skip.iter().any(|id| id == provider.id())
                && opts
                    .only
                    .as_ref()
                    .is_none_or(|only| only.iter().any(|id| id == provider.id()))
        };
        let inactive_ids: HashMap<String, String> = self
            .providers
            .iter()
            .filter(|provider| is_selected(provider.as_ref()))
            .filter_map(|provider| match provider.applicability() {
                Applicable => None,
                DepsProviderApplicability::Inactive(reason) => {
                    Some((provider.id().to_string(), reason))
                }
            })
            .collect();

        // Collect stale providers before applying dependency blocking so a
        // fresh provider remains satisfied even if one of its deps is inactive.
        let mut candidates: Vec<(DepsJob, String)> = vec![];
        // Track IDs of providers that are fresh/skipped (treated as already satisfied for deps)
        let mut satisfied_ids: HashSet<String> = HashSet::new();
        let mut providers: Vec<Box<dyn DepsProvider>> = vec![];

        for provider in &self.providers {
            let id = provider.id().to_string();

            // Check auto_only filter
            if opts.auto_only && !provider.is_auto() {
                trace!("deps step {} is not auto, skipping", id);
                results.push(DepsStepResult::Skipped(id.clone()));
                satisfied_ids.insert(id);
                continue;
            }

            // Check skip list
            if opts.skip.contains(&id) {
                results.push(DepsStepResult::Skipped(id.clone()));
                satisfied_ids.insert(id);
                continue;
            }

            // Check only list
            if let Some(ref only) = opts.only
                && !only.contains(&id)
            {
                results.push(DepsStepResult::Skipped(id.clone()));
                satisfied_ids.insert(id);
                continue;
            }

            if let DepsProviderApplicability::Inactive(_) = provider.applicability() {
                trace!("deps step {} is inactive, skipping", id);
                results.push(DepsStepResult::Skipped(id.clone()));
                continue;
            }

            let provider = provider.rendered(&opts.env)?;
            let cmd = provider.install_command()?;
            let command_hash = cmd.freshness_hash();
            let runtimes = runtimes::resolve(&provider.runtimes(), &opts.env, &cmd);
            let mut check = None;
            let freshness = if opts.force {
                FreshnessResult::Forced
            } else if provider.skip_if().is_some() {
                // Asked below: a dependency may have to run before it can answer.
                check = Some(Self::skip_if_command(provider.as_ref())?);
                FreshnessResult::Stale("skip_if condition not met".to_string())
            } else {
                self.check_freshness(provider.as_ref(), &command_hash, &runtimes)?
            };

            if !freshness.is_fresh() {
                // Carry both required and optional outputs so the stale marker
                // can be cleared on whichever paths actually exist after the run.
                let outputs: Vec<PathBuf> = provider
                    .outputs()
                    .into_iter()
                    .chain(provider.optional_outputs())
                    .collect();
                let depends = provider.depends();
                let timeout = provider.timeout();
                let reason = freshness.reason().to_string();

                candidates.push((
                    DepsJob {
                        id,
                        cmd,
                        command_hash,
                        runtimes,
                        outputs,
                        depends,
                        timeout,
                        check,
                    },
                    reason,
                ));
            } else {
                trace!("deps step {} is fresh, skipping", id);
                results.push(DepsStepResult::Fresh(id.clone()));
                satisfied_ids.insert(id);
            }
            providers.push(provider);
        }

        let mut inactive_blocked_ids: HashSet<String> = inactive_ids.keys().cloned().collect();
        loop {
            let previous_len = inactive_blocked_ids.len();
            for (job, _) in &candidates {
                if job
                    .depends
                    .iter()
                    .any(|dependency| inactive_blocked_ids.contains(dependency))
                {
                    inactive_blocked_ids.insert(job.id.clone());
                }
            }
            if inactive_blocked_ids.len() == previous_len {
                break;
            }
        }

        let mut pending: Vec<(DepsJob, String)> = vec![];
        for (job, reason) in candidates {
            if inactive_blocked_ids.contains(&job.id) {
                if let Some((dependency, reason)) = job
                    .depends
                    .iter()
                    .find_map(|dependency| inactive_ids.get(dependency).map(|r| (dependency, r)))
                {
                    warn!(
                        "deps provider '{}' skipped because dependency '{}' is inactive: {}",
                        job.id, dependency, reason
                    );
                } else {
                    warn!(
                        "deps provider '{}' skipped due to inactive dependency",
                        job.id
                    );
                }
                results.push(DepsStepResult::Skipped(job.id));
            } else {
                pending.push((job, reason));
            }
        }

        // Ask every `skip_if` that is not waiting on a dependency. A fresh answer
        // can free the providers depending on that one to be asked too.
        loop {
            let pending_ids: HashSet<&str> =
                pending.iter().map(|(job, _)| job.id.as_str()).collect();
            let Some(index) = pending.iter().position(|(job, _)| {
                job.check.is_some()
                    && !job
                        .depends
                        .iter()
                        .any(|dependency| pending_ids.contains(dependency.as_str()))
            }) else {
                break;
            };
            let job = &mut pending[index].0;
            if let Some(check) = job.check.take() {
                opts.asked_skip_if.store(true, Ordering::Relaxed);
                // Boxed to keep `mise run`, which awaits this, within its stack.
                let freshness = Box::pin(Self::check_skip_if(
                    &job.id,
                    &check,
                    job.timeout,
                    &opts.env,
                    &opts.env_remove,
                ))
                .await?;
                if freshness.is_fresh() {
                    let (job, _) = pending.remove(index);
                    trace!("deps step {} is fresh, skipping", job.id);
                    results.push(DepsStepResult::Fresh(job.id.clone()));
                    satisfied_ids.insert(job.id);
                }
            }
        }

        let mut to_run: Vec<DepsJob> = vec![];
        for (job, mut reason) in pending {
            if opts.dry_run {
                if job.check.is_some() {
                    reason = "skip_if is checked after its dependencies run".to_string();
                }
                results.push(DepsStepResult::WouldRun(job.id, reason));
            } else {
                to_run.push(job);
            }
        }

        // Run stale providers with dependency ordering
        if !to_run.is_empty() {
            // Retain the fingerprint of the exact command that will run. Rebuilding
            // commands after execution could observe a concurrently changed config.
            let command_hashes: HashMap<String, String> = to_run
                .iter()
                .map(|job| (job.id.clone(), job.command_hash.clone()))
                .collect();
            let job_runtimes: HashMap<String, BTreeMap<String, String>> = to_run
                .iter()
                .map(|job| (job.id.clone(), job.runtimes.clone()))
                .collect();
            let has_deps = to_run.iter().any(|j| !j.depends.is_empty());
            // Read before the run: a venv mise recreates during the run gets a
            // newer generation, which keeps its providers stale.
            let stale_generations: HashMap<PathBuf, Option<String>> = to_run
                .iter()
                .flat_map(|job| &job.outputs)
                .map(|output| (output.clone(), super::stale_output_generation(output)))
                .collect();

            let run_results = if has_deps {
                self.run_with_deps(to_run, &satisfied_ids, &opts).await?
            } else {
                // No dependencies — use simple parallel execution
                self.run_parallel(to_run, &opts.env, &opts.env_remove)
                    .await?
            };
            results.extend(run_results.into_iter().map(|(step_result, _)| step_result));

            // Save content hashes and existing outputs for each successfully
            // ran provider. Recording the expanded required outputs lets us
            // detect when only some matches from an output glob are deleted.
            for step in &results {
                if let DepsStepResult::Ran(id) = step
                    && let Some(provider) = providers.iter().find(|p| p.id() == id)
                {
                    let project_root = &provider.base().project_root;
                    let sources = provider.sources();
                    if let Ok(hashes) = state::hash_sources(&sources, project_root) {
                        let seen: Vec<String> = provider
                            .outputs()
                            .into_iter()
                            .chain(provider.optional_outputs())
                            .filter(|output| output.exists())
                            .map(|output| state::relative_str(&output, project_root))
                            .collect();
                        let mut st = DepsState::load(project_root);
                        let provider_id = provider.base().id.as_str();
                        st.set_hashes(provider_id, hashes);
                        st.set_seen_outputs(provider_id, seen);
                        if let Some(command_hash) = command_hashes.get(id) {
                            st.set_command_hash(provider_id, command_hash.clone());
                        }
                        st.set_runtimes(
                            provider_id,
                            job_runtimes.get(id).cloned().unwrap_or_default(),
                        );
                        st.set_output_rules(provider_id, provider.base().output_rules_hash());
                        let generations = provider
                            .outputs()
                            .into_iter()
                            .chain(provider.optional_outputs())
                            .filter_map(|output| {
                                let generation = stale_generations.get(&output)?.clone()?;
                                Some((state::relative_str(&output, project_root), generation))
                            })
                            .collect();
                        st.set_stale_marker_generations(provider_id, generations);
                        if let Err(e) = st.save(project_root) {
                            warn!("failed to save deps state: {e}");
                        }
                    }
                }
            }
        }

        Ok(DepsResult { steps: results })
    }

    /// Simple parallel execution (no dependency ordering)
    async fn run_parallel(
        &self,
        to_run: Vec<DepsJob>,
        toolset_env: &BTreeMap<String, String>,
        env_remove: &BTreeSet<String>,
    ) -> Result<Vec<(DepsStepResult, Vec<PathBuf>)>> {
        let mpr = MultiProgressReport::get();

        let to_run_with_context: Vec<_> = to_run
            .into_iter()
            .map(|job| (job, mpr.clone(), toolset_env.clone(), env_remove.clone()))
            .collect();

        crate::parallel::parallel(
            to_run_with_context,
            |(job, mpr, toolset_env, env_remove)| async move {
                let (stdout_prefix, stderr_prefix) = Self::deps_prefixes(&job.id);
                let pr = mpr.add(&stderr_prefix);
                match Self::execute_command(
                    &job.cmd,
                    &toolset_env,
                    &env_remove,
                    job.timeout,
                    Some((&stdout_prefix, &stderr_prefix)),
                    Some(pr.as_ref()),
                ) {
                    Ok(()) => {
                        pr.finish_with_message("done".to_string());
                        Ok((DepsStepResult::Ran(job.id), job.outputs))
                    }
                    Err(e) => {
                        pr.finish_with_message(format!("failed: {e}"));
                        Err(e)
                    }
                }
            },
        )
        .await
    }

    /// Dependency-aware execution using Kahn's algorithm
    async fn run_with_deps(
        &self,
        to_run: Vec<DepsJob>,
        satisfied_ids: &HashSet<String>,
        opts: &DepsOptions,
    ) -> Result<Vec<StepOutput>> {
        let (toolset_env, env_remove) = (&opts.env, &opts.env_remove);
        let mpr = MultiProgressReport::get();
        let mut results: Vec<StepOutput> = vec![];
        let mut errors: Vec<(String, String)> = vec![];

        // Build jobs map for lookup
        let running_ids: HashSet<String> = to_run.iter().map(|j| j.id.clone()).collect();
        let mut jobs: HashMap<String, DepsJob> = HashMap::new();
        let mut dep_specs: Vec<(String, Vec<String>)> = vec![];

        for job in to_run {
            // Filter depends to only those that are actually running (not fresh/skipped)
            let filtered_deps: Vec<String> = job
                .depends
                .iter()
                .filter(|dep| {
                    if satisfied_ids.contains(*dep) {
                        // Dependency is already satisfied (fresh/skipped)
                        false
                    } else if running_ids.contains(*dep) {
                        // Dependency is in the run set — need to wait
                        true
                    } else {
                        // Unknown dep — warn but don't block
                        warn!(
                            "deps provider '{}' depends on '{}' which is not configured",
                            job.id, dep
                        );
                        false
                    }
                })
                .cloned()
                .collect();

            dep_specs.push((job.id.clone(), filtered_deps));
            jobs.insert(job.id.clone(), job);
        }

        let mut deps = DepsOrdering::new(&dep_specs)?;

        // Report blocked providers (cycles)
        for blocked_id in deps.blocked_providers() {
            warn!(
                "deps provider '{}' is blocked due to dependency cycle",
                blocked_id
            );
            if let Some(job) = jobs.remove(&blocked_id) {
                results.push((DepsStepResult::Skipped(job.id), vec![]));
            }
        }

        let mut rx = deps.subscribe();
        let semaphore = Arc::new(Semaphore::new(crate::jobs::normalize(Settings::get().jobs)));
        let mut join_set: JoinSet<JobOutput> = JoinSet::new();
        // Track which tokio task ID maps to which provider ID for JoinError recovery
        let mut inflight: HashMap<tokio::task::Id, String> = HashMap::new();

        loop {
            tokio::select! {
                biased;

                // Prioritize handling completed tasks
                Some(join_result) = join_set.join_next() => {
                    match join_result {
                        Ok(Ok((id, step_result, outputs))) => {
                            inflight.retain(|_, v| v != &id);
                            results.push((step_result, outputs));
                            deps.complete_success(&id);
                        }
                        Ok(Err((id, e))) => {
                            inflight.retain(|_, v| v != &id);
                            warn!("deps provider '{}' failed: {}", id, e);
                            errors.push((id.clone(), e.to_string()));
                            results.push((DepsStepResult::Failed(id.clone()), vec![]));
                            deps.complete_failure(&id);
                            for blocked_id in deps.blocked_providers() {
                                if let Some(job) = jobs.remove(&blocked_id) {
                                    warn!(
                                        "deps provider '{}' skipped due to failed dependency",
                                        job.id
                                    );
                                    results.push((DepsStepResult::Skipped(job.id), vec![]));
                                }
                            }
                        }
                        Err(e) => {
                            // JoinError — task panicked or was cancelled
                            if let Some(id) = inflight.remove(&e.id()) {
                                warn!("deps provider '{}' panicked: {}", id, e);
                                errors.push((id.clone(), e.to_string()));
                                results.push((DepsStepResult::Failed(id.clone()), vec![]));
                                deps.complete_failure(&id);
                                for blocked_id in deps.blocked_providers() {
                                    if let Some(job) = jobs.remove(&blocked_id) {
                                        warn!(
                                            "deps provider '{}' skipped due to failed dependency",
                                            job.id
                                        );
                                        results.push((DepsStepResult::Skipped(job.id), vec![]));
                                    }
                                }
                            } else {
                                warn!("deps task join error (unknown task): {e}");
                            }
                        }
                    }
                }

                // Receive next ready provider
                Some(maybe_id) = rx.recv() => {
                    let Some(id) = maybe_id else {
                        // None = all done
                        break;
                    };

                    let Some(job) = jobs.remove(&id) else {
                        continue;
                    };

                    let permit = semaphore.clone().acquire_owned().await.unwrap();
                    let mpr = mpr.clone();
                    let toolset_env = toolset_env.clone();
                    let env_remove = env_remove.clone();
                    if job.check.is_some() {
                        opts.asked_skip_if.store(true, Ordering::Relaxed);
                    }

                    let handle = join_set.spawn(async move {
                        let id = job.id;
                        if let Some(check) = &job.check {
                            match Self::check_skip_if(
                                &id,
                                check,
                                job.timeout,
                                &toolset_env,
                                &env_remove,
                            )
                            .await
                            {
                                Ok(freshness) if freshness.is_fresh() => {
                                    let step = DepsStepResult::Fresh(id.clone());
                                    return Ok((id, step, vec![]));
                                }
                                Ok(_) => {}
                                Err(e) => return Err((id, e)),
                            }
                        }
                        let (stdout_prefix, stderr_prefix) = Self::deps_prefixes(&id);
                        let pr = mpr.add(&stderr_prefix);
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            Self::execute_command(
                                &job.cmd,
                                &toolset_env,
                                &env_remove,
                                job.timeout,
                                Some((&stdout_prefix, &stderr_prefix)),
                                Some(pr.as_ref()),
                            )
                        }));
                        drop(permit);

                        match result {
                            Ok(Ok(())) => {
                                pr.finish_with_message("done".to_string());
                                let step = DepsStepResult::Ran(id.clone());
                                Ok((id, step, job.outputs))
                            }
                            Ok(Err(e)) => {
                                pr.finish_with_message(format!("failed: {e}"));
                                Err((id, e))
                            }
                            Err(_) => {
                                pr.finish_with_message("panicked".to_string());
                                Err((id, jdx_err::err!("task panicked")))
                            }
                        }
                    });
                    inflight.insert(handle.id(), id);
                }

                else => break,
            }
        }

        // Wait for remaining in-flight tasks
        while let Some(join_result) = join_set.join_next().await {
            match join_result {
                Ok(Ok((id, step_result, outputs))) => {
                    inflight.retain(|_, v| v != &id);
                    results.push((step_result, outputs));
                }
                Ok(Err((id, e))) => {
                    inflight.retain(|_, v| v != &id);
                    warn!("deps provider '{}' failed: {}", id, e);
                    errors.push((id.clone(), e.to_string()));
                    results.push((DepsStepResult::Failed(id), vec![]));
                }
                Err(e) => {
                    if let Some(id) = inflight.remove(&e.id()) {
                        warn!("deps provider '{}' panicked: {}", id, e);
                        errors.push((id.clone(), e.to_string()));
                        results.push((DepsStepResult::Failed(id), vec![]));
                    } else {
                        warn!("deps task join error (unknown task): {e}");
                    }
                }
            }
        }

        if !errors.is_empty() {
            let details = errors
                .iter()
                .map(|(id, msg)| format!("  {id}: {msg}"))
                .collect::<Vec<_>>()
                .join("\n");
            return Err(jdx_err::err!("deps providers failed:\n{details}"));
        }
        Ok(results)
    }

    /// Check if a provider's outputs are fresh relative to its sources.
    ///
    /// Required outputs (`provider.outputs()`) must always exist. Optional
    /// outputs (`provider.optional_outputs()`) are only enforced once they've
    /// been observed on a previous successful run — this lets built-in
    /// providers declare a canonical output (`.venv`, `vendor/bundle`, etc.)
    /// that detects post-install deletion without forcing a re-run for
    /// projects that never produce that output.
    ///
    /// Uses blake3 content hashing with persistent state. On first run (no
    /// stored hashes), the provider is always considered stale.
    pub(crate) fn check_freshness(
        &self,
        provider: &dyn DepsProvider,
        command_hash: &str,
        runtimes: &BTreeMap<String, String>,
    ) -> Result<FreshnessResult> {
        if let DepsProviderApplicability::Inactive(reason) = provider.applicability() {
            return Err(jdx_err::err!(
                "deps provider '{}' is inactive: {reason}",
                provider.id()
            ));
        }

        let sources = provider.sources();
        let outputs = provider.outputs();
        let optional_outputs = provider.optional_outputs();

        let project_root = &provider.base().project_root;
        let st = DepsState::load(project_root);
        let provider_id = provider.base().id.as_str();

        // An output mise created stays stale until this provider runs against it,
        // regardless of whether it was required or optional.
        for output in outputs.iter().chain(optional_outputs.iter()) {
            if let Some(generation) = super::stale_output_generation(output)
                && st.get_stale_marker_generation(
                    provider_id,
                    &state::relative_str(output, project_root),
                ) != Some(generation.as_str())
            {
                return Ok(FreshnessResult::Stale(
                    "output created since the last run".to_string(),
                ));
            }
        }

        // Required outputs must exist whenever they are declared.
        for output in &outputs {
            if !output.exists() {
                return Ok(FreshnessResult::OutputsMissing);
            }
        }

        // Outputs that existed after the last successful run must continue to
        // exist. This catches deletion of one match from a required output glob
        // as well as deletion of an observed optional output (e.g. `.venv`).
        let output_rules_match = st
            .get_output_rules(provider_id)
            .is_some_and(|rules| rules == &provider.base().output_rules_hash());
        // State written before command hashing is migrated by the command-hash
        // check below, so only report missing output rules once that state has
        // already been migrated.
        if st.get_output_rules(provider_id).is_none()
            && st.get_command_hash(provider_id).is_some()
            && st.get_seen_outputs(provider_id).is_some()
            && (!outputs.is_empty() || !optional_outputs.is_empty())
        {
            return Ok(FreshnessResult::Stale(
                "output tracking state changed".to_string(),
            ));
        }
        if output_rules_match && let Some(seen) = st.get_seen_outputs(provider_id) {
            for output in seen {
                let output = PathBuf::from(output);
                let output = if output.is_absolute() {
                    output
                } else {
                    project_root.join(output)
                };
                if !output.exists() {
                    return Ok(FreshnessResult::OutputsMissing);
                }
            }
        }

        // A provider with neither sources nor outputs has no freshness signal —
        // always run it (matches pre-PR custom-hook behavior).
        if sources.is_empty() && outputs.is_empty() && optional_outputs.is_empty() {
            return Ok(FreshnessResult::Stale(
                "no sources or outputs defined".to_string(),
            ));
        }

        // Existing outputs without sources are fresh by definition. Command fingerprints only
        // invalidate providers whose source state can otherwise be compared across runs.
        // A runtime the installs belong to is a freshness signal of its own, so
        // a provider without sources still re-runs when it changes.
        if sources.is_empty() {
            if let Some(reason) = runtimes::change_reason(st.get_runtimes(provider_id), runtimes) {
                return Ok(FreshnessResult::Stale(reason));
            }
            return Ok(FreshnessResult::NoSources);
        }

        match st.get_command_hash(provider_id) {
            Some(stored_hash) if stored_hash != command_hash => {
                return Ok(FreshnessResult::Stale(
                    "provider command changed".to_string(),
                ));
            }
            Some(_) => {}
            None if st.get_hashes(provider_id).is_some()
                || st.get_seen_outputs(provider_id).is_some() =>
            {
                // State written by mise versions before command hashing cannot prove
                // that the provider definition is unchanged. Re-run it once to migrate.
                return Ok(FreshnessResult::Stale(
                    "provider command changed".to_string(),
                ));
            }
            None => {
                return Ok(FreshnessResult::Stale("no previous state".to_string()));
            }
        }

        // A runtime the provider's installs belong to (e.g. the Ruby that built
        // vendored gems) now resolves to a different executable.
        if let Some(reason) = runtimes::change_reason(st.get_runtimes(provider_id), runtimes) {
            return Ok(FreshnessResult::Stale(reason));
        }

        let current_hashes = state::hash_sources(&sources, project_root)?;

        match st.get_hashes(provider_id) {
            Some(stored_hashes) => {
                // Check for changed files
                for (path, hash) in &current_hashes {
                    match stored_hashes.get(path.as_str()) {
                        Some(stored_hash) if stored_hash == hash => {}
                        Some(_) => {
                            return Ok(FreshnessResult::Stale(format!("{path} changed")));
                        }
                        None => {
                            return Ok(FreshnessResult::Stale(format!("{path} added")));
                        }
                    }
                }
                // Check for removed files
                for path in stored_hashes.keys() {
                    if !current_hashes.contains_key(path) {
                        return Ok(FreshnessResult::Stale(format!("{path} removed")));
                    }
                }
                Ok(FreshnessResult::Fresh)
            }
            None => {
                // No stored state — first run, consider stale
                Ok(FreshnessResult::Stale("no previous state".to_string()))
            }
        }
    }

    /// The program to spawn for `cmd`.
    ///
    /// On Windows, std only appends `.exe` to a bare name, so `yarn` never finds the
    /// `yarn.cmd` that npm installs and the spawn fails with "program not found".
    /// Resolve the name on the PATH the command runs with instead, and keep the bare
    /// name when nothing there can be spawned, so a missing program fails as before.
    /// Unix finds the name on the child's PATH by itself.
    fn spawn_program(cmd: &super::DepsCommand, toolset_env: &BTreeMap<String, String>) -> OsString {
        let is_bare_name = Path::new(&cmd.program).components().count() == 1;
        // An inline command's program is the configured shell, not a provider's tool.
        if cfg!(windows) && !cmd.inline && is_bare_name {
            let path = runtimes::command_path(cmd, toolset_env);
            let dirs = std::env::split_paths(&path)
                // A PATH with no directories splits into one empty entry, which would be
                // looked up in mise's own working directory.
                .filter(|dir| !dir.as_os_str().is_empty())
                .collect::<Vec<_>>();
            // Keep mise's own directories: a `[wrappers]` command leads this PATH and has
            // to win here as it does when the OS looks the name up.
            if let Some(program) = crate::file::which_spawnable_in(&cmd.program, &dirs) {
                return program.into_os_string();
            }
        }
        OsString::from(&cmd.program)
    }

    /// The process for `cmd` with the environment its provider runs under.
    fn command_runner<'a>(
        cmd: &super::DepsCommand,
        toolset_env: &BTreeMap<String, String>,
        env_remove: &BTreeSet<String>,
        timeout: Option<std::time::Duration>,
    ) -> Result<CmdLineRunner<'a>> {
        let cwd = match cmd.cwd.clone() {
            Some(dir) => dir,
            None => std::env::current_dir()?,
        };

        // cmd.args is [shell flags.., run]; route the run body through
        // cmd_body_args so an inner-quoted command survives `cmd /c` on Windows.
        // On Unix / non-cmd shells this is byte-identical to .args(&cmd.args).
        let program = Self::spawn_program(cmd, toolset_env);
        let reenters_mise = Path::new(&program)
            .parent()
            .is_some_and(crate::file::is_mise_dispatch_dir);
        let mut runner = CmdLineRunner::new(program);
        runner = match cmd.args.split_last() {
            Some((body, flags)) => runner.cmd_body_args(flags, body),
            None => runner,
        };
        runner = runner.current_dir(cwd);

        // Apply timeout if configured
        if let Some(timeout) = timeout {
            runner = runner.with_timeout(timeout);
        }

        for key in env_remove {
            runner = runner.env_remove(key);
        }
        // Apply toolset environment (includes PATH with installed tools)
        for (k, v) in toolset_env {
            runner = runner.env(k, v);
        }
        // A command wrapper or shim on Windows runs `mise x -- <name>`. This provider is still
        // stale there, so checking auto providers again would start this same command, which
        // the shim refuses as recursive.
        if reenters_mise {
            runner = runner.env("MISE_DEPS_AUTO", "false");
        }

        for key in &cmd.env_remove {
            runner = runner.env_remove(key);
        }
        // Apply command-specific environment (can override toolset env).
        // Config-file templates have already been rendered with that file's
        // config_root and environment context during provider discovery.
        for (k, v) in &cmd.env {
            runner = runner.env(k, v);
        }

        if cmd.inline
            && let Some(body) = cmd.args.last()
        {
            runner = runner.optimize_inline(body, &[], Settings::get().implicit_inline_shell());
        }

        Ok(runner)
    }

    /// Execute a deps command (static version for parallel execution)
    pub fn execute_command(
        cmd: &super::DepsCommand,
        toolset_env: &BTreeMap<String, String>,
        env_remove: &BTreeSet<String>,
        timeout: Option<std::time::Duration>,
        prefixes: Option<(&str, &str)>,
        progress: Option<&dyn SingleReport>,
    ) -> Result<()> {
        let mut runner = Self::command_runner(cmd, toolset_env, env_remove, timeout)?;

        // Use raw output for better UX during dependency installation
        if Settings::get().raw {
            runner = runner.raw(true);
        }

        if let Some((stdout_prefix, stderr_prefix)) = prefixes
            && !Settings::get().raw
        {
            let stdout_prefix = stdout_prefix.to_string();
            let stderr_prefix = stderr_prefix.to_string();
            // Suppress provider command stream output when -q/--quiet is set,
            // matching `mise install -q` behavior. The progress indicator and
            // logger-routed status messages still respect the quiet level.
            let quiet = Settings::get().quiet;
            runner = runner
                .with_on_stdout(move |line| {
                    if let Some(progress) = progress {
                        progress.set_message(line.clone());
                    }
                    if quiet {
                        return;
                    }
                    if console::colors_enabled() {
                        prefix_println!(stdout_prefix, "{line}\x1b[0m");
                    } else {
                        prefix_println!(stdout_prefix, "{line}");
                    }
                })
                .with_on_stderr(move |line| {
                    if quiet {
                        return;
                    }
                    if console::colors_enabled_stderr() {
                        prefix_eprintln!(stderr_prefix, "{line}\x1b[0m");
                    } else {
                        prefix_eprintln!(stderr_prefix, "{line}");
                    }
                });
        }

        runner.execute()?;
        Ok(())
    }

    fn deps_prefixes(id: &str) -> (String, String) {
        let name = format!("deps.{id}");
        let prefix = format!("[{name}]");
        (
            style::prefix(&prefix, &name, false),
            style::prefix(prefix, name, true),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::rule::DepsProviderConfig;

    /// Not a real tool's name, so nothing else on the machine can answer to it.
    const TOOL: &str = "mise-deps-fixture";

    fn install_with_tool(dir: &Path) -> crate::deps::DepsCommand {
        crate::deps::DepsCommand {
            inline: false,
            program: TOOL.to_string(),
            args: vec!["install".to_string()],
            env: BTreeMap::new(),
            env_remove: Default::default(),
            cwd: Some(dir.to_path_buf()),
            description: format!("{TOOL} install"),
        }
    }

    /// https://github.com/jdx/mise/discussions/8710
    #[cfg(windows)]
    #[test]
    fn execute_command_runs_a_program_that_is_only_a_cmd_file() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        // What npm installs: a shebang script Windows cannot start, next to the .cmd.
        std::fs::write(bin.join(TOOL), "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::write(
            bin.join(format!("{TOOL}.cmd")),
            "@echo off\r\n> \"%~dp0ran.txt\" echo %*\r\n",
        )
        .unwrap();
        let env = BTreeMap::from([(
            crate::env::PATH_KEY.to_string(),
            bin.to_string_lossy().to_string(),
        )]);

        // The bare name alone is not enough, which is why it has to be resolved.
        let err = std::process::Command::new(TOOL)
            .arg("install")
            .env_clear()
            .envs(&env)
            .status()
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);

        let cmd = install_with_tool(tmp.path());
        DepsEngine::execute_command(&cmd, &env, &BTreeSet::new(), None, None, None).unwrap();
        let ran = std::fs::read_to_string(bin.join("ran.txt")).unwrap();
        assert_eq!(ran.trim(), "install");
    }

    #[test]
    fn spawn_program_keeps_a_name_it_cannot_resolve() {
        let tmp = tempfile::tempdir().unwrap();
        let env = BTreeMap::from([(
            crate::env::PATH_KEY.to_string(),
            tmp.path().to_string_lossy().to_string(),
        )]);
        let cmd = install_with_tool(tmp.path());
        assert_eq!(DepsEngine::spawn_program(&cmd, &env), TOOL);
    }

    /// An empty PATH entry, such as a trailing `;`, is not the project directory on
    /// Windows, so a file in the project cannot stand in for the tool.
    #[cfg(windows)]
    #[test]
    fn spawn_program_ignores_an_empty_path_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(tmp.path().join(format!("{TOOL}.cmd")), "").unwrap();
        let env = BTreeMap::from([(
            crate::env::PATH_KEY.to_string(),
            format!(";{};", bin.display()),
        )]);
        let cmd = install_with_tool(tmp.path());
        assert_eq!(DepsEngine::spawn_program(&cmd, &env), TOOL);

        let tool = bin.join(format!("{TOOL}.cmd"));
        std::fs::write(&tool, "").unwrap();
        assert!(crate::file::paths_eq(
            Path::new(&DepsEngine::spawn_program(&cmd, &env)),
            &tool
        ));
    }

    /// A PATH of only empty entries has no directories to search, so mise's own working
    /// directory is not searched either.
    #[cfg(windows)]
    #[test]
    fn spawn_program_does_not_search_the_working_directory() {
        let file = tempfile::Builder::new()
            .prefix("mise-deps-")
            .suffix(".cmd")
            .tempfile_in(".")
            .unwrap();
        let name = file.path().file_stem().unwrap().to_str().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let mut cmd = install_with_tool(tmp.path());
        cmd.program = name.to_string();
        let env = BTreeMap::from([(crate::env::PATH_KEY.to_string(), ";".to_string())]);
        assert_eq!(DepsEngine::spawn_program(&cmd, &env), name);
    }

    fn ruby(path: &str) -> BTreeMap<String, String> {
        BTreeMap::from([("ruby".to_string(), path.to_string())])
    }

    #[test]
    fn runtime_change_marks_a_provider_without_sources_stale() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("Gemfile.lock"), "").unwrap();
        std::fs::create_dir_all(tmp.path().join("vendor/bundle")).unwrap();
        // `sources = []` with an output: freshness comes from outputs only.
        let provider = BundlerDepsProvider::new(
            tmp.path(),
            DepsProviderConfig {
                sources: Some(vec![]),
                outputs: Some(vec!["vendor/bundle".into()]),
                ..Default::default()
            },
        );
        let engine = DepsEngine { providers: vec![] };
        let mut st = DepsState::default();
        st.set_runtimes("bundler", ruby("/rubies/4.0.9/bin/ruby"));
        st.save(tmp.path()).unwrap();

        let same = engine
            .check_freshness(&provider, "", &ruby("/rubies/4.0.9/bin/ruby"))
            .unwrap();
        assert!(
            matches!(same, FreshnessResult::NoSources),
            "expected no sources, got {same:?}"
        );

        let changed = engine
            .check_freshness(&provider, "", &ruby("/rubies/4.0.10/bin/ruby"))
            .unwrap();
        let FreshnessResult::Stale(reason) = changed else {
            panic!("expected stale, got {changed:?}");
        };
        let shown = |path: &str| crate::file::display_path(std::path::Path::new(path));
        assert_eq!(
            reason,
            format!(
                "ruby changed from {} to {}",
                shown("/rubies/4.0.9/bin/ruby"),
                shown("/rubies/4.0.10/bin/ruby")
            )
        );
    }
}
