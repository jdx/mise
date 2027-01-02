//! `mise upgrade --include-task-tools`: the tools tasks declare, upgraded after those of
//! `[tools]` and apart from them, since a task can ask for another version of the same tool.

use super::*;
use crate::cli::lock::LostTaskPlatforms;
use crate::cli::task_updates::{NamedTools, TaskCheck, TaskLookup, TaskUpdate};
use crate::cli::{upgrade_groups, upgrade_pr};
use crate::task::declared_tools::{self, Declaration, Place, TaskTool};
use crate::toolset::needed_key;

/// A new version to write where a task declares it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Rewrite {
    declaration: Declaration,
    task: String,
    /// The tool, as it is shown.
    name: String,
    version: String,
    /// What has to be installed first.
    installs: Option<(ToolRequest, String)>,
}

/// What to do to the tools of tasks.
#[derive(Default)]
struct Plan {
    check: TaskCheck,
    updates: Vec<TaskUpdate>,
    rewrites: Vec<Rewrite>,
    /// Only what could not be checked.
    unchecked: OutdatedVersions,
    /// Updates that could not be made as the version is not one mise can change.
    kept: usize,
}

impl Upgrade {
    /// Upgrades the tools of `[tools]` and then those of tasks. What the tasks need is looked up
    /// first: the first upgrade changes the lockfiles that say what they use now.
    pub(super) async fn upgrade_with_task_tools(&mut self, config: Arc<Config>) -> Result<()> {
        for (set, flag) in [
            (self.inactive, "--inactive"),
            (self.interactive, "--interactive"),
            (self.vulnerable, "--vulnerable"),
        ] {
            if set {
                jdx_err::bail!("--include-task-tools cannot be combined with {flag}");
            }
        }
        if !self.is_dry_run() && !Settings::get().generate_lockfiles() {
            lockfile::migrate_tool_lockfiles(&config)?;
        }
        let before_date = self.get_before_date()?;
        if let Some(cutoff) = before_date {
            set_cli_minimum_release_age_cutoff(cutoff);
        }
        let mut tools = declared_tools::task_tools(&config, self.scope()).await?;
        if let Some(names) = &self.task_tool_names {
            let here = dunce::canonicalize(std::env::current_dir()?)?;
            tools.retain(|tool| {
                names.contains(&tool.ba().short) && upgrade_groups::is_declared_in(tool, &here)
            });
        }
        if self.pr || self.task_tool_names.is_some() {
            let root = crate::git::Git::get_root()?;
            upgrade_pr::keep_in_repository(&mut tools, &root, self.pr);
        }
        let effective = self.toolset_builder().build_unresolved(&config)?;
        let configured = effective.versions.keys().map(|ba| ba.as_ref());
        let named = NamedTools::split(&self.tool, configured, &tools)?;
        // A group excludes what it does not take of `[tools]`, and says itself what it takes here.
        match self.task_tool_names {
            Some(_) => named.select(&mut tools, &[]),
            None => named.select(&mut tools, &self.exclude),
        }
        let only_tasks = named.only_tasks();

        // Names decide what `bump = false` and a lazy tool mean, so each part has its own.
        self.tool = named.tasks;
        let plan = Box::pin(self.plan_task_tools(&config, tools, before_date)).await?;
        let task_names = std::mem::replace(&mut self.tool, named.config);
        if self.fail_unchecked
            && let Some(unchecked) = UncheckedTools::of(&plan.unchecked)
        {
            // Before anything is installed: the group runs again without these, or
            // reports the error.
            return Err(UncheckedTaskTools(unchecked).into());
        }

        let mut results = vec![];
        if only_tasks {
            self.up_to_date.set(true);
        } else {
            let result = Box::pin(self.upgrade_config_tools(config)).await;
            if self.fail_unchecked && result.is_err() {
                // The group runs again without the tool that failed, or reports the error.
                return result;
            }
            results.push(result);
        }
        self.tool = task_names;
        if plan.updates.is_empty() && plan.rewrites.is_empty() {
            if self.up_to_date.get() && plan.unchecked.unchecked.is_empty() && plan.kept == 0 {
                info!("All tools are up to date");
            }
        } else {
            results.push(Box::pin(self.upgrade_task_tools(&plan, before_date)).await);
        }
        if !self.bump && plan.updates.is_empty() {
            self.note_task_tools_out_of_range(&plan).await?;
        }
        plan.unchecked.warn_unchecked();
        both_results(results)
    }

    async fn plan_task_tools(
        &self,
        config: &Arc<Config>,
        tools: Vec<TaskTool>,
        before_date: Option<Timestamp>,
    ) -> Result<Plan> {
        let check = TaskCheck::new(
            config,
            tools,
            &ResolveOptions {
                defer_missing_lazy_tools: self.defers_missing_lazy(),
                defer_missing_lazy_online: self.defers_missing_lazy(),
                ..Default::default()
            },
        )
        .await?;
        let opts = self.upgrade_resolve_options(before_date);
        let lookup = TaskLookup {
            bump: self.bump,
            opts: &opts,
            named: &self.tool,
            show_progress: self.show_update_check_progress(),
            missing_lazy: false,
        };
        let (mut updates, unchecked) = self.wait_for_updates(check.updates(config, lookup)).await;
        let mut plan = Plan::default();
        updates.retain(|update| {
            let Place::Fixed { file, reason } = &update.tool.place else {
                return true;
            };
            if update.info.bump.is_none() {
                return true;
            }
            warn!(
                "not upgrading {} to {} for task {}: its version {} {reason}, so change it yourself in {}",
                update.info.name,
                update.info.latest,
                update.tool.task,
                update.info.requested,
                display_path(file)
            );
            plan.kept += 1;
            false
        });
        for update in &updates {
            if let (Some(_), Place::Declared(declaration)) = (&update.info.bump, &update.tool.place)
            {
                plan.rewrites.push(Rewrite {
                    declaration: declaration.clone(),
                    task: update.tool.task.clone(),
                    name: update.info.name.clone(),
                    version: update.info.tool_request.version(),
                    installs: Some((update.info.tool_request.clone(), update.info.latest.clone())),
                });
            }
        }
        if self.bump && (self.pin || Settings::get().pin) {
            self.pin_task_tools(config, &check, &updates, &mut plan.rewrites);
        }
        // Another group takes an update that changes no requirement.
        updates.retain(|update| {
            !self.task_requirement_only.contains(&update.tool.ba().short)
                || plan
                    .rewrites
                    .iter()
                    .any(|rewrite| rewrite.is_for(&update.tool))
        });
        for layer in &check.layers {
            let left_alone = layer
                .list_current_versions()
                .into_iter()
                .filter(|(_, tv)| self.tool.is_empty() && tv.is_unrun_lazy())
                .map(|(_, tv)| tv.request)
                .collect_vec();
            self.warn_if_newer_versions_hidden_by_minimum_release_age(
                config,
                layer,
                &opts,
                None,
                None,
                &left_alone,
            )
            .await;
        }
        plan.check = check;
        plan.updates = updates;
        plan.unchecked = unchecked;
        Ok(plan)
    }

    /// `--pin` writes the exact version in the place of any other, as it does in `[tools]`.
    fn pin_task_tools(
        &self,
        config: &Arc<Config>,
        check: &TaskCheck,
        updates: &[TaskUpdate],
        rewrites: &mut Vec<Rewrite>,
    ) {
        for tool in &check.tools {
            let ToolRequest::Version { version, .. } = &tool.request else {
                continue;
            };
            // A request without a version, such as `nightly`, is a moving target. What another OS
            // uses is not known here.
            if !tool.request.is_os_supported()
                || version != "latest" && !version.chars().any(|c| c.is_ascii_digit())
                || self.tool.is_empty() && !tool.request.options().bump_enabled()
            {
                continue;
            }
            let Some(resolved) = check.resolved(tool) else {
                continue;
            };
            let same = |update: &&TaskUpdate| {
                update.tool.task == tool.task && update.tool.request == tool.request
            };
            let (pinned, installs) = match updates.iter().find(same) {
                Some(update) => {
                    let latest = update.info.latest.clone();
                    (
                        latest.clone(),
                        Some((update.info.tool_request.clone(), latest)),
                    )
                }
                None if (resolved.backend())
                    .is_ok_and(|backend| backend.is_version_installed(config, resolved, true)) =>
                {
                    (resolved.version.clone(), None)
                }
                None => continue,
            };
            if pinned == *version {
                continue;
            }
            let Place::Declared(declaration) = &tool.place else {
                if let Place::Fixed { file, reason } = &tool.place {
                    warn!(
                        "not pinning {} for task {}: its version {version} {reason}, so change it yourself in {}",
                        state_short(&tool.ba().short),
                        tool.task,
                        display_path(file)
                    );
                }
                continue;
            };
            rewrites.retain(|rewrite| !rewrite.is_for(tool));
            rewrites.push(Rewrite {
                declaration: declaration.clone(),
                task: tool.task.clone(),
                name: state_short(&tool.ba().short).into_owned(),
                version: pinned,
                installs,
            });
        }
    }

    async fn upgrade_task_tools(&self, plan: &Plan, before_date: Option<Timestamp>) -> Result<()> {
        // The upgrade of `[tools]` can have changed it.
        let mut config = Config::get().await?;
        // The requests go by the config they are locked for, which the task says to people only.
        let outdated = plan
            .updates
            .iter()
            .map(|update| OutdatedInfo {
                source: update.info.tool_request.source().clone(),
                ..update.info.clone()
            })
            .unique()
            .collect_vec();
        let prune_mode = self.prune_mode()?;
        let replaced = if prune_mode == PruneMode::None {
            vec![]
        } else {
            replaced_versions(&outdated)
        };
        if self.is_dry_run() {
            let kept = self.versions_kept(&config, plan).await?;
            let removed = (replaced.into_iter())
                .filter(|(_, tv)| !kept.contains(&needed_key(tv)))
                .collect_vec();
            self.preview_removal(&config, &removed, prune_mode).await?;
            for (name, latest) in outdated.iter().map(|o| (&o.name, &o.latest)).unique() {
                miseprintln!("Would install {name}@{latest}");
            }
            for rewrite in unique_rewrites(&plan.rewrites) {
                miseprintln!(
                    "Would bump {}@{} in {} (task {})",
                    rewrite.name,
                    rewrite.version,
                    display_path(rewrite.declaration.file()),
                    rewrite.task
                );
            }
            return match self.dry_run_code {
                true => Err(exit::request(1)),
                false => Ok(()),
            };
        }

        let mut ts = self.toolset_builder().build(&config).await?;
        let opts = self.install_options(before_date);
        // A project without `[tools]` has a toolset that came from nowhere.
        ts.source.get_or_insert(ToolSource::Unknown);
        // With its own request in the toolset, a tool keeps the options of its task.
        for request in outdated.iter().map(recorded_request).unique() {
            ts.add_version(request);
        }
        let (installed, errors) = self
            .install_outdated(&mut config, &mut ts, &outdated, &opts)
            .await;
        let mut lost_builds = vec![];
        if self.fail_unchecked {
            for err in &errors {
                match missing_builds(&config, &outdated, err).await {
                    Some(lost) => lost_builds.extend(lost),
                    None => {
                        lost_builds.clear();
                        break;
                    }
                }
            }
        }
        let recorded =
            Box::pin(self.record_task_tools(&mut config, plan, &outdated, replaced, &installed))
                .await;
        MultiProgressReport::get().finish_progress();
        Self::print_summary(&outdated, &installed)?;
        // Any other error is reported with them, as in the upgrade of `[tools]`.
        let only_lost_installs = errors.is_empty() || !lost_builds.is_empty();
        let only_lost_builds = match &recorded {
            Ok(()) => !lost_builds.is_empty(),
            Err(err) => match err.downcast_ref() {
                Some(LostPlatforms(lost)) => {
                    lost_builds.extend(lost.iter().cloned());
                    only_lost_installs
                }
                None => {
                    !lost_builds.is_empty() && err.chain().any(|e| e.is::<LockfilesPreserved>())
                }
            },
        };
        if only_lost_builds {
            return Err(LostTaskPlatforms(LostPlatforms(lost_builds)).into());
        }
        both_results(errors.into_iter().map(Err).chain([recorded]).collect())
    }

    /// The versions that `[tools]` and the tasks still use after the upgrade in `plan`.
    async fn versions_kept(
        &self,
        config: &Arc<Config>,
        plan: &Plan,
    ) -> Result<HashSet<(String, String)>> {
        let tools = declared_tools::task_tools(config, ConfigScope::All).await?;
        let changes = |tool: &TaskTool| {
            (plan.updates.iter())
                .any(|update| update.tool.task == tool.task && update.tool.request == tool.request)
        };
        let left = tools.into_iter().filter(|tool| !changes(tool)).collect();
        let defer_lazy = ResolveOptions {
            defer_missing_lazy_tools: true,
            defer_missing_lazy_online: true,
            ..Default::default()
        };
        let check = TaskCheck::new(config, left, &defer_lazy).await?;
        let ts = config.get_toolset_with_opts(&defer_lazy).await?;
        Ok((check.layers.iter().chain([ts]))
            .flat_map(Toolset::list_current_versions)
            .map(|(_, tv)| needed_key(&tv))
            .collect())
    }

    /// Writes what was installed to the files of the tasks and the lockfiles, and then removes
    /// the versions nothing uses any more.
    async fn record_task_tools(
        &self,
        config: &mut Arc<Config>,
        plan: &Plan,
        outdated: &[OutdatedInfo],
        replaced: Vec<(String, ToolVersion)>,
        installed: &[ToolVersion],
    ) -> Result<()> {
        // Requests such as `3` and `3.1.0` can have other options for the same version, and only
        // one of them can have failed. Those for the same request share an install.
        let was_installed = |request: &ToolRequest, version: &str| {
            installed.iter().any(|tv| {
                tv.ba() == request.ba().as_ref()
                    && tv.version == version
                    && tv.request.version() == request.version()
            })
        };
        let mut errors = vec![];
        let mut written = false;
        for rewrite in unique_rewrites(&plan.rewrites) {
            if let Some((request, version)) = &rewrite.installs
                && !was_installed(request, version)
            {
                continue;
            }
            let file = rewrite.declaration.file();
            match rewrite.declaration.write(&rewrite.version) {
                Ok(true) => written = true,
                Ok(false) => warn_changed_meanwhile(&rewrite.name, file),
                Err(err) => errors.push(Err(err.wrap_err(format!(
                    "failed to write {}@{} to {}",
                    rewrite.name,
                    rewrite.version,
                    display_path(file)
                )))),
            }
        }
        // What was written counts also if another file could not be. That one still has the old
        // version, which the lockfile and the pruning go by.
        if !installed.is_empty() || written {
            let synced = self
                .sync_task_tools(config, plan, outdated, replaced, installed)
                .await;
            errors.push(synced);
        }
        both_results(errors)
    }

    /// Brings the lockfiles and links up to date with the files of the tasks, and removes the
    /// versions nothing uses any more.
    async fn sync_task_tools(
        &self,
        config: &mut Arc<Config>,
        plan: &Plan,
        outdated: &[OutdatedInfo],
        replaced: Vec<(String, ToolVersion)>,
        installed: &[ToolVersion],
    ) -> Result<()> {
        let was_installed = |ba: &BackendArg, version: &str| {
            installed
                .iter()
                .any(|tv| tv.ba() == ba && tv.version == version)
        };
        lockfile::reload_config_after_install(config, installed).await?;
        let defer_lazy = ResolveOptions {
            defer_missing_lazy_tools: true,
            defer_missing_lazy_online: true,
            ..Default::default()
        };
        let ts = config.get_toolset_with_opts(&defer_lazy).await?;
        let paths = runtime_symlinks::changed_by_install(installed);
        runtime_symlinks::rebuild_for_toolset(config, ts, &paths)
            .await
            .wrap_err("failed to rebuild runtime symlinks")?;

        // The lockfile keeps only the versions it is told about, so it needs those of every task
        // that has one of these tools.
        let changed: HashSet<String> = (plan.rewrites.iter())
            .filter_map(|rewrite| {
                let tool = plan.check.tools.iter().find(|tool| rewrite.is_for(tool))?;
                Some(tool.ba().short.clone())
            })
            .chain(outdated.iter().map(|o| o.tool_version.ba().short.clone()))
            .collect();
        let mut current = declared_tools::task_tools(config, ConfigScope::All).await?;
        current.retain(|tool| changed.contains(&tool.ba().short));
        let check = TaskCheck::new(config, current, &defer_lazy).await?;
        let versions = check
            .tools
            .iter()
            .filter(|tool| tool.request.is_os_supported())
            .filter_map(|tool| {
                let new = installed.iter().find(|tv| {
                    tv.ba() == tool.ba().as_ref()
                        && tv.request.version() == tool.request.version()
                        && tv.request.options() == tool.request.options()
                        && tv.request.source() == tool.request.source()
                });
                let mut tv = new.or_else(|| check.resolved(tool))?.clone();
                tv.request = tool.request.clone();
                // Nothing is known of a lazy tool that waits for its first run.
                (!tv.is_unrun_lazy()).then_some(tv)
            })
            .collect_vec();
        config::rebuild_shims_and_runtime_symlinks_locking(
            config,
            ts,
            &versions,
            &paths,
            lockfile::LockfileUpdateMode::AllowLocked,
        )
        .await?;

        let replaced = replaced
            .into_iter()
            .filter(|(_, old)| {
                (outdated.iter()).any(|o| {
                    o.tool_version.ba() == old.ba()
                        && o.current.as_deref() == Some(old.version.as_str())
                        && was_installed(old.ba(), &o.latest)
                })
            })
            .collect_vec();
        if replaced.is_empty() {
            return Ok(());
        }
        // The lockfiles are up to date here, so all of them count.
        let mut needed = self
            .versions_still_needed(config, ts, &replaced, &HashSet::new())
            .await?;
        let in_use = ts.list_current_versions().into_iter().map(|(_, tv)| tv);
        for tv in in_use.chain(versions.iter().cloned()) {
            needed.entry(needed_key(&tv)).or_default();
        }
        let removed = self.retire_old_versions(config, replaced, &needed).await?;
        if !removed.is_empty() {
            // The links and shims of what was removed go as well.
            config::rebuild_links_and_shims(config, ts, &removed, &removed).await?;
        }
        Ok(())
    }

    /// Says that newer versions exist which only `--bump` upgrades to.
    async fn note_task_tools_out_of_range(&self, plan: &Plan) -> Result<()> {
        let config = Config::get().await?;
        let opts = self.upgrade_resolve_options(self.get_before_date()?);
        let lookup = TaskLookup {
            bump: true,
            opts: &opts,
            named: &self.tool,
            show_progress: false,
            missing_lazy: false,
        };
        let (bumps, _) = self
            .wait_for_updates(plan.check.updates(&config, lookup))
            .await;
        let count = bumps.iter().filter(|o| o.info.bump.is_some()).count();
        if count > 0 {
            let noun = if count == 1 { "update" } else { "updates" };
            info!(
                "{count} {noun} for tools of tasks outside their version ranges (mise outdated --bump --include-task-tools)"
            );
        }
        Ok(())
    }
}

impl Rewrite {
    fn is_for(&self, tool: &TaskTool) -> bool {
        matches!(&tool.place, Place::Declared(declaration) if *declaration == self.declaration)
    }
}

/// Tasks can share a declaration, such as one in a template.
fn unique_rewrites(rewrites: &[Rewrite]) -> impl Iterator<Item = &Rewrite> {
    rewrites.iter().unique_by(|rewrite| &rewrite.declaration)
}

/// The first error, with what the others say. A request to exit with a code counts only if
/// nothing failed.
fn both_results(results: Vec<Result<()>>) -> Result<()> {
    let errors = results.into_iter().filter_map(Result::err);
    let (exits, mut errors): (Vec<_>, Vec<_>) =
        errors.partition(|err| exit::requested_exit_code(err).is_some());
    match errors.len() {
        0 => exits.into_iter().next().map_or(Ok(()), Err),
        1 => Err(errors.remove(0)),
        _ => Err(err!(
            "{}",
            errors.iter().map(|err| format!("{err:#}")).join("\n")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_wins_over_an_exit_code() {
        assert!(both_results(vec![Ok(()), Ok(())]).is_ok());
        let code = |results| exit::requested_exit_code(&both_results(results).unwrap_err());
        assert_eq!(code(vec![Err(exit::request(1)), Ok(())]), Some(1));
        assert_eq!(code(vec![Err(exit::request(1)), Err(err!("a"))]), None);
        let both = both_results(vec![Err(err!("a")), Err(err!("b"))]).unwrap_err();
        assert_eq!(both.to_string(), "a\nb");
    }
}
