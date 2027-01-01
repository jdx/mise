use std::collections::{BTreeSet, HashSet};
use std::str::FromStr;
use std::sync::Arc;

use crate::args::{BackendArg, ToolArg};
#[cfg(nix_store)]
use crate::backend::backend_type::BackendType;
use crate::config::Settings;
use crate::config::{Config, LockedProjects, SettingsExt};
use crate::errors::split_install_result;
use crate::hooks::Hooks;
use crate::install_before::{resolve_cli_minimum_release_age, set_cli_minimum_release_age_cutoff};
use crate::task::TaskLoadContext;
use crate::task::task_context_builder::TaskContextBuilder;
use crate::task::task_tool_installer::TaskToolInstaller;
use crate::toolset::{
    InstallOptions, ResolveOptions, ToolRequest, ToolRequestSet, ToolSource, ToolVersion,
    ToolVersionOptions, Toolset, ensure_compatible_install_requests, tool_env_vars, tool_key,
};
use crate::ui::install_progress::install_progress;
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::ui::progress_report::ProgressIcon;
use crate::ui::resolve_progress;
use crate::{config, env, exit, hooks};
use itertools::Itertools;
use jdx_err::{Result, err};
use jiff::Timestamp;
use path_absolutize::Absolutize;
use std::path::PathBuf;

/// Install the tools in your config, or specific tool versions
///
/// In a checkout you trust, run `mise install` to install missing tools from
/// the loaded config. Check `mise ls --current` for the versions and their
/// source files. Use `mise install --locked` when the project requires an
/// exact match with its lockfile.
///
/// `mise install node` installs the configured Node version. An explicit
/// request such as `mise install node@24` installs a matching release without
/// adding it to your config. Use `mise use node@24` to select it for the
/// project, or `mise exec node@24 -- node --version` to try it once.
///
/// Versions install in parallel (see --jobs) under the mise data directory, by
/// default `~/.local/share/mise/installs/<TOOL>/<VERSION>`.
#[derive(Debug, Default, usage_rs::Args)]
#[usage(
    visible_alias = "i",
    verbatim_doc_comment,
    example("mise install", help = "Install every tool the config requests"),
    example(
        "mise install node",
        help = "Install the node version the config requests"
    ),
    example("mise install node@24", help = "Install the latest node 24.x release"),
    example("mise install node@24.11.0", help = "Install an exact version"),
    example(
        "mise install --include-lazy",
        help = "Also install tools marked lazy = true"
    ),
    example(
        "mise install --include-task-tools",
        help = "Also install the tools your tasks need"
    )
)]
pub(crate) struct Install {
    /// Tools to install, such as `node@24`; defaults to every tool in the config
    #[usage(value_name = "TOOL@VERSION")]
    tool: Option<Vec<ToolArg>>,

    /// Reinstall even if already installed
    ///
    /// With no TOOL arguments, reinstalls every configured tool.
    /// It also builds the packages of a `[flake]` shell again that the binary caches don't have.
    #[usage(long, short, verbatim_doc_comment)]
    force: bool,

    /// How many tools to install in parallel; defaults to the `jobs` setting
    ///
    /// Values below 1 are treated as 1.
    #[usage(long, short, env = "MISE_JOBS", verbatim_doc_comment)]
    jobs: Option<usize>,

    /// Show what would be installed, without installing anything
    #[usage(long, short = 'n', verbatim_doc_comment)]
    dry_run: bool,

    /// Show installer output
    ///
    /// Prints each backend's download, configure, and compile output.
    #[usage(long, short, action = usage_rs::ArgAction::Count)]
    verbose: u8,

    /// Like --dry-run, but exit with status 1 when anything needs installing
    ///
    /// Use it in scripts to check whether `mise install` has work to do.
    #[usage(long, verbatim_doc_comment)]
    dry_run_code: bool,

    /// Also install tools required by tasks in the current scope
    ///
    /// This prepares task tools without running task commands or dependencies.
    /// Combine with --monorepo to include tasks from every configured root.
    #[usage(long, verbatim_doc_comment)]
    include_task_tools: bool,

    /// Also install tools configured with `lazy = true`
    ///
    /// By default, a bare `mise install` leaves lazy tools to be installed the first
    /// time you run one of their commands.
    #[usage(long, verbatim_doc_comment)]
    include_lazy: bool,

    /// Only install versions released before a date or at least a duration ago
    ///
    /// Takes a date such as `2024-06-01` or a duration such as `90d` or `1y`.
    /// Overrides the `minimum_release_age` setting and tool option.
    #[usage(long, alias = "before", value_name = "AGE", verbatim_doc_comment)]
    minimum_release_age: Option<String>,

    /// Also install tools from every config root in `[monorepo].config_roots`
    ///
    /// Requires `monorepo_root = true` and an explicit `config_roots` list in the
    /// monorepo root's config. Uses the active MISE_ENV.
    #[usage(long, env = "MISE_MONOREPO", verbatim_doc_comment)]
    monorepo: bool,

    /// Connect install commands directly to the terminal; implies --jobs=1
    #[usage(long, overrides = "jobs")]
    raw: bool,

    /// Check installed tools' files against the digests in mise.lock
    ///
    /// A tool whose files differ is reinstalled from its checksum-verified
    /// download. The same as the `verify_installs` setting, for this run.
    /// Experimental: needs `experimental = true`.
    #[usage(long, verbatim_doc_comment)]
    verify: bool,

    /// Install into DIR instead of the mise data directory
    ///
    /// May require elevated permissions, depending on the path.
    #[usage(long, value_name = "DIR", verbatim_doc_comment, value_hint = ValueHint::DirPath, conflicts = "system")]
    shared: Option<PathBuf>,

    /// Install into the system-wide shared directory
    ///
    /// Installs to /usr/local/share/mise/installs (or MISE_SYSTEM_DATA_DIR/installs).
    /// On Unix, binary-download backends invoke sudo to publish into protected
    /// system directories unless system_packages.sudo is disabled. Run mise as
    /// your user, without sudo.
    #[usage(long, verbatim_doc_comment, conflicts = "shared")]
    system: bool,

    /// Skip confirmation when installing missing plugin system dependencies.
    /// Set internally by `mise bootstrap --yes`; not a user-facing flag.
    #[usage(skip)]
    yes: bool,

    /// Don't hint about missing `[bootstrap.packages]`.
    /// Set internally by `mise bootstrap`; not a user-facing flag.
    #[usage(skip)]
    skip_packages_hint: bool,
}

/// Whether the argument spells its own `os` option, which then overrides the config's.
pub(crate) fn names_os(ta: &ToolArg) -> bool {
    // Only an option typed on the command line counts, not one an alias or config supplies.
    ta.ba.explicit_opts().is_some_and(|opts| opts.os.is_some())
}

/// Reject a named tool its `os` option excludes from this platform: the argument's own
/// option when it has one, else what the config says.
pub(crate) fn check_named_os(ta: &ToolArg, configured: Vec<ToolRequest>) -> Result<()> {
    if names_os(ta) {
        let tr = match &ta.tvr {
            Some(tr) => tr.clone(),
            None => ToolRequest::new(ta.ba.clone(), "latest", ToolSource::Argument)?,
        };
        reject_os_excluded(vec![tr])?;
    } else {
        reject_os_excluded(configured)?;
    }
    Ok(())
}

/// Drop requests the tool's `os` option excludes from this platform. A named
/// tool with no supported request left is an error, so it never reaches the
/// backend; a tool with some supported requests installs those.
pub(crate) fn reject_os_excluded(requests: Vec<ToolRequest>) -> Result<Vec<ToolRequest>> {
    let (supported, excluded): (Vec<_>, Vec<_>) =
        requests.into_iter().partition(|tr| tr.is_os_supported());
    for tr in &excluded {
        if supported.iter().any(|s| s.ba().short == tr.ba().short) {
            continue;
        }
        let os = tr.os().as_ref().map(|os| os.join(", ")).unwrap_or_default();
        if os.is_empty() {
            if tr.os().is_none()
                && let Some(os) = tr.ba().alias_metadata().os
            {
                jdx_err::bail!(
                    "{} is not available on {}: the `os` of its [tool_alias] lists {}",
                    tr.ba().short,
                    *crate::platform::OS,
                    os.join(", ")
                );
            }
            jdx_err::bail!(
                "{} is not available on {}",
                tr.ba().short,
                *crate::platform::OS
            );
        }
        jdx_err::bail!(
            "{} is not available on {}: its `os` option lists {os}",
            tr.ba().short,
            *crate::platform::OS
        );
    }
    Ok(supported)
}

impl Install {
    /// a bare `mise install` (install everything missing from config), as run
    /// by `mise bootstrap`, which hints about missing packages itself once it
    /// has installed the ones it is going to
    pub(crate) fn new_bare(dry_run: bool, yes: bool) -> Self {
        Self {
            dry_run,
            yes,
            skip_packages_hint: true,
            ..Default::default()
        }
    }

    pub(crate) fn inherit_root_yes(&mut self, yes: bool) {
        self.yes |= yes;
    }

    pub(super) fn is_dry_run(&self) -> bool {
        self.dry_run || self.dry_run_code
    }

    #[async_backtrace::framed]
    pub async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.dry_run_code);
        crate::install_tree::ensure_available(self.verify)?;
        if self.verify {
            crate::install_tree::request();
        }
        // Before anything lists versions, so cached lists are kept no longer
        // than this cutoff allows.
        if let Some(cutoff) = self.get_before_date()? {
            set_cli_minimum_release_age_cutoff(cutoff);
        }
        super::lock::skip_lockfile_updates_when_tasks_fail();
        let prepares_flake = self.tool.is_none() && self.may_prepare_flake();
        if prepares_flake {
            super::flake_args::forget_commands();
        }
        let mut config = Config::get().await?;
        if prepares_flake {
            super::flake_args::forget_commands_of_selected(&config);
        }
        if self.tool.is_none() && !self.monorepo {
            // Plugins decide which idiomatic version files map to their tool, so
            // install them before the tool requests are built.
            config = Toolset::install_config_plugins_and_reload(config, self.is_dry_run()).await?;
        }
        let mut packages_pending = false;
        if self.tool.is_none() && !self.system && self.shared.is_none() {
            let locked = Settings::get().locked;
            let mut inputs = std::collections::BTreeMap::new();
            let scopes = crate::packages::install_scopes(&config, self.monorepo, |tasks| {
                if !locked && !self.is_dry_run() {
                    super::lock::snapshot_task_declarations(tasks.values(), &mut inputs)?;
                }
                Ok(())
            })
            .await?;
            if !scopes.is_empty() {
                jdx_err::ensure!(
                    Settings::get().lockfile_enabled(),
                    "native packages require lockfile = true"
                );
                if !locked && !config.lockfile_creation_enabled() {
                    for scope in &scopes {
                        jdx_err::ensure!(
                            crate::lockfile::generate::has_previous_file(&config, &scope.path),
                            "missing native package lockfile {}. Run `mise lock` or set lockfile = true in config",
                            scope.path.display()
                        );
                    }
                }
                let mode = if locked {
                    crate::packages::Mode::Locked
                } else {
                    crate::packages::Mode::Sync
                };
                // The install may spend minutes resolving and materializing
                // packages. Recheck all contributing inputs before committing.
                if !locked && !self.is_dry_run() {
                    let union = if self.monorepo {
                        Some(config.monorepo_union().await?)
                    } else {
                        None
                    };
                    let files = union
                        .as_ref()
                        .map_or(&config.config_files, |u| &u.config_files);
                    super::lock::snapshot_config_files(files, &mut inputs)?;
                }
                let plan = crate::packages::Plan::prepare_before(
                    &config,
                    scopes,
                    mode,
                    self.get_before_date()?,
                )
                .await?;
                if self.is_dry_run() {
                    super::packages::preview(&plan, true)?;
                    packages_pending = self.dry_run_code && plan.pending_install()?;
                } else {
                    plan.install().await?;
                    if !locked {
                        plan.publish(&config, || {
                            super::lock::verify_generation_snapshots(inputs.iter())
                        })?;
                    }
                }
            }
        }
        if !self.is_dry_run() && !Settings::get().generate_lockfiles() {
            // Native migrations belong to Plan::publish. A locked or
            // tool-only install may read those pins but must leave them in place.
            crate::lockfile::migrate_tool_lockfiles(&config)?;
        }
        let task_requests = self.collect_task_tool_requests(&config).await?;
        crate::plugins::warn_plugin_drift(&config);
        match &self.tool {
            Some(runtime) => {
                let original_tool_args = env::TOOL_ARGS.read().unwrap().clone();
                env::TOOL_ARGS.write().unwrap().clone_from(runtime);
                self.install_runtimes(config, runtime, original_tool_args, task_requests)
                    .await?
            }
            None => {
                // The project's environment, not what `--system`, `--shared` or another
                // config root installs.
                let flake = !self.system && self.shared.is_none();
                let mut pending = packages_pending;
                if flake && self.is_dry_run() {
                    pending |= Box::pin(super::flake_args::install(&config, true, self.force))
                        .await?
                        && self.dry_run_code;
                }
                let idle = self
                    .install_missing_runtimes(config.clone(), task_requests, pending)
                    .await;
                if flake && !self.is_dry_run() {
                    // A postinstall hook can have changed the config, which was
                    // then read again. It also ran if a tool failed to install.
                    let current = Config::get().await.unwrap_or_else(|_| config.clone());
                    super::flake_args::forget_commands_of_selected(&current);
                    let idle = idle?;
                    Box::pin(super::flake_args::install(&current, false, self.force)).await?;
                    if idle {
                        info!("{ALL_INSTALLED}");
                    }
                } else {
                    idle?;
                }
            }
        };
        crate::install_tree::report();
        if !self.skip_packages_hint {
            Self::hint_missing_system_packages().await;
        }
        Ok(())
    }

    async fn collect_task_tool_requests(&self, config: &Arc<Config>) -> Result<Vec<ToolRequest>> {
        if !self.include_task_tools {
            return Ok(vec![]);
        }

        let task_context = self.monorepo.then(TaskLoadContext::all);
        let tasks = config.tasks_with_context(task_context.as_ref()).await?;
        let context_builder = TaskContextBuilder::new();
        let installer = TaskToolInstaller::new(&context_builder, &[]);
        installer
            .collect_tool_requests(config, tasks.values())
            .await
    }

    /// one-time hint when `[bootstrap.packages]` entries are missing — mise
    /// never installs system packages implicitly
    pub(crate) async fn hint_missing_system_packages() {
        // the status queries spawn package-manager processes; skip them
        // entirely once the hint has been shown (or is disabled)
        if !crate::hint::hint_would_display("system_packages_missing") {
            return;
        }
        let Ok(config) = Config::get().await else {
            return;
        };
        // a contradictory declaration is reported by the commands that act
        // on packages; a passing hint stays quiet about it
        let Ok(mgrs) = crate::system::packages_from_config(&config) else {
            return;
        };
        if mgrs.is_empty() {
            return;
        }
        // when everything is satisfied the hint never fires, so also
        // throttle the checks to once per day — but only while the set of
        // packages that would actually be checked is unchanged, so editing
        // [bootstrap.packages] or widening system_packages.managers re-checks
        // immediately
        let mut available = std::collections::HashSet::new();
        for mp in &mgrs {
            if !mp.disabled && mp.manager.unavailable_reason_async().await.is_none() {
                available.insert(mp.manager.name().to_string());
            }
        }
        let fingerprint = mgrs
            .iter()
            .filter(|mp| available.contains(mp.manager.name()))
            .flat_map(|mp| {
                mp.requests
                    .iter()
                    .map(move |r| format!("{}:{}", mp.manager.name(), r))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let checked = crate::dirs::STATE.join("system-packages-checked");
        if checked
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age < std::time::Duration::from_secs(24 * 60 * 60))
            && crate::file::read_to_string(&checked).is_ok_and(|prev| prev == fingerprint)
        {
            return;
        }
        let mut missing = 0;
        let mut all_queries_ok = true;
        for mp in mgrs {
            if !available.contains(mp.manager.name()) {
                continue;
            }
            match mp
                .manager
                .installed_with_options(&mp.requests, &mp.options)
                .await
            {
                Ok(statuses) => {
                    // an entry that could not be resolved is a transient
                    // failure as well: it must not start the 24h throttle
                    if statuses.iter().any(|s| s.state.is_unresolved()) {
                        all_queries_ok = false;
                    }
                    missing += statuses
                        .iter()
                        .filter(|s| {
                            s.request.desired
                                == crate::system::packages::PackageDesiredState::Present
                                && !s.state.is_installed()
                                && !s.state.is_unavailable()
                                && !s.state.is_unresolved()
                        })
                        .count();
                }
                // a transient query failure must not start the 24h throttle
                Err(_) => all_queries_ok = false,
            }
        }
        if all_queries_ok {
            let _ = crate::file::write(&checked, &fingerprint);
        }
        if missing > 0 {
            hint!(
                "system_packages_missing",
                "{missing} system package(s) from [bootstrap.packages] are missing. Install them with",
                "mise bootstrap packages apply"
            );
        }
    }

    #[async_backtrace::framed]
    async fn install_runtimes(
        &self,
        config: Arc<Config>,
        runtimes: &[ToolArg],
        original_tool_args: Vec<ToolArg>,
        mut task_requests: Vec<ToolRequest>,
    ) -> Result<()> {
        let mut monorepo_union = if self.monorepo {
            Some(config.monorepo_install_union().await?)
        } else {
            None
        };
        let mut install_config = self
            .effective_config(&config, monorepo_union.as_ref())
            .await?;
        crate::lockfile::warn_outdated_lockfiles(&install_config);
        let mut base_trs = match &monorepo_union {
            Some(union) => union.tool_request_set.clone(),
            None => config.get_tool_request_set().await?.clone(),
        };
        let installs = (monorepo_union.as_ref())
            .map_or_else(|| base_trs.clone(), |union| union.installs(&install_config));
        let mut trs = extend_tool_request_set(installs, &task_requests);

        // Expand wildcards (e.g., "pipx:*") to actual ToolArgs from config
        let mut has_unmatched_wildcard = false;
        let expanded_runtimes: Vec<ToolArg> = runtimes
            .iter()
            .flat_map(|ta| {
                if let Some(backend_prefix) = ta.ba.short.strip_suffix(":*") {
                    // Find all tools in config with this backend prefix
                    let matching: Vec<_> = trs
                        .tools
                        .keys()
                        .filter(|ba| {
                            ba.short.starts_with(&format!("{backend_prefix}:"))
                                && ba.tool_name != "*"
                        })
                        .filter_map(|ba| ToolArg::from_str(&ba.short).ok())
                        .collect();
                    if matching.is_empty() {
                        warn!("no tools found in config matching {}", ta.ba.short);
                        has_unmatched_wildcard = true;
                    }
                    return matching;
                }
                vec![ta.clone()]
            })
            .collect();

        // If only wildcards were provided and none matched, exit early
        if expanded_runtimes.is_empty() && has_unmatched_wildcard {
            return Ok(());
        }

        let tools: HashSet<String> = expanded_runtimes
            .iter()
            .map(|ta| ta.ba.short.clone())
            .collect();
        let mut named_tools: BTreeSet<String> = tools.iter().cloned().collect();
        // Collect set of tools that appear in any config file or in a
        // MISE_<TOOL>_VERSION env var. We can't use trs.sources here because
        // load_runtime_args overrides the underlying source with
        // ToolSource::Argument whenever the user passes TOOL@VERSION, so config-
        // and env-sourced tools become indistinguishable from CLI-only ones.
        let configured_config_files = match &monorepo_union {
            Some(union) => union.config_files.clone(),
            None => config.config_files.clone(),
        };
        let configured_tools: HashSet<String> = configured_config_files
            .values()
            .filter_map(|cf| cf.to_tool_request_set().ok())
            .flat_map(|cf_trs| cf_trs.tools.into_keys().map(|ba| ba.short.clone()))
            .chain(tool_env_vars().map(|(name, _, _)| name))
            .chain(task_requests.iter().map(|tr| tr.ba().short.clone()))
            .collect();
        let inactive_tools: Vec<String> = tools
            .iter()
            .filter(|t| !configured_tools.contains(*t))
            .cloned()
            .collect();
        // `tool@version` replaces the configured request, dropping its `os` option, so judge
        // a named tool by what the config files say about it.
        for ta in ToolArg::double_tool_condition(&expanded_runtimes)?
            .iter()
            .filter(|ta| ta.tvr.is_some() || names_os(ta))
        {
            // The highest-precedence config file that lists the tool decides. Monorepo
            // projects are siblings, so the union of their effective requests decides.
            let configured = match &monorepo_union {
                Some(union) => union
                    .tool_request_set
                    .tools
                    .get(ta.ba.as_ref())
                    .cloned()
                    .unwrap_or_default(),
                None => configured_config_files
                    .values()
                    .find_map(|cf| {
                        cf.to_tool_request_set()
                            .ok()?
                            .tools
                            .get(ta.ba.as_ref())
                            .cloned()
                    })
                    .unwrap_or_default(),
            };
            check_named_os(ta, configured)?;
        }
        // Comparing backends needs their plugins, so only once the named tools are known
        // to be ones to install.
        let mut ts: Toolset = trs.clone().filter_by_tool(tools.clone()).into();
        extend_toolset(&mut ts, &task_requests);
        let named = self.get_requested_tool_versions(&ts, &expanded_runtimes)?;
        let anything = !named.is_empty() || !task_requests.is_empty();
        if let Some(union) = &mut monorepo_union
            && union.has_other_backends()
            && anything
        {
            union
                .ensure_plugins_installed(&install_config, self.is_dry_run())
                .await?;
            union
                .settle_backends(
                    &install_config,
                    &self.settle_options(true)?,
                    &mut task_requests,
                )
                .await?;
            base_trs = union.tool_request_set.clone();
            trs = extend_tool_request_set(union.installs(&install_config), &task_requests);
        }
        let mut ts: Toolset = trs.filter_by_tool(tools).into();
        extend_toolset(&mut ts, &task_requests);
        let mut tool_versions = self.get_requested_tool_versions(&ts, &expanded_runtimes)?;
        if let Some(union) = &mut monorepo_union {
            tool_versions = union
                .named_in_projects(
                    &install_config,
                    tool_versions,
                    &self.settle_options(true)?,
                    &mut task_requests,
                )
                .await?;
        }
        tool_versions.extend(task_requests);
        // Projects can make one request that their lockfiles pin differently.
        let pins = monorepo_union.as_ref().map(|_| &*install_config);
        dedup_tool_requests(&mut tool_versions, pins);
        ensure_compatible_install_requests(&tool_versions)?;
        named_tools.extend(tool_versions.iter().map(|tr| tr.ba().short.clone()));
        let targeted_dirs = self.targeted_tool_dirs(tool_versions.iter().map(|tr| &**tr.ba()))?;
        let (mut versions, install_error) = if tool_versions.is_empty() {
            warn!("no runtimes to install");
            warn!("specify a version with `mise install <TOOL>@<VERSION>`");
            (vec![], Ok(()))
        } else {
            if let Some(monorepo_union) = &monorepo_union {
                monorepo_union
                    .ensure_plugins_installed(&install_config, self.is_dry_run())
                    .await?;
            }
            let opts = self.install_opts(monorepo_union.as_ref())?;
            split_install_result(
                ts.install_all_versions(&mut install_config, tool_versions, &opts)
                    .await,
            )
        };
        // Tools that actually installed successfully. `versions` is mutated
        // below (retained to current versions for the lockfile/shim rebuild),
        // so capture the set now for the "installed but not activated" warning.
        let installed_shorts: HashSet<String> = versions
            .iter()
            .filter(|tv| tv.install_satisfied != Some(true))
            .map(|tv| tv.short().to_string())
            .collect();
        // In dry-run mode, check if any tools would be installed before filtering
        if self.is_dry_run() {
            if self.dry_run_code {
                let has_work = versions.iter().any(|tv| tv.install_satisfied != Some(true));
                if has_work {
                    return Err(exit::request(1));
                }
            }
            return install_error;
        }

        versions.retain(|tv| tv.install_satisfied != Some(true));

        let rebuild_result = if install_error.is_ok() || !versions.is_empty() {
            async {
                // because we may be installing a tool that is not in config, we need to restore the original tool args and reset everything
                env::TOOL_ARGS
                    .write()
                    .unwrap()
                    .clone_from(&original_tool_args);
                let config = Config::reset().await?;
                let rebuild_config = self.effective_config(&config, None).await?;
                let ts_owned;
                let ts = if self.monorepo {
                    ts_owned = Self::resolved_toolset_from_trs(
                        &rebuild_config,
                        recorded(&rebuild_config, &monorepo_union, &base_trs),
                    )
                    .await?;
                    &ts_owned
                } else {
                    rebuild_config
                        .get_toolset_with_opts(&ResolveOptions::without_lockfile_warnings())
                        .await?
                };
                let versions = configured_versions(&versions, ts);

                config::rebuild_shims_and_runtime_symlinks_targeting(
                    &rebuild_config,
                    ts,
                    &versions,
                    &targeted_dirs,
                    crate::lockfile::LockfileUpdateMode::Install,
                    self.locked_projects(LockedProjects::Using(named_tools)),
                )
                .await
            }
            .await
        } else {
            Ok(())
        };

        // Warn about tools that were installed but not in any config file.
        // Restrict to tools that actually installed — a tool whose install
        // failed is already reported by `install_error` below, and also
        // claiming it was "installed but not activated" would be misleading.
        let inactive_tools: Vec<String> = inactive_tools
            .into_iter()
            .filter(|t| installed_shorts.contains(t))
            .collect();
        // With --no-config there is no config file to add them to, as when bootstrap installs
        // tools as another account.
        if !inactive_tools.is_empty() && !Settings::no_config() {
            let tool_list = inactive_tools.join(", ");
            let use_cmds: Vec<String> = inactive_tools
                .iter()
                .map(|t| format!("  mise use {t}"))
                .collect();
            warn!(
                "{tool_list} installed but not activated — {} not in any config file.\nTo install and activate, run:\n{}",
                if inactive_tools.len() == 1 {
                    "it is"
                } else {
                    "they are"
                },
                use_cmds.join("\n"),
            );
        }

        combine_install_and_rebuild(install_error, rebuild_result)
    }

    /// The installs dir that `--system` or `--shared` names.
    fn destination(&self) -> Result<Option<PathBuf>> {
        let dir = if self.system {
            Some(Settings::get().system_installs_dir().to_path_buf())
        } else {
            self.shared.clone()
        };
        Ok(dir
            .map(|path| path.absolutize().map(|path| path.into_owned()))
            .transpose()?)
    }

    /// The dirs of `tools` in the `--system` or `--shared` destination, whose
    /// runtime links this command repairs even when it installs nothing new there.
    fn targeted_tool_dirs<'a>(
        &self,
        tools: impl Iterator<Item = &'a BackendArg>,
    ) -> Result<Vec<PathBuf>> {
        let Some(root) = self.destination()? else {
            return Ok(vec![]);
        };
        Ok(tools.map(|ba| root.join(ba.tool_dir_name())).collect())
    }

    /// `projects` with `--monorepo`, and otherwise only the current one.
    fn locked_projects(&self, projects: LockedProjects) -> LockedProjects {
        if self.monorepo {
            projects
        } else {
            LockedProjects::Current
        }
    }

    /// How to resolve what the projects of a monorepo ask for, to see what they would
    /// share. Without `latest_versions` an installed version satisfies a request, as it
    /// does for a bare `mise install`; `--force`, `--verify` and named tools look for a newer one.
    fn settle_options(&self, latest_versions: bool) -> Result<config::SettleOptions> {
        let destination = self.destination()?;
        Ok(config::SettleOptions {
            resolve: ResolveOptions {
                latest_versions,
                before_date: self.get_before_date()?,
                ..ResolveOptions::without_lockfile_warnings()
            },
            installing: true,
            keeps_installed: !self.force && destination.is_none(),
            destination,
        })
    }

    fn install_opts(&self, union: Option<&config::MonorepoUnion>) -> Result<InstallOptions> {
        #[cfg(unix)]
        if self.system && crate::system_install::under_sudo() {
            warn!(
                "running mise with sudo can leave root-owned files in your home directory; run mise as your user and it will invoke sudo only to publish into the system directory"
            );
        }
        let install_dir = self.destination()?;
        Ok(InstallOptions {
            force: self.force,
            verify: self.verify,
            jobs: self.jobs,
            raw: self.raw,
            missing_args_only: false,
            include_lazy: self.tool.is_some() || self.include_lazy,
            resolve_options: ResolveOptions {
                use_locked_version: true,
                latest_versions: true,
                latest_versions_for_all_requests: false,
                latest_versions_for_arguments_only: false,
                resolve_rolling_channels: false,
                prefer_exact_version: false,
                before_date: self.get_before_date()?,
                before_date_from_default: false,
                filter_installed_versions_by_release_date: false,
                offline: false,
                refresh_remote_versions: false,
                inactive: false,
                outdated_release_urls: false,
                warn_not_in_lockfile: true,
                defer_missing_lazy_tools: false,
                defer_missing_lazy_online: false,
                keep_moved_alias_pins: false,
                locked: false,
            },
            settled_versions: union
                .map(config::MonorepoUnion::settled_versions)
                .unwrap_or_default(),
            dry_run: self.is_dry_run(),
            locked: Settings::get().locked,
            install_dir,
            monorepo: self.monorepo,
            yes: self.yes || Settings::get().yes,
            explicit_yes: self.yes,
            mise_install: true,
            ..Default::default()
        })
    }

    /// Get the minimum_release_age cutoff from the CLI --minimum-release-age flag only.
    /// Per-tool and global setting fallbacks are handled in ToolRequest::resolve.
    fn get_before_date(&self) -> Result<Option<Timestamp>> {
        resolve_cli_minimum_release_age(self.minimum_release_age.as_deref())
    }

    fn get_requested_tool_versions(
        &self,
        ts: &Toolset,
        runtimes: &[ToolArg],
    ) -> Result<Vec<ToolRequest>> {
        let mut requests = vec![];
        // Arguments that spell their own `os` were checked by `check_named_os`, and it
        // overrides whatever the config says about the tool.
        let mut overridden = vec![];
        for ta in ToolArg::double_tool_condition(runtimes)? {
            let mut mine = vec![];
            let named_os = names_os(&ta);
            match ta.tvr {
                // user provided an explicit version
                Some(tv) => mine.push(tv),
                None => {
                    match ts.versions.get(ta.ba.as_ref()) {
                        // the tool is in config so fetch the params from config
                        // this may match multiple versions of one tool (e.g.: python)
                        Some(tvl) => {
                            for tvr in &tvl.requests {
                                mine.push(tvr.clone());
                            }
                        }
                        // In normal install mode, a bare tool absent from config defaults to
                        // @latest. In monorepo mode, bare tools are filters over the union.
                        None => {
                            if self.monorepo {
                                continue;
                            }
                            let tvr =
                                ToolRequest::new(ta.ba.clone(), "latest", ToolSource::Argument)?;
                            mine.push(tvr);
                        }
                    }
                }
            }
            if named_os {
                overridden.extend(mine);
            } else {
                requests.extend(mine);
            }
        }
        let mut requests = reject_os_excluded(requests)?;
        requests.extend(overridden);
        Ok(requests)
    }

    /// Whether a flake shell that the config selects is prepared after the tools.
    fn may_prepare_flake(&self) -> bool {
        !self.system && self.shared.is_none() && !self.is_dry_run()
    }

    /// Returns whether there was nothing to install.
    async fn install_missing_runtimes(
        &self,
        config: Arc<Config>,
        mut task_requests: Vec<ToolRequest>,
        packages_pending: bool,
    ) -> jdx_err::Result<bool> {
        let mut monorepo_union = if self.monorepo {
            Some(config.monorepo_install_union().await?)
        } else {
            None
        };
        let mut install_config = self
            .effective_config(&config, monorepo_union.as_ref())
            .await?;
        crate::lockfile::warn_outdated_lockfiles(&install_config);

        // Install plugins from [plugins] config section first
        // This must happen before checking for missing tools so env-only plugins get installed
        if let Some(monorepo_union) = &mut monorepo_union {
            monorepo_union
                .ensure_plugins_installed(&install_config, self.is_dry_run())
                .await?;
            monorepo_union
                .settle_backends(
                    &install_config,
                    &self
                        .settle_options(self.force || crate::install_tree::enabled(self.verify))?,
                    &mut task_requests,
                )
                .await?;
        } else {
            Toolset::ensure_config_plugins_installed(&config, self.is_dry_run()).await?;
        }

        let base_trs = measure!("get_tool_request_set", {
            match &monorepo_union {
                Some(union) => union.tool_request_set.clone(),
                None => config.get_tool_request_set().await?.clone(),
            }
        });
        let installs = (monorepo_union.as_ref())
            .map_or_else(|| base_trs.clone(), |union| union.installs(&install_config));
        let trs = extend_tool_request_set(installs, &task_requests);
        let install_candidates = trs
            .tools
            .values()
            .flatten()
            .filter(|tr| tr.is_os_supported() && !matches!(tr, ToolRequest::System { .. }))
            .cloned()
            .collect_vec();
        ensure_compatible_install_requests(&install_candidates)?;
        // Check for tools that don't exist in the registry
        // These were tracked during build() before being filtered out
        for ba in &trs.unknown_tools {
            // This will error with a proper message like "tool not found in mise tool registry"
            ba.backend()?;
        }
        // Before the tools, so the sync that follows their install links these
        let mut skills = crate::skills::fetch_declared(
            &install_config,
            self.get_before_date()?,
            self.monorepo,
            self.is_dry_run(),
        )
        .await?;
        let opts = self.install_opts(monorepo_union.as_ref())?;
        let install_candidates = install_candidates
            .into_iter()
            .filter(|tr| self.include_lazy || tr.options().lazy != Some(true))
            .collect_vec();
        #[cfg(nix_store)]
        let uses_nix = install_candidates
            .iter()
            .any(|tr| tr.ba().backend_type() == BackendType::Nix);
        let mut progress = (!opts.raw && !opts.dry_run)
            .then(|| {
                install_progress(
                    &MultiProgressReport::get(),
                    install_candidates
                        .iter()
                        .map(|tr| (tool_key(tr), tool_key(tr))),
                )
            })
            .flatten();
        // A version that is installed is checked against mise.lock when it is
        // installed again, so with verification on every one goes through. A
        // preview checks too, and reports one whose files differ as an install.
        let verify = crate::install_tree::enabled(self.verify);
        let requests = measure!("fetching install runtimes", {
            if self.force || verify {
                install_candidates
            } else {
                let mut missing = vec![];
                for tr in install_candidates {
                    let reporter = progress.as_ref().and_then(|p| p.start_tool(&tool_key(&tr)));
                    let satisfied = resolve_progress::scope(
                        reporter.as_ref().map(|p| p.reporter()),
                        tr.is_install_satisfied(&install_config, opts.settled_versions.get(&tr)),
                    )
                    .await;
                    // An installation that already satisfies the request is still recorded
                    // by the install layout (its version link, a lockfile pin); a preview
                    // never writes.
                    if satisfied && !opts.dry_run {
                        tr.note_layout_use(&install_config).await;
                    }
                    if satisfied && tr.options().postinstall().is_none_or(|(_, always)| !always) {
                        if let Some(reporter) = reporter {
                            reporter.finish_with_icon(
                                "already installed".into(),
                                ProgressIcon::Skipped,
                            );
                            reporter.complete(None);
                        }
                    } else {
                        if let Some(progress) = &progress {
                            progress.queue_tool(&tool_key(&tr));
                        }
                        missing.push(tr);
                    }
                }
                missing
            }
        });
        let has_work = !requests.is_empty();
        let (versions, install_error) = if requests.is_empty() {
            if let Some(mut progress) = progress.take() {
                progress.finish(vec![]);
            }
            measure!("run_postinstall_hook", {
                // A hook can still select a flake shell, and that can fail, so [Self::run] says it
                // after both.
                if !self.may_prepare_flake() {
                    info!("{ALL_INSTALLED}");
                }
                if !self.is_dry_run() {
                    // No reshim follows, and this may be the first mise sees of the project.
                    Box::pin(crate::shims::ensure_static_shims(&install_config)).await;
                }
                // Nothing was installed, but postinstall still runs (idempotent
                // project setup relies on it); MISE_INSTALLED_TOOLS is [] so hooks
                // can guard on actual installs. (#10574)
                let ts_owned;
                let ts = if self.is_dry_run() {
                    // Preview mode only needs the hook-selection context. Avoid
                    // resolving the full toolset solely to describe the hook.
                    ts_owned = Toolset::from(base_trs.clone());
                    &ts_owned
                } else if self.monorepo || self.include_task_tools {
                    ts_owned =
                        Self::resolved_toolset_from_trs(&install_config, trs.clone()).await?;
                    &ts_owned
                } else {
                    install_config
                        .get_toolset_with_opts(&ResolveOptions::without_lockfile_warnings())
                        .await?
                };
                hooks::run_one_hook_with_context(
                    &install_config,
                    ts,
                    Hooks::Postinstall,
                    None,
                    Some(hooks::HookTools::Installed(&[])),
                    self.is_dry_run(),
                    false,
                )
                .await;
                (vec![], Ok(()))
            })
        } else {
            let mut ts = Toolset::from(trs.clone());
            measure!("install_all_versions", {
                split_install_result(
                    ts.install_all_versions_with_progress(
                        &mut install_config,
                        requests,
                        &opts,
                        progress,
                    )
                    .await,
                )
            })
        };
        // An older mise installed the tools without the certificates.
        #[cfg(nix_store)]
        if uses_nix && !self.is_dry_run() {
            crate::backend::nix_flake::update_certificates();
        }
        // With nothing to install, no install syncs the skills, links mise's
        // own, or once the last `[skills]` entry has gone, prunes its link.
        let settings = Settings::get();
        let prunes = settings.skills.auto_sync && settings.skills.prune;
        if !has_work && !self.is_dry_run() {
            if self.monorepo {
                Box::pin(crate::skills::auto_sync_monorepo_skills(&config)).await;
            } else if skills.declared || prunes || crate::skills::auto_syncs_builtin() {
                crate::skills::auto_sync_skills(&install_config).await;
            } else {
                crate::skills::refresh_builtin();
            }
        }
        if self.is_dry_run() {
            if self.dry_run_code
                && (packages_pending
                    || skills.pending
                    || has_work && versions.iter().any(|tv| tv.install_satisfied != Some(true)))
            {
                return Err(exit::request(1));
            }
            return combine_with_skills(install_error, &skills.failed).map(|()| !has_work);
        }

        // An `always` postinstall on an existing tool is a successful request,
        // but no installation needs a shim or lockfile rebuild.
        let versions = versions
            .into_iter()
            .filter(|tv| tv.install_satisfied != Some(true))
            .collect::<Vec<_>>();
        let rebuild_result = if install_error.is_ok() || !versions.is_empty() {
            measure!("rebuild_shims_and_runtime_symlinks", {
                async {
                    let rebuild_config = self.effective_config(&install_config, None).await?;
                    let ts_owned;
                    let ts = if self.monorepo {
                        ts_owned = Self::resolved_toolset_from_trs(
                            &rebuild_config,
                            recorded(&rebuild_config, &monorepo_union, &base_trs),
                        )
                        .await?;
                        &ts_owned
                    } else {
                        rebuild_config
                            .get_toolset_with_opts(&ResolveOptions::without_lockfile_warnings())
                            .await?
                    };
                    let versions = configured_versions(&versions, ts);
                    config::rebuild_shims_and_runtime_symlinks_targeting(
                        &rebuild_config,
                        ts,
                        &versions,
                        &self.targeted_tool_dirs(trs.tools.keys().map(|ba| &**ba))?,
                        crate::lockfile::LockfileUpdateMode::Install,
                        self.locked_projects(LockedProjects::All),
                    )
                    .await
                }
                .await
            })
        } else {
            Ok(())
        };
        // After the rebuild: a local skill may be one that a postinstall hook
        // writes, reached through a runtime symlink
        let settled = async {
            // The project's own hook ran after the config was last read, and may
            // have changed what it declares. The tools are installed all the same
            // where it cannot be read now.
            if hooks::may_run(&install_config, Hooks::Postinstall).await {
                match Config::reset().await {
                    Ok(reloaded) => install_config = reloaded,
                    Err(err) => {
                        warn!("could not read the config again after the postinstall hook: {err:#}")
                    }
                }
            }
            // Every project of a monorepo, whether or not a tool was installed
            let config = self.effective_config(&install_config, None).await?;
            let usable = skills.settle_local(&config, self.monorepo)?;
            // Boxed: each project's config and toolset may be resolved in there.
            Box::pin(crate::skills::auto_sync_local_skills(
                &config,
                &usable,
                self.monorepo,
            ))
            .await;
            Ok(())
        }
        .await;
        combine_with_skills(
            combine_install_and_rebuild(install_error, rebuild_result.and(settled)),
            &skills.failed,
        )
        .map(|()| !has_work)
    }

    async fn effective_config(
        &self,
        config: &Arc<Config>,
        monorepo_union: Option<&config::MonorepoUnion>,
    ) -> Result<Arc<Config>> {
        if !self.monorepo {
            return Ok(config.clone());
        }
        let (config_files, repo_urls) = match monorepo_union {
            Some(union) => (union.config_files.clone(), union.repo_urls.clone()),
            None => {
                let union = config.monorepo_install_union().await?;
                (union.config_files, union.repo_urls)
            }
        };
        Ok(config.with_monorepo_config_files(config_files, repo_urls))
    }

    async fn resolved_toolset_from_trs(
        config: &Arc<Config>,
        trs: ToolRequestSet,
    ) -> Result<Toolset> {
        let mut ts: Toolset = trs.into();
        ts.resolve_with_opts(config, &ResolveOptions::without_lockfile_warnings())
            .await?;
        Ok(ts)
    }
}

/// Those of the `installed` versions that the config, resolved as `ts`, asks for. Projects of
/// a monorepo that ask for the same thing share its install: it is in the result for each of
/// them, as if installed there, so that each one's lockfile records it.
fn configured_versions(installed: &[ToolVersion], ts: &Toolset) -> Vec<ToolVersion> {
    let current = ts.list_current_versions();
    let mut configured = vec![];
    for tv in installed {
        // Match the configured package and options, not graph identity: accepting
        // an edited sidecar deliberately changes the installed graph identity.
        let matching = (current.iter().map(|(_, cv)| cv))
            .filter(|cv| {
                tv.ba() == cv.ba()
                    && tv.version == cv.version
                    && tv.request.options() == cv.request.options()
            })
            .collect_vec();
        if matching.is_empty() {
            continue;
        }
        configured.push(tv.clone());
        // A version named on the command line is no project's request.
        if !(matching.iter()).any(|cv| cv.request.source() == tv.request.source()) {
            continue;
        }
        for cv in matching {
            // The tool name can stand for another backend in each project.
            let shares_install = cv.ba().full_without_opts() == tv.ba().full_without_opts()
                && cv.request.version() == tv.request.version()
                && !(installed.iter()).any(|other| {
                    other.request.source() == cv.request.source()
                        && other.ba() == cv.ba()
                        && other.version == cv.version
                });
            // What a lockfile has for the version already stays as it is.
            if shares_install && !cv.resolved_from_lockfile() {
                let mut tv = tv.clone();
                tv.request = cv.request.clone();
                configured.push(tv);
            }
        }
    }
    configured
}

/// Report a failed install ahead of a failure in the shim and lockfile rebuild
/// that follows it. The rebuild refuses to write lockfiles after any failed
/// install, so without this its generic "previous lockfiles were preserved"
/// error would replace the reason the tool failed to install.
pub(super) fn combine_install_and_rebuild(install: Result<()>, rebuild: Result<()>) -> Result<()> {
    match (install, rebuild) {
        (Err(install), Err(rebuild)) => Err(err!("{install:#}\n{rebuild:#}")),
        (Err(install), Ok(())) => Err(install),
        (Ok(()), rebuild) => rebuild,
    }
}

const ALL_INSTALLED: &str = "all tools are installed";

/// Fail an install that left declared skills unfetched, once everything else
/// is installed, keeping the reason any tool failed ahead of it.
fn combine_with_skills(install: Result<()>, failed: &[String]) -> Result<()> {
    if failed.is_empty() {
        return install;
    }
    let skills = format!("could not fetch skills: {}", failed.join(", "));
    match install {
        Err(install) => {
            warn!("{skills}");
            Err(install)
        }
        Ok(()) => Err(err!(skills)),
    }
}

type ToolRequestIdentity = (String, String, ToolVersionOptions);

fn tool_request_identity(request: &ToolRequest) -> ToolRequestIdentity {
    (request.ba().full(), request.version(), request.options())
}

/// The requests of a monorepo install as the lockfiles record them.
fn recorded(
    config: &Config,
    union: &Option<config::MonorepoUnion>,
    installed: &ToolRequestSet,
) -> ToolRequestSet {
    let installed = installed.clone();
    match union {
        Some(union) => union.recorded_requests(config, installed),
        None => installed,
    }
}

fn extend_tool_request_set(
    mut requests: ToolRequestSet,
    additional: &[ToolRequest],
) -> ToolRequestSet {
    let mut seen = requests
        .tools
        .values()
        .flatten()
        .map(tool_request_identity)
        .collect::<HashSet<_>>();
    for request in additional {
        if seen.insert(tool_request_identity(request)) {
            requests.add_version(request.clone(), request.source());
        }
    }
    requests
}

/// Keep one of the requests for the same thing, or with `pins` one for each version that
/// the lockfiles of that config pin it at.
fn dedup_tool_requests(requests: &mut Vec<ToolRequest>, pins: Option<&Config>) {
    let mut seen = HashSet::new();
    requests.retain(|request| {
        seen.insert((
            tool_request_identity(request),
            pins.map(|config| request.pinned_version(config)),
        ))
    });
}

fn extend_toolset(toolset: &mut Toolset, additional: &[ToolRequest]) {
    let mut seen = toolset
        .versions
        .values()
        .flat_map(|versions| &versions.requests)
        .map(tool_request_identity)
        .collect::<HashSet<_>>();
    for request in additional {
        if seen.insert(tool_request_identity(request)) {
            toolset.add_version(request.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::BackendArg;
    use crate::toolset::parse_tool_options;

    fn request(version: &str, options: &str, source: ToolSource) -> ToolRequest {
        ToolRequest::new_with_options(
            Arc::new(BackendArg::new(
                "tiny".to_string(),
                Some("asdf:mise-plugins/mise-tiny".to_string()),
            )),
            version,
            parse_tool_options(options),
            source,
        )
        .unwrap()
    }

    #[test]
    fn root_yes_is_explicit_install_consent() {
        let mut install = Install::default();
        install.inherit_root_yes(true);

        let options = install.install_opts(None).unwrap();
        assert!(options.yes);
        assert!(options.explicit_yes);
    }

    #[test]
    fn task_request_union_deduplicates_identical_requests_across_sources() {
        let configured = request("1.0.0", "", ToolSource::Argument);
        let task = request(
            "1.0.0",
            "",
            ToolSource::MiseToml(PathBuf::from("mise.toml")),
        );
        let mut requests = ToolRequestSet::new();
        requests.add_version(configured.clone(), configured.source());

        let requests = extend_tool_request_set(requests, &[task]);

        assert_eq!(requests.tools.values().flatten().count(), 1);
    }

    #[test]
    fn task_request_union_preserves_versions_and_options() {
        let configured = request("1.0.0", "flavor=one", ToolSource::Argument);
        let task_version = request("2.0.0", "flavor=one", ToolSource::Argument);
        let task_options = request("1.0.0", "flavor=two", ToolSource::Argument);
        let mut requests = ToolRequestSet::new();
        requests.add_version(configured.clone(), configured.source());

        let requests = extend_tool_request_set(requests, &[task_version, task_options]);

        assert_eq!(requests.tools.values().flatten().count(), 3);
    }
}
