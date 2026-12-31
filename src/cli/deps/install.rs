use std::sync::atomic::Ordering;

use jdx_err::{Result, bail};

use crate::config::Config;
use crate::deps::{DepsEngine, DepsOptions, DepsProviderApplicability, DepsStepResult};
use crate::toolset::{InstallOptions, ResolveOptions, Toolset, ToolsetBuilder};

/// Install project dependencies
///
/// Runs each provider whose inputs changed or whose outputs are missing. Pass
/// PROVIDER to run only that one, --force to run regardless, or
/// `--explain PROVIDER` to see why it would or would not run. With --explain,
/// the only thing mise runs is the provider's `skip_if` check, if it has one, and
/// it exits non-zero unless the provider is fresh.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise deps install", help = "Run every provider that is out of date"),
    example(
        "mise deps install --force",
        help = "Run every provider, even fresh ones"
    ),
    example("mise deps install --dry-run", help = "Show which providers would run")
)]
pub(crate) struct DepsInstall {
    /// Run only this provider, or explain it with --explain
    pub provider: Option<String>,

    /// Show why a provider is fresh or stale, and exit non-zero unless it is
    /// fresh (requires a PROVIDER argument)
    #[usage(long)]
    pub explain: bool,

    /// Run providers even when their outputs are up to date
    #[usage(long, short)]
    pub force: bool,

    /// Show which providers would run, without running them; `skip_if` checks still run
    #[usage(long, short = 'n')]
    pub dry_run: bool,

    /// List configured providers with their status, sources, and outputs
    #[usage(long)]
    pub list: bool,

    /// Also run providers from every config root in `[monorepo].config_roots`
    ///
    /// Requires `monorepo_root = true` and an explicit `config_roots` list in the
    /// monorepo root's config. Provider names then include their root, such as
    /// `//apps/api:uv`.
    #[usage(long, env = "MISE_MONOREPO", verbatim_doc_comment)]
    pub monorepo: bool,

    /// Run only these providers
    #[usage(long, value_name = "PROVIDER")]
    pub only: Option<Vec<String>>,

    /// Skip these providers
    #[usage(long, value_name = "PROVIDER")]
    pub skip: Option<Vec<String>>,
}

impl DepsInstall {
    pub(super) async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let mut monorepo_union = if self.monorepo {
            Some(config.monorepo_union_to_settle().await?)
        } else {
            None
        };
        let engine = match &monorepo_union {
            Some(union) => DepsEngine::new_monorepo(&config, union.config_files.values().cloned())?,
            None => DepsEngine::new(&config)?,
        };

        if self.list {
            self.list_providers(&engine)?;
            return Ok(());
        }

        if self.explain && self.provider.is_none() {
            bail!("--explain requires a provider argument, e.g.: mise deps install npm --explain");
        }

        // If a provider is specified as a positional arg, treat it like --only.
        let only = match (&self.provider, &self.only) {
            (Some(p), None) => Some(vec![p.clone()]),
            (Some(p), Some(list)) => {
                let mut combined = list.clone();
                if !combined.contains(p) {
                    combined.push(p.clone());
                }
                Some(combined)
            }
            (None, only) => only.clone(),
        };
        let skip = self.skip.unwrap_or_default();

        // Report an explicitly selected inactive provider before resolving or
        // installing unrelated tools from the project toolset.
        engine.validate_selection(only.as_deref(), &skip)?;

        // Build and install the effective toolset so package managers declared
        // in monorepo config roots are available to their deps providers.
        let mut install_config = match &monorepo_union {
            Some(union) => config.with_config_files(union.config_files.clone()),
            None => config.clone(),
        };
        if let Some(union) = &mut monorepo_union {
            // Which version a request is, and so what it shares, is up to its backend.
            if union.has_other_backends() && !self.explain {
                union
                    .ensure_plugins_installed(&install_config, self.dry_run)
                    .await?;
            }
            union
                .settle_backends(
                    &install_config,
                    &crate::config::SettleOptions {
                        resolve: ResolveOptions::without_lockfile_warnings(),
                        installing: true,
                        keeps_installed: true,
                        destination: None,
                    },
                    &mut [],
                )
                .await?;
        }
        let mut ts = match &monorepo_union {
            Some(union) => {
                let mut ts: Toolset = union.installs(&install_config).into();
                ts.resolve(&install_config).await?;
                ts
            }
            None => {
                ToolsetBuilder::new()
                    .with_default_to_latest(true)
                    .build(&install_config)
                    .await?
            }
        };

        if self.explain {
            // Explaining runs the provider's `skip_if`, so an exclusion must stop it.
            if let Some(id) = self.provider.as_ref().filter(|id| skip.contains(id)) {
                bail!("cannot explain provider '{id}': it is excluded by --skip");
            }
            let asks_skip_if = self
                .provider
                .as_deref()
                .and_then(|id| engine.find_provider(id))
                .is_some_and(|p| {
                    p.skip_if().is_some()
                        && p.applicability() == DepsProviderApplicability::Applicable
                });
            if asks_skip_if {
                engine
                    .warn_if_skip_if_lacks_tools(&install_config, &ts)
                    .await;
            }
            let (env, env_remove) = ts.env_with_path_and_removals(&install_config).await?;
            return Self::explain_provider(
                &engine,
                self.provider.as_deref().expect("provider checked above"),
                &env,
                &env_remove,
            )
            .await;
        }

        let install_opts = InstallOptions {
            missing_args_only: false,
            settled_versions: monorepo_union
                .as_ref()
                .map(|union| union.settled_versions())
                .unwrap_or_default(),
            dry_run: self.dry_run,
            ..Default::default()
        };
        ts.install_missing_versions(&mut install_config, &install_opts)
            .await?;

        // Get toolset environment with PATH
        let (env, env_remove) = ts.env_with_path_and_removals(&install_config).await?;

        let opts = DepsOptions {
            dry_run: self.dry_run,
            force: self.force,
            only,
            skip,
            env,
            env_remove,
            ..Default::default()
        };

        let asked_skip_if = opts.asked_skip_if.clone();
        let result = engine.run(opts).await;
        // Before the `?`: a check that fails still needs the warning.
        if self.dry_run && asked_skip_if.load(Ordering::Relaxed) {
            engine
                .warn_if_skip_if_lacks_tools(&install_config, &ts)
                .await;
        }
        let result = result?;

        // Report results
        for step in &result.steps {
            match step {
                DepsStepResult::Ran(id) => {
                    info!("Installed: {}", id);
                }
                DepsStepResult::WouldRun(id, reason) => {
                    info!("[dry-run] Would install: {} ({})", id, reason);
                }
                DepsStepResult::Fresh(id) => {
                    debug!("Fresh: {}", id);
                }
                DepsStepResult::Skipped(id) => {
                    debug!("Skipped: {}", id);
                }
                DepsStepResult::Failed(id) => {
                    error!("Failed: {}", id);
                }
            }
        }

        if !result.had_work() && !self.dry_run {
            info!("All dependencies are up to date");
        }

        Ok(())
    }

    async fn explain_provider(
        engine: &DepsEngine,
        provider_id: &str,
        effective_env: &std::collections::BTreeMap<String, String>,
        env_remove: &std::collections::BTreeSet<String>,
    ) -> Result<()> {
        mise_util::output::ignore_closed();
        let Some(provider) = engine.find_provider(provider_id) else {
            let available = engine
                .list_providers()
                .iter()
                .map(|p| format!("  {}", p.id()))
                .collect::<Vec<_>>()
                .join("\n");
            bail!("Provider '{provider_id}' not found.\n\nAvailable providers:\n{available}");
        };

        let applicability = provider.applicability();

        // Header
        miseprintln!("Provider: {}", provider.id());
        miseprintln!("Auto: {}", if provider.is_auto() { "yes" } else { "no" });

        // Sources
        let sources = provider.sources();
        miseprintln!("Sources:");
        for source in &sources {
            let exists = source.exists();
            let marker = if exists { "+" } else { "-" };
            miseprintln!("  {} {}", marker, crate::file::display_path(source));
        }

        // Outputs
        let outputs = provider.outputs();
        miseprintln!("Outputs:");
        for output in &outputs {
            let exists = output.exists();
            let marker = if exists { "+" } else { "-" };
            miseprintln!("  {} {}", marker, crate::file::display_path(output));
        }

        // Optional outputs (tracked but not required on first run)
        let optional_outputs = provider.optional_outputs();
        if !optional_outputs.is_empty() {
            miseprintln!("Optional outputs:");
            for output in &optional_outputs {
                let exists = output.exists();
                let marker = if exists { "+" } else { "-" };
                miseprintln!("  {} {}", marker, crate::file::display_path(output));
            }
        }

        // Rendered once, so the check printed is the check that runs: a template can
        // differ between renders. Inactive providers are not rendered here, since
        // their templates may not resolve.
        let rendered = match &applicability {
            DepsProviderApplicability::Applicable => Some(provider.rendered(effective_env)?),
            DepsProviderApplicability::Inactive(_) => None,
        };

        // Command
        let cmd = match &rendered {
            Some(rendered) => rendered.install_command(),
            None => provider.install_command_with_env(effective_env),
        };
        if let Ok(cmd) = cmd {
            miseprintln!("Command: {}", cmd.description);
        }
        if let Some(skip_if) = rendered.as_ref().and_then(|p| p.skip_if()) {
            miseprintln!("Skip if: {skip_if}");
        }

        // Verdict
        miseprintln!("");
        let rendered = match (rendered, applicability) {
            (Some(rendered), _) => rendered,
            (None, DepsProviderApplicability::Inactive(reason)) => {
                miseprintln!("Status: inactive ({reason})");
                bail!("provider '{}' is inactive: {reason}", provider.id());
            }
            (None, DepsProviderApplicability::Applicable) => {
                bail!("provider '{}' was not rendered", provider.id())
            }
        };

        let freshness = engine
            .check_provider_freshness(rendered.as_ref(), effective_env, env_remove)
            .await?;
        if freshness.is_fresh() {
            miseprintln!("Status: fresh ({})", freshness.reason());
        } else {
            miseprintln!("Status: stale ({})", freshness.reason());
        }

        if !freshness.is_fresh() {
            bail!("provider '{}' is stale", provider.id());
        }

        Ok(())
    }

    fn list_providers(&self, engine: &DepsEngine) -> Result<()> {
        let providers = engine.list_providers();

        if providers.is_empty() {
            miseprintln!("No deps providers found for this project");
            return Ok(());
        }

        miseprintln!("Available deps providers:");
        for provider in providers {
            let sources = provider
                .sources()
                .iter()
                .map(crate::file::display_path)
                .collect::<Vec<_>>()
                .join(", ");
            let outputs = provider
                .outputs()
                .iter()
                .chain(provider.optional_outputs().iter())
                .map(crate::file::display_path)
                .collect::<Vec<_>>()
                .join(", ");

            miseprintln!("  {}", provider.id());
            match provider.applicability() {
                DepsProviderApplicability::Applicable => {
                    miseprintln!("    status: active");
                }
                DepsProviderApplicability::Inactive(reason) => {
                    miseprintln!("    status: inactive ({reason})");
                }
            }
            miseprintln!("    sources: {}", sources);
            miseprintln!("    outputs: {}", outputs);
        }

        Ok(())
    }
}
