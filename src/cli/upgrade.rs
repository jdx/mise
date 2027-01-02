use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::args::{BackendArg, ToolArg};
use crate::backend::ABackend;
use crate::backend::gem;
use crate::backend::pipx::PIPXBackend;
use crate::config::config_file::ToolDeclaration;
use crate::config::{Config, Settings, SettingsExt, config_file};
use crate::errors::{Error, split_install_result};
use crate::file::display_path;
use crate::hooks::{self, Hooks, UninstalledToolInfo};
use crate::install_before::{
    effective_minimum_release_age_for_tool, format_hidden_release_details,
    resolve_cli_minimum_release_age, set_cli_minimum_release_age_cutoff,
};
use crate::install_context::install_dependency_declarations;
use crate::lockfile::generate::LockfilesPreserved;
use crate::lockfile::{self, LockResolutionStatus, LockfileTool};
use crate::platform::Platform;
use crate::semver::split_version_prefix;
use crate::skills::{DeclaredUpgrade, SkillsScope};
use crate::tool_uninstall_hooks;
use crate::toolset::install_state::state_short;
use crate::toolset::is_outdated_version;
use crate::toolset::outdated_info::{
    ConfigBump, apply_config_bumps, compute_config_bumps, is_declared_as_loaded, lock_for_bump,
    prefixed_latest_query, warn_changed_meanwhile,
};
use crate::toolset::outdated_info::{OutdatedInfo, drop_replaced_inactive};
use crate::toolset::{
    ConfigScope, InstallOptions, NeededVersions, ResolveOptions, ToolRequest, ToolSource,
    ToolVersion, Toolset, ToolsetBuilder, get_versions_needed_by_tracked_configs_excluding_locks,
    get_versions_needed_by_tracked_stubs,
};
use crate::toolset::{OutdatedSelection, OutdatedVersions};
use crate::ui::install_progress::removal_progress;
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::ui::progress_report::{ProgressIcon, SingleReport};
use crate::{config, env, exit, runtime_symlinks, ui};
use console::Term;
use demand::DemandOption;
use indexmap::IndexMap;
use itertools::Itertools;
use jdx_err::{Context, Result, err};
use jiff::Timestamp;

use super::configured_args::ConfiguredArgs;
use super::deps::upgrade as deps_upgrade;
use super::lock::{LostPlatform, LostPlatforms};

mod task_tools;

const MAX_OUT_OF_RANGE_UPDATES: usize = 5;

/// Why a group's upgrade stopped: some tools could not be checked for updates.
/// Without these, the others can be upgraded.
#[derive(Debug, thiserror::Error)]
#[error("could not check {} for updates", .versions.iter().unique().join(", "))]
pub(super) struct UncheckedTools {
    versions: Vec<String>,
    /// Their short names.
    pub tools: BTreeSet<String>,
}

impl UncheckedTools {
    fn of(checked: &OutdatedVersions) -> Option<Self> {
        (!checked.unchecked.is_empty()).then(|| Self {
            versions: checked.unchecked.clone(),
            tools: checked.unchecked_tools.clone(),
        })
    }
}

/// [`UncheckedTools`] of tasks, which leave those of `[tools]` alone.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub(super) struct UncheckedTaskTools(pub UncheckedTools);

#[derive(Debug, Clone)]
struct ExplicitConfigBump {
    path: PathBuf,
    // Keep the original selector for matching successful resolutions even when pinning.
    request: ToolRequest,
    persisted_request: ToolRequest,
    /// The request the config holds now, which the bump replaces.
    configured: ToolRequest,
    /// What that config declared for the tool when it was loaded.
    declared: Option<ToolDeclaration>,
}

/// What the config file at `path` declares for `ba` in `config`, its includes merged in.
fn loaded_declaration(config: &Config, path: &Path, ba: &BackendArg) -> Option<ToolDeclaration> {
    config.config_files.get(path)?.tool_declaration(ba)
}

/// Upgrade outdated tools
///
/// Run `mise upgrade --dry-run` to preview updates. With `node = "24"` in
/// mise.toml, `mise upgrade node` installs the newest eligible 24.x release
/// and keeps the request. Check the result with `mise ls --current node`.
///
/// Use `--bump` to upgrade to the newest release overall and update the
/// request in mise.toml. mise also updates mise.lock when lockfiles are
/// enabled. See https://mise.jdx.dev/dev-tools/mise-lock.html
///
/// A run that names no tools also moves the skills `[skills]` declares to what
/// their `ref` or `version` names now, unless it is `--interactive` or
/// `--vulnerable`. With `--bump`, a `version` moves to the newest release first.
///
/// The version you upgraded from is removed after the `upgrade.prune_after`
/// setting's grace period unless a tracked config or tool stub still uses it.
/// Pass `--prune` to remove it now or `--no-prune` to keep it.
/// A replaced system install that needs `sudo` to remove is kept instead,
/// because later commands never prompt for a password; pass `--prune` or run
/// `mise prune --system` to remove it.
#[derive(Debug, Default, usage_rs::Args)]
#[usage(visible_alias = "up", verbatim_doc_comment, after_long_help = AFTER_LONG_HELP,
    example(r###"mise upgrade"###, help = r###"Upgrade every configured tool within its range"###),
    example(r###"mise upgrade node"###, help = r###"Upgrade only node"###),
    example(r###"mise upgrade --bump"###, help = r###"Upgrade every tool to its newest release and update mise.toml"###),
    example(r###"mise upgrade --dry-run"###, help = r###"Show what would be upgraded"###),
    example(r###"mise upgrade --exclude go"###, help = r###"Upgrade everything except go"###),
    example(r###"mise upgrade --interactive"###, help = r###"Choose tools from a menu"###),
    example(r###"mise upgrade --vulnerable"###, help = r###"Upgrade only tools with a known vulnerability (see `mise audit`)"###),
    example(r###"mise upgrade --bump --include-task-tools"###, help = r###"Also upgrade the tools that tasks declare"###),
    example(r###"mise upgrade --global claude"###, help = r###"Upgrade claude within the global config's request, leaving project config alone"###),
    example(r###"mise upgrade --pr"###, help = r###"Open pull requests that upgrade the project's tools, dependencies, GitHub Actions and Docker images"###),
    example(r###"mise upgrade --bump --pr"###, help = r###"Open a pull request that upgrades every tool and relocks mise.lock"###))]
pub(crate) struct Upgrade {
    /// Tools to upgrade, such as node@20 python@3.10
    ///
    /// Upgrades every configured tool when omitted.
    #[usage(value_name = "INSTALLED_TOOL@VERSION")]
    tool: Vec<ToolArg>,

    /// Upgrade past the configured range to the newest release, and update the config to match
    ///
    /// The config keeps its precision: `node = "20"` becomes `node = "22"`, and
    /// `node = "20.0.0"` becomes `node = "22.1.0"`. If you name a version on the
    /// command line (`node@latest`, `node@3`, or `node@prefix:3`), that request is
    /// written instead; `mise upgrade node@latest --bump` writes `latest`. With
    /// the `pin` setting on, a version request such as `node@3` is written as the
    /// version it resolved to, and a bare `mise upgrade --bump` writes the
    /// resolved version for every request that is not exact, such as `latest`
    /// or `20`. Requests that do not come from a config file mise
    /// can write, such as `MISE_NODE_VERSION`, are upgraded but not written.
    #[usage(long, short = 'b')]
    bump: bool,

    /// With --bump, write the resolved version instead of keeping the request's precision
    ///
    /// `node = "latest"` and `node = "20"` become `node = "24.14.0"`. A named
    /// request such as `node@3` is written as the version it resolved to. Make
    /// this the default with the `pin` setting (`MISE_PIN=1`).
    #[usage(long, requires = "bump")]
    pin: bool,

    /// Choose which tools to upgrade from a multiselect menu
    #[usage(long, short, verbatim_doc_comment, conflicts = "tool")]
    interactive: bool,

    /// Number of jobs to run in parallel (default: the `jobs` setting)
    #[usage(long, short, env = "MISE_JOBS", verbatim_doc_comment)]
    jobs: Option<usize>,

    /// Deprecated shorthand for --bump
    #[usage(short = 'l', hide = true)]
    legacy_bump: bool,

    /// Show what would change without changing anything
    #[usage(long, short = 'n', verbatim_doc_comment)]
    dry_run: bool,

    /// Tools to exclude from upgrading, such as go python
    #[usage(long, short = 'x', value_name = "INSTALLED_TOOL", verbatim_doc_comment)]
    exclude: Vec<ToolArg>,

    /// Only upgrade tools with a known vulnerability
    ///
    /// Looks up the installed versions in OSV.dev, as `mise audit` does, and
    /// upgrades only the affected tools: within their configured range, or to
    /// the newest release with `--bump`. Warns about affected tools that have
    /// no newer version to upgrade to, and about upgrades that are still affected.
    #[usage(long)]
    vulnerable: bool,

    /// Like --dry-run, but exit with code 1 if there are outdated tools
    ///
    /// Use it in scripts that check whether tools need upgrading.
    #[usage(long)]
    dry_run_code: bool,

    /// Skip confirmation when installing missing plugin system dependencies.
    /// Set internally by `mise bootstrap --yes`; not a user-facing flag.
    #[usage(skip)]
    yes: bool,

    /// Only upgrade installed tools; leave missing ones to `mise install`.
    /// Set internally by `mise bootstrap --upgrade`, which installs first, so a
    /// dry run would otherwise preview each missing tool twice.
    #[usage(skip)]
    installed_only: bool,

    /// Also upgrade installed tools that the current config does not request
    #[usage(long, verbatim_doc_comment, conflicts = ["local", "no_global"])]
    inactive: bool,

    /// Only upgrade tools defined in the global config
    ///
    /// Upgrades the requests in the global and system config
    /// (~/.config/mise/config.toml, /etc/mise/config.toml), even where a project
    /// config or a `MISE_<TOOL>_VERSION` environment variable sets its own
    /// version of the tool. It runs as if from outside any project, so project
    /// config, lockfiles, and `[env]` are neither read nor changed. Tools that
    /// update themselves, such as coding agents, run this instead of their own
    /// updater; see https://mise.jdx.dev/dev-tools/self-updating-tools.html
    #[usage(long, short = 'g', conflicts = ["local", "no_global", "inactive"])]
    global: bool,

    /// Deprecated alias for --no-global
    ///
    /// Removed in mise 2027.7.0.
    #[usage(long, conflicts = ["global", "no_global"])]
    local: bool,

    /// Only upgrade tools defined in project config files
    ///
    /// Skips tools defined in the global config (~/.config/mise/config.toml) and
    /// tools set through `MISE_<TOOL>_VERSION` environment variables.
    #[usage(long, conflicts = ["global", "local"])]
    no_global: bool,

    /// Also run dependency upgrade providers in the current directory (experimental)
    ///
    /// Implies --no-global. Runs `mise deps upgrade` after upgrading the tools.
    /// With --pr, include project updates (including go.mod) in the same PR. With
    /// --dry-run, list the package manager commands without running them.
    /// --bump also moves the `version` of each `[skills]` and `[bootstrap.plugins]`
    /// entry, but only when no tool is named. It does not apply to project
    /// packages. An explicit --minimum-release-age also applies to them within
    /// their manifest ranges.
    ///
    /// The npm provider updates the first existing lockfile. It checks
    /// aube-lock.yaml, pnpm-lock.yaml, bun.lock, yarn.lock,
    /// npm-shrinkwrap.json and package-lock.json, in that order.
    #[usage(long, conflicts = ["global", "inactive", "vulnerable", "dry_run_code"])]
    deps: bool,

    /// Also upgrade the tools that tasks declare in their `tools`
    ///
    /// Each task's request is upgraded by itself, also when `[tools]` or another
    /// task has the same tool in another version. With --bump, the new version is
    /// written where the task has the old one: its table in mise.toml or in an
    /// included file, the template it extends, or the `#MISE` lines of its script.
    /// A version that comes from a template expression or a remote file can't be
    /// written, so that tool is left alone with a warning.
    /// Tools can be named only without a version.
    #[usage(long, conflicts = ["inactive", "interactive", "vulnerable", "monorepo"])]
    include_task_tools: bool,

    /// Only upgrade to versions released before this date or older than this duration
    ///
    /// Supports absolute dates such as "2024-06-01" and relative durations such as
    /// "90d" or "1y".
    ///
    /// Applies only to requests that can match several versions, such as "20" or
    /// "latest". Exact versions such as "22.5.0" are not filtered.
    #[usage(long, alias = "before")]
    minimum_release_age: Option<String>,

    /// Placeholder for future monorepo upgrades; `mise upgrade --monorepo` is not implemented yet.
    #[usage(long, hide = true, verbatim_doc_comment)]
    monorepo: bool,

    /// Do not uninstall the versions that were upgraded away from
    ///
    /// The old version is left in place and is not scheduled for removal. Use this when
    /// something outside mise points at the install directory.
    ///
    /// Set `upgrade.auto_prune = false` to make this the default.
    #[usage(long, overrides = "prune")]
    no_prune: bool,

    /// Immediately uninstall the versions that were upgraded away from
    ///
    /// Use this to bypass `upgrade.prune_after`, or to override
    /// `upgrade.auto_prune = false` for a single run.
    #[usage(long, overrides = "no_prune")]
    prune: bool,

    /// Connect the install commands' stdin, stdout, and stderr to the terminal
    ///
    /// Implies `--jobs=1`.
    #[usage(long, overrides = "jobs")]
    raw: bool,

    /// Upgrading a global tool for `auto_update` as it launches: read only
    /// global config, and keep stdout, which belongs to the launched tool, clean.
    #[usage(skip)]
    for_auto_update: bool,

    /// Commit the upgrade to a branch and open a pull request for it on GitHub, GitLab, Forgejo or Gitea
    ///
    /// Upgrades as usual, then commits what changed in the project's config
    /// files and lockfiles to the `mise/upgrade` branch (`--pr-branch`), pushes
    /// it to the `origin` remote, and opens a pull request against the current
    /// branch (`--pr-base`). The description lists each tool's old and new
    /// version, a link to the release notes where the backend knows one, and
    /// the advisories `mise audit` reports for the old version but not the new.
    ///
    /// On its own, `--pr` covers the whole project without any config: one pull
    /// request for the tools, one for each package manager with a lockfile, and
    /// one each for GitHub Actions and Docker images. It moves
    /// past the configured ranges, and gives each breaking package update a
    /// pull request of its own. Releases have to be 7 days old, or as old as
    /// `minimum_release_age` says when it is set, except for a `run`
    /// provider, and Cargo before 1.97, which cannot wait. `--dry-run`
    /// lists the pull requests. Groups in `[upgrade_prs]` in mise.toml take
    /// their place.
    ///
    /// With tool names, `--bump`, `--deps` or another flag that says what to
    /// upgrade, or with `--pr-title`, `--pr-branch` or `--pr-verify`, all
    /// upgrades go into one pull request instead, which only works while
    /// mise.toml has no `[upgrade_prs]` groups. A later run
    /// force-pushes the same branch and rewrites the open pull request instead
    /// of opening another.
    /// A run that changes nothing closes the pull request mise opened once
    /// merging it would change nothing on the base branch, unless the pull
    /// request also carries commits the base lacks. A branch with commits mise
    /// did not make, such as a fix someone pushed or an amended commit with
    /// changed files, is left alone until it is deleted. An amend that changes
    /// only the message is replaced, and so is a clean merge of the base
    /// branch, as GitHub's "Update branch" button makes.
    /// Only project config is upgraded, as with `--no-global`, and the
    /// versions upgraded from stay installed: the checkout is left as it was,
    /// and the upgrade lives on the branch.
    ///
    /// With `[upgrade_prs]` in mise.toml, each group there gets a pull request
    /// of its own on its own branch, and the tools and packages to upgrade,
    /// `--bump` and the release age come from the groups; see
    /// https://mise.jdx.dev/dev-tools/upgrade-prs.html#split-updates-into-groups.
    /// A group that fails is reported and the others still run.
    ///
    /// Needs a clean working tree and a GitHub token (see
    /// https://mise.jdx.dev/dev-tools/github-tokens.html), or for a project on
    /// GitLab, Forgejo or Gitea one of that server (see
    /// https://mise.jdx.dev/dev-tools/upgrade-prs.html). Experimental.
    #[usage(long, conflicts = ["dry_run_code", "global", "local", "inactive", "prune"])]
    pr: bool,

    /// With --pr, run only the `[upgrade_prs]` groups whose names match this glob, or a comma-separated list of them (repeatable)
    #[usage(long, requires = "pr", value_name = "GLOB")]
    group: Vec<String>,

    /// With --pr --dry-run, print the `[upgrade_prs]` groups' pull requests as JSON
    ///
    /// Lists each pull request's group, branch, directory, tools and packages, and whether it moves `[skills]`.
    #[usage(long, requires = "pr")]
    json: bool,

    /// Leave `[skills]` alone, for an `[upgrade_prs]` group that does not move them.
    #[usage(skip)]
    skip_skills: bool,

    /// Leave `[bootstrap.plugins]` alone, as an `[upgrade_prs]` group or a
    /// bootstrap that skips plugins does.
    #[usage(skip)]
    skip_plugins: bool,

    /// Fail when a tool could not be checked for updates, as an `[upgrade_prs]`
    /// group does: its pull request would otherwise look up to date.
    #[usage(skip)]
    fail_unchecked: bool,

    /// Tools an `[upgrade_prs]` group that bumps shares with one that does
    /// not: it upgrades them only when their requirement changes, and leaves
    /// an update within it to the other group.
    #[usage(skip)]
    requirement_only: Vec<ToolArg>,

    /// The only tools of tasks an `[upgrade_prs]` group takes, by the names the
    /// tasks give them, or all without any.
    #[usage(skip)]
    task_tool_names: Option<Vec<String>>,

    /// What [`Self::requirement_only`] is for the tools of tasks.
    #[usage(skip)]
    task_requirement_only: Vec<String>,

    /// Whether the tools of `[tools]` turned out to be up to date, for a run that
    /// goes on with those of tasks.
    #[usage(skip)]
    up_to_date: std::cell::Cell<bool>,

    /// The only `[skills]` an `[upgrade_prs]` group moves, or all without any.
    #[usage(skip)]
    skill_names: Vec<String>,

    /// The `[upgrade_prs]` table a parent run hands to the run it starts in a
    /// group's `dir`, so that run keeps the group as the parent read it
    #[usage(long, hide = true, requires = "pr", value_name = "JSON")]
    upgrade_prs_json: Option<String>,

    /// What `[upgrade_prs]` says about release notes, with the file it extends,
    /// for a run without groups.
    #[usage(skip)]
    release_notes: Option<bool>,

    /// Branch to push the upgrade to [default: mise/upgrade]
    #[usage(long, requires = "pr", value_name = "BRANCH")]
    pr_branch: Option<String>,

    /// With --pr, redo this pull request from the latest commit of its base branch
    ///
    /// This is what ticking the rebase box mise comments on an upgrade pull
    /// request asks for; the workflow `mise generate github-action
    /// --upgrade-pr` writes runs it. The pull request must be open, on a branch
    /// of this repository, opened by mise, with that box ticked, and the
    /// checkout must be at the latest commit of its base. Commits someone else
    /// pushed to its branch are replaced, and the box is unticked again. With
    /// `[upgrade_prs]`, only that pull request of the group its branch belongs
    /// to is updated; without, its branch must be the one --pr-branch names.
    #[usage(long, requires = "pr", conflicts = ["group", "pr_base", "dry_run"], value_name = "NUMBER")]
    pr_rebase: Option<u64>,

    /// A file the run in a group's `dir` writes once it has published the
    /// `--pr-rebase` request; otherwise the parent run unticks the box
    #[usage(long, hide = true, requires = "pr_rebase", value_name = "PATH")]
    pr_rebase_report: Option<PathBuf>,

    /// With --pr, only redo open pull requests that have merge conflicts
    ///
    /// Update pull requests can change the same files, so merging one can leave
    /// another with conflicts. This redoes those from the checkout and leaves
    /// every other pull request as it is. It opens none. As in any run, a
    /// branch with commits mise did not make is left alone. The workflow
    /// `mise generate github-action --upgrade-pr` writes runs this after each
    /// push to the default branch.
    #[usage(long, requires = "pr", conflicts = ["pr_rebase"])]
    pr_conflicts: bool,

    /// Branch the pull request targets [default: the current branch]
    #[usage(long, requires = "pr", value_name = "BRANCH")]
    pr_base: Option<String>,

    /// Run this task after upgrading, and open no pull request if it fails
    ///
    /// The task runs as with `mise run --force`, so outputs from before the
    /// upgrade do not count. A task that changes a config file mise loaded,
    /// creates one in the repository, or changes a lockfile in the repository
    /// stops the pull request too; other files it writes are not committed.
    #[usage(long, requires = "pr", value_name = "TASK")]
    pr_verify: Option<String>,

    /// Title of the pull request and its commit
    ///
    /// Defaults to `Upgrade node to 22.3.0` for one tool, or
    /// `Upgrade 3 tools (node, python, go)` for several.
    #[usage(long, requires = "pr", value_name = "TITLE")]
    pr_title: Option<String>,
}

/// What an `[upgrade_prs]` group upgrades its tools with.
pub(super) struct GroupUpgrade {
    /// The project tools the group does not take.
    pub exclude: Vec<ToolArg>,
    pub bump: bool,
    pub pin: bool,
    /// The tools an earlier group without bump also takes, which this one
    /// upgrades only when it changes their requirement.
    pub requirement_only: Vec<ToolArg>,
    /// The tools of tasks it takes.
    pub task_tools: Vec<String>,
    /// Those of them it upgrades only when it changes their requirement.
    pub task_requirement_only: Vec<String>,
    /// Whether the group also moves `[skills]`.
    pub skills: bool,
    /// The only ones it moves, or all without any.
    pub skill_names: Vec<String>,
    /// `--jobs` and `--raw` from the command line.
    pub jobs: Option<usize>,
    pub raw: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PruneMode {
    None,
    Immediate,
    Deferred(Duration),
}

impl Upgrade {
    /// a bare `mise upgrade` (every configured tool within its range, no
    /// `--bump`), as run by `mise bootstrap --upgrade`
    pub(crate) fn new_bare(dry_run: bool, yes: bool) -> Self {
        Self {
            dry_run,
            yes,
            installed_only: true,
            ..Default::default()
        }
    }

    /// Leaves `[bootstrap.plugins]` alone, for a bootstrap that skips them.
    pub(super) fn skip_plugins(mut self, skip: bool) -> Self {
        self.skip_plugins = skip;
        self
    }

    pub(super) fn is_dry_run(&self) -> bool {
        self.dry_run || self.dry_run_code
    }

    /// `mise --dry-run upgrade` previews as `mise upgrade --dry-run` does.
    pub(super) fn inherit_root_dry_run(&mut self, dry_run: bool) {
        self.dry_run |= dry_run;
    }

    /// An `auto_update` launch shows only the install itself, not the lookups.
    fn show_resolution_progress(&self) -> bool {
        !self.is_dry_run() && !self.raw && !self.for_auto_update
    }

    // Resolving the current requests can already block on a remote lookup.
    // Keep that first phase visible and only repeat the tools in verbose mode.
    fn show_update_check_progress(&self) -> bool {
        self.show_resolution_progress() && Settings::get().verbose
    }

    // Installed or locked requests may resolve instantly even when fetching
    // newer releases takes a while. Keep waiting on the same lookup.
    async fn wait_for_updates<T>(&self, check: impl Future<Output = T>) -> T {
        if !self.show_resolution_progress() || self.show_update_check_progress() {
            return check.await;
        }
        let mut check = std::pin::pin!(check);
        if let Ok(result) = tokio::time::timeout(Duration::from_secs(2), &mut check).await {
            return result;
        }
        let progress = MultiProgressReport::get().add("checking for updates");
        progress.set_message("waiting for remote versions".into());
        let result = check.await;
        progress.finish();
        result
    }

    // Use a count only when the suggested outdated command can reproduce
    // the selection. In particular it has no release-age or exclusion flags.
    fn summarize_out_of_range(&self) -> bool {
        self.tool.is_empty()
            && self.exclude.is_empty()
            && self.minimum_release_age.is_none()
            && !self.inactive
            && !self.installed_only
            && !self.is_dry_run()
            && !Settings::get().verbose
    }

    /// How versions upgraded away from should be handled. Either flag wins over
    /// the settings, and `overrides_with` makes the later flag win.
    fn prune_mode(&self) -> Result<PruneMode> {
        if self.prune {
            return Ok(PruneMode::Immediate);
        }
        if self.no_prune || !Settings::get().upgrade.auto_prune {
            return Ok(PruneMode::None);
        }
        Ok(PruneMode::Deferred(
            Settings::get().upgrade_prune_after_duration()?,
        ))
    }

    /// Toolsets in this upgrade's scope. An `auto_update` or `--global` upgrade
    /// works on the global config's requests, so a `MISE_*_VERSION` in the
    /// environment doesn't replace the request it was asked to upgrade.
    /// Whether resolution leaves a lazy tool with nothing installed unresolved:
    /// `auto_update` always does, and a bare upgrade does because it leaves that
    /// tool alone. Naming a tool resolves it in full.
    fn defers_missing_lazy(&self) -> bool {
        self.for_auto_update || self.tool.is_empty()
    }

    fn toolset_builder(&self) -> ToolsetBuilder {
        let builder = ToolsetBuilder::new().with_scope(self.scope());
        let builder = if self.for_auto_update {
            builder
                .without_runtime_env()
                .with_deferred_lazy_resolution_online()
        } else if self.global {
            builder.without_runtime_env()
        } else {
            builder
        };
        // A bare upgrade leaves a lazy tool with nothing installed alone, so it does
        // not wait on that tool's remote version list either. Naming a tool resolves
        // it in full.
        if self.defers_missing_lazy() && !self.for_auto_update {
            builder.with_deferred_lazy_resolution_online()
        } else {
            builder
        }
    }

    /// A lazy tool with no version installed is waiting for its first run, so a
    /// bare upgrade leaves it alone, as a bare `mise install` does, unless a tool
    /// it upgrades depends on it. Naming the tool installs it, as `mise install
    /// node` does. A tool left alone is not looked up at all, so a slow or
    /// failing backend cannot hold up the upgrade. Returns the outdated tools
    /// and the requests left alone, as configured, since `tool_request` may
    /// already name the version it would move to.
    async fn list_outdated_leaving_missing_lazy(
        &self,
        ts: &Toolset,
        config: &Arc<Config>,
        opts: &ResolveOptions,
        filter_tools: Option<&[ToolArg]>,
        exclude_tools: Option<&[ToolArg]>,
    ) -> (OutdatedVersions, Vec<ToolRequest>) {
        let mut unrun = if self.tool.is_empty() {
            ts.list_current_versions()
                .into_iter()
                .map(|(_, tv)| tv)
                .filter(ToolVersion::is_unrun_lazy)
                .map(|tv| tv.request)
                .collect::<Vec<_>>()
        } else {
            vec![]
        };
        let mut checked = ts
            .list_outdated_versions_selecting(
                config,
                self.bump,
                opts,
                OutdatedSelection {
                    filter_tools,
                    exclude_tools,
                    named_tools: (!self.tool.is_empty()).then_some(self.tool.as_slice()),
                    show_progress: self.show_update_check_progress(),
                    select: &|tv| !unrun.contains(&tv.request),
                },
            )
            .await;
        // Put back what an upgraded tool depends on, and what that depends on.
        let mut scanned = 0;
        while scanned < checked.outdated.len() && !unrun.is_empty() {
            let declarations =
                install_dependency_declarations(&checked.outdated[scanned].tool_version.request);
            scanned += 1;
            let needed = unrun
                .iter()
                .filter(|request| declarations.matches(request.ba()))
                .cloned()
                .collect::<Vec<_>>();
            if needed.is_empty() {
                continue;
            }
            unrun.retain(|request| !needed.contains(request));
            checked.extend(
                ts.list_outdated_versions_selecting(
                    config,
                    self.bump,
                    opts,
                    OutdatedSelection {
                        filter_tools,
                        exclude_tools,
                        named_tools: (!self.tool.is_empty()).then_some(self.tool.as_slice()),
                        show_progress: false,
                        select: &|tv| needed.contains(&tv.request),
                    },
                )
                .await,
            );
        }
        (checked, unrun)
    }

    /// Move the skills `[skills]` declares, when every tool is being upgraded:
    /// naming tools, or choosing among them, leaves skills alone. The links of
    /// the ones that moved follow at once, whatever happens to the tools.
    async fn upgrade_skills(&self, config: &mut Arc<Config>) -> Result<DeclaredUpgrade> {
        if !self.tool.is_empty()
            || self.interactive
            || self.vulnerable
            || self.for_auto_update
            || self.skip_skills
        {
            return Ok(DeclaredUpgrade::default());
        }
        let scope = match self.scope() {
            ConfigScope::GlobalOnly | ConfigScope::SystemOnly => SkillsScope::Global,
            ConfigScope::LocalOnly => SkillsScope::Project,
            ConfigScope::All => SkillsScope::Active,
        };
        let upgrade = crate::skills::upgrade_bumped(
            config,
            scope,
            &self.skill_names,
            self.get_before_date()?,
            self.is_dry_run(),
            self.bump,
        )
        .await?;
        if upgrade.upgraded > 0 && !self.is_dry_run() {
            crate::skills::sync_upgraded_skills(config, &upgrade).await;
        }
        Ok(upgrade)
    }

    /// Move the installed `[bootstrap.plugins]` entries that have a `version`,
    /// on the runs that move skills, except those that open a pull request: the
    /// installed plugin is shared, and could not be put back. Returns how many moved, or would have,
    /// and the ones that failed.
    async fn upgrade_plugins(
        &self,
        config: &Arc<Config>,
        names: &[String],
    ) -> Result<(usize, Vec<String>)> {
        let mut upgraded = 0;
        let mut failed = vec![];
        if (!self.tool.is_empty() && names.is_empty())
            || self.interactive
            || self.vulnerable
            || self.for_auto_update
            || self.skip_skills
            || self.skip_plugins
            || self.pr
        {
            if !names.is_empty() {
                jdx_err::bail!("this upgrade mode does not support bootstrap plugins");
            }
            return Ok((upgraded, failed));
        }

        let checked =
            crate::cli::bootstrap::plugin_updates(config, self.scope(), self.bump, names).await?;
        // A named run bypasses the regular tool upgrade's migration. PluginPin
        // reads legacy pins but writes only to the shared monorepo lockfile.
        // This path never runs tool lock generation, so both modes need it.
        if !names.is_empty() && !checked.updates.is_empty() && !self.is_dry_run() {
            crate::lockfile::migrate_tool_lockfiles(config)?;
        }
        failed.extend(checked.unchecked);
        for update in checked.updates {
            let change = format!(
                "plugin {} from {} to {}",
                update.name, update.current, update.latest.tag
            );
            if self.is_dry_run() {
                miseprintln!("Would upgrade {change}");
                upgraded += 1;
                continue;
            }
            match crate::cli::bootstrap::upgrade_plugin(config, &update).await {
                Ok(()) => {
                    info!("upgraded {change}");
                    upgraded += 1;
                }
                Err(err) => {
                    error!("failed to upgrade {change}: {err:#}");
                    failed.push(format!("plugin:{}", update.name));
                }
            }
        }
        Ok((upgraded, failed))
    }

    fn scope(&self) -> ConfigScope {
        if self.for_auto_update || self.global {
            ConfigScope::GlobalOnly
        } else if self.local || self.no_global {
            ConfigScope::LocalOnly
        } else {
            ConfigScope::All
        }
    }

    /// The upgrade an `[upgrade_prs]` group runs: every project tool but the
    /// ones it leaves out, as `mise upgrade --pr` would upgrade them.
    pub(super) fn for_group(group: GroupUpgrade) -> Self {
        Self {
            exclude: group.exclude,
            bump: group.bump,
            pin: group.pin,
            requirement_only: group.requirement_only,
            include_task_tools: !group.task_tools.is_empty(),
            task_tool_names: Some(group.task_tools),
            task_requirement_only: group.task_requirement_only,
            skip_skills: !group.skills,
            skill_names: group.skill_names,
            skip_plugins: true,
            jobs: group.jobs,
            raw: group.raw,
            fail_unchecked: true,
            no_global: true,
            no_prune: true,
            ..Default::default()
        }
    }

    /// For a group, an error that names the tools whose check failed.
    fn fail_on_unchecked(&self, checked: &OutdatedVersions) -> Result<()> {
        match UncheckedTools::of(checked) {
            Some(unchecked) if self.fail_unchecked => Err(unchecked.into()),
            _ => Ok(()),
        }
    }

    /// The first flag given of those `[upgrade_prs]` groups set for themselves.
    fn group_flag(&self) -> Option<&'static str> {
        let set = [
            (!self.tool.is_empty(), "naming tools"),
            (self.bump || self.legacy_bump, "--bump"),
            (self.pin, "--pin"),
            (self.interactive, "--interactive"),
            (!self.exclude.is_empty(), "--exclude"),
            (self.vulnerable, "--vulnerable"),
            (self.deps, "--deps"),
            (self.include_task_tools, "--include-task-tools"),
            (self.minimum_release_age.is_some(), "--minimum-release-age"),
            (self.pr_branch.is_some(), "--pr-branch"),
            (self.pr_title.is_some(), "--pr-title"),
            (self.pr_verify.is_some(), "--pr-verify"),
            (self.monorepo, "--monorepo"),
        ];
        set.iter().find(|(set, _)| *set).map(|(_, flag)| *flag)
    }

    fn check_group_flags(&self) -> Result<()> {
        if let Some(flag) = self.group_flag() {
            jdx_err::bail!(
                "{flag} cannot be combined with --pr while mise.toml has [upgrade_prs]: each group sets what it upgrades, its bump, release age, branch and verify task"
            );
        }
        if self.json && !self.dry_run {
            jdx_err::bail!("--json requires --dry-run");
        }
        Ok(())
    }

    pub(crate) async fn run(mut self) -> Result<()> {
        mise_util::output::ignore_closed_if(self.dry_run_code);
        // A preview would untick the box without redoing anything. The flag
        // conflict misses `mise --dry-run upgrade` and `--dry-run-code`.
        if self.pr_rebase.is_some() && self.is_dry_run() {
            jdx_err::bail!("--pr-rebase cannot be combined with a dry run");
        }
        if self.pr {
            super::upgrade_pr::check_job_token()?;
        }
        // Checked before anything is read or planned, and unticked however the
        // run ends: the box as it is now is the request this run answers, and
        // one ticked again later is for the next run.
        let request = match self.pr_rebase {
            Some(number) => {
                Settings::get().ensure_experimental("mise upgrade --pr")?;
                Some(super::upgrade_pr::RebaseRequest::check(number).await?)
            }
            None => None,
        };
        if self.pr {
            let declared = match Box::pin(self.groups()).await {
                Ok(declared) => declared,
                Err(err) => {
                    // A run in a group's dir leaves the box to its parent.
                    if let Some(request) = &request
                        && self.pr_rebase_report.is_none()
                    {
                        request.finish(false).await;
                    }
                    return Err(err);
                }
            };
            if let Some(declared) = declared {
                let args = super::upgrade_groups::Args {
                    groups: std::mem::take(&mut self.group),
                    rebase: self.pr_rebase.take(),
                    rebase_report: self.pr_rebase_report.take(),
                    conflicts: self.pr_conflicts,
                    base: self.pr_base.take(),
                    dry_run: self.dry_run,
                    json: self.json,
                    jobs: self.jobs,
                    raw: self.raw,
                };
                return Box::pin(super::upgrade_groups::run(args, declared, request)).await;
            }
        }
        let published = std::rc::Rc::new(std::cell::Cell::new(false));
        let result = self.run_plain(request.as_ref(), &published).await;
        if let Some(request) = &request {
            request.finish(published.get()).await;
        }
        result
    }

    /// The groups a `--pr` run is for, or None when it asks for one pull
    /// request by itself.
    async fn groups(&mut self) -> Result<Option<super::upgrade_groups::Declared>> {
        let declared = match self.upgrade_prs_json.take() {
            Some(json) => Some(super::upgrade_groups::inherited(&json)?),
            None => super::upgrade_groups::declared(&*Config::get().await?).await?,
        };
        self.release_notes = declared.as_ref().map(|declared| declared.release_notes());
        // Without groups, a run that says what to upgrade opens one pull
        // request with that. A bare one gets mise's own groups.
        let declared = match declared {
            Some(declared) if declared.has_groups() => Some(declared),
            declared if self.group_flag().is_none() => Some(match declared {
                Some(declared) => declared,
                None => super::upgrade_groups::Declared::nothing(&*Config::get().await?)?,
            }),
            _ => None,
        };
        if declared.is_some() {
            self.check_group_flags()?;
            return Ok(declared);
        }
        if !self.group.is_empty() || self.json {
            let flag = if self.json { "--json" } else { "--group" };
            jdx_err::bail!(
                "{flag} works on groups, and {} asks for one pull request instead",
                self.group_flag().unwrap_or("this run")
            );
        }
        if self.dry_run {
            jdx_err::bail!(
                "--pr cannot be combined with --dry-run and {}, which asks for one pull request instead of groups",
                self.group_flag().unwrap_or("other flags")
            );
        }
        Ok(None)
    }

    /// Runs the upgrade, or with --pr, publishes it without `[upgrade_prs]`,
    /// setting `published` once the pull request is.
    async fn run_plain(
        mut self,
        request: Option<&super::upgrade_pr::RebaseRequest>,
        published: &std::rc::Rc<std::cell::Cell<bool>>,
    ) -> Result<()> {
        if let Some(request) = request {
            let branch = self
                .pr_branch
                .as_deref()
                .unwrap_or(super::upgrade_pr::DEFAULT_BRANCH);
            if request.branch != branch {
                jdx_err::bail!(
                    "{} is on {}, not {branch}, the branch this run updates; pass --pr-branch {} to rebase it",
                    request.label(),
                    request.branch,
                    request.branch
                );
            }
            self.pr_base = Some(request.base.clone());
        }
        let mut only = None;
        if self.pr_conflicts {
            Settings::get().ensure_experimental("mise upgrade --pr")?;
            let branch = self
                .pr_branch
                .as_deref()
                .unwrap_or(super::upgrade_pr::DEFAULT_BRANCH);
            let conflicting =
                super::upgrade_pr::conflicting(self.pr_base.as_deref(), |b| b == branch).await?;
            only = conflicting.get(branch).copied();
            if only.is_none() {
                info!("the pull request of {branch} has no merge conflicts to redo");
                return Ok(());
            }
        }
        self.no_global |= self.deps;
        let age = self.minimum_release_age.clone();
        // Planning the listed providers runs the project's tools, which this
        // upgrade can install. A pull request needs its files known before.
        let plans_after = self.deps && !self.pr && deps_upgrade::has_listed().await?;
        let upgrades = if self.deps && !plans_after {
            // Planning runs tools the project picks. Keep them from reading the
            // token from this process's environment.
            #[cfg(target_os = "linux")]
            if self.pr {
                mise_util::sandbox::hide_environment_from_children()?;
            }
            deps_upgrade::prepare_default(age.clone(), self.is_dry_run(), self.pr).await?
        } else {
            None
        };
        if self.pr {
            // Only project config goes into the pull request, and the checkout
            // goes back to the versions it had, so those stay installed.
            self.no_global = true;
            self.no_prune = true;
            let opts = super::upgrade_pr::PrOptions {
                branch: self.pr_branch.take(),
                base: self.pr_base.take(),
                verify: self.pr_verify.take(),
                verify_task_only: false,
                title: self.pr_title.take(),
                subject: None,
                scope: Some(self.scope()),
                defer_lazy: self.defers_missing_lazy(),
                tools: true,
                same_version: None,
                other_paired_crates: Default::default(),
                task_tools: self.include_task_tools,
                upgrades: upgrades.unwrap_or_default(),
                retire: false,
                resolved: false,
                label: None,
                carries: vec![],
                updates: vec![],
                unplanned: false,
                group: None,
                rebase: request.map(|request| request.asked()),
                only,
                fixup_authors: vec![],
                published: published.clone(),
                automerge: false,
                automerge_breaking: false,
                release_notes: self.release_notes,
            };
            return super::upgrade_pr::run(&opts, Box::pin(self.run_tools()))
                .await
                .map(drop);
        }
        let dry_run = self.is_dry_run();
        Box::pin(self.run_tools()).await?;
        if !plans_after {
            return match upgrades {
                Some(upgrades) => deps_upgrade::update(&upgrades, dry_run).await,
                None => Ok(()),
            };
        }
        Config::reset().await?;
        let updated = async {
            match deps_upgrade::prepare_default(age, dry_run, false).await? {
                Some(upgrades) => deps_upgrade::update(&upgrades, dry_run).await,
                None => Ok(()),
            }
        };
        let updated = Box::pin(updated).await;
        if dry_run && updated.is_err() {
            warn!(
                "cannot preview the dependency updates. A dry run installs no tools, so if one is missing, run `mise install` first"
            );
        }
        updated
    }

    pub(super) async fn run_tools(mut self) -> Result<()> {
        if self.local {
            deprecated_at!(
                "2027.1.0",
                "2027.7.0",
                "cli.upgrade.local",
                "`mise upgrade --local` is deprecated. Use `mise upgrade --no-global` instead."
            );
        }
        if self.legacy_bump {
            deprecated_at!(
                "2026.8.5",
                "2027.8.5",
                "cli.upgrade.bump-l",
                "`mise upgrade -l` is deprecated. Use `mise upgrade -b` or `mise upgrade --bump` instead."
            );
            self.bump = true;
        }
        if self.monorepo {
            jdx_err::bail!("--monorepo is not supported by mise upgrade yet");
        }
        if self.global && super::tool_update::needs_global_scope() {
            // Its own update would wait for the lock that update holds.
            if !self.is_dry_run() && super::tool_update::inside_update() {
                warn!("skipping `mise upgrade --global`: it runs inside another mise update");
                return Ok(());
            }
            return super::tool_update::rerun_in_global_scope();
        }
        // Like an `auto_update` upgrade, a global one rewrites the global config
        // and lockfile, so it waits for any other update and reads config after.
        let _update_lock = (self.global && !self.is_dry_run())
            .then(crate::tool_update::lock_for_update)
            .transpose()?;
        let config = if _update_lock.is_some() {
            Config::reset().await?
        } else {
            Config::get().await?
        };
        let names = super::bootstrap::named_plugins(
            &config,
            &self.tool,
            self.toolset_builder(),
            self.scope(),
            self.inactive,
            self.include_task_tools,
        )?;
        if !names.is_empty() {
            if !self.exclude.is_empty() {
                jdx_err::bail!("plugin selectors cannot be combined with --exclude");
            }
            let (count, failed) = self.upgrade_plugins(&config, &names).await?;
            if !failed.is_empty() {
                jdx_err::bail!("could not upgrade plugins: {}", failed.join(", "));
            }
            if self.dry_run_code && count > 0 {
                return Err(exit::request(1));
            }
            return Ok(());
        }
        if self.include_task_tools {
            return Box::pin(self.upgrade_with_task_tools(config)).await;
        }
        self.upgrade_config_tools(config).await
    }

    /// Upgrades the tools of `[tools]` and the other config, and the skills and plugins.
    async fn upgrade_config_tools(&mut self, mut config: Arc<Config>) -> Result<()> {
        let mut explicit_config_bumps = Vec::new();
        let mut all_named_configured = true;
        // A group leaves tools out by their configured names, and another name of
        // the same backend is a tool it may still take.
        let exclude_other_names = !self.exclude.is_empty() && !self.fail_unchecked;
        let effective = (!self.tool.is_empty() || exclude_other_names)
            .then(|| self.toolset_builder().build_unresolved(&config))
            .transpose()?;
        if let Some(effective) = &effective {
            let configured = || effective.versions.keys().map(|ba| ba.as_ref());
            let named = ConfiguredArgs::new(configured(), &self.tool, self.inactive)?;
            named.check_unmatched(configured())?;
            all_named_configured = named.all_matched();
            self.tool = named.tools;
            if exclude_other_names {
                // Only the name of an excluded tool counts, not a version or options.
                let names = self
                    .exclude
                    .iter()
                    .map(|tool| tool.ba.short.parse())
                    .collect::<Result<Vec<ToolArg>>>()?;
                // Kept under the name given too: a version named with options of its
                // own is upgraded under that name.
                let excluded = ConfiguredArgs::new(configured(), &names, self.inactive)?;
                self.exclude.extend(excluded.tools);
            }
        }
        if self.bump
            && !self.tool.is_empty()
            && let Some(effective) = &effective
        {
            for tool in &self.tool {
                let Some(request) = tool.tvr.as_ref() else {
                    continue;
                };
                let Some((configured_ba, configured_request)) =
                    effective_persistable_request(effective, &tool.ba)
                else {
                    if let Some((_, versions)) = effective
                        .versions
                        .iter()
                        .find(|(ba, _)| same_tool(ba, &tool.ba))
                        && versions
                            .requests
                            .iter()
                            .filter(|request| request.is_os_supported())
                            .count()
                            > 1
                    {
                        warn!("upgrading multiple versions with --bump is not yet supported");
                    }
                    let source = effective
                        .versions
                        .iter()
                        .find(|(ba, _)| same_tool(ba, &tool.ba))
                        .and_then(|(_, versions)| {
                            versions
                                .requests
                                .iter()
                                .find(|request| request.is_os_supported())
                        })
                        .map(|request| request.source().to_string())
                        .unwrap_or_else(|| "no matching writable config source".to_string());
                    warn!(
                        "cannot persist explicit bump for {} from {}",
                        tool.ba, source
                    );
                    continue;
                };

                let path = configured_request
                    .source()
                    .path()
                    .expect("persistable request must have a path")
                    .to_path_buf();
                if let ToolRequest::Path { path, .. } = request
                    && !path.exists()
                {
                    warn!(
                        "cannot persist explicit bump for {} from nonexistent {}",
                        tool.ba,
                        display_path(path)
                    );
                    continue;
                }
                let request = ToolRequest::new_with_options(
                    configured_ba.clone(),
                    &request.version(),
                    configured_request.without_registry_options().options(),
                    configured_request.source().clone(),
                )?;
                explicit_config_bumps.push(ExplicitConfigBump {
                    declared: loaded_declaration(&config, &path, configured_ba),
                    path,
                    persisted_request: request.clone(),
                    request,
                    configured: configured_request.clone(),
                });
            }
            explicit_config_bumps.retain(|bump| {
                !self
                    .exclude
                    .iter()
                    .any(|tool| same_tool(tool.ba.as_ref(), bump.request.ba()))
            });
        }
        if !self.is_dry_run() && !self.for_auto_update && !Settings::get().generate_lockfiles() {
            crate::lockfile::migrate_tool_lockfiles(&config)?;
        }
        let skills = self.upgrade_skills(&mut config).await?;
        let (plugins_upgraded, plugins_failed) = self.upgrade_plugins(&config, &[]).await?;
        let ts = self
            .toolset_builder()
            .with_resolution_progress(self.show_resolution_progress())
            .with_args(&self.tool)
            .build(&config)
            .await?;
        // An upgrade with nothing to install still takes in edited uninstall commands.
        if !self.is_dry_run() {
            // From the config's own requests: a tool named with a version replaces them.
            tool_uninstall_hooks::refresh_from_config(&config).await;
        }
        // Compute before_date once to ensure consistency when using relative durations
        let before_date = self.get_before_date()?;
        if let Some(cutoff) = before_date {
            // The cutoff alone doesn't tell the flag from the built-in default.
            set_cli_minimum_release_age_cutoff(cutoff);
        }
        let opts = self.upgrade_resolve_options(before_date);
        // Filter tools to check before doing expensive version lookups
        let filter_tools = if !self.interactive && !self.tool.is_empty() {
            Some(self.tool.as_slice())
        } else {
            None
        };
        let exclude_tools = if !self.exclude.is_empty() {
            Some(self.exclude.as_slice())
        } else {
            None
        };
        // An explicit CLI selector is the target to persist, not merely a
        // hint for the usual backend-latest bump. Resolve those requests
        // against their own selector while retaining backend-latest bumping
        // for bare tool arguments.
        let explicit_filter_tools = self
            .bump
            .then(|| {
                self.tool
                    .iter()
                    .filter(|tool| tool.tvr.is_some())
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .filter(|tools| !tools.is_empty())
            .unwrap_or_default();
        let check = async {
            if !explicit_filter_tools.is_empty() {
                let mut explicit = ts
                    .list_outdated_versions_with_progress(
                        &config,
                        false,
                        &opts,
                        Some(&explicit_filter_tools),
                        exclude_tools,
                        self.show_update_check_progress(),
                    )
                    .await;
                let bare_filter_tools = self
                    .tool
                    .iter()
                    .filter(|tool| tool.tvr.is_none())
                    .cloned()
                    .collect::<Vec<_>>();
                if !bare_filter_tools.is_empty() {
                    explicit.extend(
                        ts.list_outdated_versions_with_progress(
                            &config,
                            true,
                            &opts,
                            Some(&bare_filter_tools),
                            exclude_tools,
                            self.show_update_check_progress(),
                        )
                        .await,
                    );
                }
                (explicit, vec![])
            } else {
                self.list_outdated_leaving_missing_lazy(
                    &ts,
                    &config,
                    &opts,
                    filter_tools,
                    exclude_tools,
                )
                .await
            }
        };
        let (mut checked, left_alone) = self.wait_for_updates(check).await;
        if self.fail_unchecked {
            // A request that did not resolve has no version to check, so the
            // outdated check leaves it out: count its tool as one it could not
            // check. Resolution stops at a tool's first failed request, so the
            // requests past its versions are the ones that failed. A lazy tool
            // left unresolved on purpose still has its version.
            let picked = |tools: Option<&[ToolArg]>, ba: &BackendArg| {
                tools.is_some_and(|tools| tools.iter().any(|t| t.ba.as_ref() == ba))
            };
            for (ba, tvl) in &ts.versions {
                if !picked(exclude_tools, ba)
                    && (filter_tools.is_none() || picked(filter_tools, ba))
                    && tvl
                        .requests
                        .iter()
                        .skip(tvl.versions.len())
                        .any(ToolRequest::is_os_supported)
                {
                    checked.unchecked.push(ba.short.clone());
                    checked.unchecked_tools.insert(ba.short.clone());
                }
            }
            // Before anything is installed: the group runs again without these,
            // or reports the error.
            self.fail_on_unchecked(&checked)?;
        }
        let mut outdated = std::mem::take(&mut checked.outdated);
        // `--prune` still takes these, since it removes them right away.
        let pending_prune = if self.inactive && self.prune_mode()? != PruneMode::Immediate {
            drop_replaced_inactive(&config, &ts, &mut outdated).await?
        } else {
            vec![]
        };
        let pin = self.pin || Settings::get().pin;
        // Groups claim tools by the name the config gives them, so two aliases
        // of one backend are two tools here too.
        let requirement_only = |o: &OutdatedInfo| {
            self.requirement_only
                .iter()
                .any(|tool| tool.ba.short == o.tool_version.ba().short)
        };
        // A tool with several versions, or one that only a daemon, an
        // idiomatic version file or no config file asks for, gets no
        // requirement written, as below.
        let writes_requirement = |o: &OutdatedInfo| {
            o.bump.is_some()
                && writable_source(&o.source)
                && !ts.versions.iter().any(|(ba, tvl)| {
                    ba.short == o.tool_version.ba().short && tvl.requests.len() > 1
                })
        };
        // A newer version within the requirement is another group's update,
        // unless the requirement is pinned to it: then it changes too.
        if !pin {
            outdated.retain(|o| writes_requirement(o) || !requirement_only(o));
        }
        // Naming a tool without a version (`mise upgrade node --bump --pin`) pins
        // just that tool; a named version is handled as an explicit bump.
        let pin_all = pin && self.bump && self.tool.iter().all(|tool| tool.tvr.is_none());
        if pin {
            if pin_all {
                // With `pin` on, a bare `--bump` also records exact versions for
                // requests that are not exact, such as `latest` or `20`.
                for (_, tv) in ts.list_current_versions() {
                    let ToolRequest::Version { version, .. } = &tv.request else {
                        continue;
                    };
                    // A request with no version in it (`java = "zulu"`, `nightly`)
                    // names a moving target, and the backend-wide latest need not
                    // belong to it. Only `latest` is resolved without a version.
                    if version != "latest" && !version.chars().any(|c| c.is_ascii_digit()) {
                        continue;
                    }
                    // `bump = false` keeps a tool out of a bare sweep, pinning included.
                    if self.tool.is_empty() && !tv.request.options().bump_enabled() {
                        continue;
                    }
                    if self
                        .exclude
                        .iter()
                        .any(|tool| same_tool(tool.ba.as_ref(), tv.ba()))
                        || !(self.tool.is_empty()
                            || self
                                .tool
                                .iter()
                                .any(|tool| same_tool(tool.ba.as_ref(), tv.ba())))
                    {
                        continue;
                    }
                    // Replacing a multi-entry tool would drop the entries for
                    // other platforms, as the ordinary bump path also avoids.
                    if ts
                        .versions
                        .iter()
                        .any(|(ba, tvl)| same_tool(ba, tv.ba()) && tvl.requests.len() > 1)
                    {
                        continue;
                    }
                    let Some((_, configured)) = effective_persistable_request(&ts, tv.ba()) else {
                        continue;
                    };
                    let Some(path) = configured.source().path() else {
                        continue;
                    };
                    explicit_config_bumps.push(ExplicitConfigBump {
                        declared: loaded_declaration(&config, path, configured.ba()),
                        path: path.to_path_buf(),
                        persisted_request: configured.clone(),
                        request: configured.clone(),
                        configured: configured.clone(),
                    });
                }
            }
            for bump in &mut explicit_config_bumps {
                let resolved = outdated
                    .iter()
                    .find(|o| {
                        same_tool(o.tool_version.ba(), bump.request.ba())
                            && o.tool_version.request.version() == bump.request.version()
                    })
                    .map(|o| o.latest.clone())
                    .or_else(|| {
                        ts.list_current_versions().into_iter().find_map(|(_, tv)| {
                            (same_tool(tv.ba(), bump.request.ba())
                                && tv.request.version() == bump.request.version())
                            .then_some(tv.version)
                        })
                    });
                if let Some(resolved) = resolved
                    && let ToolRequest::Version { version, .. } = &mut bump.persisted_request
                {
                    *version = resolved;
                }
            }
        }
        if pin_all {
            explicit_config_bumps
                .retain(|bump| bump.persisted_request.version() != bump.request.version());
            // The exact version is what gets written, so the precision-keeping
            // bump must not also be applied or previewed.
            for o in &mut outdated {
                if explicit_config_bumps.iter().any(|bump| {
                    same_tool(o.tool_version.ba(), bump.request.ba())
                        && o.tool_version.request.version() == bump.request.version()
                }) {
                    o.bump = None;
                }
            }
        }
        // With pin, such an update stays only for a tool whose requirement
        // the pin changes: one it cannot pin is the other group's.
        if pin {
            explicit_config_bumps.retain(|bump| {
                writable_source(bump.configured.source())
                    || !self
                        .requirement_only
                        .iter()
                        .any(|tool| tool.ba.short == bump.request.ba().short)
            });
            outdated.retain(|o| {
                writes_requirement(o)
                    || !requirement_only(o)
                    || explicit_config_bumps.iter().any(|bump| {
                        bump.request.ba().short == o.tool_version.ba().short
                            && o.tool_version.request.version() == bump.request.version()
                    })
            });
        }
        if self.installed_only {
            outdated.retain(|o| o.current.is_some());
        }
        if self.vulnerable {
            self.keep_vulnerable(
                &config,
                &ts,
                &mut outdated,
                &mut explicit_config_bumps,
                &pending_prune,
            )
            .await?;
            if outdated.is_empty() && explicit_config_bumps.is_empty() {
                checked.warn_unchecked();
                return Ok(());
            }
        }
        if self.for_auto_update {
            // Another version of the same tool can opt out: `auto_update` upgrades
            // only the requests that enable it. It also only moves an installed
            // version forward: a request with nothing installed is missing, not
            // outdated, and installing it is for `mise install` or a lazy tool's
            // first run, whichever updater (prompt, service, launch) asked.
            outdated.retain(|o| {
                o.current.is_some() && crate::tool_update::enabled(&o.tool_version.request)
            });
            if outdated.is_empty() {
                // Nothing outdated can also mean a lookup failed and was only
                // warned about. Check again so a failure isn't taken as "up to
                // date" (which would clear the failure `mise doctor` reports).
                for (_, tv) in ts.list_current_versions() {
                    let requested = self
                        .tool
                        .iter()
                        .any(|tool| same_tool(tool.ba.as_ref(), tv.ba()));
                    if requested && crate::tool_update::enabled(&tv.request) {
                        self.latest_for_upgrade(&config, &tv, &opts)
                            .await
                            .wrap_err_with(|| format!("checking {} for updates", tv.ba()))?;
                    }
                }
                return Ok(());
            }
        }
        if !self.for_auto_update {
            self.report_newer_versions_held_back(
                &config,
                &ts,
                &opts,
                filter_tools,
                exclude_tools,
                &left_alone,
            )
            .await;
        }
        if self.interactive && !outdated.is_empty() {
            let offered = outdated
                .iter()
                .map(|o| o.tool_version.ba().clone())
                .collect::<Vec<_>>();
            outdated = self.get_interactive_tool_set(&outdated)?;
            if pin_all {
                // A tool that was not selected is not upgraded, so its config
                // must not move to a version that is not installed.
                explicit_config_bumps.retain(|bump| {
                    let deselected = offered.iter().any(|ba| same_tool(ba, bump.request.ba()))
                        && !outdated
                            .iter()
                            .any(|o| same_tool(o.tool_version.ba(), bump.request.ba()));
                    !deselected
                });
            }
            // Pins for requests that were not offered still apply when nothing
            // was selected, as they do when something was.
            if outdated.is_empty() && (!pin_all || explicit_config_bumps.is_empty()) {
                return Ok(());
            }
        }
        if outdated.is_empty() {
            let installed_explicit_config_bumps = explicit_config_bumps
                .iter()
                .filter(|bump| explicit_bump_is_installed(&ts, &config, bump))
                .cloned()
                .collect::<Vec<_>>();
            let has_explicit_config_bumps = !installed_explicit_config_bumps.is_empty();
            if has_explicit_config_bumps {
                if self.is_dry_run() {
                    print_explicit_config_bumps(&installed_explicit_config_bumps)?;
                } else {
                    apply_explicit_config_bumps(&installed_explicit_config_bumps).await?;
                    config = Config::reset().await?;
                    // Re-resolve without the old lockfile pin so a config-only
                    // selector change updates the lockfile to the installed
                    // version instead of preserving the stale entry.
                    let ts = self
                        .toolset_builder()
                        .with_resolve_options(opts.clone())
                        .build(&config)
                        .await?;
                    config::rebuild_shims_and_runtime_symlinks(
                        &config,
                        &ts,
                        &[],
                        crate::lockfile::LockfileUpdateMode::AllowLocked,
                    )
                    .await?;
                    // The bump moved the active version without an install,
                    // so nothing else relinks the skills.
                    crate::skills::auto_sync_skills(&config).await;
                }
            }
            let bump_outdated = if self.bump {
                Vec::new()
            } else {
                // The note only reports, and installs nothing, so a missing lazy tool
                // is left out even when a reported tool depends on it.
                let mut bumps = self
                    .wait_for_updates(ts.list_outdated_versions_selecting(
                        &config,
                        true,
                        &opts,
                        OutdatedSelection {
                            filter_tools,
                            exclude_tools,
                            named_tools: (!self.tool.is_empty()).then_some(self.tool.as_slice()),
                            show_progress: false,
                            select: &|tv| !(self.tool.is_empty() && tv.is_unrun_lazy()),
                        },
                    ))
                    .await;
                // A tool whose backend-wide lookup failed may be out of date too.
                checked.unchecked.extend(bumps.unchecked);
                checked.unchecked_tools.extend(bumps.unchecked_tools);
                if self.inactive && self.prune_mode()? != PruneMode::Immediate {
                    drop_replaced_inactive(&config, &ts, &mut bumps.outdated).await?;
                }
                // With `python = ["3.15", "3.14"]`, 3.15.2 is not news for the
                // 3.14 entry: another entry of the same tool already uses it.
                let current = ts.list_current_versions();
                bumps
                    .outdated
                    .into_iter()
                    .filter(|o| o.bump.is_some() && (!self.installed_only || o.current.is_some()))
                    .filter(|o| {
                        // Entries that differ in install-affecting options can
                        // install into separate directories, so the newer
                        // version must be the same installation.
                        // Built fresh so no checksum or dependency graph of the
                        // old release leaks into the identity of the new one.
                        let latest =
                            ToolVersion::new(o.tool_version.request.clone(), o.latest.clone());
                        let latest_path = latest.install_path();
                        !current.iter().any(|(_, tv)| {
                            same_tool(tv.ba(), o.tool_version.ba())
                                && tv.version == o.latest
                                && tv.install_path() == latest_path
                        })
                    })
                    .collect::<Vec<_>>()
            };
            if bump_outdated.is_empty() && !has_explicit_config_bumps {
                // A tool whose check failed may still be out of date.
                if checked.unchecked.is_empty() && all_named_configured {
                    // Said for both, once the tools of tasks are checked too.
                    if self.include_task_tools {
                        self.up_to_date.set(true);
                    } else {
                        info!("All tools are up to date");
                    }
                }
            } else if !bump_outdated.is_empty() && self.summarize_out_of_range() {
                let count = bump_outdated.len();
                let noun = if count == 1 { "update" } else { "updates" };
                let scope = match self.scope() {
                    ConfigScope::GlobalOnly => " --global",
                    ConfigScope::LocalOnly => " --no-global",
                    ConfigScope::All | ConfigScope::SystemOnly => "",
                };
                info!(
                    "{count} {noun} outside configured version ranges (mise outdated --bump{scope})"
                );
            } else if !bump_outdated.is_empty() {
                let hidden = bump_outdated.len().saturating_sub(MAX_OUT_OF_RANGE_UPDATES);
                let mut updates = bump_outdated
                    .iter()
                    .take(MAX_OUT_OF_RANGE_UPDATES)
                    .map(|o| {
                        let current = o.current.as_deref().unwrap_or("MISSING");
                        format!("  {} {} → {} ({})", o.name, current, o.latest, o.source)
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if hidden > 0 {
                    updates.push_str(&format!("\n  … and {hidden} more"));
                }
                let hint = if bump_outdated
                    .iter()
                    .any(|o| !o.tool_request.options().bump_enabled())
                {
                    // A tool that sets `bump = false` is bumped only when named.
                    let names = bump_outdated
                        .iter()
                        .map(|o| super::outdated::quote_tool_name(&o.name))
                        .join(" ");
                    format!(
                        "Run `mise outdated --bump {names}` to view all, or `mise upgrade --bump {names}` to update the configuration and upgrade."
                    )
                } else {
                    "Run `mise outdated --bump` to view all, or `mise upgrade --bump` to update the configuration and upgrade.".to_string()
                };
                info!(
                    "Newer versions are available but do not match the configured version ranges:\n{updates}\n{hint}"
                );
            }
        } else {
            self.upgrade(&mut config, outdated, before_date, &explicit_config_bumps)
                .await?;
        }
        checked.warn_unchecked();
        self.fail_on_unchecked(&checked)?;
        if !skills.failed.is_empty() {
            jdx_err::bail!("could not upgrade skills: {}", skills.failed.join(", "));
        }
        if !plugins_failed.is_empty() {
            jdx_err::bail!("could not upgrade plugins: {}", plugins_failed.join(", "));
        }
        if (skills.upgraded > 0 || plugins_upgraded > 0) && self.dry_run_code {
            return Err(exit::request(1));
        }

        Ok(())
    }

    /// Narrows `outdated` and `bumps` to the tools whose installed version has a
    /// known vulnerability, and warns about the ones an upgrade will not fix.
    async fn keep_vulnerable(
        &self,
        config: &Arc<Config>,
        ts: &Toolset,
        outdated: &mut Vec<OutdatedInfo>,
        bumps: &mut Vec<ExplicitConfigBump>,
        pending_prune: &[OutdatedInfo],
    ) -> Result<()> {
        let selected = |ba: &BackendArg| {
            (self.tool.is_empty() || self.tool.iter().any(|tool| same_tool(tool.ba.as_ref(), ba)))
                && !self
                    .exclude
                    .iter()
                    .any(|tool| same_tool(tool.ba.as_ref(), ba))
        };
        // `--inactive` also upgrades installed versions the config doesn't use.
        let versions = if self.inactive {
            ts.list_all_versions(config).await?
        } else {
            ts.list_current_versions()
        };
        let mut installed = versions
            .into_iter()
            .filter(|(backend, tv)| {
                selected(tv.ba()) && backend.is_version_installed(config, tv, true)
            })
            // A version can resolve to another backend than its group's.
            .map(|(backend, tv)| (tv.backend().unwrap_or(backend), tv))
            .collect_vec();
        // The pending install of a bump's target, which replaces nothing
        // installed.
        let installs_bump = |o: &OutdatedInfo, bump: &ExplicitConfigBump| {
            same_tool(o.tool_version.ba(), bump.request.ba())
                && o.tool_version.request.version() == bump.request.version()
        };
        // A version named on the command line replaces the configured request,
        // so installing it replaces what the configured request resolves to.
        let configured = self
            .tool
            .iter()
            .any(|t| t.tvr.is_some())
            .then(|| self.toolset_builder().build_unresolved(config))
            .transpose()?;
        // The installed version an upgrade replaces, which is not the resolved
        // one when that is not installed yet. Each upgrade keeps the index of
        // its item, so it is judged by its own advisory source.
        let mut outdated_items = vec![];
        let mut replaced = vec![];
        for o in outdated.iter() {
            let mut item = None;
            // A new version, not a copy of the resolved one: lockfile metadata
            // such as a release tag describes the resolved release.
            let mut current = o.current.clone().and_then(|current| {
                // Nothing in the config asks for this one, so its advisory
                // source is in its install record, which only the listed
                // version points at.
                if o.tool_version.request.source() == &ToolSource::Unknown
                    && let Some(listed) = installed.iter().find(|(_, tv)| {
                        tv.request.source() == &ToolSource::Unknown
                            && tv.version == current
                            // Variants of one version can come from different
                            // registries, so only the same installation counts.
                            && tv.install_path() == o.tool_version.install_path()
                    })
                {
                    return Some(listed.clone());
                }
                let tv = ToolVersion::new(o.tool_version.request.clone(), current);
                Some((tv.backend().ok()?, tv))
            });
            if o.current.is_none()
                && let Some(configured) = &configured
                && self
                    .tool
                    .iter()
                    .any(|t| t.tvr.is_some() && same_tool(t.ba.as_ref(), o.tool_version.ba()))
                && !bumps.iter().any(|bump| installs_bump(o, bump))
            {
                current =
                    configured_installed_version(config, configured, o.tool_version.ba()).await;
            }
            if let Some((backend, tv)) = &current
                && selected(tv.ba())
            {
                item = Some(installed.len());
                installed.push((backend.clone(), tv.clone()));
            }
            outdated_items.push(item);
            replaced.push(current.map(|(_, tv)| tv.version));
        }
        // The version a config bump moves away from: what the configured
        // request resolves to now. The toolset holds the bump's target instead
        // when the target was named on the command line.
        let mut bumped = vec![];
        for bump in bumps.iter() {
            let entry = match installed_version(config, &bump.configured).await {
                Some((backend, tv)) => {
                    let mut item = None;
                    if selected(tv.ba()) {
                        item = Some(installed.len());
                        installed.push((backend, tv.clone()));
                    }
                    (Some(tv.version), item)
                }
                // The request can resolve to a version that is not installed,
                // such as one a lockfile pins. The upgrade of the same request
                // then replaces the installed version, so the bump goes with it.
                None => outdated
                    .iter()
                    .zip(&outdated_items)
                    .find(|(o, _)| {
                        same_tool(o.tool_version.ba(), bump.configured.ba())
                            && o.tool_version.request.version() == bump.configured.version()
                    })
                    .map_or((None, None), |(o, item)| (o.current.clone(), *item)),
            };
            bumped.push(entry);
        }
        let with_config = |(backend, tv)| (backend, tv, config.clone());
        let report = crate::audit::scan(installed.into_iter().map(with_config).collect()).await?;
        report.log_unchecked();
        let affected = |item: Option<usize>| item.is_some_and(|i| report.affected[i]);
        let bumped = std::mem::take(bumps)
            .into_iter()
            .zip(bumped)
            .filter(|(_, (_, item))| affected(*item))
            .map(|(bump, (version, _))| (bump, version))
            .collect_vec();
        *bumps = bumped.iter().map(|(bump, _)| bump.clone()).collect();
        // Keep an upgrade when the version it replaces is affected, and the
        // install of a kept bump's target.
        let kept = outdated
            .iter()
            .zip(&outdated_items)
            .map(|(o, item)| {
                affected(*item) || bumped.iter().any(|(bump, _)| installs_bump(o, bump))
            })
            .collect_vec();
        let mut kept_iter = kept.iter();
        outdated.retain(|_| *kept_iter.next().unwrap());
        let replaced = replaced
            .into_iter()
            .zip(&kept)
            .filter_map(|(version, kept)| kept.then_some(version))
            .collect_vec();
        if report.findings.is_empty() {
            let checked = report.checked;
            if checked > 0 {
                info!(
                    "no known vulnerabilities in {checked} installed tool version{}",
                    if checked == 1 { "" } else { "s" }
                );
            }
            return Ok(());
        }
        // A tool with `bump = false` stays in its range under `--bump`, unless named.
        let opted_out = |ba: &BackendArg, version: &str| {
            self.bump
                && self.tool.is_empty()
                && ts.versions.iter().any(|(b, tvl)| {
                    same_tool(b, ba)
                        && tvl
                            .versions
                            .iter()
                            .any(|tv| tv.version == version && !tv.request.options().bump_enabled())
                })
        };
        let (kept_in_range, stuck): (Vec<_>, Vec<_>) = report
            .findings
            .iter()
            // One waiting to be pruned was already replaced, so it is not
            // missing a newer version.
            .filter(|f| {
                !pending_prune.iter().any(|o| {
                    o.current.as_deref() == Some(f.version.as_str())
                        && same_tool(o.tool_version.ba(), &f.ba)
                })
            })
            .filter(|f| {
                !outdated.iter().zip(&replaced).any(|(o, version)| {
                    version.as_deref() == Some(f.version.as_str())
                        && same_tool(o.tool_version.ba(), &f.ba)
                }) && !bumped.iter().any(|(bump, version)| {
                    same_tool(bump.configured.ba(), &f.ba)
                        && version.as_deref() == Some(f.version.as_str())
                })
            })
            .partition(|f| opted_out(&f.ba, &f.version));
        let name = |findings: Vec<&crate::audit::Finding>| {
            findings
                .into_iter()
                .map(|f| format!("{}@{}", f.tool, f.version))
                .unique()
                .collect_vec()
        };
        let (kept_in_range, stuck) = (name(kept_in_range), name(stuck));
        if !kept_in_range.is_empty() {
            warn!(
                "known vulnerabilities in tools with `bump = false`, which stay in the configured range: {}\nName the tool to upgrade past it, such as `mise upgrade --vulnerable --bump <tool>`.",
                kept_in_range.join(", ")
            );
        }
        if !stuck.is_empty() {
            let (range, hint) = if self.bump {
                ("", "")
            } else {
                (
                    " in the configured range",
                    "\nRun `mise upgrade --vulnerable --bump` to upgrade past the range.",
                )
            };
            warn!(
                "known vulnerabilities, but no newer version{range}: {}{hint}",
                stuck.join(", ")
            );
        }
        // The version an upgrade or a config bump moves to can be affected too.
        let mut targets = outdated
            .iter()
            .filter_map(|o| {
                // A new version, not a copy of the installed one: lockfile
                // metadata such as a release URL describes the old release.
                // The registry can install the new version with another
                // backend, which this picks too.
                let tv = ToolVersion::new(o.tool_version.request.clone(), o.latest.clone());
                Some((tv.backend().ok()?, tv))
            })
            .collect_vec();
        // A bump with a pending install has its target in `targets` already.
        // Only a bump whose target is installed resolves it here.
        for (bump, _) in &bumped {
            if outdated.iter().any(|o| installs_bump(o, bump)) {
                continue;
            }
            if let Some(target) = resolve_request(config, &bump.persisted_request).await {
                targets.push(target);
            }
        }
        let with_config = |(backend, tv)| (backend, tv, config.clone());
        let target_report =
            crate::audit::scan(targets.into_iter().map(with_config).collect()).await?;
        target_report.log_unchecked();
        let still = target_report
            .findings
            .iter()
            .map(|f| format!("{}@{}", f.tool, f.version))
            .unique()
            .collect_vec();
        if !still.is_empty() {
            let hint = if self.bump {
                ""
            } else {
                "\nRun `mise upgrade --vulnerable --bump` to upgrade past the configured range."
            };
            warn!(
                "upgrading to versions that still have known vulnerabilities: {}{hint}",
                still.join(", ")
            );
        }
        Ok(())
    }

    /// The config updates for the versions named on the command line.
    fn named_config_bumps(&self, config: &Config) -> Vec<ConfigBump> {
        let tool_versions = self
            .tool
            .iter()
            .filter_map(|t| Some((t.ba.short.as_str(), t.tvr.as_ref()?.version())))
            .collect_vec();
        let refs = tool_versions
            .iter()
            .map(|(name, version)| (*name, version.as_str()))
            .collect_vec();
        compute_config_bumps(config, &refs)
    }

    async fn upgrade(
        &self,
        config: &mut Arc<Config>,
        outdated: Vec<OutdatedInfo>,
        before_date: Option<Timestamp>,
        explicit_config_bumps: &[ExplicitConfigBump],
    ) -> Result<()> {
        let mpr = MultiProgressReport::get();
        let prune_mode = self.prune_mode()?;
        let mut ts = self
            .toolset_builder()
            .with_args(&self.tool)
            .build(config)
            .await?;

        let mut parsed_config_files: IndexMap<PathBuf, Arc<dyn config_file::ConfigFile>> =
            IndexMap::new();
        let mut failed_config_files = HashSet::new();
        let mut outdated_with_config_files = vec![];
        for o in outdated.iter() {
            if let (Some(path), Some(_bump)) = (o.source.path(), &o.bump)
                && !o.source.is_mise_toml_daemon()
            {
                let cf = if let Some(cf) = parsed_config_files.get(path) {
                    Some(Arc::clone(cf))
                } else if failed_config_files.contains(path) {
                    None
                } else {
                    match config_file::parse(path).await {
                        Ok(cf) => {
                            parsed_config_files.insert(path.to_path_buf(), Arc::clone(&cf));
                            Some(cf)
                        }
                        Err(e) => {
                            warn!("failed to parse {}: {e}", display_path(path));
                            failed_config_files.insert(path.to_path_buf());
                            None
                        }
                    }
                };
                if let Some(cf) = cf {
                    outdated_with_config_files.push((o, cf));
                }
            }
        }
        let config_file_updates = outdated_with_config_files
            .iter()
            .filter_map(|(o, cf)| {
                if let Ok(trs) = cf.to_tool_request_set()
                    && let Some(versions) = trs.tools.get(o.tool_request.ba())
                    && versions.len() != 1
                {
                    warn!("upgrading multiple versions with --bump is not yet supported");
                    return None;
                }
                let declared = loaded_declaration(config, cf.get_path(), o.tool_request.ba());
                Some((*o, Arc::clone(cf), declared))
            })
            .collect::<Vec<_>>();

        // Determine which old versions should be uninstalled after upgrade
        let to_remove = if prune_mode == PruneMode::None {
            vec![]
        } else {
            replaced_versions(&outdated)
        };

        if self.is_dry_run() {
            self.preview_removal(config, &to_remove, prune_mode).await?;
            for o in &outdated {
                miseprintln!("Would install {}@{}", o.name, o.latest);
            }
            for (o, cf, _) in &config_file_updates {
                miseprintln!(
                    "Would bump {}@{} in {}",
                    o.name,
                    o.tool_request.version(),
                    display_path(cf.get_path())
                );
            }
            let mut planned_explicit_config_bumps = Vec::new();
            for bump in explicit_config_bumps {
                let pending = find_explicit_bump_outdated(&outdated, bump);
                let eligible = explicit_bump_is_eligible(pending, bump, None, &ts, config);
                if eligible {
                    planned_explicit_config_bumps.push(bump.clone());
                }
            }
            print_explicit_config_bumps(&planned_explicit_config_bumps)?;
            if !self.bump {
                let bumps = self.named_config_bumps(config);
                for bump in &bumps {
                    miseprintln!(
                        "Would update {} from {} to {} in {}",
                        bump.tool_name,
                        bump.old_version,
                        bump.new_version,
                        display_path(&bump.config_path)
                    );
                }
            }
            if self.dry_run_code {
                return Err(exit::request(1));
            }
            return Ok(());
        }

        // When a specific version is provided via CLI (e.g., `mise upgrade tiny@3.0.1`),
        // update the config file prefix if the new version doesn't match the current specifier.
        // Skip if --bump was used since it already handles config updates. Taken from the config
        // as it is before the install, during which another command may change it.
        let mut named_config_bumps = if self.bump {
            vec![]
        } else {
            self.named_config_bumps(config)
        };

        let opts = self.install_options(before_date);

        let (mut successful_versions, install_errors) = self
            .install_outdated(config, &mut ts, &outdated, &opts)
            .await;
        // The locked builds for this platform that the new releases lack.
        let mut lost_builds = vec![];
        // Only a group acts on a missing build. Read before the lockfile changes.
        if self.fail_unchecked {
            for err in &install_errors {
                match missing_builds(config, &outdated, err).await {
                    Some(lost) => lost_builds.extend(lost),
                    // Something else failed as well, which the group reports.
                    None => {
                        lost_builds.clear();
                        break;
                    }
                }
            }
        }
        let install_error = if install_errors.is_empty() {
            Ok(())
        } else {
            Err(err!(
                "{}",
                install_errors
                    .into_iter()
                    .map(|err| format!("{err:#}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ))
        };

        // Installation has already changed disk state. Always report those results,
        // even if updating config, pruning, or rebuilding links subsequently fails.
        let post_install_result: Result<()> = async {
            let mut eligible_explicit_config_bumps = Vec::new();
            for bump in explicit_config_bumps {
                let pending = find_explicit_bump_outdated(&outdated, bump);
                if explicit_bump_is_eligible(pending, bump, Some(&successful_versions), &ts, config)
                {
                    eligible_explicit_config_bumps.push(bump.clone());
                }
            }
            // Only update config files for tools that were successfully installed
            let mut config_file_updates_by_path = IndexMap::new();
            for (o, cf, declared) in config_file_updates {
                let is_explicit = eligible_explicit_config_bumps.iter().any(|bump| {
                    bump.path == cf.get_path() && bump.request.ba() == o.tool_request.ba()
                });
                if !is_explicit
                    && successful_versions
                        .iter()
                        .any(|v| v.ba() == o.tool_version.ba())
                {
                    config_file_updates_by_path
                        .entry(cf.get_path().to_path_buf())
                        .or_insert_with(IndexMap::new)
                        .insert(o.tool_request.ba(), (o, declared));
                }
            }
            let mut config_file_errors = vec![];
            for (path, updates) in config_file_updates_by_path {
                // Installing leaves time for another command to write the file, so read it again
                // under the lock.
                let (_lock, latest) = match config_file::lock_and_parse(&path).await {
                    Ok(locked) => locked,
                    Err(e) => {
                        let tools = updates.values().map(|(o, _)| &o.name).join(", ");
                        config_file_errors.push(err!("Failed to update config for {tools}: {e}"));
                        continue;
                    }
                };
                let mut update_failed = false;
                let mut updated = false;
                for (ba, (o, declared)) in updates {
                    match is_declared_as_loaded(&latest, ba, declared.as_ref()).await {
                        Ok(true) => {}
                        Ok(false) => {
                            warn_changed_meanwhile(&ba.short, &path);
                            continue;
                        }
                        Err(e) => {
                            config_file_errors
                                .push(err!("Failed to update config for {}: {e:#}", o.name));
                            update_failed = true;
                            break;
                        }
                    }
                    updated = true;
                    if let Err(e) =
                        latest.replace_versions(o.tool_request.ba(), vec![o.tool_request.clone()])
                    {
                        config_file_errors.push(err!(
                            "Failed to update config for {}: {}",
                            o.name,
                            e
                        ));
                        update_failed = true;
                        break;
                    }
                }
                if update_failed || !updated {
                    continue;
                }
                if let Err(e) = latest.save() {
                    config_file_errors.push(err!(
                        "Failed to save config {}: {}",
                        display_path(&path),
                        e
                    ));
                }
            }
            if let Err(e) = apply_explicit_config_bumps(&eligible_explicit_config_bumps).await {
                config_file_errors.push(e.wrap_err("failed to apply explicit configuration bumps"));
            }
            if config_file_errors.len() == 1 {
                return Err(config_file_errors.pop().unwrap());
            }
            if !config_file_errors.is_empty() {
                let errors = config_file_errors
                    .into_iter()
                    .map(|e| format!("{e:#}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err(err!("Failed to update config files:\n{errors}"));
            }

            // Only process tools that were successfully installed
            named_config_bumps.retain(|bump| {
                successful_versions
                    .iter()
                    .any(|v| v.ba().short == bump.tool_name)
            });
            apply_config_bumps(&named_config_bumps).await?;

            // Reset config after upgrades so tracked configs resolve with new versions
            crate::lockfile::reload_config_after_install(config, &successful_versions).await?;

            // Rebuild symlinks BEFORE getting versions needed by tracked configs
            // This ensures "latest" symlinks point to the new versions, not the old ones
            let ts = config
                .get_toolset_with_opts(&ResolveOptions {
                    defer_missing_lazy_tools: self.defers_missing_lazy(),
                    defer_missing_lazy_online: self.defers_missing_lazy(),
                    ..Default::default()
                })
                .await?;
            let installed_paths = runtime_symlinks::changed_by_install(&successful_versions);
            runtime_symlinks::rebuild_for_toolset(config, ts, &installed_paths)
                .await
                .wrap_err("failed to rebuild runtime symlinks")?;

            // Before anything is pruned, so that a gem whose reinstall fails keeps the
            // Ruby it runs on. Boxed: an install is a large future.
            let upgraded_rubies = outdated
                .iter()
                .filter(|o| *o.tool_version.ba() == BackendArg::from("ruby"))
                .filter_map(|o| {
                    let new = successful_versions
                        .iter()
                        .find(|v| v.ba() == o.tool_version.ba() && v.version == o.latest)?;
                    Some((o.current.clone()?, new.clone()))
                })
                .collect::<Vec<_>>();
            if !upgraded_rubies.is_empty() {
                // Versions this upgrade replaced are on their way out.
                let replaced = to_remove
                    .iter()
                    .filter(|(_, old)| successful_versions.iter().any(|v| v.ba() == old.ba()))
                    .map(|(_, old)| old.install_path())
                    .collect::<HashSet<_>>();
                Box::pin(gem::reinstall_after_ruby_upgrade(
                    config,
                    &upgraded_rubies,
                    &replaced,
                    opts.locked,
                    opts.resolve_options.use_locked_version,
                ))
                .await
                .unwrap_or_else(|err| warn!("failed to reinstall gem tools: {err:#}"));
            }

            // Get versions needed by tracked configs AFTER upgrade. Preserve lockfile pins
            // from other projects, but ignore stale pre-upgrade locks for configs we just
            // upgraded so their old versions can still be removed.
            let successful_backends: HashSet<_> = successful_versions
                .iter()
                .flat_map(|v| {
                    [
                        v.ba().short.clone(),
                        v.ba().tool_name.clone(),
                        v.ba().full(),
                        v.ba().full_without_opts(),
                    ]
                })
                .collect();
            let mut upgraded_config_paths: HashSet<_> = outdated
                .iter()
                .filter(|o| backend_matches(&successful_backends, o.tool_version.ba()))
                .filter_map(|o| o.source.path().map(|path| path.to_path_buf()))
                .collect();
            for tvl in ts.versions.values() {
                if backend_matches(&successful_backends, &tvl.backend)
                    && let Some(path) = tvl.source.path()
                {
                    upgraded_config_paths.insert(path.to_path_buf());
                }
            }
            for (path, cf) in config.config_files.iter() {
                let Ok(trs) = cf.to_tool_request_set() else {
                    continue;
                };
                if trs
                    .tools
                    .keys()
                    .any(|ba| backend_matches(&successful_backends, ba))
                {
                    upgraded_config_paths.insert(path.clone());
                }
            }
            // Resolving every tracked config and stub is only worth doing when something is
            // actually up for removal — with --no-prune, or when every upgrade was in-place,
            // the answer would be discarded.
            let removes = !to_remove.is_empty();
            let old_versions = to_remove
                .into_iter()
                .filter(|(_, old)| successful_versions.iter().any(|v| v.ba() == old.ba()))
                .collect::<Vec<_>>();
            let mut removed_paths = vec![];
            if removes {
                let needed = self
                    .versions_still_needed(config, ts, &old_versions, &upgraded_config_paths)
                    .await?;
                removed_paths = self
                    .retire_old_versions(config, old_versions, &needed)
                    .await?;
            }

            mpr.finish_progress();

            // Fix up sources and requests for lockfile update - CLI args produce
            // ToolSource::Argument but lockfile update only processes ToolSource::MiseToml.
            // Also copy the config's request version (e.g., "latest") so the lockfile update
            // correctly replaces the old entry instead of adding a duplicate.
            for tv in &mut successful_versions {
                if matches!(tv.request.source(), ToolSource::Argument)
                    && let Some(tvl) = ts.versions.get(tv.ba())
                    && matches!(&tvl.source, ToolSource::MiseToml(_))
                {
                    // Use the config's request (preserves version specifier like "latest")
                    // but keep the resolved version from the upgrade
                    if let Some(config_tv) = tvl.versions.first() {
                        tv.request = config_tv.request.clone();
                    } else {
                        tv.request.set_source(tvl.source.clone());
                    }
                }
            }

            config::rebuild_shims_and_runtime_symlinks_targeting(
                config,
                ts,
                &successful_versions,
                &removed_paths,
                crate::lockfile::LockfileUpdateMode::AllowLocked,
                config::LockedProjects::Current,
            )
            .await?;
            // The sync inside install ran before the `latest` links moved, and this
            // config memoized its toolset from then, so both resolved `latest` to
            // the version just replaced.
            if Settings::get().skills.auto_sync {
                *config = Config::reset().await?;
                crate::skills::auto_sync_skills(config).await;
            }

            if successful_versions.iter().any(|v| v.short() == "python") {
                PIPXBackend::reinstall_all(
                    config,
                    opts.locked,
                    opts.resolve_options.use_locked_version,
                )
                .await
                .unwrap_or_else(|err| {
                    warn!("failed to reinstall pipx tools: {err}");
                });
            }

            Ok(())
        }
        .await;

        mpr.finish_progress();
        if !self.for_auto_update {
            Self::print_summary(&outdated, &successful_versions)?;
        }

        if !lost_builds.is_empty() {
            // The failed installs also keep the lockfiles from being written. Any
            // other error is reported with them: the run without these tools may
            // not get this far again.
            let only_lost_builds = match &post_install_result {
                Ok(()) => true,
                Err(post) => match post.downcast_ref() {
                    Some(LostPlatforms(lost)) => {
                        lost_builds.extend(lost.iter().cloned());
                        true
                    }
                    None => post.chain().any(|e| e.is::<LockfilesPreserved>()),
                },
            };
            if only_lost_builds {
                return Err(LostPlatforms(lost_builds).into());
            }
        }

        match (install_error, post_install_result) {
            (Err(install), Err(post)) => Err(err!("{install:#}\n{post:#}")),
            (Err(install), Ok(())) => Err(install),
            (Ok(()), post) => post,
        }
    }

    /// How an upgrade resolves: to the newest version a request allows, not the locked one.
    fn upgrade_resolve_options(&self, before_date: Option<Timestamp>) -> ResolveOptions {
        ResolveOptions {
            use_locked_version: false,
            latest_versions: true,
            latest_versions_for_all_requests: false,
            latest_versions_for_arguments_only: false,
            resolve_rolling_channels: false,
            prefer_exact_version: false,
            before_date,
            before_date_from_default: false,
            filter_installed_versions_by_release_date: false,
            offline: false,
            refresh_remote_versions: false,
            inactive: self.inactive,
            outdated_release_urls: false,
            warn_not_in_lockfile: true,
            defer_missing_lazy_tools: false,
            defer_missing_lazy_online: false,
            keep_moved_alias_pins: false,
            locked: false,
        }
    }

    fn install_options(&self, before_date: Option<Timestamp>) -> InstallOptions {
        InstallOptions {
            reason: "upgrade".to_string(),
            hide_success_summary: true,
            force: false,
            jobs: self.jobs,
            raw: self.raw,
            resolve_options: self.upgrade_resolve_options(before_date),
            // What resolves after the install leaves missing lazy tools alone, as the
            // toolset builder did before it.
            after_install_resolve: ResolveOptions {
                defer_missing_lazy_tools: self.defers_missing_lazy(),
                defer_missing_lazy_online: self.defers_missing_lazy(),
                ..Default::default()
            },
            locked: false,
            yes: self.yes || Settings::get().yes,
            explicit_yes: self.yes || Settings::cli_yes(),
            ..Default::default()
        }
    }

    /// Installs the new versions, and returns those that were with the errors of the others.
    async fn install_outdated(
        &self,
        config: &mut Arc<Config>,
        ts: &mut Toolset,
        outdated: &[OutdatedInfo],
        opts: &InstallOptions,
    ) -> (Vec<ToolVersion>, Vec<jdx_err::Report>) {
        // Preserve the storage scope of an existing system install while upgrading it.
        // Equal user/system roots classify as local, so they intentionally take the
        // ordinary path and are never scanned or installed twice.
        let (system_outdated, user_outdated): (Vec<_>, Vec<_>) =
            outdated.iter().partition(|outdated| {
                env::install_path_category(&outdated.tool_version.install_path())
                    == env::InstallPathCategory::System
            });
        let user_requests = user_outdated
            .into_iter()
            .map(recorded_request)
            .collect::<Vec<_>>();
        let system_requests = system_outdated
            .into_iter()
            .map(recorded_request)
            .collect::<Vec<_>>();

        let mut successful_versions = vec![];
        let mut install_errors = vec![];
        if !user_requests.is_empty() {
            let (installed, result) =
                split_install_result(ts.install_all_versions(config, user_requests, opts).await);
            successful_versions.extend(installed);
            if let Err(err) = result {
                install_errors.push(err);
            }
        }
        if !system_requests.is_empty() {
            let system_opts = InstallOptions {
                install_dir: Some(Settings::get().system_installs_dir().to_path_buf()),
                ..opts.clone()
            };
            let (installed, result) = split_install_result(
                ts.install_all_versions(config, system_requests, &system_opts)
                    .await,
            );
            successful_versions.extend(installed);
            if let Err(err) = result {
                install_errors.push(err);
            }
        }
        (successful_versions, install_errors)
    }

    /// Prints what [`Self::retire_old_versions`] would do.
    async fn preview_removal(
        &self,
        config: &Arc<Config>,
        old: &[(String, ToolVersion)],
        prune_mode: PruneMode,
    ) -> Result<()> {
        for (name, tv) in old {
            match prune_mode {
                PruneMode::Immediate => miseprintln!("Would uninstall {name}@{}", tv.version),
                PruneMode::Deferred(_) => miseprintln!(
                    "Would schedule {name}@{} for pruning after {}",
                    tv.version,
                    Settings::get().upgrade.prune_after
                ),
                PruneMode::None => unreachable!(),
            }
        }
        if prune_mode == PruneMode::Immediate {
            let uninstalling = old
                .iter()
                .map(|(_, tv)| UninstalledToolInfo::from(tv))
                .collect::<Vec<_>>();
            hooks::run_uninstall_hooks(config, Hooks::Preuninstall, &uninstalling, true).await;
            for (_, tv) in old {
                tool_uninstall_hooks::preview(config, tv).await;
            }
            hooks::run_uninstall_hooks(config, Hooks::Postuninstall, &uninstalling, true).await;
        }
        Ok(())
    }

    /// The installed versions that tracked configs and tool stubs still need, when the
    /// versions `old` were upgraded away from. The lock entries of `upgraded_configs` don't
    /// count, as they can still have what was upgraded.
    async fn versions_still_needed(
        &self,
        config: &Arc<Config>,
        ts: &Toolset,
        old: &[(String, ToolVersion)],
        upgraded_configs: &HashSet<PathBuf>,
    ) -> Result<NeededVersions> {
        let mpr = MultiProgressReport::get();
        // This resolves every config tracked on the machine, which can take a
        // while, so show progress rather than appearing to hang.
        let scan_pr = self
            .show_resolution_progress()
            .then(|| mpr.add("checking tracked configs"));
        // Text-mode reports print nothing until the first message.
        if let Some(pr) = &scan_pr {
            pr.set_message("resolving tracked configs".into());
        }
        // Only installed versions can be kept, so the scan resolves offline: what
        // a project's request matches among them is what it uses now. Other
        // projects' problems are not this upgrade's, so they are counted and
        // summarized in one line rather than warned about one by one.
        let (result, skipped) = crate::config::with_quiet_tracked_config_errors(async {
            let mut needed = get_versions_needed_by_tracked_configs_excluding_locks(
                config,
                true,
                true,
                upgraded_configs,
                self.defers_missing_lazy(),
            )
            .await?;
            needed.extend(get_versions_needed_by_tracked_stubs(config).await?);
            Result::<_>::Ok(needed)
        })
        .await;
        crate::config::warn_quiet_tracked_problems(skipped, "upgrade");
        if let Some(pr) = &scan_pr {
            match &result {
                Ok(_) => pr.finish(),
                Err(_) => pr.finish_with_icon(String::new(), ProgressIcon::Error),
            }
        }
        let mut needed = result?;
        let removing = old.iter().map(|(_, tv)| tv.clone()).collect::<Vec<_>>();
        crate::toolset::need_released_env_pythons(&removing, &mut needed)?;
        if removing
            .iter()
            .any(|tv| *tv.ba() == BackendArg::from("ruby"))
        {
            let installed = ts
                .list_installed_versions(config)
                .await?
                .into_iter()
                .map(|(_, tv)| tv)
                .collect::<Vec<_>>();
            crate::toolset::need_rubies_of_gems(&installed, &removing, &mut needed)?;
        }
        Ok(needed)
    }

    /// Removes or schedules the versions that an upgrade replaced, named as their tools are
    /// shown, unless they are `needed`. Returns the paths that the removals changed.
    async fn retire_old_versions(
        &self,
        config: &Arc<Config>,
        old: Vec<(String, ToolVersion)>,
        needed: &NeededVersions,
    ) -> Result<Vec<PathBuf>> {
        let mpr = MultiProgressReport::get();
        let prune_mode = self.prune_mode()?;
        // Immediate removals are collected and run as one session below, with a summary of
        // removed versions.
        let mut immediate: Vec<ToolVersion> = Vec::new();
        let mut scheduled_pruning = false;
        for (name, old_tv) in old {
            let version_key = crate::toolset::needed_key(&old_tv);
            if needed.contains_key(&version_key) {
                debug!(
                    "Keeping {}@{} because it's still needed by a tracked config or tool stub",
                    name, old_tv.version
                );
                continue;
            }

            match prune_mode {
                PruneMode::Immediate => immediate.push(old_tv),
                // Deferred pruning runs during a later command, which must not
                // ask for a sudo password, so a system install that needs sudo
                // stays until it is removed on purpose.
                PruneMode::Deferred(_)
                    if crate::tool_purgatory::needs_sudo_to_prune(&old_tv.install_path()) =>
                {
                    info!(
                        "kept {}@{} in the system installs directory; remove it with `mise prune --system` or upgrade with `--prune`",
                        name, old_tv.version
                    );
                }
                PruneMode::Deferred(after) => {
                    if let Err(err) = crate::tool_purgatory::schedule(&old_tv, after) {
                        warn!(
                            "failed to schedule {}@{} for pruning: {err:#}",
                            name, old_tv.version
                        );
                    } else {
                        scheduled_pruning = true;
                        debug!(
                            "{}@{} will be pruned after {}",
                            name,
                            old_tv.version,
                            Settings::get().upgrade.prune_after
                        );
                    }
                }
                PruneMode::None => unreachable!(),
            }
        }

        if scheduled_pruning && !self.for_auto_update {
            let prune_after = &Settings::get().upgrade.prune_after;
            hint!(
                "upgrade_auto_prune",
                "old tool versions are kept for {prune_after} before automatic pruning. Disable this for future upgrades with",
                "mise settings upgrade.auto_prune=false"
            );
        }

        let mut removed_paths = vec![];
        // Environments and gems go before Pythons and Rubies, so that one which
        // stays after all keeps its interpreter.
        immediate.sort_by_key(|tv| !crate::toolset::runs_on_another_tool(tv));
        let mut runs_on = BTreeMap::new();
        for tv in &immediate {
            let runtimes = crate::toolset::runtimes_run_by(tv, &immediate)?;
            runs_on.insert(tv.install_path(), runtimes);
        }
        let mut held = HashSet::new();
        immediate.retain(|tv| {
            if let Err(err) = tv
                .backend()
                .and_then(|backend| backend.check_install_resources(tv))
            {
                warn!("Failed to uninstall old version of {tv}: {err:#}");
                held.extend(
                    runs_on
                        .get(&tv.install_path())
                        .into_iter()
                        .flatten()
                        .cloned(),
                );
                return false;
            }
            true
        });
        if !immediate.is_empty() {
            let mut progress = removal_progress(
                &mpr,
                immediate
                    .iter()
                    .map(|tv| (format!("{}@{}", tv.ba().short, tv.version), tv.style())),
            );
            let uninstalling = immediate
                .iter()
                .map(UninstalledToolInfo::from)
                .collect::<Vec<_>>();
            hooks::run_uninstall_hooks(config, Hooks::Preuninstall, &uninstalling, false).await;
            let mut uninstalled = Vec::with_capacity(uninstalling.len());
            for (old_tv, info) in immediate.into_iter().zip(uninstalling) {
                if held.contains(&old_tv.install_path()) {
                    warn!("keeping {}: another tool still runs on it", old_tv.style());
                    continue;
                }
                let key = format!("{}@{}", old_tv.ba().short, old_tv.version);
                let tool = progress
                    .as_ref()
                    .and_then(|progress| progress.start_tool(&key));
                let pr = match &tool {
                    Some(tool) => tool.reporter(),
                    None => mpr.add(&format!("uninstall {}", old_tv.style())),
                };
                // Once it is gone, a version from a shared dir is looked for elsewhere.
                let changed = runtime_symlinks::changed_by_removal(&old_tv.install_path());
                let result = self
                    .uninstall_old_version(config, &old_tv, pr.as_ref())
                    .await;
                if let Some(tool) = &tool {
                    tool.complete(result.as_ref().err().map(|e| e.to_string()).as_deref());
                }
                if !info.is_removed() {
                    held.extend(
                        runs_on
                            .get(&old_tv.install_path())
                            .into_iter()
                            .flatten()
                            .cloned(),
                    );
                }
                if result.is_ok() || info.is_removed() {
                    removed_paths.extend(changed);
                    uninstalled.push(info);
                }
                match result {
                    Err(e) => {
                        warn!(
                            "Failed to uninstall old version of {}: {}",
                            crate::toolset::install_state::state_short(&old_tv.ba().short),
                            e
                        );
                        // It may be half deleted, and then no other command lists it.
                        if crate::install_leftovers::is_prunable(
                            old_tv.ba(),
                            &old_tv.install_path(),
                        ) {
                            info!(
                                "run `mise prune` to delete what is left of it once nothing uses it"
                            );
                        }
                    }
                    Ok(()) => {
                        if let Err(err) = crate::tool_purgatory::forget_path(&old_tv.install_path())
                        {
                            warn!("failed to clear tool purgatory entry: {err:#}");
                        }
                    }
                }
            }
            if let Some(progress) = progress.as_mut() {
                progress.finish(vec![]);
            }
            hooks::run_uninstall_hooks(config, Hooks::Postuninstall, &uninstalled, false).await;
        }
        Ok(removed_paths)
    }

    async fn uninstall_old_version(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        pr: &dyn SingleReport,
    ) -> Result<()> {
        let backend = tv.backend()?;
        tool_uninstall_hooks::uninstall_version(&backend, config, tv, pr, self.dry_run)
            .await
            .wrap_err_with(|| format!("failed to uninstall {tv}"))?;
        pr.finish();
        Ok(())
    }

    fn print_summary(outdated: &[OutdatedInfo], successful_versions: &[ToolVersion]) -> Result<()> {
        let upgraded: Vec<_> = outdated
            .iter()
            .filter(|o| {
                successful_versions
                    .iter()
                    .any(|v| v.ba() == o.tool_version.ba() && v.version == o.latest)
            })
            .collect();
        if !upgraded.is_empty() {
            let s = if upgraded.len() == 1 { "" } else { "s" };
            miseprintln!("\nUpgraded {} tool{}:", upgraded.len(), s);
            for o in &upgraded {
                let from = o.current.as_deref().unwrap_or("(none)");
                miseprintln!("  {} {} → {}", o.name, from, o.latest);
            }
        }
        Ok(())
    }

    fn get_interactive_tool_set(&self, outdated: &Vec<OutdatedInfo>) -> Result<Vec<OutdatedInfo>> {
        if mise_util::env::prompts_disabled()
            || !console::user_attended_stderr()
            || !std::io::IsTerminal::is_terminal(&std::io::stdin())
        {
            jdx_err::bail!("--interactive requires an interactive terminal");
        }
        ui::ctrlc::show_cursor_after_ctrl_c();
        let theme = crate::ui::theme::get_theme();
        let mut ms = demand::MultiSelect::new("mise upgrade")
            .description("Select tools to upgrade")
            .filterable(true)
            .theme(&theme);
        for out in outdated {
            ms = ms.option(DemandOption::new(out.clone()));
        }
        match ms.run() {
            Ok(selected) => Ok(selected.into_iter().collect()),
            Err(e) => {
                Term::stderr().show_cursor()?;
                Err(err!(e))
            }
        }
    }

    /// Get the minimum_release_age cutoff from the CLI --minimum-release-age flag only.
    /// Per-tool and global setting fallbacks are handled in ToolRequest::resolve.
    fn get_before_date(&self) -> Result<Option<Timestamp>> {
        resolve_cli_minimum_release_age(self.minimum_release_age.as_deref())
    }

    async fn report_newer_versions_held_back(
        &self,
        config: &Arc<Config>,
        ts: &crate::toolset::Toolset,
        opts: &ResolveOptions,
        filter_tools: Option<&[ToolArg]>,
        exclude_tools: Option<&[ToolArg]>,
        left_alone: &[ToolRequest],
    ) {
        let list_versions = if opts.inactive {
            match ts.list_all_versions(config).await {
                Ok(v) => v,
                Err(err) => {
                    warn!("Failed to list all versions: {err:#}");
                    vec![]
                }
            }
        } else {
            ts.list_current_versions()
        };
        let mut warned = HashSet::new();
        for (_, tv) in list_versions {
            if let Some(exclude) = exclude_tools
                && exclude.iter().any(|t| t.ba.as_ref() == tv.ba())
            {
                continue;
            }
            if left_alone.contains(&tv.request) {
                continue;
            }
            if let Some(tools) = filter_tools
                && !tools.iter().any(|t| t.ba.as_ref() == tv.ba())
            {
                continue;
            }
            let warning_key = format!("{}@{}", tv.ba().short, tv.request.version());
            if !warned.insert(warning_key) {
                continue;
            }
            let mut opts_with_effective_before_date = opts.clone();
            if let Err(err) = opts_with_effective_before_date
                .apply_before_date_for_tool(tv.ba(), tv.request.options().minimum_release_age())
            {
                warn!(
                    "Error resolving minimum_release_age for {}: {err:#}",
                    tv.ba()
                );
                continue;
            }
            // A cutoff that is not in the past hides no release. That is what
            // `--minimum-release-age 0s` resolves to; the setting gives none.
            if opts_with_effective_before_date
                .before_date
                .is_none_or(|before| before >= crate::duration::process_now())
            {
                continue;
            }
            // The raw age value for display: a cutoff already present in
            // `opts` came from the CLI flag; otherwise it resolved from the
            // per-tool option, the global setting, or the built-in default.
            let age = if opts.before_date.is_some() {
                self.minimum_release_age.clone()
            } else {
                effective_minimum_release_age_for_tool(
                    tv.ba(),
                    tv.request.options().minimum_release_age(),
                )
            };
            let eligible_latest = self
                .latest_for_upgrade(config, &tv, &opts_with_effective_before_date)
                .await;
            let eligible_latest = match eligible_latest {
                Ok(latest) => latest,
                Err(err) => {
                    warn!("Error getting latest version for {}: {err:#}", tv.ba());
                    continue;
                }
            };
            let baseline_latest = match self.baseline_latest_for_upgrade(config, &tv, opts).await {
                Ok(latest) => latest,
                Err(err) => {
                    warn!("Error getting latest version for {}: {err:#}", tv.ba());
                    continue;
                }
            };
            match (eligible_latest, baseline_latest) {
                (Some(eligible), Some(baseline)) if is_outdated_version(&eligible, &baseline) => {
                    if current_satisfies_hidden_release(config, &tv, &baseline) {
                        continue;
                    }
                    report_held_back_release(
                        config,
                        &tv,
                        &baseline,
                        age.as_deref(),
                        Some(&eligible),
                    )
                    .await;
                }
                (None, Some(baseline)) => {
                    if current_satisfies_hidden_release(config, &tv, &baseline) {
                        continue;
                    }
                    report_held_back_release(config, &tv, &baseline, age.as_deref(), None).await;
                }
                _ => {}
            }
        }
    }

    /// Whether `--bump` applies to this tool: a `bump = false` tool stays in its range
    /// unless it is named on the command line.
    fn bump_applies(&self, tv: &ToolVersion) -> bool {
        self.bump
            && (self.tool.iter().any(|t| t.ba.as_ref() == tv.ba())
                || tv.request.options().bump_enabled())
    }

    async fn latest_for_upgrade(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        opts: &ResolveOptions,
    ) -> Result<Option<String>> {
        let backend = tv.backend()?;
        if self.bump_applies(tv) || (opts.inactive && tv.request.source() == &ToolSource::Unknown) {
            tv.request.ensure_safe_url_tool_key()?;
            let (prefix, prefix_version) = split_version_prefix(&tv.request.version());
            backend
                .latest_version(
                    config,
                    prefixed_latest_query(&prefix, &prefix_version),
                    opts.before_date,
                )
                .await
        } else {
            tv.latest_version_with_opts(config, opts).await.map(Some)
        }
    }

    async fn baseline_latest_for_upgrade(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        opts: &ResolveOptions,
    ) -> Result<Option<String>> {
        tv.request.ensure_safe_url_tool_key()?;
        let backend = tv.backend()?;
        let query = if self.bump_applies(tv)
            || (opts.inactive && tv.request.source() == &ToolSource::Unknown)
        {
            let (prefix, prefix_version) = split_version_prefix(&tv.request.version());
            prefixed_latest_query(&prefix, &prefix_version)
        } else {
            Some(tv.request.version())
        };
        backend.latest_version_unfiltered(config, query).await
    }
}

/// The installed versions that `outdated` replaces, with the names of their tools.
fn replaced_versions(outdated: &[OutdatedInfo]) -> Vec<(String, ToolVersion)> {
    outdated
        .iter()
        // A tool excluded from pruning keeps its old versions, whichever
        // way the upgrade would have removed them.
        .filter(|o| !crate::toolset::is_excluded_from_pruning(o.tool_version.ba()))
        .filter_map(|o| {
            // Channels like "nightly", "stable", "beta" update in-place.
            let current = o.current.clone().filter(|current| *current != o.latest)?;
            // Build a ToolVersion that targets the actual installed old version
            // (e.g., "1.0.0"), not the resolved latest (e.g., "2.0.0").
            // When minimum_release_age forces a remote lookup for "latest",
            // the toolset resolves to the remote version, and tv_pathname()
            // on the toolset version would give the wrong key.
            let old = ToolVersion::new(o.tool_version.request.clone(), current);
            Some((o.name.clone(), old))
        })
        .collect()
}

/// The request to install for an outdated tool. The upgrade writes it to the
/// lockfile even when it came from a `tool@version` argument.
fn recorded_request(outdated: &OutdatedInfo) -> ToolRequest {
    let mut request = outdated.tool_request.clone();
    request.record_in_lockfile();
    request
}

/// The locked builds for this platform that the failed installs of `err` were to
/// replace, if every one failed because its release has no build for it. None if
/// any failed for another reason, or that cannot be told.
async fn missing_builds(
    config: &Arc<Config>,
    outdated: &[OutdatedInfo],
    err: &jdx_err::Report,
) -> Option<Vec<LostPlatform>> {
    let Some(Error::InstallFailed {
        failed_installations,
        ..
    }) = err.downcast_ref()
    else {
        return None;
    };
    let mut lost = vec![];
    for (request, report) in failed_installations {
        // A release that could not be read may well have the build.
        if mise_util::http::is_unavailable(report) {
            return None;
        }
        let o = outdated.iter().find(|o| {
            o.tool_request.ba() == request.ba() && o.tool_request.version() == request.version()
        })?;
        let (path, _) = lockfile::lockfile_path_for_tool_source(config, &o.source)?;
        let short = state_short(&request.ba().short);
        let platform = Platform::current();
        let lockfile = lockfile::read_lockfile_as_trusted(config, &path).ok()?;
        let (key, locked) = locked_for(&platform, lockfile.tools_for(&short)?, &o.latest)?;
        // Only an error that says so shows that the release has no build. A lookup
        // that merely finds no file can hide any other error, such as an asset filter
        // that matches nothing.
        let mut missing = says_missing_build(report);
        if !missing {
            // Some backends say it only when they look for a build to lock.
            let tv = ToolVersion::new(request.clone(), o.latest.clone());
            let backend = tv.backend().ok()?;
            let resolution = lockfile::resolve_tool_lock_info(
                request.ba().as_ref().clone(),
                tv,
                platform,
                Some(backend),
            )
            .await;
            missing = resolution.7 == LockResolutionStatus::Unsupported;
        }
        if !missing {
            return None;
        }
        lost.push(LostPlatform {
            short: short.to_string(),
            version: o.latest.clone(),
            platform: key,
            locked,
            no_build: true,
        });
    }
    Some(lost)
}

/// The key `platform` has in the lockfile entries `tools`, and the versions other
/// than `latest` that are locked for it. `mise lock --platform` can also name a glibc
/// host by its libc (`linux-x64-gnu`).
fn locked_for(
    platform: &Platform,
    tools: &[LockfileTool],
    latest: &str,
) -> Option<(String, Vec<String>)> {
    let mut keys = vec![platform.to_key()];
    if platform.os == "linux" && platform.qualifier.is_none() {
        keys.extend(["gnu", "glibc"].map(|libc| format!("{}-{libc}", platform.to_key())));
    }
    keys.into_iter().find_map(|key| {
        let locked = tools
            .iter()
            .filter(|tool| tool.version != latest && tool.platforms.contains_key(&key))
            .map(|tool| tool.version.clone())
            .collect_vec();
        (!locked.is_empty()).then_some((key, locked))
    })
}

/// Whether `err` is that a release has no build for this platform.
fn says_missing_build(err: &jdx_err::Report) -> bool {
    err.chain()
        .any(|e| matches!(e.downcast_ref(), Some(Error::UnsupportedTarget(_))))
}

/// Upgrade one tool within its global config request, for `auto_update`. Only
/// global config is read, so a project's config and lockfile never change.
pub(crate) async fn upgrade_global_tool(tool: ToolArg) -> Result<()> {
    Upgrade {
        tool: vec![tool],
        for_auto_update: true,
        ..Default::default()
    }
    .run()
    .await
}

fn current_satisfies_hidden_release(
    config: &Arc<Config>,
    tv: &ToolVersion,
    hidden_version: &str,
) -> bool {
    OutdatedInfo::new(config, tv.clone(), hidden_version.to_string())
        .ok()
        .and_then(|info| info.current)
        .as_deref()
        .is_some_and(|current| current_version_satisfies_hidden_release(current, hidden_version))
}

fn current_version_satisfies_hidden_release(current: &str, hidden_version: &str) -> bool {
    !is_outdated_version(current, hidden_version)
}

fn backend_matches(backends: &HashSet<String>, ba: &BackendArg) -> bool {
    backends.contains(&ba.short)
        || backends.contains(&ba.tool_name)
        || backends.contains(&ba.full())
        || backends.contains(&ba.full_without_opts())
}

/// Whether `upgrade` can write a new requirement where `source` holds one:
/// `mise.toml` and `.tool-versions`, but not a daemon, an idiomatic version
/// file, a tool stub, or no file at all.
fn writable_source(source: &ToolSource) -> bool {
    matches!(
        source,
        ToolSource::MiseToml(_) | ToolSource::ToolVersions(_)
    )
}

/// Whether two names are the same configured tool. Named tools are already under
/// their configured names here, and aliases of one backend each have a requirement
/// and an installation of their own, so sharing a backend is not enough.
fn same_tool(left: &BackendArg, right: &BackendArg) -> bool {
    left == right
}

fn explicit_bump_is_installed(
    toolset: &Toolset,
    config: &Arc<Config>,
    bump: &ExplicitConfigBump,
) -> bool {
    toolset
        .list_current_versions()
        .into_iter()
        .any(|(backend, version)| {
            same_tool(version.ba(), bump.request.ba())
                && version.request.version() == bump.request.version()
                && backend.is_version_installed(config, &version, true)
        })
}

fn find_explicit_bump_outdated<'a>(
    outdated: &'a [OutdatedInfo],
    bump: &ExplicitConfigBump,
) -> Option<&'a OutdatedInfo> {
    outdated.iter().find(|outdated| {
        same_tool(outdated.tool_version.ba(), bump.request.ba())
            && outdated.tool_version.request.version() == bump.request.version()
    })
}

fn explicit_bump_is_eligible(
    pending: Option<&OutdatedInfo>,
    bump: &ExplicitConfigBump,
    successful_versions: Option<&[ToolVersion]>,
    toolset: &Toolset,
    config: &Arc<Config>,
) -> bool {
    if let Some(pending) = pending {
        return successful_versions
            .is_none_or(|versions| explicit_bump_matches_successful(pending, versions));
    }
    explicit_bump_is_installed(toolset, config, bump)
}

fn explicit_bump_matches_successful(
    outdated: &OutdatedInfo,
    successful_versions: &[ToolVersion],
) -> bool {
    successful_versions.iter().any(|version| {
        same_tool(version.ba(), outdated.tool_request.ba())
            && version.request.version() == outdated.tool_request.version()
    })
}

fn effective_persistable_request<'a>(
    toolset: &'a Toolset,
    requested: &BackendArg,
) -> Option<(&'a Arc<BackendArg>, &'a ToolRequest)> {
    let (ba, versions) = toolset
        .versions
        .iter()
        .find(|(ba, _)| same_tool(ba, requested))?;
    let mut supported = versions
        .requests
        .iter()
        .filter(|request| request.is_os_supported());
    let request = supported.next()?;
    if supported.next().is_some()
        || request.source().path().is_none()
        || request.source().is_mise_toml_daemon()
    {
        return None;
    }
    Some((ba, request))
}

fn print_explicit_config_bumps(bumps: &[ExplicitConfigBump]) -> Result<()> {
    for bump in bumps {
        miseprintln!("{}", explicit_config_bump_line(bump));
    }
    Ok(())
}

/// The `--dry-run` line for `bump`. Printed, so it leaves out the credentials of a URL.
fn explicit_config_bump_line(bump: &ExplicitConfigBump) -> String {
    format!(
        "Would bump {}@{} in {}",
        crate::toolset::install_state::state_short(&bump.request.ba().short),
        bump.persisted_request.version(),
        display_path(&bump.path)
    )
}

async fn apply_explicit_config_bumps(bumps: &[ExplicitConfigBump]) -> Result<()> {
    // A tool named with several versions gets the last one.
    let by_tool: IndexMap<_, _> = bumps
        .iter()
        .map(|bump| ((&bump.path, bump.request.ba()), bump))
        .collect();
    for bump in by_tool.into_values() {
        let ba = bump.request.ba();
        let declared = bump.declared.as_ref();
        if let Some((_lock, cf)) = lock_for_bump(&bump.path, ba, declared).await? {
            cf.replace_versions(ba, vec![bump.persisted_request.clone()])?;
            cf.save()?;
        }
    }
    Ok(())
}

async fn report_held_back_release(
    config: &Arc<Config>,
    tv: &ToolVersion,
    hidden_version: &str,
    age: Option<&str>,
    eligible: Option<&str>,
) {
    let name = crate::toolset::install_state::state_short(&tv.ba().short);
    super::upgrade_pr::dashboard::note_held(&name, hidden_version);
    let created_at = hidden_release_date(config, tv, hidden_version).await;
    let (released, age) =
        format_hidden_release_details(created_at, age, jiff::tz::TimeZone::system());
    let outcome = match eligible {
        Some(eligible) => format!("latest eligible release is {eligible}"),
        None => "no eligible release found".to_string(),
    };
    log::log!(
        held_back_release_level(eligible.is_some(), created_at.is_some()),
        "newer {name} release {hidden_version}{released} held back by minimum_release_age{age}; {outcome}"
    );
}

/// A release that only has to wait while an older one can be used is the cutoff
/// doing its job. With nothing to use, or no date to tell when the wait ends,
/// the user may have to act.
fn held_back_release_level(has_eligible: bool, has_date: bool) -> log::Level {
    if has_eligible && has_date {
        log::Level::Info
    } else {
        log::Level::Warn
    }
}

/// When the release that minimum_release_age hides came out, if known. The
/// remote version list is already cached in memory by the resolution that found
/// the hidden release, so this does not trigger another fetch.
async fn hidden_release_date(
    config: &Arc<Config>,
    tv: &ToolVersion,
    hidden_version: &str,
) -> Option<jiff::Timestamp> {
    match tv.backend() {
        Ok(backend) => {
            let listed = backend
                .list_remote_versions_with_info(config)
                .await
                .ok()
                .and_then(|versions| versions.into_iter().find(|v| v.version == hidden_version));
            match listed {
                Some(listed) => backend.release_timestamp(config, &listed).await,
                None => None,
            }
        }
        Err(_) => None,
    }
}

static AFTER_LONG_HELP: &str = color_print::cstr!(
    r###"<bold><underline>Deprecation:</underline></bold>

The `-l` shorthand for `--bump` is deprecated and will be removed in mise 2027.8.5.
Use `-b` or `--bump` instead.

The `--local` flag is deprecated in favor of `--no-global`. mise warns about it from
2027.1.0 and removes it in 2027.7.0."###
);

/// What `request` resolves to now, with the backend it resolved to.
async fn resolve_request(
    config: &Arc<Config>,
    request: &ToolRequest,
) -> Option<(ABackend, ToolVersion)> {
    let tv = request
        .resolve(config, &ResolveOptions::default())
        .await
        .ok()?;
    let backend = tv.backend().ok()?;
    Some((backend, tv))
}

/// What `request` resolves to now, if that version is installed.
async fn installed_version(
    config: &Arc<Config>,
    request: &ToolRequest,
) -> Option<(ABackend, ToolVersion)> {
    let (backend, tv) = resolve_request(config, request).await?;
    backend
        .is_version_installed(config, &tv, true)
        .then_some((backend, tv))
}

/// The installed version the configured request for `ba` uses, as
/// `mise outdated` finds it: one matching the request when the version it
/// resolves to is not installed.
async fn configured_installed_version(
    config: &Arc<Config>,
    configured: &Toolset,
    ba: &BackendArg,
) -> Option<(ABackend, ToolVersion)> {
    let request = configured
        .versions
        .iter()
        .find(|(configured_ba, _)| same_tool(configured_ba, ba))?
        .1
        .requests
        .iter()
        .find(|request| request.is_os_supported())?;
    let (backend, tv) = resolve_request(config, request).await?;
    let current = OutdatedInfo::current_version(config, &backend, &tv).ok()??;
    // Not the resolved version with its number changed: its lockfile metadata
    // describes the resolved release, not the installed one.
    let tv = ToolVersion::new(tv.request, current);
    Some((tv.backend().ok()?, tv))
}

#[cfg(test)]
mod tests {
    use super::{
        ExplicitConfigBump, current_version_satisfies_hidden_release,
        explicit_bump_matches_successful, explicit_config_bump_line, held_back_release_level,
        locked_for,
    };
    use crate::args::BackendArg;
    use crate::lockfile::LockfileTool;
    use crate::platform::Platform;
    use crate::toolset::outdated_info::OutdatedInfo;
    use crate::toolset::{ToolRequest, ToolSource, ToolVersion};
    use std::sync::Arc;

    #[test]
    fn test_held_back_release_level() {
        assert_eq!(held_back_release_level(true, true), log::Level::Info);
        assert_eq!(held_back_release_level(true, false), log::Level::Warn);
        assert_eq!(held_back_release_level(false, true), log::Level::Warn);
        assert_eq!(held_back_release_level(false, false), log::Level::Warn);
    }

    #[test]
    fn test_current_version_satisfies_hidden_release() {
        assert!(!current_version_satisfies_hidden_release("1.0.0", "1.1.0"));
        assert!(current_version_satisfies_hidden_release("1.1.0", "1.1.0"));
        assert!(current_version_satisfies_hidden_release("1.2.0", "1.1.0"));
    }

    #[test]
    fn a_glibc_host_finds_its_builds_locked_under_a_libc() {
        let locked = |version: &str, key: &str| -> LockfileTool {
            toml::from_str(&format!("version = {version:?}\n[platforms.{key}]\n")).unwrap()
        };
        let found = |host: &str, tools: &[LockfileTool]| {
            locked_for(&Platform::parse(host).unwrap(), tools, "2.0.0")
        };
        for key in ["linux-x64", "linux-x64-gnu", "linux-x64-glibc"] {
            assert_eq!(
                found("linux-x64", &[locked("1.0.0", key)]),
                Some((key.to_string(), vec!["1.0.0".to_string()]))
            );
        }
        let other = [
            locked("1.0.0", "linux-x64-musl"),
            locked("1.0.0", "linux-arm64-gnu"),
            locked("2.0.0", "linux-x64"),
        ];
        assert_eq!(found("linux-x64", &other), None);
        assert_eq!(
            found("linux-x64-musl", &[locked("1.0.0", "linux-x64-gnu")]),
            None
        );
    }

    #[test]
    fn test_explicit_bump_matches_its_successful_selector() {
        let backend = Arc::new(BackendArg::from("dummy"));
        let original = ToolRequest::new(backend.clone(), "3", ToolSource::Argument).unwrap();
        let bumped = ToolRequest::new(backend.clone(), "3.1.0", ToolSource::Argument).unwrap();
        let outdated = OutdatedInfo {
            name: "dummy".to_string(),
            tool_request: bumped,
            tool_version: ToolVersion::new(original, "1.0.0".to_string()),
            requested: "3".to_string(),
            current: Some("1.0.0".to_string()),
            bump: Some("3.1.0".to_string()),
            latest: "3.1.0".to_string(),
            release_url: None,
            source: ToolSource::Argument,
        };
        let other = ToolRequest::new(backend.clone(), "4.0.0", ToolSource::Argument).unwrap();
        let own = ToolRequest::new(backend, "3.1.0", ToolSource::Argument).unwrap();

        assert!(!explicit_bump_matches_successful(
            &outdated,
            &[ToolVersion::new(other, "4.0.0".to_string())],
        ));
        assert!(explicit_bump_matches_successful(
            &outdated,
            &[ToolVersion::new(own, "3.1.0".to_string())],
        ));
    }

    #[test]
    fn a_dry_run_bump_leaves_out_url_credentials() {
        let backend = Arc::new(BackendArg::from(
            "cargo:https://user:secrettoken@example.com/repo",
        ));
        let request = ToolRequest::new(backend.clone(), "1", ToolSource::Argument).unwrap();
        let persisted = ToolRequest::new(backend, "2.0.0", ToolSource::Argument).unwrap();
        let line = explicit_config_bump_line(&ExplicitConfigBump {
            path: "/tmp/mise.toml".into(),
            request: request.clone(),
            persisted_request: persisted,
            configured: request,
            declared: None,
        });
        assert!(!line.contains("secrettoken"), "{line}");
        assert!(
            line.contains("cargo:https://example.com/repo@2.0.0"),
            "{line}"
        );
    }
}
