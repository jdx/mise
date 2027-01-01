use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use indexmap::{IndexMap, IndexSet};
use itertools::Itertools;
use jdx_err::Result;
use jdx_err::WrapErr;
use tokio::sync::OnceCell;
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;

use crate::args::BackendArg;
use crate::config::settings::Settings;
use crate::config::{Config, SettingsExt};
use crate::errors::Error;
use crate::hooks::{Hooks, InstalledToolInfo};
use crate::install_context::{InstallContext, install_dependency_declarations};
use crate::plugins::PluginType;
use crate::registry::REGISTRY;
use crate::toolset::Toolset;
use crate::toolset::helpers::{TVTuple, preflight_system_deps, show_python_install_hint};
use crate::toolset::install_options::InstallOptions;
use crate::toolset::tool_deps::{
    ToolDeps, ensure_compatible_install_requests, graph_key, tool_key,
};
use crate::toolset::tool_request::ToolRequest;
use crate::toolset::tool_source::ToolSource;
use crate::toolset::tool_version::{ResolveOptions, ToolVersion};
use crate::ui::install_progress::{InstallProgress, ToolProgress, install_progress};
use crate::ui::multi_progress_report::{InstallBatch, MultiProgressReport};
use crate::{backend, config, env, hooks, runtime_symlinks, shims};

/// The options of `request` that can change where its commands are found, such as `bin_path`,
/// `filter_bins` or a `platforms` table.
fn bin_layout_options(request: &ToolRequest) -> IndexMap<String, toml::Value> {
    request
        .options()
        .opts
        .iter()
        .filter(|(key, _)| {
            key.contains("bin") || key.starts_with("platforms") || *key == "rename_exe"
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// What `request` asks for, with any alias that needs no network expanded.
fn static_selector(
    config: &Config,
    backend: &crate::backend::ABackend,
    request: &ToolRequest,
) -> String {
    let version = request.version();
    match config.resolve_static_alias(backend, &version) {
        Ok(Some(alias)) => alias,
        _ => version,
    }
}

impl Toolset {
    async fn missing_lazy_bin_provider(
        &self,
        config: &Arc<Config>,
        bin_name: &str,
    ) -> Result<Option<ToolVersion>> {
        // Only versions that could provide this bin need the backend-specific
        // satisfaction check; running it for every tool would spawn e.g. rustup
        // on each shim call.
        let may_provide = |tv: &ToolVersion| {
            tv.request.options().lazy == Some(true)
                || tv.ba().matches_bin_name(bin_name)
                || tv
                    .ba()
                    .registry_tool()
                    .is_some_and(|tool| tool.provides_bin(bin_name))
        };
        let not_hidden = self.not_hidden_by_flake(bin_name);
        let mut providers = self
            .list_missing_versions_checking(config, may_provide)
            .await
            .into_iter()
            .filter(&not_hidden)
            .filter_map(|tv| {
                let options = tv.request.options();
                if options.lazy == Some(true) {
                    match tv.request.lazy_bins() {
                        Ok(Some(bins))
                            if bins.iter().any(|bin| lazy_bin_names_eq(bin, bin_name)) =>
                        {
                            Some(Ok(tv))
                        }
                        Ok(_) => None,
                        // Missing metadata for one lazy declaration says nothing
                        // about whether another declaration provides this command.
                        // ensure_lazy_shims reports that declaration's error while
                        // still materializing the valid providers' shims.
                        Err(_) => None,
                    }
                } else if tv.ba().matches_bin_name(bin_name)
                    || tv
                        .ba()
                        .registry_tool()
                        .is_some_and(|tool| tool.provides_bin(bin_name))
                {
                    Some(Ok(tv))
                } else {
                    None
                }
            })
            .map(|tv| tv.and_then(|tv| Ok((tv.backend()?, tv))))
            .collect::<Result<Vec<_>>>()?;
        Self::sort_by_overrides(&mut providers)?;
        Ok(providers
            .into_iter()
            .next()
            .and_then(|(_, tv)| (tv.request.options().lazy == Some(true)).then_some(tv)))
    }

    pub async fn has_missing_lazy_bin_provider(
        &self,
        config: &Arc<Config>,
        bin_name: &str,
    ) -> Result<bool> {
        Ok(self
            .missing_lazy_bin_provider(config, bin_name)
            .await?
            .is_some())
    }

    /// `requests` plus the missing configured tools they depend on, transitively.
    ///
    /// A dependency is commonly lazy itself (a lazy npm tool and a lazy `node`), so
    /// nothing else installs it and the dependent alone fails its dependency preflight.
    /// A dependency is added only when `may_install` allows it, the same check the
    /// caller applies to the tool it installs: trust (see [`may_install_unasked`]) and,
    /// for the not-found path, `auto_install_disable_tools`. A dependency it refuses is
    /// left out, and the dependent then fails its preflight with the message that says
    /// which dependency to install.
    async fn with_missing_install_dependencies(
        &self,
        config: &Arc<Config>,
        mut requests: Vec<ToolRequest>,
        may_install: impl Fn(&ToolVersion) -> bool,
    ) -> Vec<ToolRequest> {
        let missing = self.list_missing_versions_for_install(config).await;
        let mut next = 0;
        while next < requests.len() {
            let declarations = install_dependency_declarations(&requests[next]);
            next += 1;
            for candidate in &missing {
                // Keyed on the request, not the backend: the preflight requires every
                // configured version of a dependency, not just the first one.
                if declarations.matches(candidate.ba())
                    && may_install(candidate)
                    && !requests.contains(&candidate.request)
                {
                    requests.push(candidate.request.clone());
                }
            }
        }
        requests
    }

    pub async fn install_missing_lazy_bin(
        &mut self,
        config: &mut Arc<Config>,
        bin_name: &str,
    ) -> Result<Option<Vec<ToolVersion>>> {
        let Some(tv) = self.missing_lazy_bin_provider(config, bin_name).await? else {
            return Ok(None);
        };
        // The provider passes the same check as its dependencies.
        if !may_install_unasked(&tv, true) {
            return Ok(None);
        }
        // The batch can span scopes, so each tool resolves its own destination rather
        // than inheriting the provider's. The provider's own directory is still needed
        // to explain a failure that is caused by writing outside the user's install dir.
        let provider_install_dir = scope_installs_dir(&tv.request);
        // Running a lazy tool for the first time doesn't need the other missing ones resolved.
        let install_options = InstallOptions {
            reason: "lazy shim".into(),
            scoped_install_dirs: true,
            after_install_resolve: ResolveOptions {
                defer_missing_lazy_tools: true,
                // Nothing shows what resolves after the install, so this doesn't wait for
                // `prefer_offline`: a command wrapper can reach here without it.
                defer_missing_lazy_online: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let requests = self
            .with_missing_install_dependencies(config, vec![tv.request.clone()], |dep| {
                may_install_unasked(dep, true)
            })
            .await;
        let installed = self
            .install_all_versions(config, requests, &install_options)
            .await
            .wrap_err_with(|| {
                provider_install_dir.as_ref().map_or_else(
                    || format!("failed to install lazy tool {}", tv.style()),
                    |dir| {
                        format!(
                            "failed to install lazy tool {} into {}. Preinstall it with appropriate privileges or set system_installs_dir to a writable directory",
                            tv.style(),
                            crate::file::display_path(dir)
                        )
                    },
                )
            })?;
        if !installed.is_empty() {
            let ts = config
                .get_toolset_with_opts(&ResolveOptions {
                    warn_not_in_lockfile: false,
                    ..install_options.after_install_resolve.clone()
                })
                .await?;
            config::rebuild_shims_and_runtime_symlinks(
                config,
                ts,
                &installed,
                crate::lockfile::LockfileUpdateMode::Normal,
            )
            .await?;
        }
        Ok(Some(installed))
    }

    pub async fn should_install_missing_registry_bin_provider(
        &self,
        config: &Arc<Config>,
        bin_name: &str,
    ) -> Result<bool> {
        let not_hidden = self.not_hidden_by_flake(bin_name);
        let mut providers = vec![];
        for (backend, tv) in self.list_current_versions() {
            if !not_hidden(&tv) {
                continue;
            }
            if backend.is_version_installed(config, &tv, true) {
                if backend
                    .which(config, &tv, bin_name)
                    .await
                    .ok()
                    .flatten()
                    .is_some()
                {
                    providers.push((backend, tv));
                }
            } else if REGISTRY
                .get(&tv.ba().short)
                .is_some_and(|tool| tool.provides_bin(bin_name))
                && match &Settings::get().auto_install_disable_tools {
                    Some(disable_tools) => !disable_tools.contains(&tv.ba().short),
                    None => true,
                }
            {
                providers.push((backend, tv));
            }
        }
        Self::sort_by_overrides(&mut providers)?;
        Ok(providers.first().is_some_and(|(backend, tv)| {
            !backend.is_version_installed(config, tv, true)
                && REGISTRY
                    .get(&tv.ba().short)
                    .is_some_and(|tool| tool.provides_bin(bin_name))
        }))
    }

    #[async_backtrace::framed]
    /// Installs missing tool versions and returns (installed_versions, still_missing_versions).
    /// This avoids callers needing to re-compute the missing versions list.
    pub async fn install_missing_versions(
        &mut self,
        config: &mut Arc<Config>,
        opts: &InstallOptions,
    ) -> Result<(Vec<ToolVersion>, Vec<ToolVersion>)> {
        // Only versions this call may install need the backend-specific
        // satisfaction check. The rest are reported from install markers, as
        // hook-env does, so a shim call does not run e.g. rustup for every
        // configured tool.
        let missing = self
            .list_missing_versions_checking(config, |tv| self.may_auto_install(tv, opts))
            .await;

        // If auto-install is explicitly disabled, skip installation but return what's missing
        if opts.skip_auto_install {
            return Ok((vec![], missing));
        }

        let mut versions = missing
            .iter()
            .filter(|tv| self.may_auto_install(tv, opts))
            .map(|tv| tv.request.clone())
            .collect_vec();
        // Ensure options from toolset are preserved during auto-install
        self.init_request_options(&mut versions);
        let installed = self.install_all_versions(config, versions, opts).await?;
        if opts.dry_run {
            // Dry-run install results describe the planned installs. They are not
            // present on disk, so rebuilding shims/runtime symlinks or updating
            // lockfiles for them would both mutate state and advertise tools that
            // cannot be executed.
            return Ok((installed, missing));
        }
        if !installed.is_empty() {
            let ts = config
                .get_toolset_with_opts(&ResolveOptions {
                    warn_not_in_lockfile: false,
                    ..opts.after_install_resolve.clone()
                })
                .await?;
            config::rebuild_shims_and_runtime_symlinks(
                config,
                ts,
                &installed,
                crate::lockfile::LockfileUpdateMode::Normal,
            )
            .await?;
            // Re-check what's still missing after installation
            let still_missing = self
                .list_missing_versions_checking(config, |tv| self.may_auto_install(tv, opts))
                .await;
            return Ok((installed, still_missing));
        }
        // Nothing was installed, the missing list is unchanged
        Ok((installed, missing))
    }

    /// Whether `install_missing_versions` would install `tv` if it were missing.
    fn may_auto_install(&self, tv: &ToolVersion, opts: &InstallOptions) -> bool {
        !opts.skip_auto_install
            && (tv.request.options().lazy != Some(true)
                || opts.include_lazy
                || opts.include_lazy_tools.contains(&tv.ba().short))
            && (!opts.missing_args_only
                || self
                    .versions
                    .get(tv.ba())
                    .is_some_and(|tvl| matches!(tvl.source, ToolSource::Argument)))
            && opts
                .auto_install_disable_tools
                .as_ref()
                .is_none_or(|tools| !tools.contains(&tv.ba().short))
            && may_install_unasked(tv, true)
    }

    /// sets the options on incoming requests to install to whatever is already in the toolset
    /// this handles the use-case where you run `mise use github:cilium/cilium-cli` (without CLi options)
    /// but this tool has options inside mise.toml
    pub(super) fn init_request_options(&self, requests: &mut Vec<ToolRequest>) {
        for tr in requests {
            // Read from its own project's config, whose options these are.
            if tr.ba().project().is_some() {
                continue;
            }
            tr.reapply_alias_options();
            let unloaded = self.unloaded.as_ref();
            if let Some(entries) = unloaded.and_then(|unloaded| unloaded.requests.get(tr.ba())) {
                if let Some(config_options) =
                    super::tool_request_set::configured_options_for_runtime_request(entries, tr)
                {
                    tr.apply_config_options(config_options);
                }
                continue;
            }
            if let Some(tvl) = self.versions.get(tr.ba()) {
                // Requests cloned from this toolset already carry their own
                // per-entry options, including platform filters. Do not
                // collapse duplicate selectors onto another config entry.
                if tvl.requests.contains(tr) {
                    continue;
                }
                // A late request (such as one from `mise use`) needs the original
                // declaration, not options borrowed by the active env version.
                let candidates = if matches!(tvl.source, ToolSource::Environment(..)) {
                    self.pre_env_requests.get(tr.ba()).unwrap_or(&tvl.requests)
                } else {
                    &tvl.requests
                };
                // Those of a project with another backend are for that backend.
                let candidates = candidates.iter().filter(|r| r.ba().project().is_none());
                // If selection is ambiguous, preserve options already on the request.
                if let Some(config_options) =
                    super::tool_request_set::configured_options_for_runtime_request(candidates, tr)
                {
                    tr.apply_config_options(config_options);
                }
            }
        }
    }

    #[async_backtrace::framed]
    pub async fn install_all_versions(
        &mut self,
        config: &mut Arc<Config>,
        versions: Vec<ToolRequest>,
        opts: &InstallOptions,
    ) -> Result<Vec<ToolVersion>> {
        self.install_all_versions_with_progress(config, versions, opts, None)
            .await
    }

    pub async fn install_all_versions_with_progress(
        &mut self,
        config: &mut Arc<Config>,
        mut versions: Vec<ToolRequest>,
        opts: &InstallOptions,
        progress: Option<Box<dyn InstallProgress>>,
    ) -> Result<Vec<ToolVersion>> {
        if versions.is_empty() {
            // Configured plugins are still installed when no tools need work
            // (for example, env-only plugins).
            Self::ensure_config_plugins_installed(config, opts.dry_run).await?;
            return Ok(vec![]);
        }

        self.init_request_options(&mut versions);
        // Some backends own a versioned runtime for one consumer. Add those
        // requests to this installation batch before constructing the graph so
        // the runtime is installed first rather than being borrowed from the
        // active shell toolset.
        // The backend itself may request a runtime from the same backend as a
        // tool selected by the caller. Track dependencies by their full request
        // key, rather than just their backend, so that private runtimes are not
        // returned to callers such as `mise use` and persisted as user tools.
        let private_dependency_keys = self.add_private_install_dependencies(&mut versions)?;
        for request in &versions {
            crate::backend::npm::ensure_node_option_unlocked(config, request, opts.locked)?;
        }
        ensure_compatible_install_requests(&versions)?;
        ensure_safe_install_options(&versions)?;

        // Validate shared install destinations before plugin installation or
        // hooks introduce side effects.
        Self::ensure_config_plugins_installed(config, opts.dry_run).await?;

        // Initialize a footer for the entire install session once (before batching)
        let mpr = MultiProgressReport::get();
        let lookup = std::mem::take(&mut *self.lookup.lock().unwrap());
        let mut install_progress = progress.or_else(|| {
            let progress = (!opts.raw && !opts.dry_run)
                .then(|| {
                    install_progress(&mpr, versions.iter().map(|tr| (tool_key(tr), tool_key(tr))))
                })
                .flatten()?;
            // Without a session of the caller, the user waited for the lookup before this one.
            progress.count_lookup(lookup);
            Some(progress)
        });
        if opts.hide_success_summary
            && let Some(progress) = &mut install_progress
        {
            progress.hide_success_summary();
        }
        let footer = if opts.dry_run || install_progress.is_some() {
            InstallBatch::default()
        } else {
            mpr.init_footer(None, versions.len())
        };

        let preinstall_ts = if opts.dry_run {
            None
        } else {
            hooks::toolset_for_install_hooks(config, Hooks::Preinstall, self).await
        };
        hooks::run_one_hook_with_context(
            config,
            preinstall_ts.as_ref().unwrap_or(self),
            Hooks::Preinstall,
            None,
            None,
            opts.dry_run,
            opts.global_hooks_only,
        )
        .await;

        show_python_install_hint(&versions);

        let mut disabled_backend_errors = vec![];
        versions.retain(|tr| {
            if let Ok(backend) = tr.backend()
                && let Err(err) = backend::ensure_backend_enabled(&backend.get_type())
            {
                disabled_backend_errors.push((tr.clone(), err));
                false
            } else {
                true
            }
        });

        // Ensure plugins are installed before building dependency graph
        let plugin_errors = self.ensure_plugins_installed(config, &versions, opts).await;

        // Filter out tools with plugin errors
        let tools_with_plugin_errors: HashSet<_> =
            plugin_errors.iter().map(|(tr, _)| tr.clone()).collect();
        versions.retain(|tr| !tools_with_plugin_errors.contains(tr));

        // Check plugin-declared system prerequisites before compiling anything.
        // Runs here (after plugins are installed, before parallel install tasks
        // spawn) so declarations are readable and the non-Send driver stays on
        // the main task.
        preflight_system_deps(config, &versions, opts).await;

        // Build dependency graph and install using Kahn's algorithm
        let (installed, failed, attempted_failures) = self
            .install_with_deps(config, versions, opts, install_progress.as_deref(), &footer)
            .await;
        // Capture the completed installation itself before config reload, floating-link
        // rebuilds, or a caller's later config write can change what a second lookup sees.
        // Hook-only requests must remain in the return value for callers such as
        // `mise use` that persist the selected version, but they are not installs.
        let installed_tools: Vec<InstalledToolInfo> = installed
            .iter()
            .filter(|tv| tv.install_satisfied != Some(true))
            .map(InstalledToolInfo::from)
            .collect();
        // What this batch did install, whose links the rebuild after a failure
        // may repair even in a dir this user cannot write.
        let mut changed_paths = runtime_symlinks::changed_by_install(
            installed
                .iter()
                .filter(|tv| tv.install_satisfied != Some(true)),
        );
        let failed_backends = attempted_failures
            .iter()
            .filter_map(|tr| tr.backend().ok())
            .unique_by(|backend| backend.ba().installs_path().to_path_buf())
            .collect_vec();
        if let Some(root) = &opts.install_dir {
            changed_paths.extend(runtime_symlinks::changed_by_failure(root, &failed_backends));
        }

        // Update footer for errors found before install tasks are spawned.
        let pre_install_error_count = disabled_backend_errors.len() + plugin_errors.len();
        if pre_install_error_count > 0 {
            footer.advance(pre_install_error_count);
        }

        // Combine plugin errors with installation failures
        let mut all_failed = disabled_backend_errors;
        all_failed.extend(plugin_errors);
        all_failed.extend(failed);
        if let Some(progress) = install_progress.as_mut() {
            progress.finish(
                all_failed
                    .iter()
                    .map(|(tr, error)| (tool_key(tr), error.to_string()))
                    .collect(),
            );
        }

        // Skip config reload and resolve in dry-run mode
        if !opts.dry_run && opts.reload_config {
            // Reload config and resolve (ignoring errors like the original does)
            trace!("install: reloading config");
            crate::lockfile::reload_config_after_install(config, &installed).await?;
            trace!("install: resolving");
            if let Err(err) = self
                .resolve_with_opts(config, &opts.after_install_resolve)
                .await
            {
                debug!("error resolving versions after install: {err:#}");
            }
            if !failed_backends.is_empty()
                && let Err(err) = runtime_symlinks::rebuild_for_backends(
                    config,
                    self,
                    failed_backends,
                    &changed_paths,
                )
                .await
            {
                warn!("failed to restore runtime symlinks after install failure: {err:#}");
            }
        } else if !opts.dry_run {
            // The caller has a live config that other work is using. Refresh this
            // toolset against that snapshot without replacing the global config.
            trace!("install: resolving without reloading config");
            if let Err(err) = self
                .resolve_with_opts(config, &opts.after_install_resolve)
                .await
            {
                debug!("error resolving versions after install: {err:#}");
            }
            if !failed_backends.is_empty()
                && let Err(err) = runtime_symlinks::rebuild_for_backends(
                    config,
                    self,
                    failed_backends,
                    &changed_paths,
                )
                .await
            {
                warn!("failed to restore runtime symlinks after install failure: {err:#}");
            }
        }
        if !opts.dry_run {
            if opts.monorepo {
                // Boxed: each project's config and toolset are resolved in there.
                Box::pin(crate::skills::auto_sync_monorepo_skills(config)).await;
            } else {
                crate::skills::auto_sync_skills(config).await;
            }
        }

        // Debug logging for successful installations. This can run plugin scripts, so a log file
        // at debug does not ask for it; only the terminal's level does.
        if env::term_log_level() >= log::LevelFilter::Debug {
            for tv in installed.iter() {
                let backend = tv.backend()?;
                let bin_paths = backend
                    .list_bin_paths(config, tv)
                    .await
                    .map_err(|e| {
                        warn!("Error listing bin paths for {tv}: {e:#}");
                    })
                    .unwrap_or_default();
                debug!("[{tv}] list_bin_paths: {bin_paths:?}");
                let env = backend
                    .exec_env(config, self, tv)
                    .await
                    .map_err(|e| {
                        warn!("Error running exec-env: {e:#}");
                    })
                    .unwrap_or_default();
                if !env.is_empty() {
                    // Names only: a plugin's values can be secrets nobody registered.
                    debug!("[{tv}] exec_env: {:?}", env.keys().collect_vec());
                }
            }
        }

        // Finish the global footer before running hooks so output isn't masked
        footer.finish(all_failed.is_empty());
        if install_progress.is_some() && !opts.dry_run {
            mpr.finish_progress();
        }

        if opts.dry_run {
            hooks::run_one_hook_with_context(
                config,
                self,
                Hooks::Postinstall,
                None,
                None,
                opts.dry_run,
                opts.global_hooks_only,
            )
            .await;
        } else {
            // Run post-install hook with installed tools info
            // `self` was re-resolved after the config reload above and still
            // contains explicitly requested and task-only tools that are not
            // present in the reloaded project config.
            //
            // Runtime symlinks for fuzzy requests (`latest`, `1`) are only rebuilt
            // after the hook, so lock the just-installed versions in a copy of the
            // toolset: the hook's PATH then resolves to them rather than to the
            // version being replaced (#14842).
            let mut hook_ts = self.clone();
            hook_ts.tera_ctx = Default::default();
            for tvl in hook_ts.versions.values_mut() {
                let sole_entry = tvl.versions.len() == 1;
                for tv in tvl.versions.iter_mut() {
                    // Take the completed install itself rather than the re-resolved
                    // entry: a lockfile pinning the old version re-resolves `self`
                    // back to it even though the upgrade installed a newer one. A
                    // version that was already installed counts too (`upgrade --bump`
                    // can select one), though it is not listed as installed.
                    let same_slot = |d: &&ToolVersion| {
                        !private_dependency_keys.contains(&graph_key(&d.request))
                            && d.ba().installs_path() == tv.ba().installs_path()
                            && d.request.source() == tv.request.source()
                            && d.request.lockfile_scope() == tv.request.lockfile_scope()
                    };
                    // `upgrade --bump` installs a new selector while the config still
                    // holds the old one, so fall back to the only install of a tool
                    // that is configured once.
                    let done = installed
                        .iter()
                        .filter(same_slot)
                        .find(|d| d.request.version() == tv.request.version())
                        .or_else(|| {
                            let mut slot = installed.iter().filter(same_slot);
                            slot.next().filter(|_| sole_entry && slot.next().is_none())
                        });
                    if let Some(done) = done {
                        *tv = done.clone().with_locked();
                    }
                }
            }
            // `self` holds only this batch: with the config's other tools added, a hook
            // run by `mise install caddy` still finds the project's tools on PATH.
            if let Some(ts) =
                hooks::toolset_for_install_hooks(config, Hooks::Postinstall, &hook_ts).await
            {
                hook_ts = ts;
            }
            hooks::run_one_hook_with_context(
                config,
                &hook_ts,
                Hooks::Postinstall,
                None,
                Some(hooks::HookTools::Installed(&installed_tools)),
                opts.dry_run,
                opts.global_hooks_only,
            )
            .await;
        }

        // Return appropriate result
        let requested_installations = || {
            installed
                .iter()
                .filter(|tv| !private_dependency_keys.contains(&graph_key(&tv.request)))
                .cloned()
                .collect()
        };
        if all_failed.is_empty() {
            Ok(requested_installations())
        } else {
            crate::lockfile::generate::record_install_failure();
            let failed_tools = all_failed
                .iter()
                .filter(|(tr, _)| !private_dependency_keys.contains(&graph_key(tr)))
                .map(|(tr, _)| tr.ba().short.clone())
                .collect();
            Err(Error::InstallFailed {
                successful_installations: requested_installations(),
                failed_tools,
                failed_installations: all_failed,
            }
            .into())
        }
    }

    fn add_private_install_dependencies(
        &self,
        versions: &mut Vec<ToolRequest>,
    ) -> Result<HashSet<String>> {
        let requested: HashSet<String> = versions.iter().map(graph_key).collect();
        let mut private_dependency_keys = HashSet::new();
        let mut next = 0;
        while next < versions.len() {
            // Only a runtime selector (pipx `python`, npm `node`) owns a private
            // runtime. Do not inspect every backend's install metadata here: an
            // ordinary unknown tool must continue through the installer so its
            // failure is rendered as `Failed to install <tool>`, rather than
            // escaping this setup phase without install context.
            let mut dependencies = crate::backend::selected_runtime_dependency(&versions[next])?
                .into_iter()
                .collect_vec();
            // A selector-owned runtime is resolved in the consumer's source
            // scope, but its installer options still come from the effective
            // configured runtime request. Apply those before duplicate and
            // compatibility checks so the private dependency is the same
            // concrete install request as an explicitly configured Python.
            self.init_request_options(&mut dependencies);
            for dependency in dependencies {
                if !versions.contains(&dependency) {
                    // A key leaves out some options, such as `os`.
                    let key = graph_key(&dependency);
                    if !requested.contains(&key) {
                        private_dependency_keys.insert(key);
                    }
                    versions.push(dependency);
                }
            }
            next += 1;
        }
        Ok(private_dependency_keys)
    }

    /// Ensure all plugins for the requested tools are installed
    async fn ensure_plugins_installed(
        &self,
        config: &Arc<Config>,
        versions: &[ToolRequest],
        opts: &InstallOptions,
    ) -> Vec<(ToolRequest, jdx_err::Error)> {
        let mut plugin_errors = Vec::new();
        let mut checked_backends: Vec<Arc<BackendArg>> = vec![];

        for tr in versions {
            let ba = tr.ba();
            let same_backend = |other: &BackendArg| other == &**ba && other.full() == ba.full();
            if checked_backends.iter().any(|ba| same_backend(ba)) {
                continue;
            }
            checked_backends.push(ba.clone());

            if let Ok(backend) = tr.backend()
                && let Some(plugin) = backend.plugin()
                && !plugin.is_installed()
            {
                let mpr = MultiProgressReport::get();
                if let Err(e) = plugin
                    .ensure_installed(config, &mpr, false, opts.dry_run)
                    .await
                    .or_else(|err| {
                        if let Some(&Error::PluginNotInstalled(_)) = err.downcast_ref::<Error>() {
                            Ok(())
                        } else {
                            Err(err)
                        }
                    })
                {
                    // Collect errors for all tools using this plugin
                    for tr2 in versions {
                        if same_backend(tr2.ba()) {
                            plugin_errors.push((
                                tr2.clone(),
                                jdx_err::err!("Plugin '{}' installation failed: {}", ba.short, e),
                            ));
                        }
                    }
                }
            }
        }

        plugin_errors
    }

    /// Install tools using Kahn's algorithm for dependency ordering.
    /// Returns (successful_installations, failed_installations, attempted_failures).
    /// The final collection excludes tools blocked before their installer was spawned.
    async fn install_with_deps(
        &self,
        config: &Arc<Config>,
        versions: Vec<ToolRequest>,
        opts: &InstallOptions,
        install_progress: Option<&dyn InstallProgress>,
        footer: &InstallBatch<'_>,
    ) -> (
        Vec<ToolVersion>,
        Vec<(ToolRequest, jdx_err::Error)>,
        Vec<ToolRequest>,
    ) {
        if versions.is_empty() {
            return (vec![], vec![], vec![]);
        }

        // Build index map to preserve original request order
        let request_order: HashMap<String, usize> = versions
            .iter()
            .enumerate()
            .map(|(i, tr)| (graph_key(tr), i))
            .collect();

        // Build dependency graph
        let tool_deps = match ToolDeps::new(versions.clone()) {
            Ok(deps) => Arc::new(Mutex::new(deps)),
            Err(e) => {
                // If we can't build the graph, return error for all versions
                let failed: Vec<_> = versions
                    .into_iter()
                    .map(|tr| (tr, jdx_err::err!("Failed to build dependency graph: {}", e)))
                    .collect();
                return (vec![], failed, vec![]);
            }
        };

        // Tell the display which tools are held behind which, before anything
        // starts, so a row can say "waiting for node" instead of nothing.
        if let Some(progress) = install_progress {
            let deps = tool_deps.lock().await;
            for tr in &versions {
                let pending = deps.pending_dependencies(tr);
                if !pending.is_empty() {
                    progress.set_waiting(&tool_key(tr), pending);
                }
            }
        }

        let mut rx = tool_deps.lock().await.subscribe();

        let raw = opts.raw || Settings::get().raw;
        let jobs = match raw {
            true => 1,
            false => crate::jobs::resolve(Settings::get().jobs, opts.jobs),
        };
        let jobs = if Settings::get().generate_lockfiles() {
            jobs.saturating_sub(1).max(1)
        } else {
            jobs
        };
        let semaphore = Arc::new(Semaphore::new(jobs));
        let ts = Arc::new(self.clone());
        let opts = Arc::new(opts.clone());

        let mut installed = vec![];
        let mut failed = vec![];
        let mut attempted_failures = vec![];
        let mut jset: JoinSet<(ToolRequest, Result<ToolVersion>)> = JoinSet::new();
        let preparations = Arc::new(crate::lockfile::generate::PreparationBatch::new(
            opts.mise_install,
        ));
        let named_tool_dirs: Arc<[PathBuf]> = opts
            .install_dir
            .iter()
            .flat_map(|root| versions.iter().map(|tr| root.join(tr.ba().tool_dir_name())))
            .collect();
        // Track in-flight tools to recover from task panics
        let mut in_flight: HashMap<tokio::task::Id, ToolRequest> = HashMap::new();

        loop {
            tokio::select! {
                // Use `biased` to ensure completed installations are handled before starting new ones.
                // This priority ordering ensures dependency tracking stays correct: we must process
                // completions (which may unblock dependents) before spawning new installations.
                biased;

                // Handle completed installations first (higher priority)
                Some(result) = jset.join_next() => {
                    footer.advance(1);
                    match result {
                        Ok((tr, Ok(tv))) => {
                            installed.push(tv);
                            tool_deps.lock().await.complete_success(&tr);
                        }
                        Ok((tr, Err(e))) => {
                            attempted_failures.push(tr.clone());
                            failed.push((tr.clone(), e));
                            tool_deps.lock().await.complete_failure(&tr);
                        }
                        Err(e) => {
                            // Task panicked - try to recover the tool request from in_flight tracking
                            if let Some(tr) = in_flight.remove(&e.id()) {
                                attempted_failures.push(tr.clone());
                                failed.push((tr.clone(), jdx_err::err!("Installation task panicked: {e:#}")));
                                tool_deps.lock().await.complete_failure(&tr);
                            } else {
                                warn!("Task panicked but tool request not found: {e:#}");
                            }
                        }
                    }
                }

                // Receive new tools to install
                Some(maybe_tr) = rx.recv() => {
                    match maybe_tr {
                        Some(tr) => {
                            // Spawn installation task
                            let permit = match semaphore.clone().acquire_owned().await {
                                Ok(p) => p,
                                Err(e) => {
                                    // Mark as failed and notify tool_deps so dependents are blocked
                                    footer.advance(1);
                                    failed.push((tr.clone(), jdx_err::err!("Failed to acquire semaphore: {}", e)));
                                    tool_deps.lock().await.complete_failure(&tr);
                                    continue;
                                }
                            };

                            let config = config.clone();
                            let ts = ts.clone();
                            let opts = opts.clone();
                            let tr_clone = tr.clone();

                            let progress = install_progress.and_then(|p| p.start_tool(&tool_key(&tr)));
                            let preparations = preparations.clone();
                            let named_tool_dirs = named_tool_dirs.clone();
                            let handle = jset.spawn(async move {
                                let _permit = permit;
                                let result = Self::install_single_tool(&config, &ts, &tr, &opts, progress.as_deref(), &preparations, &named_tool_dirs).await;
                                if let Some(progress) = progress {
                                    let error = result.as_ref().err().map(|e| e.to_string());
                                    progress.complete(error.as_deref());
                                }
                                (tr, result)
                            });
                            in_flight.insert(handle.id(), tr_clone);
                        }
                        None => {
                            // All tools have been emitted, wait for remaining tasks
                            break;
                        }
                    }
                }

                else => break,
            }
        }

        // Wait for all remaining tasks to complete
        while let Some(result) = jset.join_next().await {
            footer.advance(1);
            match result {
                Ok((tr, Ok(tv))) => {
                    installed.push(tv);
                    tool_deps.lock().await.complete_success(&tr);
                }
                Ok((tr, Err(e))) => {
                    attempted_failures.push(tr.clone());
                    failed.push((tr.clone(), e));
                    tool_deps.lock().await.complete_failure(&tr);
                }
                Err(e) => {
                    if let Some(tr) = in_flight.remove(&e.id()) {
                        attempted_failures.push(tr.clone());
                        failed.push((
                            tr.clone(),
                            jdx_err::err!("Installation task panicked: {e:#}"),
                        ));
                        tool_deps.lock().await.complete_failure(&tr);
                    } else {
                        warn!("Task panicked but tool request not found: {e:#}");
                    }
                }
            }
        }

        // Add blocked tools to failures
        failed.extend(preparations.finish().await);
        let blocked = tool_deps.lock().await.blocked_tools();
        for tr in blocked {
            failed.push((
                tr.clone(),
                jdx_err::err!("Skipped due to failed dependency"),
            ));
            footer.advance(1);
        }

        // Sort installed versions by original request order to preserve user's intended ordering
        installed.sort_by_key(|tv| {
            let key = graph_key(&tv.request);
            request_order.get(&key).copied().unwrap_or(usize::MAX)
        });

        (installed, failed, attempted_failures)
    }

    /// Install a single tool
    async fn install_single_tool(
        config: &Arc<Config>,
        ts: &Arc<Toolset>,
        tr: &ToolRequest,
        opts: &Arc<InstallOptions>,
        tool_progress: Option<&dyn ToolProgress>,
        preparations: &crate::lockfile::generate::PreparationBatch,
        named_tool_dirs: &Arc<[PathBuf]>,
    ) -> Result<ToolVersion> {
        let mpr = MultiProgressReport::get();
        let pre_resolve_backend = tr.backend()?;
        backend::ensure_backend_enabled(&pre_resolve_backend.get_type())?;
        let resolve_options =
            install_resolve_options(config, tr, &pre_resolve_backend, &opts.resolve_options);
        let resolved = crate::ui::resolve_progress::scope(
            tool_progress.map(|p| p.reporter()),
            resolve_to_install(config, tr, opts, &resolve_options),
        )
        .await;
        // `latest` under the cutoff names an older release than one already
        // installed, so installing it would only add a version that `mise prune`
        // removes. Keep the installed one, as every command that resolves
        // `latest` without asking the remote does, but only when that resolution
        // is itself installed: a graph-locked installation a fresh request cannot
        // reuse would otherwise be installed a second time.
        let kept_tv = if opts.force || opts.install_dir.is_some() {
            None
        } else {
            let resolved = resolved.as_ref().ok();
            let settled = opts.settled_versions.get(tr);
            installed_version_to_keep(config, tr, resolved, &pre_resolve_backend, &resolve_options)
                .await
                .filter(|tv| settled.is_none_or(|settled| settled == tv.version))
        };
        let mut tv = if let Some(tv) = kept_tv {
            tv
        } else {
            resolved?
        };
        let backend = tv.backend()?;
        backend::ensure_backend_enabled(&backend.get_type())?;
        crate::lockfile::ensure_locked_url_matches_version(
            &tv,
            &backend.get_platform_key_for(&tv),
        )?;
        tv.ba()
            .warn_if_locked_backend_superseded(
                &tv.version,
                tv.request.lockfile_owner_source(),
                tv.request.options().opts.contains_key("checksum"),
            )
            .await;
        let install_dir = opts.install_dir.clone().or_else(|| {
            opts.scoped_install_dirs
                .then(|| scope_installs_dir(tr))
                .flatten()
        });
        if let Some(dir) = &install_dir {
            let tool_dir_name = tv.ba().tool_dir_name();
            tv.install_path = Some(dir.join(tool_dir_name).join(tv.tv_pathname()));
            tv.install_path_is_explicit = true;
        }
        let before_date = transitive_dependency_before_date(tr, &tv);
        // Silent unless resolution picked this version under a cutoff without a
        // date, so it needs no cutoff check of its own: an upgrade installs what
        // it picked as an exact pin, which has no `before_date` here.
        if !opts.dry_run {
            let options = tv.request.options();
            crate::backend::warn_if_release_date_unchecked(
                tv.ba(),
                options.minimum_release_age(),
                &tv.version,
            );
        }

        let ctx = InstallContext {
            config: config.clone(),
            ts: ts.clone(),
            pr: Arc::from(if let Some(progress) = tool_progress {
                progress.set_prefix(tv.style());
                progress.reporter()
            } else {
                mpr.add_with_options(&tv.style(), opts.dry_run)
            }),
            force: opts.force,
            dry_run: opts.dry_run,
            explicit_yes: opts.explicit_yes,
            locked: config.invocation_locked_for_request(tr, opts.locked)
                || (!opts.ignore_tool_config_locked
                    && tr.tool_config_locked(config, resolve_options.use_locked_version)),
            verify: opts.verify,
            before_date,
            keep_unless_replaced: false,
            dependency_override: None,
            named_tool_dirs: named_tool_dirs.clone(),
            dependency_context: OnceCell::new(),
        };

        let generate = Settings::get().generate_lockfiles()
            && Settings::get().lockfile_enabled()
            && !ctx.locked
            && !opts.dry_run;
        let installed = if generate {
            let concurrent = crate::jobs::resolve(Settings::get().jobs, opts.jobs) > 1
                && !opts.raw
                && !Settings::get().raw;
            let request = tv.request.clone();
            preparations.start(config.clone(), tv.clone(), concurrent)?;
            let installed = backend.install_version(ctx, tv).await;
            if installed.is_err() {
                preparations.cancel(&request);
            }
            installed
        } else {
            backend.install_version(ctx, tv).await
        };
        // After the install has released its lock and cleared its incomplete
        // marker, a copy under a credential-named directory can go.
        if let Ok(tv) = &installed
            && !opts.dry_run
        {
            crate::toolset::install_state::remove_credential_named_installs(&tv.ba().short);
        }
        installed
    }

    /// The versions in `missing` that provide `bin_name`. A missing version has no bins to list,
    /// so this relies on the signals available before install: the tool's name, registry bin
    /// metadata, or another installed version of the same tool that ships the bin.
    pub async fn missing_bin_providers(
        &self,
        config: &Arc<Config>,
        missing: Vec<ToolVersion>,
        bin_name: &str,
    ) -> Vec<ToolVersion> {
        let mut missing = missing;
        missing.retain(self.not_hidden_by_flake(bin_name));
        let (mut providers, unmatched): (Vec<_>, Vec<_>) = missing.into_iter().partition(|tv| {
            tv.ba().matches_bin_name(bin_name)
                || tv
                    .ba()
                    .registry_tool()
                    .is_some_and(|tool| tool.provides_bin(bin_name))
        });
        if unmatched.is_empty() {
            return providers;
        }
        // Without the scan, the name and registry signals above are all there is. Failing here
        // instead would stop commands that no missing tool provides.
        let installed = match self.list_installed_versions(config).await {
            Ok(installed) => installed,
            Err(err) => {
                warn!("failed to list installed versions: {err:#}");
                return providers;
            }
        };
        for tv in unmatched {
            if installed_version_ships_bin(config, &installed, &tv, bin_name).await {
                providers.push(tv);
            }
        }
        providers
    }

    /// Whether a configured, installed version of `tv`'s tool ships `bin_name`.
    pub async fn configured_version_ships_bin(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        bin_name: &str,
    ) -> bool {
        let installed = self.list_current_installed_versions(config);
        installed_version_ships_bin(config, &installed, tv, bin_name).await
    }

    /// Whether [`Self::install_missing_bin`] could find a provider of `bin_name` once these
    /// tools are resolved. It reads only the registry and what is installed, so it answers for
    /// an unresolved toolset, and a command nothing configured provides (a typo, usually)
    /// costs no version lookup. `false` means there is nothing to install; `true` is no
    /// promise that there is.
    pub async fn may_provide_bin(&self, config: &Arc<Config>, bin_name: &str) -> bool {
        let registry_provides = self.versions.keys().any(|ba| {
            REGISTRY
                .get(&ba.short)
                .is_some_and(|tool| tool.provides_bin(bin_name))
        });
        if registry_provides {
            return true;
        }
        let Ok(installed) = self.list_installed_versions(config).await else {
            // Unknown is not "no": let the caller resolve and report the error.
            return true;
        };
        for (backend, tvl) in self.list_versions_by_plugin() {
            // A `path:` version lives outside the installs directory, so nothing lists it.
            let linked = tvl.requests.iter().filter_map(|request| {
                let selector = static_selector(config, &backend, request);
                selector.strip_prefix("path:")?;
                let path = match request {
                    ToolRequest::Path { .. } => request.clone(),
                    _ => ToolRequest::new_with_options(
                        request.ba().clone(),
                        &selector,
                        request.options(),
                        request.source().clone(),
                    )
                    .ok()?,
                };
                Some(ToolVersion::new(path, selector))
            });
            let mut candidates = linked.collect_vec();
            let listed = installed
                .iter()
                .filter(|(p, _)| p.ba() == backend.ba())
                .map(|(_, tv)| tv);
            // With several requests, one that selects an installed version may lend it options
            // (`bin_path`, say) the listing lacks. Which version that is takes resolving, and
            // `which` under any other request's options can rewrite an install's links
            // (`filter_bins`), so that case is left to resolution.
            if tvl.requests.len() > 1
                && listed.clone().any(|tv| {
                    let listed_layout = bin_layout_options(&tv.request);
                    tvl.requests
                        .iter()
                        .any(|request| bin_layout_options(request) != listed_layout)
                })
            {
                return true;
            }
            candidates.extend(listed.cloned());
            for tv in candidates {
                if let Ok(Some(_bin)) = backend.which(config, &tv, bin_name).await {
                    return true;
                }
            }
        }
        false
    }

    /// Installs the missing configured versions of the tools that provide `bin_name`. `typed`
    /// says whether the user typed the command that wants the bin, as with a shim, rather than
    /// the shell asking after a mistyped command: without a typed command, a tool an untrusted
    /// file lists is not installed. See [`may_install_unasked`].
    pub async fn install_missing_bin(
        &mut self,
        config: &mut Arc<Config>,
        bin_name: &str,
        typed: bool,
    ) -> Result<Option<Vec<ToolVersion>>> {
        let may_install = |tv: &ToolVersion| {
            may_install_unasked(tv, typed)
                && match &Settings::get().auto_install_disable_tools {
                    Some(disable_tools) => !disable_tools.contains(&tv.ba().short),
                    None => true,
                }
        };
        let not_hidden = self.not_hidden_by_flake(bin_name);
        // Commands of the flake shell get here on each call of their shim. Without a tool
        // above the shell there is nothing to install, so don't read all installed versions.
        if !(self.list_current_versions().iter()).any(|(_, tv)| not_hidden(tv)) {
            return Ok(None);
        }
        // Registry bin metadata is the only provider signal available before a tool has ever
        // been installed. Prefer those configured providers, applying registry override order,
        // before falling back to executable discovery from existing installs.
        let mut plugins = IndexSet::new();
        // Only the registry providers of this bin need the backend-specific
        // satisfaction check. Running it for every configured tool would spawn
        // e.g. rustup on each inactive shim call.
        let provides_bin = |tv: &ToolVersion| {
            REGISTRY
                .get(&tv.ba().short)
                .is_some_and(|tool| tool.provides_bin(bin_name))
        };
        let mut registry_providers = self
            .list_missing_versions_checking(config, provides_bin)
            .await
            .into_iter()
            .filter(provides_bin)
            .filter(&not_hidden)
            .filter(may_install)
            .map(|tv| jdx_err::Ok((tv.backend()?, tv)))
            .collect::<Result<Vec<_>>>()?;
        Self::sort_by_overrides(&mut registry_providers)?;
        plugins.extend(registry_providers.into_iter().map(|(backend, _)| backend));

        // Check currently active installed versions.
        for (p, tv) in self.list_current_installed_versions(config) {
            if let Ok(Some(_bin)) = p.which(config, &tv, bin_name).await {
                plugins.insert(p);
            }
        }

        // Also check backends that are requested but not currently active.
        // This handles the case where a user has tool@v1 globally and tool@v2 locally (not installed)
        // When looking for a bin provided by the tool, we check if any installed version provides it
        let all_installed = self.list_installed_versions(config).await?;
        for (backend, _versions) in self.list_versions_by_plugin() {
            // Skip if we already found this backend
            if plugins.contains(&backend) {
                continue;
            }

            // Check if this backend has ANY installed version that provides the bin
            let backend_versions: Vec<_> = all_installed
                .iter()
                .filter(|(p, _)| p.ba() == backend.ba())
                .collect();

            for (_, tv) in backend_versions {
                if let Ok(Some(_bin)) = backend.which(config, tv, bin_name).await {
                    plugins.insert(backend.clone());
                    break;
                }
            }
        }

        // Install missing versions for backends that provide this bin
        for plugin in plugins {
            let versions = self
                .list_missing_versions_checking(config, |tv| tv.ba() == &**plugin.ba())
                .await
                .into_iter()
                .filter(|tv| tv.ba() == &**plugin.ba())
                .filter(&not_hidden)
                .filter(may_install)
                .map(|tv| tv.request)
                .collect_vec();
            if !versions.is_empty() {
                // The provider fails its dependency preflight unless the configured tools
                // it depends on are installed as well, and those are commonly lazy (#16292).
                let versions = self
                    .with_missing_install_dependencies(config, versions, may_install)
                    .await;
                // The batch can span config scopes, so each tool resolves its own
                // destination, as on the lazy path.
                let install_options = InstallOptions {
                    scoped_install_dirs: true,
                    ..Default::default()
                };
                let mut versions = self
                    .install_all_versions(config, versions, &install_options)
                    .await?;
                // Callers take the first installed version that has the bin, which has to
                // be the provider rather than a dependency that happens to ship one too.
                versions.sort_by_key(|tv| tv.ba() != &**plugin.ba());
                if !versions.is_empty() {
                    let ts = config
                        .get_toolset_with_opts(&ResolveOptions::without_lockfile_warnings())
                        .await?;
                    config::rebuild_shims_and_runtime_symlinks(
                        config,
                        ts,
                        &versions,
                        crate::lockfile::LockfileUpdateMode::Normal,
                    )
                    .await?;
                }
                for tv in versions.iter().filter(|tv| tv.ba() == &**plugin.ba()) {
                    let backend = tv.backend()?;
                    if backend.which(config, tv, bin_name).await?.is_some() {
                        return Ok(Some(versions));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Install all plugins defined in [plugins] config section
    pub async fn ensure_config_plugins_installed(
        config: &Arc<Config>,
        dry_run: bool,
    ) -> Result<()> {
        Self::ensure_config_plugins_installed_from_urls(config, &config.repo_urls, dry_run)
            .await
            .map(|_| ())
    }

    /// Install the plugins of the [plugins] config section that are missing and
    /// reload the config if any were installed.
    ///
    /// A plugin decides which idiomatic version files map to its tool, and the
    /// config reads those when it loads. A plugin installed afterwards would
    /// leave its version files unread until the next run.
    pub async fn install_config_plugins_and_reload(
        config: Arc<Config>,
        dry_run: bool,
    ) -> Result<Arc<Config>> {
        let installed =
            Self::ensure_config_plugins_installed_from_urls(&config, &config.repo_urls, dry_run)
                .await?;
        if installed {
            Config::reset().await
        } else {
            Ok(config)
        }
    }

    /// Install all plugins from an explicit plugin URL map. Returns whether a
    /// plugin was installed.
    pub async fn ensure_config_plugins_installed_from_urls(
        config: &Arc<Config>,
        repo_urls: &HashMap<String, String>,
        dry_run: bool,
    ) -> Result<bool> {
        if repo_urls.is_empty() {
            return Ok(false);
        }

        let mpr = MultiProgressReport::get();
        let mut installed = false;

        for (plugin_key, url) in repo_urls {
            let (plugin_type, name) = PluginType::from_plugin_entry(plugin_key, url);

            // Skip empty plugin names (e.g., from malformed keys like "" or "vfox:")
            if name.is_empty() {
                warn!("skipping empty plugin name from key: {plugin_key}");
                continue;
            }

            let plugin = plugin_type.plugin(name.to_string());
            plugin.set_remote_url(url.clone());

            if !plugin.is_installed() {
                // An unprefixed packslip entry already resolved to vfox, so
                // only an explicit non-vfox prefix can reach this.
                if url.starts_with("packslip:")
                    && !matches!(plugin_type, PluginType::Vfox | PluginType::VfoxBackend)
                {
                    jdx_err::bail!(
                        "plugin {plugin_key}: packslip plugin sources require the vfox or vfox-backend plugin type"
                    );
                }
                plugin
                    .ensure_installed(config, &mpr, false, dry_run)
                    .await?;
                installed |= !dry_run && plugin.is_installed();
            }
        }
        Ok(installed)
    }
}

/// The install directory a tool belongs in based on the scope of the config file that
/// declares it. Only system configuration relocates; everything else uses the default.
fn scope_installs_dir(tr: &ToolRequest) -> Option<PathBuf> {
    tr.source()
        .path()
        .and_then(|path| {
            (crate::config::provenance::ConfigProvenance::from_path(path).scope()
                == crate::config::provenance::ConfigFileScope::System)
                .then(|| Settings::get().system_installs_dir().to_path_buf())
        })
        .filter(|dir| dir != *crate::dirs::INSTALLS)
}

/// Whether a missing `tv` may be installed without asking. A plain tool list loads without
/// trust because it is inert until the user installs it, so a command the user typed (`typed`)
/// is the consent to install what an untrusted file lists. A process that requires explicit
/// trust (the `mise run` of a task hook, an MCP request) has no typed command behind it, and
/// neither has the shell's command-not-found handler: there only a trusted config's tools are
/// installed.
fn may_install_unasked(tv: &ToolVersion, typed: bool) -> bool {
    (typed && !config::config_file::requires_explicit_trust()) || requested_by_trusted_config(tv)
}

/// Whether the config file that asked for `tv` is the user's own or one they trusted. A tool no
/// config file asked for (an argument, an env var, a tool stub that was run) was named by
/// whoever started the command.
fn requested_by_trusted_config(tv: &ToolVersion) -> bool {
    match tv.request.source() {
        ToolSource::ToolVersions(path)
        | ToolSource::MiseToml(path)
        | ToolSource::MiseTomlDaemon(path)
        | ToolSource::IdiomaticVersionFile(path)
        | ToolSource::Task { path, .. } => {
            config::is_global_config(path) || config::config_file::is_path_trusted(path)
        }
        ToolSource::ToolStub(_)
        | ToolSource::Argument
        | ToolSource::Environment(..)
        | ToolSource::Unknown => true,
    }
}

fn lazy_bin_names_eq(configured: &str, requested: &str) -> bool {
    if cfg!(windows) {
        shims::command_name_without_exe_suffix(configured)
            .eq_ignore_ascii_case(shims::command_name_without_exe_suffix(requested))
    } else {
        configured == requested
    }
}

fn ensure_safe_install_options(versions: &[ToolRequest]) -> Result<()> {
    for request in versions {
        request.ensure_trusted_git_ref()?;
        request.ensure_safe_install_options()?;
    }
    Ok(())
}

/// `tr` at the version of [`installed_version_newer_than_cutoff`], when that is how it
/// resolves without asking the remote.
pub(crate) async fn installed_version_to_keep(
    config: &Arc<Config>,
    tr: &ToolRequest,
    resolved: Option<&ToolVersion>,
    backend: &crate::backend::ABackend,
    resolve_options: &ResolveOptions,
) -> Option<ToolVersion> {
    installed_version_newer_than_cutoff(config, tr, resolved, backend, resolve_options).await?;
    let installed_only = ResolveOptions {
        latest_versions: false,
        ..resolve_options.clone()
    };
    let tv = tr.resolve(config, &installed_only).await.ok()?;
    backend
        .is_version_installed(config, &tv, true)
        .then_some(tv)
}

/// The installed version to keep when a configured `latest` resolved under a
/// release-age cutoff would install an older release (or none at all, when the
/// cutoff hides every release) while an installed version is newer than the
/// cutoff allows. Versions are never ordered here: the version kept is the one
/// the installed-only resolution picks, and it counts only when the cutoff
/// hides it, which makes it newer than anything the cutoff selects.
async fn installed_version_newer_than_cutoff(
    config: &Arc<Config>,
    tr: &ToolRequest,
    resolved: Option<&ToolVersion>,
    backend: &crate::backend::ABackend,
    resolve_options: &ResolveOptions,
) -> Option<String> {
    if !resolve_options.latest_versions
        || matches!(tr.source(), ToolSource::Argument)
        || !matches!(tr, ToolRequest::Version { version, .. } if config.asks_for_latest(tr.ba(), version))
    {
        return None;
    }
    let before = tr.resolve_options(resolve_options).ok()?.before_date?;
    if resolved.is_some_and(|tv| backend.list_installed_versions().contains(&tv.version)) {
        return None;
    }
    let kept = backend
        .latest_installed_version_for(None, &tr.options())
        .ok()??;
    let hidden = backend
        .versions_hidden_by_before_date(config, "latest", before, Some(&tr.options()))
        .await
        .ok()?;
    // A graph-locked installation is listed as `<version>~uv|aube~<16 hex>`;
    // the remote lists the bare version.
    let kept_version = kept
        .rsplit_once('~')
        .filter(|(_, digest)| digest.len() == 16 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
        .and_then(|(rest, _)| {
            rest.strip_suffix("~uv")
                .or_else(|| rest.strip_suffix("~aube"))
        })
        .unwrap_or(kept.as_str());
    hidden
        .iter()
        .any(|v| v.version == kept_version)
        .then_some(kept)
}

/// Whether install-time resolution should refresh the remote-versions cache
/// before picking a version. Only selectors whose meaning depends on the
/// freshest upstream entry benefit: `latest`, `sub-N:latest`, and prefix
/// queries that have no matching installed version. Fully-pinned exact
/// versions, refs, paths, `system`, and prefix queries already satisfied by
/// an installed version are unaffected by cache staleness — for those the
/// cached answer is either correct or harmless, and refreshing is wasted
/// network traffic. Users who want to pull the absolute latest matching a
/// prefix can run `mise upgrade` or pin to `@latest`.
///
/// Skipped in `prefer_offline` mode (shims, hook-env, activate, etc.) because
/// the versions host is disabled there, so a refresh would bypass the
/// on-disk cache populated by an earlier non-prefer-offline command and fall
/// through to a backend listing that often has far fewer versions (e.g. the
/// GitHub releases listing only returns the most recent ~30), turning a
/// previously-resolvable prefix query into "no versions found".
fn should_refresh_remote_versions(
    config: &Config,
    tr: &ToolRequest,
    backend: &crate::backend::ABackend,
    opts: &ResolveOptions,
) -> bool {
    if opts.refresh_remote_versions || opts.offline || Settings::get().prefer_offline() {
        return false;
    }
    match tr {
        ToolRequest::Version { version, .. } => config.asks_for_latest(tr.ba(), version),
        ToolRequest::Prefix { prefix, .. } => {
            backend.list_installed_versions_matching(prefix).is_empty()
        }
        ToolRequest::Sub { orig_version, .. } => orig_version == "latest",
        ToolRequest::Ref { .. } | ToolRequest::Path { .. } | ToolRequest::System { .. } => false,
    }
}

/// `tr` at the version it had when backends were compared, if they were, else at the one
/// it has now.
async fn resolve_to_install(
    config: &Arc<Config>,
    tr: &ToolRequest,
    opts: &InstallOptions,
    resolve_options: &ResolveOptions,
) -> Result<ToolVersion> {
    let tv = tr.resolve(config, resolve_options).await?;
    let settled = opts.settled_versions.get(tr);
    let Some(settled) = settled.filter(|version| *version != tv.version) else {
        return Ok(tv);
    };
    debug!("installing {tr} as {settled}, not {}", tv.version);
    // Not looked up again: `1` could be a release then and only a prefix now.
    Ok(ToolVersion::new(tr.clone(), settled.to_string()).with_before_date(tv.before_date))
}

/// `opts` as installing `tr` resolves it, which can take fetching its version list again.
pub(crate) fn install_resolve_options(
    config: &Config,
    tr: &ToolRequest,
    backend: &crate::backend::ABackend,
    opts: &ResolveOptions,
) -> ResolveOptions {
    let refresh = should_refresh_remote_versions(config, tr, backend, opts);
    ResolveOptions {
        refresh_remote_versions: opts.refresh_remote_versions || refresh,
        ..opts.clone()
    }
}

fn transitive_dependency_before_date(
    tr: &ToolRequest,
    tv: &ToolVersion,
) -> Option<jiff::Timestamp> {
    match tr {
        ToolRequest::Version { version, .. } if version != "latest" && version == &tv.version => {
            None
        }
        ToolRequest::Ref { .. } | ToolRequest::Path { .. } | ToolRequest::System { .. } => None,
        _ => tv.before_date,
    }
}

/// Whether a version in `installed` of the same tool as `tv` ships `bin_name`.
async fn installed_version_ships_bin(
    config: &Arc<Config>,
    installed: &[TVTuple],
    tv: &ToolVersion,
    bin_name: &str,
) -> bool {
    for (backend, installed_tv) in installed.iter().filter(|(b, _)| &**b.ba() == tv.ba()) {
        if let Ok(Some(_bin)) = backend.which(config, installed_tv, bin_name).await {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::BackendArg;
    use crate::toolset::parse_tool_options;

    #[cfg(windows)]
    #[test]
    fn lazy_bin_names_match_windows_command_case() {
        assert!(lazy_bin_names_eq("dummy", "DUMMY"));
        assert!(lazy_bin_names_eq("dummy.exe", "DUMMY"));
        assert!(lazy_bin_names_eq("DUMMY.EXE", "dummy.exe"));
        assert!(!lazy_bin_names_eq("dummy", "other"));
    }

    #[tokio::test]
    async fn test_init_request_options_preserves_unmatched_request_options() {
        crate::toolset::install_state::init().await.unwrap();
        let ba = Arc::new(BackendArg::from("dummy"));
        let mut toolset = Toolset::new(ToolSource::Unknown);
        for version in ["1.0.0", "2.0.0"] {
            toolset.add_version(
                ToolRequest::new_with_options(
                    ba.clone(),
                    version,
                    parse_tool_options(&format!(r#"postinstall="echo configured {version}""#)),
                    ToolSource::Unknown,
                )
                .unwrap(),
            );
        }

        let mut requests = vec![
            ToolRequest::new_with_options(
                ba.clone(),
                "3.0.0",
                parse_tool_options(r#"postinstall="echo carried""#),
                ToolSource::Argument,
            )
            .unwrap(),
        ];
        toolset.init_request_options(&mut requests);

        assert_eq!(
            requests[0].options().get("postinstall"),
            Some("echo carried")
        );

        let mut inactive_options = parse_tool_options(r#"postinstall="echo inactive""#);
        let inactive_os = match crate::platform::OS.as_str() {
            "linux" => "macos",
            _ => "linux",
        };
        inactive_options.core.os = Some(vec![inactive_os.to_string()]);
        let inactive = ToolRequest::new_with_options(
            ba.clone(),
            "4.0.0",
            inactive_options,
            ToolSource::Unknown,
        )
        .unwrap();
        let active = ToolRequest::new_with_options(
            ba,
            "4.0.0",
            parse_tool_options(r#"postinstall="echo active""#),
            ToolSource::Unknown,
        )
        .unwrap();
        let mut toolset = Toolset::new(ToolSource::Unknown);
        toolset.add_version(inactive.clone());
        toolset.add_version(active.clone());
        let mut requests = vec![inactive.clone(), active.clone()];
        toolset.init_request_options(&mut requests);

        assert_eq!(requests, vec![inactive, active]);
    }

    #[tokio::test]
    async fn test_init_request_options_preserves_matching_request_options() {
        crate::toolset::install_state::init().await.unwrap();
        let ba = Arc::new(BackendArg::from("dummy[inline_only=inline]"));
        let configured = ToolRequest::new_with_options(
            ba.clone(),
            "1.0.0",
            parse_tool_options(r#"selected="config""#),
            ToolSource::Unknown,
        )
        .unwrap();
        let mut toolset = Toolset::new(ToolSource::Unknown);
        toolset.add_version(configured);
        let mut requests = vec![
            ToolRequest::new_with_options(
                ba,
                "1.0.0",
                parse_tool_options(r#"request_only="request""#),
                ToolSource::Argument,
            )
            .unwrap(),
        ];

        toolset.init_request_options(&mut requests);

        let options = requests[0].options();
        assert_eq!(options.get("selected"), Some("config"));
        assert_eq!(options.get("request_only"), Some("request"));
        assert_eq!(options.get("inline_only"), Some("inline"));
    }

    #[test]
    fn selected_python_dependency_inherits_configured_python_options() {
        let python = Arc::new(BackendArg::from("python"));
        let pypi = Arc::new(BackendArg::from("pypi:black"));
        let configured_python = ToolRequest::new_with_options(
            python.clone(),
            "3.12",
            parse_tool_options("patch_sysconfig=false"),
            ToolSource::Unknown,
        )
        .unwrap();
        let selected_tool = ToolRequest::new_with_options(
            pypi,
            "24.10.0",
            parse_tool_options(r#"python="3.12""#),
            ToolSource::Unknown,
        )
        .unwrap();
        let mut toolset = Toolset::new(ToolSource::Unknown);
        toolset.add_version(configured_python);
        let mut versions = vec![selected_tool];

        let private = toolset
            .add_private_install_dependencies(&mut versions)
            .unwrap();
        let dependency = versions
            .iter()
            .find(|request| request.ba() == &python)
            .expect("selected Python dependency should be added");

        assert_eq!(dependency.options().get("patch_sysconfig"), Some("false"));
        assert!(private.contains(&graph_key(dependency)));
        ensure_compatible_install_requests(&versions).unwrap();
    }
}
