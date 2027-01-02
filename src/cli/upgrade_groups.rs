//! `mise upgrade --pr` with `[upgrade_prs]` in mise.toml: one pull request per
//! group instead of one for everything.
//!
//! Groups are matched in the order they are written, and a tool or package
//! belongs to the first group whose globs match it, so a later catch-all group
//! (`cargo = ["*"]`) gets only what the groups before it left. Each group then
//! runs through the same publisher as a plain `mise upgrade --pr`, from the
//! checkout as it was, on a branch of its own: a group with nothing left to
//! update closes its stale pull request, and a branch someone else pushed to
//! is left alone.
//!
//! A group with `breaking = "separate"` opens a pull request of its own for
//! each package update its provider calls breaking, on the group's branch
//! followed by `--`, the provider, `/` and the package. No group's branch has a
//! `--` in the group name, so these branches are the group's alone. With
//! `breaking = "grouped"` they share one, on the group's branch followed by
//! `--breaking`. Tools are never split: which tool version is a breaking one is
//! the backend's business.
//!
//! On a day that a group's `schedule` leaves out, it takes only packages with an
//! advisory that a release fixes, on a branch of its own: the group's, followed by
//! `--security`, and `--security--` and the package for a breaking one. The group's
//! regular run leaves those alone, and the other way around.
//!
//! A group with `dir` runs in a child mise started in that directory, so it
//! sees that directory's config, tools and lockfiles as a run there would. The
//! child gets the `[upgrade_prs]` table the parent read, not a closer one.
//!
//! With `extends`, the table is a shared file's with the project's on top, which
//! the parent works out once. A shared group stands for what the repositories
//! that share it have in common, so one that names a directory or a package
//! manager this project lacks is left out instead of failing.
//!
//! Without groups, mise makes its own: one for the tools and one for each
//! provider the project has files for. They wait [`RELEASE_AGE`], give each
//! breaking package update its own pull request, and pin nothing.

pub(super) mod condition;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use indexmap::{IndexMap, IndexSet};
use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail, err};
use mise_config::upgrade_prs::{
    Breaking, GROUP_NAME_PATTERN, ScheduleDay, UpgradePrGroup, UpgradePrsConfig,
};
use serde::{Deserialize, Serialize};

use super::deps::upgrade as deps_upgrade;
use super::deps::upgrade::group::{Package, Request, Selection};
use super::deps::upgrade::limits::Limits;
use super::lock::{LostPlatforms, LostTaskPlatforms};
use super::upgrade::{UncheckedTaskTools, UncheckedTools};
use super::upgrade_pr::dashboard::{self, Status, Waiting};
use super::upgrade_pr::{Comment, Outcome};
use crate::args::ToolArg;
use crate::config::config_file::config_root::spelled_project;
use crate::config::shared_upgrade_prs::{self, SharedSource};
use crate::config::{Config, Settings, SettingsExt};
use crate::file::display_path;
use crate::task::declared_tools::{self, TaskTool};
use crate::toolset::install_state::state_short;
use crate::toolset::{ConfigScope, ToolsetBuilder};

/// How old a release has to be for mise's own groups.
const RELEASE_AGE: &str = "7d";

/// `[upgrade_prs]` from the closest config that has it, and the project
/// directory that config belongs to: a group's `dir` is relative to it.
#[derive(Serialize, Deserialize)]
pub(super) struct Declared {
    root: PathBuf,
    config: UpgradePrsConfig,
    /// Whether the groups are mise's own, not the project's.
    #[serde(default)]
    built_in: bool,
    /// Whether the groups wait for mise's own release age, which nobody asked
    /// for.
    #[serde(default)]
    default_age: bool,
    /// Whether groups were declared, also when none of them is left here.
    #[serde(default)]
    declares_groups: bool,
    /// The file `extends` named, whose groups are in `config` too.
    #[serde(default)]
    shared: Option<SharedSource>,
    /// The groups whose `verify` the shared file wrote, which may only name a
    /// task: a script's path would run something this project never offered.
    #[serde(default)]
    shared_verify: BTreeSet<String>,
    /// By group, those of [`FILTERS`] that the project did not write, which go
    /// when the group turns out to take nothing they apply to.
    #[serde(default)]
    shared_filters: BTreeMap<String, Vec<String>>,
    /// By group, the providers the shared file names for another directory,
    /// whose config can declare them or take over their lockfile. The run there
    /// looks for them again.
    #[serde(default)]
    shared_providers: BTreeMap<String, Vec<String>>,
    /// The groups that are turned off, and the shared ones this project has
    /// nothing for. `--group` can still name one, as the same command can run
    /// in every project.
    #[serde(default)]
    left_out: BTreeSet<String>,
    /// Handed down by the run that started this one in a group's `dir`: the
    /// file to write what the dashboard says about that group to.
    #[serde(default)]
    status_report: Option<PathBuf>,
    /// Handed down by the run that started this one in a group's `dir`: the
    /// ticked rebase boxes that it answers. This run checks later, and could
    /// find newer ones.
    #[serde(default)]
    rebase_boxes: Vec<Comment>,
    /// Handed down by the run that started this one in a group's `dir`: whether
    /// the group takes only security fixes. The day can change in between.
    #[serde(default)]
    only_security: bool,
    /// Handed down by the run that started this one in a group's `dir`.
    #[serde(skip)]
    inherited: bool,
}

impl Declared {
    /// What a project without an `[upgrade_prs]` table declares.
    pub(super) fn nothing(config: &Config) -> Result<Self> {
        // The project's own config can be in a directory of it, `.config/mise`.
        let mut paths = config.config_files.values().map(|cf| cf.get_path());
        let root = match paths.find(|path| !crate::config::is_global_config(path)) {
            Some(path) => spelled_project(path),
            None => std::env::current_dir()?,
        };
        Ok(Self {
            root,
            config: Default::default(),
            built_in: false,
            default_age: false,
            declares_groups: false,
            shared: None,
            shared_verify: Default::default(),
            shared_filters: Default::default(),
            shared_providers: Default::default(),
            left_out: Default::default(),
            status_report: None,
            rebase_boxes: vec![],
            only_security: false,
            inherited: false,
        })
    }

    /// Whether pull requests get a comment with release notes.
    pub(super) fn release_notes(&self) -> bool {
        self.config.release_notes()
    }

    /// Whether grouped runs keep a dependency dashboard.
    pub(super) fn dashboard(&self) -> bool {
        self.config.dashboard
    }

    /// Whether the table says on which days groups run.
    pub(super) fn is_scheduled(&self) -> bool {
        self.config.is_scheduled()
    }

    pub(super) fn has_groups(&self) -> bool {
        self.declares_groups || !self.config.groups.is_empty()
    }

    /// Puts the table on top of the shared one `extends` names, if it names one.
    async fn extend(&mut self) -> Result<()> {
        let Some(extends) = &self.config.extends else {
            return Ok(());
        };
        Settings::get().ensure_experimental(mise_config::experimental::UPGRADE_PRS.what)?;
        // Looking for what the shared groups can take reads the environment of
        // the project's tools, whose plugins can run programs. Those must not
        // read the token from this process, also when only a workflow is
        // generated.
        #[cfg(target_os = "linux")]
        mise_util::sandbox::hide_environment_from_children()?;
        let (source, shared) = shared_upgrade_prs::fetch(extends).await?;
        info!(
            "[upgrade_prs] extends {} at {}",
            source.extends, source.commit
        );
        let own = std::mem::take(&mut self.config);
        self.config = own.extending(&shared)?;
        for (name, group) in &own.groups {
            if shared.has_group(name) || !group.tools.is_empty() || !group.providers.is_empty() {
                continue;
            }
            // It changes a shared group that is gone or was never there. One it
            // turns off may only have a new name, and would run under that.
            if group.enabled == Some(false) {
                bail!(
                    "[upgrade_prs.groups.{name}] turns off a group that {} does not have; use its new name if it was renamed, or remove this one",
                    source.extends
                );
            }
            bail!(
                "[upgrade_prs.groups.{name}] takes no tools or packages, and {} has no group of that name to change",
                source.extends
            );
        }
        self.shared = Some(source);
        // Asked before any group is left out: a file whose groups are all left
        // out here is not one without groups, which means mise's own.
        self.declares_groups = !self.config.groups.is_empty();
        let mut found: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
        let root = canonical(&self.root);
        let mut absent = vec![];
        let groups = self.config.groups.iter();
        let groups =
            groups.filter(|(name, group)| shared.has_group(name) && group.enabled != Some(false));
        let named = groups.flat_map(|(_, group)| group.providers.keys().cloned());
        let named: BTreeSet<String> = named.collect();
        for (name, group) in &mut self.config.groups {
            if !shared.has_group(name) || group.enabled == Some(false) {
                continue;
            }
            if group.verify.is_some() && !own.writes(name, "verify") {
                self.shared_verify.insert(name.clone());
            }
            // The project turned the shared group's bump off, so nothing is left
            // to wait for.
            let turned_off = own.writes(name, "bump") || own.writes(name, "pin");
            if turned_off && !group.bump && !group.pin && !own.writes(name, "bump_when") {
                group.bump_when = None;
            }
            let filters = FILTERS.iter().filter(|key| !own.writes(name, key));
            let filters = filters.map(|key| key.to_string()).collect_vec();
            self.shared_filters.insert(name.clone(), filters.clone());
            let dir = canonical(&root.join(group.dir.as_deref().unwrap_or(".")));
            if !dir.is_dir() {
                // A directory the project names itself is a mistake its group
                // reports.
                if own.writes(name, "dir") {
                    continue;
                }
                info!(
                    "leaving out the shared group {name}: there is no {} directory here",
                    group.dir.as_deref().unwrap_or_default()
                );
                absent.push(name.clone());
                continue;
            }
            let mut lacks = vec![];
            for provider in group.providers.keys() {
                if own.writes(name, provider) {
                    continue;
                }
                // Only a run there reads the providers another directory declares,
                // which can also own the lockfile of one of mise's.
                if dir != root {
                    let there = self.shared_providers.entry(name.clone()).or_default();
                    there.push(provider.clone());
                    if !deps_upgrade::group::is_built_in(provider) {
                        continue;
                    }
                }
                if !found.contains_key(&dir) {
                    let here = deps_upgrade::group::found_by_name(&dir, &named).await?;
                    found.insert(dir.clone(), here);
                }
                if !found[&dir].contains(provider) {
                    lacks.push(provider.clone());
                }
            }
            if lacks.is_empty() {
                continue;
            }
            debug!(
                "the shared group {name} has nothing here for {}",
                lacks.join(", ")
            );
            for provider in &lacks {
                group.providers.shift_remove(provider);
            }
            if group.tools.is_empty() && group.providers.is_empty() {
                info!(
                    "leaving out the shared group {name}: this project has no files for {}",
                    lacks.join(", ")
                );
                absent.push(name.clone());
                continue;
            }
            clear_unused(group, &filters);
        }
        self.config.groups.retain(|name, _| !absent.contains(name));
        self.left_out.extend(absent);
        Ok(())
    }

    /// For the groups whose `dir` this run is in, drops the shared providers
    /// that have nothing to update with the config here, and the groups left with
    /// nothing.
    async fn leave_out_here(&mut self) -> Result<()> {
        if self.shared_providers.is_empty() {
            return Ok(());
        }
        let root = canonical(&self.root);
        let cwd = canonical(&std::env::current_dir()?);
        let named = self.shared_providers.values().flatten().cloned().collect();
        let mut found: Option<BTreeSet<String>> = None;
        for (name, providers) in &self.shared_providers {
            let Some(group) = self.config.groups.get_mut(name) else {
                continue;
            };
            if canonical(&root.join(group.dir.as_deref().unwrap_or("."))) != cwd {
                continue;
            }
            if found.is_none() {
                found = Some(deps_upgrade::group::found_by_name(&cwd, &named).await?);
            }
            let lacks = providers
                .iter()
                .filter(|provider| !found.as_ref().is_some_and(|here| here.contains(*provider)))
                .collect_vec();
            for provider in &lacks {
                group.providers.shift_remove(*provider);
            }
            if !lacks.is_empty()
                && let Some(filters) = self.shared_filters.get(name)
            {
                clear_unused(group, filters);
            }
            if !lacks.is_empty() && group.tools.is_empty() && group.providers.is_empty() {
                info!(
                    "leaving out the shared group {name}: {} has no files for {}",
                    display_path(&cwd),
                    lacks.iter().join(", ")
                );
                self.left_out.insert(name.clone());
            }
        }
        let left_out = &self.left_out;
        self.config
            .groups
            .retain(|name, _| !left_out.contains(name));
        Ok(())
    }

    /// Without groups in the table, or without the table, gives the project
    /// mise's own. `globs` are the groups the run is for, or none for all.
    async fn or_built_in(mut self, globs: &[String]) -> Result<Self> {
        if self.has_groups() {
            self.check_cargo(globs).await?;
            return Ok(self);
        }
        self.built_in = true;
        // The operator's setting covers only tools by itself.
        let setting = Settings::get().minimum_release_age.clone();
        self.default_age = setting.is_none() && self.config.minimum_release_age.is_none();
        if self.config.minimum_release_age.is_none() {
            self.config.minimum_release_age = Some(setting.unwrap_or_else(|| RELEASE_AGE.into()));
        }
        let every = || vec!["*".to_string()];
        let found = deps_upgrade::group::found(&self.root).await?;
        self.config.groups.insert(
            "tools".into(),
            UpgradePrGroup {
                tools: every(),
                bump: true,
                ..Default::default()
            },
        );
        for found in found {
            let group = UpgradePrGroup {
                providers: [(found.provider.clone(), every())].into_iter().collect(),
                bump: found.bump,
                breaking: Breaking::Separate,
                minimum_release_age: (!found.release_age).then(|| "0s".to_string()),
                ..Default::default()
            };
            // A provider named like a key of a group, such as `tools`, cannot
            // be written in one.
            let written = serde_json::to_value(&group)?;
            if !serde_json::from_value::<UpgradePrGroup>(written)
                .is_ok_and(|group| group.providers.contains_key(&found.provider))
            {
                warn!(
                    "the {} provider is not updated: `{0}` is a key of [upgrade_prs] groups, so rename [deps.{0}]",
                    found.provider
                );
                continue;
            }
            let name = group_name(&found.provider, &self.config.groups);
            self.config.groups.insert(name, group);
        }
        self.check_cargo(globs).await?;
        Ok(self)
    }

    /// Lets the cargo group update without mise's own wait when the project's
    /// Cargo cannot hold a release back. Only a run in the project's directory
    /// looks, as config in another one can choose another Cargo.
    async fn check_cargo(&mut self, globs: &[String]) -> Result<()> {
        if !self.default_age
            || Settings::safe_mode()
            || canonical(&std::env::current_dir()?) != canonical(&self.root)
        {
            return Ok(());
        }
        let mut groups = self.config.groups.iter_mut();
        let Some((name, group)) = groups.find(|(_, group)| group.providers.contains_key("cargo"))
        else {
            return Ok(());
        };
        // Cargo is the project's to choose, so it runs only for its own group.
        let mut takes = globs.iter().flat_map(|list| split_globs(list));
        let takes = globs.is_empty()
            || takes.any(|glob| {
                Glob::new(&glob).is_ok_and(|glob| glob.compile_matcher().is_match(name))
            });
        if !takes {
            return Ok(());
        }
        if let Some(version) = deps_upgrade::group::cargo_without_age(&self.root).await? {
            warn!(
                "{version} cannot hold back new releases, so the cargo group updates to ones less than {RELEASE_AGE} old; Cargo 1.97 or newer can"
            );
            group.minimum_release_age = Some("0s".into());
        }
        Ok(())
    }

    /// What every group's branch name starts with.
    pub(super) fn branch_prefix(&self) -> &str {
        self.config.branch_prefix()
    }
}

/// The closest project config's `[upgrade_prs]`, if any has one, on top of the
/// shared one it extends. Groups are a repository's pull requests, so global
/// config has none.
pub(super) async fn declared(config: &Config) -> Result<Option<Declared>> {
    let closest = config.config_files.values().find_map(|cf| {
        let path = cf.get_path();
        let table = cf.upgrade_prs_config()?;
        if crate::config::is_global_config(path) {
            warn!(
                "ignoring [upgrade_prs] in {}: groups belong in a project's mise.toml",
                display_path(path)
            );
            return None;
        }
        Some(table.map(|table| Declared {
            root: spelled_project(path),
            built_in: false,
            default_age: false,
            declares_groups: !table.groups.is_empty(),
            shared: None,
            shared_verify: Default::default(),
            shared_filters: Default::default(),
            shared_providers: Default::default(),
            left_out: Default::default(),
            config: table,
            status_report: None,
            rebase_boxes: vec![],
            only_security: false,
            inherited: false,
        }))
    });
    let Some(mut declared) = closest.transpose()? else {
        return Ok(None);
    };
    Box::pin(declared.extend()).await?;
    let Declared {
        config, left_out, ..
    } = &mut declared;
    config.groups.retain(|name, group| {
        let on = group.enabled != Some(false);
        if !on {
            left_out.insert(name.clone());
        }
        on
    });
    Ok(Some(declared))
}

/// Whether the closest project config wants release notes on its pull
/// requests, for `mise deps upgrade --pr`, which does not read the file that
/// config extends.
pub(super) fn release_notes(config: &Config) -> Result<bool> {
    let table = config
        .config_files
        .values()
        .filter(|cf| !crate::config::is_global_config(cf.get_path()))
        .find_map(|cf| cf.upgrade_prs_config())
        .transpose()?;
    Ok(table.unwrap_or_default().release_notes())
}

/// The `[upgrade_prs]` a parent run handed to this one with `--upgrade-prs-json`.
pub(super) fn inherited(json: &str) -> Result<Declared> {
    let declared: Declared = serde_json::from_str(json)
        .wrap_err("reading the [upgrade_prs] the parent run handed down")?;
    Ok(Declared {
        inherited: true,
        ..declared
    })
}

/// What the command line asks of a grouped run.
pub(super) struct Args {
    /// Globs of the groups to run, on any day; when empty, every group as its
    /// schedule says.
    pub groups: Vec<String>,
    /// `--pr-rebase`: the pull request to redo. Only the group its branch
    /// belongs to runs, and only that pull request is updated.
    pub rebase: Option<u64>,
    /// Handed down by the run that started this one in a group's `dir`: the
    /// file to write once this run has published the request.
    pub rebase_report: Option<PathBuf>,
    /// `--pr-conflicts`: only update the open pull requests with conflicts.
    pub conflicts: bool,
    pub base: Option<String>,
    pub dry_run: bool,
    pub json: bool,
    pub jobs: Option<usize>,
    pub raw: bool,
}

/// What a group takes, as the matcher decided.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Claims {
    tools: Vec<String>,
    /// The tools of a group with bump that a group without also takes: this
    /// group upgrades them only when it changes their requirement.
    requirement_only: Vec<String>,
    /// The tools of tasks, claimed apart from those of `[tools]`: a task can
    /// have another version of one.
    task_tools: Vec<String>,
    /// What `requirement_only` is for `task_tools`.
    task_requirement_only: Vec<String>,
    providers: IndexMap<String, Selection>,
    /// The packages earlier groups excluded, by provider: this group's update
    /// must not move them either.
    withheld: BTreeMap<String, Vec<String>>,
    /// Why the group cannot run, such as a glob that does not parse. It still
    /// takes what it matched, so that does not move to a later group.
    error: Option<String>,
}

/// What groups at one directory can take: the tools its config declares, and
/// each provider's package names, or None for a provider a group takes whole.
#[derive(Debug, Default)]
struct Universe {
    tools: Vec<String>,
    /// The tools the tasks here declare, if a group takes any.
    task_tools: Vec<String>,
    providers: BTreeMap<String, Option<BTreeSet<String>>>,
    /// The packages a group sees past its `exclude_paths`, by those
    /// paths: a file one group skips is read only for the groups that do not.
    excluding: BTreeMap<(String, Vec<String>), BTreeSet<String>>,
    /// The packages a group without `bump` takes, by its `exclude_paths`, for
    /// the providers that have others which only a bump moves.
    refreshable: BTreeMap<(String, Vec<String>), BTreeSet<String>>,
    /// The cargo requirements a bump can raise, and the packages a `plan`
    /// command updates with a bump, which are all a group with `bump` takes:
    /// it leaves the others to a group that refreshes them.
    bumpable: BTreeMap<String, BTreeSet<String>>,
    /// Providers whose names could not be listed, with why, by the
    /// `exclude_paths` of the listing if it reads them. The groups that name one
    /// fail, and the others still run.
    failed: BTreeMap<(String, Vec<String>), String>,
    /// Providers whose names for a group with `bump` could not be listed,
    /// which fails only the groups with `bump`.
    bump_failed: BTreeMap<String, String>,
    /// Every package the Cargo and npm lockfiles hold, where `providers` leaves
    /// some out. Read when a group excludes packages.
    locked: BTreeMap<String, BTreeSet<String>>,
    /// Each package's source repository URL, by provider, for the providers a
    /// group with `source_urls` takes.
    sources: BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
    /// Providers whose source repositories could not be read, with why.
    sources_failed: BTreeMap<String, String>,
}

impl Universe {
    /// The key of a listing of `provider`'s names, which only some providers
    /// read `exclude_paths` for.
    fn key(provider: &str, exclude_paths: &[String]) -> (String, Vec<String>) {
        let paths = match deps_upgrade::group::excludes_paths(provider) {
            true => exclude_paths.to_vec(),
            false => vec![],
        };
        (provider.to_string(), paths)
    }

    /// Why `provider`'s names could not be listed for a group with
    /// `exclude_paths`, and `bump` or not.
    fn failure(&self, provider: &str, exclude_paths: &[String], bump: bool) -> Option<&String> {
        if bump {
            if let Some(err) = self.bump_failed.get(provider) {
                return Some(err);
            }
            // The listing a group with bump uses is a listing of its own.
            if self.bumpable.contains_key(provider) {
                return None;
            }
        }
        self.failed.get(&Self::key(provider, exclude_paths))
    }

    /// The names of `provider`'s packages a group with `exclude_paths`, and
    /// `bump` or not, can take.
    fn names(
        &self,
        provider: &str,
        exclude_paths: &[String],
        bump: bool,
    ) -> Option<&BTreeSet<String>> {
        if bump && let Some(names) = self.bumpable.get(provider) {
            return Some(names);
        }
        let key = Self::key(provider, exclude_paths);
        if !bump && let Some(names) = self.refreshable.get(&key) {
            return Some(names);
        }
        if let Some(names) = self.excluding.get(&key) {
            return Some(names);
        }
        self.providers.get(provider)?.as_ref()
    }
}

/// `source_urls` globs, which ignore case as hosts do.
fn source_globs(group: &str, patterns: &[String]) -> Result<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        let pattern = deps_upgrade::group::normalize_source_url(pattern);
        set.add(
            GlobBuilder::new(&pattern)
                .case_insensitive(true)
                .build()
                .wrap_err_with(|| {
                    format!("[upgrade_prs.groups.{group}] source_urls: {pattern:?}")
                })?,
        );
    }
    Ok(set.build()?)
}

fn globs(group: &str, key: &str, patterns: &[String]) -> Result<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        set.add(
            Glob::new(pattern)
                .wrap_err_with(|| format!("[upgrade_prs.groups.{group}] {key}: {pattern:?}"))?,
        );
    }
    Ok(set.build()?)
}

/// Matches tools and packages to `groups`, in order: each goes to the first
/// group that matches it. A group that takes all of a provider's packages
/// before any other group took one gets [`Selection::All`], which lets the
/// provider update its lockfile as a whole. A group's mistakes are its own:
/// the groups after it are still matched, but never to the packages the
/// broken group would have taken. Where those cannot be told, the later
/// groups take none of that provider's packages.
fn claim(groups: &[(&str, &UpgradePrGroup)], universe: &Universe) -> Vec<Claims> {
    // A group with bump and one without each take a tool: the first changes
    // its requirement, the second updates it within the requirement.
    let mut taken_tools: [BTreeSet<&String>; 2] = Default::default();
    let mut taken_task_tools: [BTreeSet<&String>; 2] = Default::default();
    let mut taken: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    let mut taken_whole = BTreeSet::new();
    let mut withheld: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    // The selectors of earlier, broken groups whose packages could not be
    // listed: a later group takes none of the names one matches, and none of
    // the provider at all after one that is itself broken (None).
    let mut blocked: BTreeMap<&str, Vec<(&str, Option<GlobSet>)>> = BTreeMap::new();
    // Reserve both halves before ordinary groups can claim either mode.
    // Keep declaration order within each class and return claims in the
    // original order, which the caller uses to associate them with names.
    let mut order = groups.iter().enumerate().collect_vec();
    order.sort_by_key(|(_, (_, group))| !group.same_version);
    let mut result = (0..groups.len()).map(|_| Claims::default()).collect_vec();
    for (index, (name, group)) in order {
        let mut claims = Claims::default();
        let mut errors = vec![];
        for (key, unused) in [
            ("exclude_packages", group.exclude_packages.is_empty()),
            ("allowed_versions", group.allowed_versions.is_empty()),
        ] {
            if !unused && group.providers.is_empty() {
                errors.push(format!(
                    "[upgrade_prs.groups.{name}] {key} applies to packages, and this group takes none"
                ));
            }
        }
        if group.same_version
            && (group.tools.len() != 1
                || group.providers.len() != 1
                || group
                    .providers
                    .get("cargo")
                    .is_none_or(|names| names.len() != 1)
                || group
                    .tools
                    .iter()
                    .chain(group.providers.values().flatten())
                    .any(|name| name.contains(['*', '?', '[', '{']))
                || group.breaking != Breaking::Together)
        {
            errors.push(format!("[upgrade_prs.groups.{name}] same_version needs one literal tool, one literal cargo package and breaking = \"together\""));
        }
        if group.same_version {
            for (other, pair) in groups {
                if other == name || !pair.same_version {
                    continue;
                }
                let shared_tool = group.tools.iter().any(|tool| pair.tools.contains(tool));
                let shared_crate = group
                    .providers
                    .get("cargo")
                    .zip(pair.providers.get("cargo"))
                    .is_some_and(|(a, b)| a.iter().any(|package| b.contains(package)));
                if shared_tool || shared_crate {
                    errors.push(format!("[upgrade_prs.groups.{name}] same_version cannot share a tool or Cargo crate with group {other} in this directory"));
                }
            }
        }
        if group.include_task_tools && group.tools.is_empty() {
            errors.push(format!(
                "[upgrade_prs.groups.{name}] include_task_tools applies to tools, and this group takes none"
            ));
        }
        if !group.exclude_paths.is_empty()
            && !group
                .providers
                .keys()
                .any(|provider| deps_upgrade::group::excludes_paths(provider))
        {
            errors.push(format!(
                "[upgrade_prs.groups.{name}] exclude_paths applies only to {}, which this group does not take",
                deps_upgrade::group::excluding_paths()
            ));
        }
        if !group.age_exclude.is_empty()
            && !group.providers.is_empty()
            && !group
                .providers
                .keys()
                .any(|provider| deps_upgrade::group::exempts_packages(provider))
        {
            errors.push(format!(
                "[upgrade_prs.groups.{name}] age_exclude does not apply to {}, whose packages all have the group's minimum_release_age",
                group.providers.keys().join(" and ")
            ));
        }
        for provider in group.providers.keys() {
            // A planner matches excluded names itself.
            let excluded: &[String] = if deps_upgrade::group::is_planner(provider) {
                &[]
            } else {
                &group.exclude_packages
            };
            if let Err(err) = Limits::new(provider, excluded, &group.allowed_versions) {
                errors.push(format!("[upgrade_prs.groups.{name}] {err:#}"));
            }
        }
        // Packages must also come from one of these repositories.
        let mut sources = None;
        if !group.source_urls.is_empty() {
            if let Some(provider) = group.providers.keys().find(|p| p.as_str() != "cargo") {
                errors.push(format!(
                    "[upgrade_prs.groups.{name}] source_urls applies only to cargo, and this group also takes {provider}"
                ));
            } else if group.providers.is_empty() {
                errors.push(format!(
                    "[upgrade_prs.groups.{name}] source_urls applies only to cargo, and this group takes no cargo packages"
                ));
            }
            match source_globs(name, &group.source_urls) {
                Ok(set) => sources = Some(set),
                Err(err) => errors.push(format!("{err:#}")),
            }
        }
        if !group.tools.is_empty() {
            let include = globs(name, "tools", &group.tools);
            let exclude = globs(name, "exclude_tools", &group.exclude_tools);
            match (include, exclude) {
                (Ok(include), Ok(exclude)) => {
                    let moves = usize::from(group.bump || group.pin);
                    let matches =
                        |tool: &&String| include.is_match(tool) && !exclude.is_match(tool);
                    for tool in universe.tools.iter().filter(matches) {
                        if taken_tools[moves].insert(tool) {
                            if group.same_version {
                                taken_tools[1 - moves].insert(tool);
                            }
                            claims.tools.push(tool.clone());
                        }
                    }
                    for tool in universe.task_tools.iter().filter(matches) {
                        if group.include_task_tools && taken_task_tools[moves].insert(tool) {
                            if group.same_version {
                                taken_task_tools[1 - moves].insert(tool);
                            }
                            claims.task_tools.push(tool.clone());
                        }
                    }
                }
                (Err(err), _) | (_, Err(err)) => errors.push(format!("{err:#}")),
            }
        }
        for (provider, patterns) in &group.providers {
            let blockers = blocked
                .get(provider.as_str())
                .map_or(&[][..], Vec::as_slice);
            if let Some((earlier, _)) = blockers.iter().find(|(_, set)| set.is_none()) {
                errors.push(format!(
                    "group {earlier} failed before it could tell which {provider} packages are its own, so no later group takes any"
                ));
                continue;
            }
            let reserved = |name: &str| {
                blockers
                    .iter()
                    .any(|(_, set)| set.as_ref().is_some_and(|set| set.is_match(name)))
            };
            let set = globs(name, provider, patterns);
            let failure = universe
                .failure(provider, &group.exclude_paths, group.bump)
                .or_else(|| {
                    (!group.source_urls.is_empty())
                        .then(|| universe.sources_failed.get(provider))
                        .flatten()
                });
            if let Some(err) = failure {
                errors.push(format!("listing the {provider} packages failed: {err}"));
                // What it matches without a bump is a later group's no more;
                // without that listing, nothing its selector could match is.
                match (set, universe.names(provider, &group.exclude_paths, false)) {
                    (Ok(set), Some(names)) => taken
                        .entry(provider.as_str())
                        .or_default()
                        .extend(names.iter().filter(|n| set.is_match(n.as_str())).cloned()),
                    (Ok(set), None) => {
                        blocked
                            .entry(provider.as_str())
                            .or_default()
                            .push((name, Some(set)));
                    }
                    (Err(_), _) => {
                        blocked
                            .entry(provider.as_str())
                            .or_default()
                            .push((name, None));
                    }
                }
                continue;
            }
            let set = match set {
                Ok(set) => set,
                Err(err) => {
                    errors.push(format!("{err:#}"));
                    blocked
                        .entry(provider.as_str())
                        .or_default()
                        .push((name, None));
                    continue;
                }
            };
            match universe.names(provider, &group.exclude_paths, group.bump) {
                Some(names) => {
                    let earlier = taken.entry(provider.as_str()).or_default();
                    let untouched = earlier.is_empty() && blockers.is_empty();
                    // A group whose source_urls do not parse fails, and
                    // still takes what its other globs match.
                    let from_source = |name: &str| match &sources {
                        None => true,
                        Some(sources) => universe
                            .sources
                            .get(provider)
                            .and_then(|urls| urls.get(name))
                            // A name locked from more than one repository is
                            // taken only when each of them matches, and a copy
                            // that names none ("") matches no glob, not even *.
                            .is_some_and(|urls| {
                                urls.iter()
                                    .all(|url| !url.is_empty() && sources.is_match(url))
                            }),
                    };
                    let mut matched = names
                        .iter()
                        .filter(|name| {
                            set.is_match(name.as_str())
                                && from_source(name)
                                && !earlier.contains(*name)
                                && !reserved(name)
                        })
                        .cloned()
                        .collect_vec();
                    earlier.extend(matched.iter().cloned());
                    let whole = untouched && matched.len() == names.len();
                    if !deps_upgrade::group::is_planner(provider)
                        && let Ok(excluded) =
                            Limits::new(provider, &group.exclude_packages, &IndexMap::new())
                    {
                        let own = withheld.entry(provider.as_str()).or_default();
                        if !own.is_empty() {
                            claims.withheld.insert(provider.clone(), own.clone());
                        }
                        // A later group does not get them either, nor those
                        // this one could not have taken: the ones a bump has
                        // nothing for, and those only other packages require.
                        let left_out = |name: &String| {
                            set.is_match(name.as_str())
                                && excluded.excludes(name)
                                && from_source(name)
                                && !reserved(name)
                        };
                        let own_before = own.len();
                        own.extend(matched.extract_if(.., |name| excluded.excludes(name)));
                        let all = universe.providers.get(provider).and_then(Option::as_ref);
                        for name in all.into_iter().flatten() {
                            if left_out(name) && earlier.insert(name.clone()) {
                                own.push(name.clone());
                            }
                        }
                        for name in universe.locked.get(provider).into_iter().flatten() {
                            if left_out(name) && !earlier.contains(name) && !own.contains(name) {
                                own.push(name.clone());
                            }
                        }
                        own[own_before..].sort();
                    }
                    if matched.is_empty() {
                        continue;
                    }
                    // A group that picks packages by repository names them:
                    // updating the provider whole would also move crates the
                    // listing leaves out, such as git dependencies.
                    let selection = if whole && group.source_urls.is_empty() {
                        Selection::All
                    } else {
                        Selection::Only(matched)
                    };
                    claims.providers.insert(provider.clone(), selection);
                }
                None => {
                    if let Some((earlier, _)) = blockers.first() {
                        errors.push(format!(
                            "group {earlier} failed before it could tell which {provider} packages are its own, so no later group takes any"
                        ));
                        continue;
                    }
                    if !patterns.iter().any(|p| p == "*") {
                        errors.push(format!(
                            "[upgrade_prs.groups.{name}] {provider}: this provider has no package names to match here, so a group takes it whole with [\"*\"]"
                        ));
                        continue;
                    }
                    if taken_whole.insert(provider.as_str()) {
                        claims.providers.insert(provider.clone(), Selection::All);
                    }
                }
            }
        }
        if !errors.is_empty() {
            claims.error = Some(errors.join("; "));
        }
        result[index] = claims;
    }
    for ((_, group), claims) in groups.iter().zip(&mut result) {
        if (group.bump || group.pin) && !group.same_version {
            let shared = |tools: &[String], taken: &BTreeSet<&String>| {
                let tools = tools.iter().filter(|tool| taken.contains(tool));
                tools.cloned().collect()
            };
            claims.requirement_only = shared(&claims.tools, &taken_tools[0]);
            claims.task_requirement_only = shared(&claims.task_tools, &taken_task_tools[0]);
        }
    }
    result
}

/// `name` as a part of a branch name: anything but letters, digits, `.`,
/// `_` and `-` becomes `-`, as `@types/node` becomes `types-node`, and what
/// git does not take in a branch name goes.
fn branch_part(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut part = replaced
        .split('-')
        .filter(|part| !part.is_empty())
        .join("-");
    while part.contains("..") {
        part = part.replace("..", ".");
    }
    let mut part = part.trim_matches(['.', '-']).to_string();
    if let Some(stem) = part.strip_suffix(".lock") {
        part = format!("{stem}-lock");
    }
    part
}

/// `name` as a part of a branch name that no other name makes: a name that
/// `branch_part` has to change, or that already ends the way such a part
/// does, also gets a short hash of itself.
fn branch_key(name: &str) -> String {
    let part = branch_part(name);
    // A hash alone is what a name `branch_part` empties becomes.
    let bytes = name.as_bytes();
    let looks_hashed = bytes.len() >= 8
        && (bytes.len() == 8 || bytes[bytes.len() - 9] == b'-')
        && bytes[bytes.len() - 8..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b));
    if part == name && !looks_hashed {
        return part;
    }
    let hash = &mise_util::hash::hash_sha256_to_str(name)[..8];
    if part.is_empty() {
        hash.to_string()
    } else {
        format!("{part}-{hash}")
    }
}

/// The name of the group that updates `provider`: its own where a group can
/// have it, and otherwise one no other provider makes.
fn group_name(provider: &str, taken: &IndexMap<String, UpgradePrGroup>) -> String {
    let name = branch_key(provider);
    // A group's name has a single separator between its parts.
    let single = !name
        .as_bytes()
        .windows(2)
        .any(|pair| pair.iter().all(|b| matches!(b, b'.' | b'_' | b'-')))
        && !name.starts_with('_')
        && !name.ends_with('_');
    // Branches that differ only in case are one file on some systems.
    if single && !taken.keys().any(|other| other.eq_ignore_ascii_case(&name)) {
        return name;
    }
    let hash = &mise_util::hash::hash_sha256_to_str(provider)[..8];
    provider
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .chain([hash])
        .join("-")
}

/// The updates of `packages` that plan ahead, as a group's commit names
/// them, and whether each is breaking.
fn update_ids(packages: &[Package]) -> Vec<(String, bool)> {
    packages
        .iter()
        .filter_map(|package| {
            let id = super::upgrade_pr::update_id(
                &package.provider,
                package.path.as_deref(),
                &package.name,
                package.from.as_deref(),
                package.to.as_deref()?,
            );
            Some((id, package.breaking))
        })
        .collect()
}

/// The branch of a group's breaking update of `provider`'s `package`. It
/// depends on nothing but the two names, so it stays the same from run to run.
fn split_branch(branch: &str, provider: &str, package: &str) -> String {
    let mut key = branch_key(provider);
    if key == SECURITY || key == BREAKING {
        // The group's branches for advisories and for all its breaking updates are
        // named these, and git takes no branch below another.
        key = format!(
            "{key}-{}",
            &mise_util::hash::hash_sha256_to_str(provider)[..8]
        );
    }
    format!("{branch}--{key}/{}", branch_key(package))
}

/// What follows a group's branch, and `--`, in the one for its advisories.
const SECURITY: &str = "security";

/// What follows a group's branch, and `--`, in the one its breaking updates share.
const BREAKING: &str = "breaking";

/// The branch of `group_branch`'s updates for advisories.
fn security_branch(group_branch: &str) -> String {
    format!("{group_branch}--{SECURITY}")
}

/// Whether `branch`, one of the group whose own is `group_branch`, is for
/// advisories.
fn is_security_branch(group_branch: &str, branch: &str) -> bool {
    branch
        .strip_prefix(&security_branch(group_branch))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with("--"))
}

/// Whether git takes `name` as a branch name, by the rules of
/// `git check-ref-format --branch`.
pub(super) fn valid_branch(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.ends_with('.')
        && name != "@"
        && !name.contains("..")
        && !name.contains("@{")
        && !name.chars().any(|c| {
            c.is_ascii_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

/// A group's own branch.
fn group_branch(config: &UpgradePrsConfig, name: &str) -> String {
    format!("{}{name}", config.branch_prefix())
}

/// A group's planned packages, split by whether they get a pull request of
/// their own.
#[derive(Debug, Default)]
struct Split {
    /// The breaking updates, by the branch each goes to, as (provider, package).
    separate: IndexMap<String, Vec<(String, String)>>,
    /// The packages that stay in the group's own pull request, by provider.
    together: IndexMap<String, Vec<String>>,
}

/// Splits a group's planned `packages` by `breaking`.
fn split_breaking(branch: &str, breaking: Breaking, packages: &[Package]) -> Split {
    let mut split = Split::default();
    for package in packages {
        let pair = (package.provider.clone(), package.name.clone());
        if breaking != Breaking::Together && package.breaking {
            let key = match breaking {
                Breaking::Grouped => format!("{branch}--{BREAKING}"),
                _ => split_branch(branch, &pair.0, &pair.1),
            };
            let entry = split.separate.entry(key).or_default();
            if !entry.contains(&pair) {
                entry.push(pair);
            }
        } else {
            let names = split.together.entry(package.provider.clone()).or_default();
            if !names.contains(&package.name) {
                names.push(package.name.clone());
            }
        }
    }
    // A package with a breaking update somewhere moves as a whole.
    let separate = &split.separate;
    for (provider, names) in &mut split.together {
        names.retain(|name| {
            !separate
                .values()
                .flatten()
                .any(|(p, breaking)| p == provider && breaking == name)
        });
    }
    split
}

/// One pull request: a group's, or one for its breaking updates.
struct Job {
    branch: String,
    title: Option<String>,
    /// Whether it is one of the group's breaking updates.
    breaking: bool,
    tools: Vec<String>,
    /// The tools it upgrades only when it changes their requirement.
    requirement_only: Vec<String>,
    /// The same for the tools of tasks.
    task_tools: Vec<String>,
    task_requirement_only: Vec<String>,
    /// Whether it also moves the project's `[skills]`.
    skills: bool,
    packages: Vec<Package>,
    upgrades: deps_upgrade::Upgrades,
}

/// A planned pull request, as `--dry-run` shows it.
#[derive(Debug, Serialize, Deserialize)]
struct Report {
    group: String,
    branch: String,
    dir: String,
    tools: Vec<String>,
    /// The tools of tasks that it takes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    task_tools: Vec<String>,
    /// Whether it also moves the project's `[skills]` that have an update.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    skills: bool,
    packages: Vec<Package>,
    /// The `bump_when` that is false, so the group does not bump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bump_waits_for: Option<String>,
    /// The group's settings, with the ones `[upgrade_prs]` sets for every group.
    settings: UpgradePrGroup,
    /// The shared file that `extends` names, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shared: Option<SharedSource>,
}

/// `group` as it applies: each setting it leaves to the top of the table is
/// filled in from there.
fn effective(config: &UpgradePrsConfig, group: &UpgradePrGroup) -> UpgradePrGroup {
    let age = group.minimum_release_age.clone();
    UpgradePrGroup {
        minimum_release_age: age.or_else(|| config.minimum_release_age.clone()),
        commit_message: Some(config.commit_message(group).to_string()),
        schedule: Some(config.schedule(group).clone()),
        security: Some(config.security(group)),
        automerge: Some(config.automerge(group)),
        automerge_breaking: Some(config.automerge_breaking(group)),
        ..group.clone()
    }
}

/// What every group at this directory shares.
struct Context<'a> {
    args: &'a Args,
    config: &'a UpgradePrsConfig,
    dir: String,
    /// Every tool the config here resolves, which a group that does not take
    /// one leaves out.
    all_tools: Vec<String>,
    /// The group that also moves the project's `[skills]`, if it has any: the
    /// first to take a tool, or else the first that would take one.
    skills_group: Option<String>,
    /// The only skills that group moves, or all without any.
    skill_names: Vec<String>,
    /// With `--pr-rebase`, the pull request to redo: its branch is the only
    /// one this run updates.
    rebase: Option<&'a super::upgrade_pr::RebaseRequest>,
    /// With `--pr-conflicts`, the branches whose pull requests have merge
    /// conflicts, and those pull requests' numbers: the only ones this run
    /// updates.
    conflicting: Option<BTreeMap<String, u64>>,
    /// Set once the pull request to redo is published.
    rebased: std::rc::Rc<std::cell::Cell<bool>>,
    /// The actions any group here excludes, which no group here updates.
    excluded_actions: Vec<String>,
    /// Only groups in this directory share the provider's Cargo.lock.
    paired_crates: BTreeSet<String>,
    /// Whether the groups are mise's own, which leave actions and images that
    /// name a tag on a tag: pinning them is for the project to choose.
    built_in: bool,
    shared: Option<&'a SharedSource>,
    /// The groups whose `verify` may only name a task.
    shared_verify: &'a BTreeSet<String>,
    /// Whether to look for what the dashboard lists. A run for some of the
    /// open pull requests leaves the rest of a group out.
    watch: bool,
    /// Whether the group that runs now takes only packages with an advisory.
    security: bool,
    /// The groups that take only those in this run.
    only_security: &'a BTreeSet<String>,
    /// What the groups that did found.
    found: RefCell<Vulnerable>,
    /// The `bump_when` that is false, by group.
    bump_waits: &'a BTreeMap<String, String>,
    /// Why the group that runs now leaves some tools or packages out, whose
    /// updates could not be looked up. It fails, with the others updated.
    unchecked: RefCell<Vec<String>>,
}

/// The packages with an advisory that the groups of a run found, by provider and
/// name.
#[derive(Default)]
struct Vulnerable {
    /// The release that fixes each, for the ones that have one.
    fixes: BTreeMap<(String, String), String>,
    /// The ones a group has an update for.
    taken: BTreeSet<(String, String)>,
    /// Why a group left one out.
    limited: BTreeMap<(String, String), &'static str>,
}

impl Vulnerable {
    fn add(&mut self, provider: &str, found: &deps_upgrade::group::Security) {
        let key = |name: &String| (provider.to_string(), name.clone());
        for (name, fix) in &found.vulnerable {
            if let Some(fix) = fix {
                self.fixes.insert(key(name), fix.clone());
            }
        }
        self.taken.extend(found.taken.iter().map(key));
        let limited = found.limited.iter().map(|(name, why)| (key(name), *why));
        self.limited.extend(limited);
    }

    /// Warns about the fixes no group takes. Another group could, unless `all`
    /// ran.
    fn report(&self, all: bool) {
        for (package, fix) in &self.fixes {
            if self.taken.contains(package) {
                continue;
            }
            let (provider, name) = package;
            match self.limited.get(package) {
                Some(why) => warn!(
                    "{name} ({provider}) has an advisory that {fix} fixes, but it is held back: {why}"
                ),
                None if all => warn!(
                    "{name} ({provider}) has an advisory that {fix} fixes, but no group takes it"
                ),
                None => {}
            }
        }
    }
}

impl Context<'_> {
    /// Whether to run the group `name` for its advisories, or its regular updates,
    /// or both.
    fn kinds(&self, name: &str) -> BTreeSet<bool> {
        let Some(conflicting) = &self.conflicting else {
            return [self.only_security.contains(name)].into();
        };
        let branches = conflicting.keys();
        let ours = branches.filter(|branch| is_branch_of(self.config, name, branch));
        let group = group_branch(self.config, name);
        ours.map(|branch| is_security_branch(&group, branch))
            .collect()
    }

    /// Whether this run may update `branch`: a rebase updates its own pull
    /// request and no other, and `--pr-conflicts` those with conflicts.
    fn wants(&self, branch: &str) -> bool {
        self.rebase.is_none_or(|rebase| rebase.branch == branch)
            && self
                .conflicting
                .as_ref()
                .is_none_or(|branches| branches.contains_key(branch))
    }
}

/// Turns off the bump of each group whose `bump_when` does not hold in `dir`, for
/// the groups that run there. Returns the conditions that are false and the ones
/// that say nothing, by group.
fn apply_conditions<'a>(
    dir: &Path,
    groups: impl Iterator<Item = (&'a String, &'a mut UpgradePrGroup)>,
) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let mut waiting = BTreeMap::new();
    let mut errors = BTreeMap::new();
    let mut facts = None;
    for (name, group) in groups {
        let Some(condition) = group.bump_when.clone() else {
            continue;
        };
        if !group.bump && !group.pin {
            errors.insert(
                name.clone(),
                format!(
                    "[upgrade_prs.groups.{name}] bump_when says when to bump, and this group sets neither bump nor pin"
                ),
            );
            continue;
        }
        let facts = facts
            .get_or_insert_with(|| condition::Facts::read(dir).map_err(|err| format!("{err:#}")));
        let holds = match facts {
            Ok(facts) => condition::holds(&condition, facts).map_err(|err| format!("{err:#}")),
            Err(err) => Err(err.clone()),
        };
        match holds {
            Ok(true) => {}
            Ok(false) => {
                group.bump = false;
                group.pin = false;
                waiting.insert(name.clone(), condition);
            }
            Err(err) => {
                errors.insert(
                    name.clone(),
                    format!("[upgrade_prs.groups.{name}] bump_when {condition:?}: {err}"),
                );
            }
        }
    }
    (waiting, errors)
}

fn paired_crates(here: &[(&str, &UpgradePrGroup)]) -> BTreeSet<String> {
    here.iter()
        .filter(|(_, group)| group.same_version)
        .filter_map(|(_, group)| group.providers.get("cargo"))
        .flatten()
        .cloned()
        .collect()
}

/// The actions and reusable workflows that a group taking github-actions
/// excludes. arbitre stops at a reference it cannot verify, such as one
/// pinned to a commit no release tag names, so they are left out wherever
/// actions are listed or planned: an exclusion is how a project gets past one.
fn excluded_actions(groups: &[(&str, &UpgradePrGroup)]) -> Vec<String> {
    groups
        .iter()
        .filter(|(_, group)| group.providers.contains_key("github-actions"))
        .flat_map(|(_, group)| &group.exclude_packages)
        .unique()
        .cloned()
        .collect()
}

/// Runs `mise upgrade --pr` once per group of `declared`. `request` is the
/// checked `--pr-rebase`, unticked however the run ends, but never by a run in
/// a group's `dir`: it checked later than the run that started it, so its box
/// can be a request made since.
pub(super) async fn run(
    args: Args,
    mut declared: Declared,
    mut request: Option<super::upgrade_pr::RebaseRequest>,
) -> Result<()> {
    Settings::get().ensure_experimental(mise_config::experimental::UPGRADE_PRS.what)?;
    if args.rebase_report.is_some()
        && let Some(request) = &mut request
    {
        request.answer(std::mem::take(&mut declared.rebase_boxes));
    }
    // Set once the request is finished: by this run, or by one in a group's dir
    // that reports it published it, even if it failed afterwards. Otherwise
    // unticking is up to this run.
    let delegated = std::cell::Cell::new(false);
    // Set once the requested pull request is published, even if the run
    // fails afterwards.
    let rebased = std::rc::Rc::new(std::cell::Cell::new(false));
    let report = args.rebase_report.clone();
    let result = run_groups(args, declared, request.as_ref(), &delegated, &rebased).await;
    finish(request.as_ref(), &delegated, &rebased, report.as_deref()).await;
    result
}

/// The keys that narrow what a group takes of its providers, each an error in a
/// group that takes nothing it applies to.
const FILTERS: [&str; 5] = [
    "age_exclude",
    "allowed_versions",
    "exclude_packages",
    "exclude_paths",
    "source_urls",
];

/// Clears those of `filters` that apply to nothing `group` still takes, after it
/// lost the providers a project lacks. A limit on packages stays while there is
/// any provider: one that cannot keep it has to fail the group, not to update
/// what the shared file holds back.
fn clear_unused(group: &mut UpgradePrGroup, filters: &[String]) {
    let takes = |applies: fn(&str) -> bool| group.providers.keys().any(|name| applies(name));
    let any = takes(|_| true);
    let paths = takes(deps_upgrade::group::excludes_paths);
    let cargo = takes(|provider| provider == "cargo");
    let exempts = takes(deps_upgrade::group::exempts_packages);
    for key in filters {
        match key.as_str() {
            "age_exclude" if !exempts => group.age_exclude.clear(),
            "allowed_versions" if !any => group.allowed_versions.clear(),
            "exclude_packages" if !any => group.exclude_packages.clear(),
            "exclude_paths" if !paths => group.exclude_paths.clear(),
            "source_urls" if !cargo => group.source_urls.clear(),
            _ => {}
        }
    }
}

/// Leaves only what can have advisories to look up in `group`. Listing anything else
/// could fail.
fn only_advisories(group: &mut UpgradePrGroup) {
    if !group.same_version {
        group.tools.clear();
        group.include_task_tools = false;
    }
    group
        .providers
        .retain(|provider, _| deps_upgrade::group::has_advisories(provider));
    clear_unused(group, &FILTERS.map(String::from));
}

/// Finishes `request` unless that is already `done`, by this run or one in the
/// group's dir. A run in a group's dir has a `report` to write, and only says
/// whether it published: the box is for the run that started it to untick.
async fn finish(
    request: Option<&super::upgrade_pr::RebaseRequest>,
    done: &std::cell::Cell<bool>,
    rebased: &std::cell::Cell<bool>,
    report: Option<&Path>,
) {
    let Some(request) = request.filter(|_| !done.get()) else {
        return;
    };
    done.set(true);
    let Some(report) = report else {
        return request.finish(rebased.get()).await;
    };
    if rebased.get()
        && let Err(err) = std::fs::write(report, "published")
    {
        warn!("could not tell the parent run the rebase was published: {err}");
    }
}

/// Runs the selected groups.
async fn run_groups(
    mut args: Args,
    mut declared: Declared,
    request: Option<&super::upgrade_pr::RebaseRequest>,
    delegated: &std::cell::Cell<bool>,
    rebased: &std::rc::Rc<std::cell::Cell<bool>>,
) -> Result<()> {
    if let Some(request) = request {
        args.base = Some(request.base.clone());
    }
    // Planning runs programs the project picks, such as arbitre, in a dry
    // run too, and those must not read the token from this process.
    #[cfg(target_os = "linux")]
    mise_util::sandbox::hide_environment_from_children()?;
    Box::pin(declared.leave_out_here()).await?;
    // Found before anything here runs a program of the project's, which could
    // change the checkout's remote or branch.
    let dashboard = (declared.dashboard()
        && !args.dry_run
        && !declared.inherited
        && declared.status_report.is_none())
    .then(|| dashboard::Target::find(args.base.as_deref()));
    let Declared {
        root,
        mut config,
        built_in,
        default_age,
        declares_groups,
        shared,
        shared_verify,
        shared_filters,
        shared_providers,
        left_out,
        status_report,
        rebase_boxes: _,
        only_security: inherits_security,
        inherited,
    } = declared
        // A rebase goes by the branch, so it can be for any group.
        .or_built_in(if request.is_some() { &[] } else { &args.groups })
        .await?;
    let name_pattern = regex::Regex::new(GROUP_NAME_PATTERN)?;
    for name in config.groups.keys() {
        if !name_pattern.is_match(name) {
            bail!(
                "[upgrade_prs.groups.{name}]: a group name is part of its branch name, so it may only use letters and digits, with a single ., _ or - between them"
            );
        }
        let branch = group_branch(&config, name);
        if !valid_branch(&branch) {
            bail!(
                "[upgrade_prs.groups.{name}]: {branch:?} is not a branch name git takes; rename the group or change upgrade_prs.branch_prefix"
            );
        }
    }
    if config.groups.is_empty() {
        info!("no [upgrade_prs] group has anything to update in this project");
    }
    let mut selected = match request {
        // As with --group, one that is left out has nothing to update.
        Some(request) => match left_out_group(&config, &left_out, &request.branch) {
            Some(name) => {
                warn!(
                    "{} was not rebased: the {name} group is turned off or has nothing to update in this project. Close its pull request if you no longer want it",
                    request.branch
                );
                vec![]
            }
            None => vec![owning_group(&config, &request.branch)?],
        },
        None => select(config.groups.keys(), &left_out, &args.groups)?,
    };
    // A group that takes only security fixes, because a request is for those, the
    // parent run says so, or its regular updates are not due.
    let only_security = match request {
        Some(request) => {
            let mut groups = config.groups.keys();
            let is_security = groups
                .any(|name| is_security_branch(&group_branch(&config, name), &request.branch));
            is_security.then(|| selected.iter().cloned().collect())
        }
        None if inherits_security => Some(selected.iter().cloned().collect()),
        None if args.conflicts || !args.groups.is_empty() => None,
        None => Some(leave_for_later(&config, &mut selected, today())),
    };
    let only_security: BTreeSet<String> = only_security.unwrap_or_default();
    if !selected.is_empty() && selected.iter().all(|name| only_security.contains(name)) {
        // Nothing else has advisories to look up, and listing it could fail.
        config.groups.values_mut().for_each(only_advisories);
    }
    let mut conflicting = None;
    if args.conflicts {
        let owner = |branch: &str| {
            owning_group(&config, branch)
                .ok()
                .filter(|name| selected.contains(name))
        };
        let branches =
            super::upgrade_pr::conflicting(args.base.as_deref(), |b| owner(b).is_some()).await?;
        let owners = branches
            .keys()
            .filter_map(|b| owner(b))
            .collect::<BTreeSet<_>>();
        selected.retain(|name| owners.contains(name));
        if selected.is_empty() {
            info!("no pull request of these upgrade groups has merge conflicts");
        } else {
            info!(
                "redoing the pull requests with merge conflicts: {}",
                branches.keys().join(", ")
            );
        }
        // As on a day without regular updates, when no regular one is among them.
        let is_security = |branch: &String| {
            owning_group(&config, branch)
                .is_ok_and(|name| is_security_branch(&group_branch(&config, &name), branch))
        };
        if branches.keys().all(is_security) {
            config.groups.values_mut().for_each(only_advisories);
        }
        conflicting = Some(branches);
    }
    // GitHub refuses a push that changes a workflow with the token it gives a
    // workflow, whatever that is allowed. mise's own groups would fail on each
    // run, so they leave workflows out; a group the project wrote says so itself.
    let takes = |config: &UpgradePrsConfig, name: &String, provider: &str| {
        config.groups[name].providers.contains_key(provider)
    };
    let edits_workflows =
        |name: &String| takes(&config, name, "github-actions") || takes(&config, name, "docker");
    if built_in
        && selected.iter().any(edits_workflows)
        && super::upgrade_pr::uses_workflow_token().await
    {
        let why = "the workflow's own GITHUB_TOKEN cannot change workflow files. Generate the workflow again with `mise generate github-action --upgrade-pr --token-secret <SECRET> --write`";
        let actions = selected
            .iter()
            .any(|name| takes(&config, name, "github-actions"));
        // Without the images in workflows, a rebase would drop them from a
        // pull request that another token opened with them.
        if let Some(request) = request
            && (actions || request.changes_workflows().await?)
        {
            bail!("{} was not rebased: {why}", request.branch);
        }
        if actions {
            warn!("GitHub Actions and images in workflows were not updated: {why}");
        } else {
            info!("images in workflows, if there are any, are not updated: {why}");
        }
        selected.retain(|name| !takes(&config, name, "github-actions"));
        for group in config.groups.values_mut() {
            if group.providers.contains_key("docker") {
                group.exclude_paths.push(".github/workflows".into());
            }
        }
    }
    // A selected group's commit_message template that can't render, with or
    // without `breaking`, fails before any group runs, in any directory.
    for name in &selected {
        for breaking in [false, true] {
            Subject {
                template: config.commit_message(&config.groups[name]).to_string(),
                group: name.to_string(),
                breaking,
            }
            .render("Update dependencies")?;
        }
    }
    let root = canonical(&root);
    let cwd = canonical(&std::env::current_dir()?);
    let dir_of =
        |group: &UpgradePrGroup| canonical(&root.join(group.dir.as_deref().unwrap_or(".")));
    // A group in another directory asks there. Every group here is asked, also
    // one that does not run now, since a bump decides what it leaves to others.
    let (bump_waits, bump_errors) = apply_conditions(
        &cwd,
        config
            .groups
            .iter_mut()
            .filter(|(_, group)| dir_of(group) == cwd),
    );
    let here = config
        .groups
        .iter()
        .filter(|(_, group)| dir_of(group) == cwd)
        .map(|(name, group)| (name.as_str(), group))
        .collect_vec();
    let mut ctx = Context {
        args: &args,
        config: &config,
        dir: display_dir(&root, &cwd),
        all_tools: vec![],
        skills_group: None,
        skill_names: vec![],
        rebase: request,
        conflicting,
        rebased: rebased.clone(),
        excluded_actions: excluded_actions(&here),
        paired_crates: paired_crates(&here),
        built_in,
        shared: shared.as_ref(),
        shared_verify: &shared_verify,
        watch: config.dashboard && !args.dry_run && !args.conflicts && request.is_none(),
        security: false,
        only_security: &only_security,
        found: Default::default(),
        unchecked: Default::default(),
        bump_waits: &bump_waits,
    };
    let (claims, security_claims) = if here
        .iter()
        .any(|(name, _)| selected.iter().any(|s| s == name))
    {
        let (universe, all_tools) = universe(&here).await?;
        ctx.all_tools = all_tools;
        let claims = claim(&here, &universe);
        // A pull request for advisories that is redone next to a regular one does
        // not depend on what else its group takes.
        let limited = here.iter().map(|(name, group)| {
            let mut group = (*group).clone();
            only_advisories(&mut group);
            (*name, group)
        });
        let limited = limited.collect_vec();
        let limited = limited.iter().map(|(name, group)| (*name, group));
        let security_claims = claim(&limited.collect_vec(), &universe);
        let skills = crate::skills::project_skill_names(&*Config::get().await?);
        // Groups in several directories see the skills of a config above them,
        // so those go to the project's root, or else to the first directory
        // with a group for tools.
        let tool_dirs = config
            .groups
            .values()
            .filter(|group| !group.tools.is_empty());
        let tool_dirs = tool_dirs.map(dir_of).collect_vec();
        let inherits = match tool_dirs.contains(&root) {
            true => cwd == root,
            false => tool_dirs.first() == Some(&cwd),
        };
        // The skills a directory with such a group declares itself are its own.
        let mine = skills.iter().filter(|(dir, _)| {
            let dir = canonical(dir);
            dir == cwd || (inherits && !tool_dirs.contains(&dir))
        });
        let mine = mine.collect_vec();
        if !mine.is_empty() {
            if mine.len() < skills.len() {
                let names = mine.into_iter().flat_map(|(_, names)| names);
                ctx.skill_names = names.unique().cloned().collect();
            }
            let able = here
                .iter()
                .zip(&claims)
                .filter(|((name, _), claims)| {
                    claims.error.is_none() && !bump_errors.contains_key(*name)
                })
                .collect_vec();
            ctx.skills_group = able
                .iter()
                .find(|(_, claims)| !claims.tools.is_empty())
                .or_else(|| able.iter().find(|((_, group), _)| !group.tools.is_empty()))
                .map(|((name, _), _)| name.to_string());
        }
        let by_name = |claims: Vec<Claims>| {
            let names = here.iter().map(|(name, _)| name.to_string());
            let claims = names.zip(claims).map(|(name, mut claims)| {
                if let Some(err) = bump_errors.get(&name) {
                    let errors = [Some(err.clone()), claims.error.take()];
                    claims.error = Some(errors.into_iter().flatten().join("; "));
                }
                (name, claims)
            });
            claims.collect::<BTreeMap<_, _>>()
        };
        (by_name(claims), by_name(security_claims))
    } else {
        Default::default()
    };

    let mut reports = vec![];
    let mut failed = vec![];
    let mut statuses = BTreeMap::new();
    let mut checks = vec![];
    for name in &selected {
        let group = &config.groups[name];
        let mut status = Status::default();
        let mut asked = vec![];
        let dir = dir_of(group);
        // Fixes alone say nothing about what else waits.
        let fixes_only = only_security.contains(name);
        let watch = ctx.watch && !fixes_only;
        let result = if dir == cwd {
            if watch {
                dashboard::collect_held();
            }
            if let Some(condition) = bump_waits.get(name) {
                info!(
                    "upgrade group {name} stays within its requirements: bump_when is false: {condition}"
                );
                status.bump_when = Some(condition.clone());
            }
            let mut result = Ok(vec![]);
            // The pull requests with conflicts can be of both kinds.
            for security in ctx.kinds(name) {
                ctx.security = security;
                let claims = match security {
                    true => &security_claims[name.as_str()],
                    false => &claims[name.as_str()],
                };
                let one = match &claims.error {
                    Some(err) => Err(err!("{err}")),
                    None => run_group(&ctx, name, group, claims, &mut status, &mut asked).await,
                };
                result = match (result, one) {
                    (Ok(all), Ok(one)) => Ok(all.into_iter().chain(one).collect()),
                    (Err(err), Ok(_)) | (Ok(_), Err(err)) => Err(err),
                    (Err(first), Err(err)) => Err(err!("{first:#}; {err:#}")),
                };
            }
            status.wait(dashboard::take_held());
            result
        } else if inherited {
            // The parent started this run in the group's directory.
            Err(err!(
                "this run was started for {} in {}, which is not {}",
                name,
                cwd.display(),
                dir.display()
            ))
        } else {
            run_child(
                &args,
                Declared {
                    root: root.clone(),
                    config: config.clone(),
                    built_in,
                    default_age,
                    declares_groups,
                    shared: shared.clone(),
                    shared_verify: shared_verify.clone(),
                    shared_filters: shared_filters.clone(),
                    shared_providers: shared_providers.clone(),
                    left_out: left_out.clone(),
                    status_report: None,
                    rebase_boxes: request.map_or_else(Vec::new, |request| request.boxes().to_vec()),
                    only_security: fixes_only,
                    inherited: true,
                },
                name,
                &dir,
                delegated,
                watch.then_some(&mut status),
            )
        };
        let unchecked = ctx.unchecked.take();
        status.failed = result.is_err() || !unchecked.is_empty();
        // The dashboard keeps what the last regular run found.
        if !fixes_only {
            statuses.insert(name.clone(), status);
            checks.push((name, asked));
        }
        match result {
            // A dry run shows each group as it is planned, as a group in
            // another directory does.
            Ok(planned) if !args.json => {
                for report in &planned {
                    print_report(report)?;
                }
            }
            Ok(planned) => reports.extend(planned),
            Err(err) => {
                error!("upgrade group {name}: {err:#}");
                failed.push(name.clone());
            }
        }
        if !unchecked.is_empty() {
            error!("upgrade group {name}: {}", unchecked.join("; "));
            if !failed.contains(name) {
                failed.push(name.clone());
            }
        }
    }
    if !only_security.is_empty() && request.is_none() {
        // A group that ran its regular updates did not say what it takes.
        let ran = config.groups.len() == only_security.len() && !inherited;
        ctx.found.borrow().report(ran && failed.is_empty());
    }
    if args.json {
        miseprintln!("{}", serde_json::to_string_pretty(&reports)?);
    }
    if status_report.is_some() || dashboard.is_some() {
        // First, so that nothing about the dashboard can leave the box ticked.
        finish(request, delegated, rebased, args.rebase_report.as_deref()).await;
    }
    // After every group, so that no pull request waits for what only the
    // dashboard shows, or follows a plan that is not its own.
    for (name, asked) in checks {
        let Some(status) = statuses.get_mut(name) else {
            continue;
        };
        for (req, planned) in asked {
            let provider = req.provider.clone();
            match waiting(req, &planned).await {
                Some(waiting) => status.wait(waiting),
                None => {
                    status.unchecked.insert(provider);
                }
            }
        }
    }
    if let Some(report) = &status_report {
        // This run is for one group, which has nothing to say when it is left
        // out here.
        let status = statuses.into_values().next().unwrap_or_default();
        if let Err(err) = std::fs::write(report, serde_json::to_string(&status)?) {
            warn!("could not tell the parent run what the dashboard lists: {err}");
        }
    } else if let Some(target) = dashboard {
        if !ctx.watch {
            statuses.clear();
        }
        let groups = config.groups.keys().cloned().collect_vec();
        let owner = |branch: &str| owning_group(&config, branch).ok();
        Box::pin(dashboard::publish(target, &groups, owner, statuses)).await;
    }
    if !failed.is_empty() {
        bail!(
            "{} of {} upgrade groups failed: {}",
            failed.len(),
            selected.len(),
            failed.join(", ")
        );
    }
    Ok(())
}

/// Today, in UTC, as the cron of a workflow counts.
fn today() -> ScheduleDay {
    let now = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::UTC);
    let day = now.weekday().to_monday_zero_offset();
    ScheduleDay::WEEK[usize::from(day.unsigned_abs())]
}

/// The groups in `selected` whose regular updates are not due `today`, which take
/// only security fixes. Drops the ones that take none.
fn leave_for_later(
    config: &UpgradePrsConfig,
    selected: &mut Vec<String>,
    today: ScheduleDay,
) -> BTreeSet<String> {
    let (mut fixes, mut skipped) = (BTreeSet::new(), vec![]);
    selected.retain(|name| {
        let group = &config.groups[name];
        if config.schedule(group).includes(today) {
            return true;
        }
        let takes_fixes = config.security(group);
        match takes_fixes {
            true => _ = fixes.insert(name.clone()),
            false => skipped.push(name.clone()),
        }
        takes_fixes
    });
    let today = today.name();
    if !fixes.is_empty() {
        info!(
            "only security fixes, as their schedule leaves out {today}: {}. --group runs a group on any day",
            fixes.iter().join(", ")
        );
    }
    if !skipped.is_empty() {
        info!(
            "not updated, as their schedule leaves out {today}: {}. --group runs a group on any day",
            skipped.join(", ")
        );
    }
    fixes
}

/// The groups whose names match any of `patterns`, in the order they are
/// written; every group without patterns. A pattern can be a comma-separated
/// list of globs, as `--group a,b` and a workflow input are written. One that
/// matches only groups in `left_out` selects nothing.
fn select<'a>(
    names: impl Iterator<Item = &'a String> + Clone,
    left_out: &'a BTreeSet<String>,
    patterns: &[String],
) -> Result<Vec<String>> {
    if patterns.is_empty() {
        return Ok(names.cloned().collect());
    }
    let mut globs = vec![];
    for pattern in patterns {
        let split = split_globs(pattern);
        if split.is_empty() {
            bail!("--group {pattern:?} names no group");
        }
        globs.extend(split);
    }
    let patterns = globs;
    let mut set = GlobSetBuilder::new();
    for pattern in &patterns {
        let glob = Glob::new(pattern).wrap_err_with(|| format!("--group {pattern:?}"))?;
        let one = glob.compile_matcher();
        // Every group there is, also when that is none.
        let matches =
            pattern == "*" || names.clone().chain(left_out).any(|name| one.is_match(name));
        if !matches {
            bail!(
                "--group {pattern:?} matches no group in [upgrade_prs]; the groups are {}",
                names.clone().join(", ")
            );
        }
        set.add(glob);
    }
    let set = set.build()?;
    Ok(names.filter(|name| set.is_match(name)).cloned().collect())
}

/// The globs of a comma-separated list, trimmed. A comma belongs to a glob
/// when the text before it is no glob on its own, as inside braces or a
/// character class (`cargo-{aube,usage}`, `cargo-[a,b]`), so globset's own
/// syntax, escapes included, decides where each glob ends.
pub(crate) fn split_globs(list: &str) -> Vec<String> {
    let mut globs = vec![];
    let mut pending: Option<String> = None;
    for piece in list.split(',') {
        let glob = match pending.take() {
            Some(before) => format!("{before},{piece}"),
            None => piece.to_string(),
        };
        if Glob::new(glob.trim()).is_ok() {
            globs.push(glob);
        } else {
            pending = Some(glob);
        }
    }
    // An unfinished glob stays, for `Glob::new` to report.
    globs.extend(pending);
    globs
        .into_iter()
        .map(|glob| glob.trim().to_string())
        .filter(|glob| !glob.is_empty())
        .collect()
}

/// The group `branch` belongs to: its own branch, or one of its breaking
/// updates' (`<group branch>--...`). No group name has `--` in it, so at most
/// one group matches.
fn owning_group(config: &UpgradePrsConfig, branch: &str) -> Result<String> {
    config
        .groups
        .keys()
        .find(|name| is_branch_of(config, name, branch))
        .cloned()
        .ok_or_else(|| {
            err!(
                "{branch} is the branch of no [upgrade_prs] group; the groups are {}",
                config.groups.keys().join(", ")
            )
        })
}

/// The group in `left_out` that `branch` belongs to, unless it is one of a group
/// that is still here.
fn left_out_group<'a>(
    config: &UpgradePrsConfig,
    left_out: &'a BTreeSet<String>,
    branch: &str,
) -> Option<&'a String> {
    if owning_group(config, branch).is_ok() {
        return None;
    }
    left_out
        .iter()
        .find(|name| is_branch_of(config, name, branch))
}

fn is_branch_of(config: &UpgradePrsConfig, name: &str, branch: &str) -> bool {
    branch
        .strip_prefix(&group_branch(config, name))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with("--"))
}

/// Whether the task that declares `tool` is one of the project in `dir`, rather
/// than of one above it. `dir` has its links resolved.
pub(super) fn is_declared_in(tool: &TaskTool, dir: &Path) -> bool {
    let config = tool.request.source().path();
    config.is_some_and(|path| canonical(&spelled_project(path)) == dir)
}

/// What groups here can take, and every tool the config here resolves.
async fn universe(groups: &[(&str, &UpgradePrGroup)]) -> Result<(Universe, Vec<String>)> {
    let mut universe = Universe::default();
    let mut all_tools = vec![];
    if groups.iter().any(|(_, group)| !group.tools.is_empty()) {
        let config = Config::get().await?;
        let ts = ToolsetBuilder::new()
            .with_scope(ConfigScope::LocalOnly)
            .with_deferred_lazy_resolution_online()
            .build(&config)
            .await?;
        let cwd = canonical(&std::env::current_dir()?);
        let mut tools = IndexSet::new();
        let mut every = IndexSet::new();
        // Requests rather than resolved versions: a tool that did not
        // resolve still belongs to its group, whose upgrade then says why.
        for (ba, tvl) in &ts.versions {
            for request in tvl.os_supported_requests() {
                let name = ba.short.clone();
                // Only the config here: a parent directory's tools belong to
                // the groups that run there.
                let here = request
                    .source()
                    .path()
                    .is_some_and(|path| canonical(&spelled_project(path)) == cwd);
                if here {
                    tools.insert(name.clone());
                }
                every.insert(name);
            }
        }
        universe.tools = tools.into_iter().collect();
        all_tools = every.into_iter().collect();
        if groups.iter().any(|(_, group)| group.include_task_tools) {
            let mut tools = declared_tools::task_tools(&config, ConfigScope::LocalOnly).await?;
            tools.retain(|tool| tool.request.is_os_supported() && is_declared_in(tool, &cwd));
            super::upgrade_pr::keep_in_repository(&mut tools, &crate::git::Git::get_root()?, true);
            universe.task_tools = tools
                .iter()
                .map(|tool| tool.ba().short.clone())
                .unique()
                .collect();
        }
    }
    let excluded = excluded_actions(groups);
    let mut referenced: IndexMap<&str, Vec<&UpgradePrGroup>> = IndexMap::new();
    for (_, group) in groups {
        for provider in group.providers.keys() {
            referenced.entry(provider).or_default().push(group);
        }
    }
    for (provider, uses) in referenced {
        // One group that takes everything needs no names, which for
        // github-actions would take a full preview.
        if uses.len() == 1
            && uses[0].source_urls.is_empty()
            && uses[0].providers[provider].iter().all(|p| p == "*")
        {
            universe.providers.insert(provider.to_string(), None);
            continue;
        }
        if deps_upgrade::group::excludes_paths(provider) {
            // Each `exclude_paths` gets a listing of its own, so a file a
            // group skips is not read for it.
            for paths in uses.iter().map(|group| &group.exclude_paths).unique() {
                let skipped = paths.iter().map(PathBuf::from).collect_vec();
                let key = Universe::key(provider, paths);
                match deps_upgrade::group::package_names(provider, &skipped, &[]).await {
                    Ok(Some(names)) => {
                        universe.excluding.insert(key.clone(), names);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        universe.failed.insert(key, format!("{err:#}"));
                        continue;
                    }
                }
                match deps_upgrade::group::refreshable_names(provider, &skipped).await {
                    Ok(Some(names)) => {
                        universe.refreshable.insert(key, names);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        universe.failed.insert(key, format!("{err:#}"));
                    }
                }
            }
            continue;
        }
        match deps_upgrade::group::package_names(provider, &[], &excluded).await {
            Ok(names) => {
                universe.providers.insert(provider.to_string(), names);
            }
            Err(err) => {
                universe
                    .failed
                    .insert(Universe::key(provider, &[]), format!("{err:#}"));
            }
        }
        if uses.iter().any(|group| !group.exclude_packages.is_empty()) {
            match deps_upgrade::group::every_locked_name(provider).await {
                Ok(Some(names)) => {
                    universe.locked.insert(provider.to_string(), names);
                }
                Ok(None) => {}
                Err(err) => {
                    universe
                        .failed
                        .insert(Universe::key(provider, &[]), format!("{err:#}"));
                }
            }
        }
        if uses.iter().any(|group| !group.source_urls.is_empty()) {
            match deps_upgrade::group::source_urls(provider).await {
                Ok(Some(urls)) => {
                    universe.sources.insert(provider.to_string(), urls);
                }
                Ok(None) => {}
                Err(err) => {
                    universe
                        .sources_failed
                        .insert(provider.to_string(), format!("{err:#}"));
                }
            }
        }
        if uses.iter().any(|group| group.bump) {
            match deps_upgrade::group::bumpable_names(provider).await {
                Ok(Some(names)) => {
                    universe.bumpable.insert(provider.to_string(), names);
                }
                Ok(None) => {}
                Err(err) => {
                    universe
                        .bump_failed
                        .insert(provider.to_string(), format!("{err:#}"));
                }
            }
        }
    }
    Ok((universe, all_tools))
}

/// Plans `group` and opens its pull requests, or only reports them in a dry run.
/// `checks` gets what to ask [`waiting`] once every group had its turn.
async fn run_group(
    ctx: &Context<'_>,
    name: &str,
    group: &UpgradePrGroup,
    claims: &Claims,
    status: &mut Status,
    checks: &mut Vec<(Request, Vec<Package>)>,
) -> Result<Vec<Report>> {
    let regular = group_branch(ctx.config, name);
    let branch = match ctx.security {
        true => security_branch(&regular),
        false => regular.clone(),
    };
    let mut asked = vec![];
    let Planned {
        jobs,
        resolved,
        unverified,
    } = plan_group(ctx, name, group, claims, &branch, &mut asked).await?;
    *checks = asked;
    let mut kept = BTreeSet::new();
    if !unverified.is_empty() {
        // What a group takes from several places can belong together.
        let is_mixed =
            claims.providers.len() > 1 || !claims.tools.is_empty() || !claims.task_tools.is_empty();
        if is_mixed {
            bail!("{}", unverified.iter().join("; "));
        }
        if !ctx.args.dry_run {
            for job in &jobs {
                if has_open_pull(ctx, &job.branch).await? {
                    kept.insert(job.branch.clone());
                }
            }
        }
        ctx.unchecked.borrow_mut().extend(unverified);
    }
    if ctx.args.dry_run {
        // A group whose updates are all breaking ones has no pull request of
        // its own to show; a real run still checks whether its old one landed.
        // Nor has one without a package that has an advisory.
        let several = jobs.len() > 1 || ctx.security;
        return Ok(jobs
            .into_iter()
            .enumerate()
            .filter(|(i, job)| {
                !(*i == 0
                    && several
                    && !job.skills
                    && job.tools.is_empty()
                    && job.task_tools.is_empty()
                    && job.packages.is_empty())
                    && ctx.wants(&job.branch)
            })
            .map(|(_, job)| Report {
                group: name.to_string(),
                branch: job.branch,
                dir: ctx.dir.clone(),
                tools: job.tools,
                task_tools: job.task_tools,
                skills: job.skills,
                packages: job.packages,
                bump_waits_for: ctx.bump_waits.get(name).cloned(),
                settings: effective(ctx.config, group),
                shared: ctx.shared.cloned(),
            })
            .collect());
    }
    let live = jobs
        .iter()
        .map(|job| job.branch.clone())
        .collect::<BTreeSet<_>>();
    // The updates the group's pull requests published in this run, which an
    // unlanded split needs before it closes.
    let mut published = vec![];
    let mut failed = vec![];
    let mut left_alone = false;
    if let Some(rebase) = ctx.rebase.map(|rebase| &rebase.branch)
        && !live.contains(rebase)
        && !super::upgrade_pr::remote_branches(rebase)?.contains(rebase)
    {
        info!("upgrade group {name} has nothing on {rebase} to redo");
    }
    // Without an update for an advisory, there is only an old one to close, which the
    // splits can have taken over: they go first.
    let is_unplanned = |job: &Job| ctx.security && job.packages.is_empty();
    let jobs = jobs.into_iter().filter(|job| ctx.wants(&job.branch));
    let jobs = jobs.filter(|job| !kept.contains(&job.branch));
    for job in jobs.sorted_by_key(is_unplanned) {
        let job_branch = job.branch.clone();
        let unplanned = is_unplanned(&job);
        let kind = Kind {
            unplanned,
            retire: unplanned && failed.is_empty() && !left_alone && !published.is_empty(),
            carries: match unplanned {
                true => published.clone(),
                false => vec![],
            },
            resolved,
            takes_packages: !claims.providers.is_empty(),
        };
        match publish(ctx, name, group, job, kind).await {
            Ok(Outcome::Published(updates)) => published.extend(updates),
            Ok(Outcome::Done) => {}
            Ok(Outcome::TurnedDown(number)) => status.closed.push(number),
            // Its update is on no branch, so nothing it replaces retires.
            Ok(Outcome::LeftAlone) => {
                left_alone = true;
                status.left_alone = true;
                status.skipped = true;
            }
            Err(err) => {
                error!("{job_branch}: {err:#}");
                failed.push(job_branch);
            }
        }
    }
    // A breaking update that has landed, is no longer one, went to another
    // group, or that the group no longer separates leaves a branch this plan
    // does not have. Its pull request closes unless someone else pushed to it,
    // but before it lands, only once the pull requests that now take its
    // update are up to date.
    // One whose update could not be looked up stays as well.
    let retire = failed.is_empty() && !left_alone && ctx.unchecked.borrow().is_empty();
    let prefix = format!("{branch}--");
    for stale in super::upgrade_pr::remote_branches(&prefix)? {
        if live.contains(&stale)
            || !ctx.wants(&stale)
            || is_security_branch(&regular, &stale) != ctx.security
        {
            continue;
        }
        let job = Job {
            branch: stale.clone(),
            title: None,
            breaking: false,
            tools: vec![],
            requirement_only: vec![],
            task_tools: vec![],
            task_requirement_only: vec![],
            skills: false,
            packages: vec![],
            upgrades: Default::default(),
        };
        // Before it lands, a split closes only once another of the group's
        // pull requests published its update in this run: the breaking one,
        // from and to the same versions. One the release age holds back, that
        // went to another group, or that has nothing left to update stays open
        // until it lands, even next to another update of the same package.
        let retire = retire && !published.is_empty();
        let kind = Kind {
            unplanned: true,
            retire,
            carries: published.clone(),
            resolved,
            takes_packages: !claims.providers.is_empty(),
        };
        match publish(ctx, name, group, job, kind).await {
            Ok(Outcome::LeftAlone) => status.left_alone = true,
            Ok(_) => {}
            Err(err) => {
                error!("{stale}: {err:#}");
                failed.push(stale);
            }
        }
    }
    if !failed.is_empty() {
        bail!("could not update {}", failed.join(", "));
    }
    Ok(vec![])
}

/// What [`plan_group`] planned.
struct Planned {
    jobs: Vec<Job>,
    /// For advisories, whether nothing the group takes has one any more.
    resolved: bool,
    /// Why some packages could not be looked up.
    unverified: BTreeSet<String>,
}

/// Whether a pull request of the group is open on `branch`. It can have an update
/// that this run could not look up, so a run without that one leaves it alone.
async fn has_open_pull(ctx: &Context<'_>, branch: &str) -> Result<bool> {
    super::upgrade_pr::is_open(ctx.args.base.as_deref(), branch).await
}

/// `plan` without the updates that one of the group's open regular pull requests
/// has already, unless one for advisories has them too: those stay as they are.
async fn without_carried(
    ctx: &Context<'_>,
    name: &str,
    req: &Request,
    plan: deps_upgrade::group::ProviderPlan,
) -> Result<deps_upgrade::group::ProviderPlan> {
    let Some(found) = plan
        .security
        .as_ref()
        .filter(|found| !found.taken.is_empty())
    else {
        return Ok(plan);
    };
    if ctx.args.dry_run {
        return Ok(plan);
    }
    let group = group_branch(ctx.config, name);
    let wanted = |branch: &str| is_branch_of(ctx.config, name, branch);
    let (base, authors) = (ctx.args.base.as_deref(), &ctx.config.fixup_authors);
    let pulls = match super::upgrade_pr::OpenPulls::read(base, authors, wanted).await {
        Ok(pulls) => pulls,
        // Better the same update twice than a fix nobody sees.
        Err(err) => {
            warn!("could not read the open pull requests of upgrade group {name}: {err:#}");
            return Ok(plan);
        }
    };
    let mut rest = vec![];
    for package in &found.taken {
        // The first regular pull request with the fix, unless one for advisories
        // has it.
        let mut carrier = None;
        for pull in pulls.iter() {
            let is_security = is_security_branch(&group, pull.branch());
            if !is_security && carrier.is_some() {
                continue;
            }
            // One for advisories is redone from the base. A regular one stays as it is,
            // so what counts is what merging it leaves.
            let read = |path: &Path| match is_security {
                true => pull.file(path),
                false => pull.merged(path),
            };
            match found.is_fixed_in(package, read).await {
                Ok(true) if is_security => {
                    carrier = None;
                    break;
                }
                Ok(true) => carrier = Some(pull),
                Ok(false) => {}
                Err(err) => warn!(
                    "could not tell whether {} fixes the advisory for {package}: {err:#}",
                    pull.label()
                ),
            }
        }
        match carrier {
            Some(pull) => info!(
                "{} already moves {package} to a version without the advisory",
                pull.label()
            ),
            None => rest.push(package.clone()),
        }
    }
    if rest.len() == found.taken.len() {
        return Ok(plan);
    }
    let mut req = req.clone();
    req.selection = Selection::Only(rest);
    deps_upgrade::group::plan(&req).await
}

/// The pull requests `group` opens: its own, and one for each breaking
/// update it separates. For the dashboard, `checks` gets what to ask
/// [`waiting`] afterwards.
async fn plan_group(
    ctx: &Context<'_>,
    name: &str,
    group: &UpgradePrGroup,
    claims: &Claims,
    branch: &str,
    checks: &mut Vec<(Request, Vec<Package>)>,
) -> Result<Planned> {
    // A group that separates breaking updates keeps them apart when it
    // applies, too: its own pull request takes no breaking change, and a
    // split only a breaking one.
    let separate = group.breaking != Breaking::Together;
    let request = |provider: &str, selection: Selection, breaking: bool| Request {
        provider: provider.to_string(),
        selection,
        bump: group.bump,
        minimum_release_age: group
            .minimum_release_age
            .clone()
            .or_else(|| ctx.config.minimum_release_age.clone()),
        age_exclude: group.age_exclude.clone(),
        exclude_paths: group.exclude_paths.iter().map(PathBuf::from).collect(),
        exclude_packages: if provider == "github-actions" {
            ctx.excluded_actions.clone()
        } else {
            let earlier = claims.withheld.get(provider).into_iter().flatten();
            let earlier = earlier.map(|name| globset::escape(name));
            group
                .exclude_packages
                .iter()
                .cloned()
                .chain(earlier)
                .collect()
        },
        allowed_versions: group.allowed_versions.clone(),
        keep_tags: ctx.built_in,
        dry_run: ctx.args.dry_run,
        breaking: separate.then_some(breaking),
        held: vec![],
        security: ctx.security,
    };
    let mut main = Job {
        branch: branch.to_string(),
        title: None,
        breaking: false,
        tools: match ctx.security {
            true => vec![],
            false => claims.tools.clone(),
        },
        requirement_only: claims.requirement_only.clone(),
        task_tools: match ctx.security {
            true => vec![],
            false => claims.task_tools.clone(),
        },
        task_requirement_only: claims.task_requirement_only.clone(),
        skills: !ctx.security && ctx.skills_group.as_deref() == Some(name),
        packages: vec![],
        upgrades: Default::default(),
    };
    let mut splits: IndexMap<String, Job> = IndexMap::new();
    // Without a provider that looked, nothing is known.
    let mut is_checked = false;
    let mut has_rest = false;
    // Each plan looks the releases up again, and any of them can fail to.
    let mut unverified = BTreeSet::new();
    for (provider, selection) in &claims.providers {
        // Only a bump can take some of this provider's packages, so while that
        // waits, they stay as they are.
        if ctx.bump_waits.contains_key(name)
            && !ctx.security
            && matches!(selection, Selection::Only(_))
            && !deps_upgrade::group::refreshes_some(provider)
        {
            info!(
                "upgrade group {name} leaves its {provider} packages as they are: without a bump, {provider} can only update them all"
            );
            continue;
        }
        let mut req = request(provider, selection.clone(), false);
        let mut plan = deps_upgrade::group::plan(&req)
            .await
            .wrap_err_with(|| format!("planning {provider}"))?;
        unverified.extend(std::mem::take(&mut plan.unverified));
        if let Some(found) = &plan.security {
            ctx.found.borrow_mut().add(provider, found);
            is_checked = true;
            has_rest |= !found.ours.is_empty() || found.is_partial;
            plan = without_carried(ctx, name, &req, plan).await?;
            // Planned again below without the breaking ones.
            let taken = plan.packages.iter().map(|package| package.name.clone());
            req.selection = Selection::Only(taken.unique().collect());
        }
        if ctx.watch {
            let mut req = request(provider, selection.clone(), false);
            req.breaking = None;
            checks.push((req, plan.packages.clone()));
        }
        let Split { separate, together } = split_breaking(branch, group.breaking, &plan.packages);
        if separate.is_empty() {
            main.packages.extend(plan.packages);
            main.upgrades.extend(plan.upgrades)?;
            continue;
        }
        // Plan again without the breaking updates, then each on its own.
        let rest = together.get(provider.as_str()).cloned().unwrap_or_default();
        let mut req = request(provider, Selection::Only(rest), false);
        req.held = separate
            .values()
            .flatten()
            .filter(|(p, _)| p == provider)
            .map(|(_, name)| name.clone())
            .collect();
        let plan = deps_upgrade::group::plan(&req).await?;
        unverified.extend(plan.unverified);
        // One that a registry did not show in the first plan would land here
        // without the pull request of its own that the group asks for.
        if let Some(package) = plan.packages.iter().find(|package| package.breaking) {
            bail!(
                "a breaking update of {} appeared while the group was planned; run it again",
                package.name
            );
        }
        main.packages.extend(plan.packages);
        main.upgrades.extend(plan.upgrades)?;
        for (split, packages) in separate {
            if !valid_branch(&split) {
                bail!(
                    "the breaking update of {} would go to {split:?}, which is not a branch name git takes",
                    packages[0].1
                );
            }
            let job = splits.entry(split.clone()).or_insert_with(|| Job {
                branch: split,
                title: None,
                breaking: true,
                tools: vec![],
                requirement_only: vec![],
                task_tools: vec![],
                task_requirement_only: vec![],
                skills: false,
                packages: vec![],
                upgrades: Default::default(),
            });
            // Those that share a pull request are planned together, since one can
            // need another to move with it.
            let names = packages.into_iter().map(|(_, name)| name).collect();
            let plan =
                deps_upgrade::group::plan(&request(provider, Selection::Only(names), true)).await?;
            unverified.extend(plan.unverified);
            job.packages.extend(plan.packages);
            job.upgrades.extend(plan.upgrades)?;
        }
    }
    // A security-only run may move the companion only when it is
    // actually fixing the crate. Never open a tool-only security PR.
    if ctx.security && group.same_version && !main.packages.is_empty() {
        main.tools.clone_from(&claims.tools);
        main.task_tools.clone_from(&claims.task_tools);
    }
    let resolved = is_checked && !has_rest;
    if ctx.security && single_package(&main.packages).is_none() {
        main.title = Some(format!("Fix advisories in {name} dependencies"));
        return Ok(Planned {
            jobs: with_splits(main, splits, name),
            resolved,
            unverified,
        });
    }
    let no_tools = main.tools.is_empty() && main.task_tools.is_empty();
    main.title = match (no_tools, single_package(&main.packages)) {
        // The publisher names the tools it upgraded.
        (false, _) if main.packages.is_empty() => None,
        (true, None) if main.skills && main.packages.is_empty() => Some("Upgrade skills".into()),
        (true, Some(package)) => Some(package_title(package)),
        (true, None) => Some(format!("Update {name} dependencies")),
        (false, _) => Some(format!("Upgrade {name} tools and dependencies")),
    };
    Ok(Planned {
        jobs: with_splits(main, splits, name),
        resolved,
        unverified,
    })
}

/// A group's own pull request, and the ones of its breaking updates, which get
/// their titles.
fn with_splits(main: Job, mut splits: IndexMap<String, Job>, name: &str) -> Vec<Job> {
    for job in splits.values_mut() {
        // Next to the others, a package can have a breaking update that it does
        // not have on its own.
        job.breaking = job.packages.is_empty() || job.packages.iter().any(|p| p.breaking);
        job.title = match single_package(&job.packages) {
            Some(package) => Some(package_title(package)),
            None => Some(format!("Update {} breaking dependencies", name)),
        };
    }
    std::iter::once(main).chain(splits.into_values()).collect()
}

/// What `req` would update to without its release age, next to `planned`, which
/// it does update. A lockfile that a provider refreshes as a whole does not
/// say what it moves, so nothing is listed for it. Nor for one that could run code
/// from a release that is still too young.
async fn waiting(mut req: Request, planned: &[Package]) -> Option<Vec<Waiting>> {
    if req
        .minimum_release_age
        .as_deref()
        .is_none_or(|age| age == "0s")
        || deps_upgrade::builds_releases(&req.provider)
    {
        return Some(vec![]);
    }
    req.minimum_release_age = Some("0s".into());
    req.dry_run = true;
    let all = match deps_upgrade::group::plan(&req).await {
        Ok(plan) => plan.packages,
        Err(err) => {
            warn!(
                "could not tell which {} releases wait for their release age: {err:#}",
                req.provider
            );
            return None;
        }
    };
    let waiting = all
        .into_iter()
        .filter(|package| {
            !planned
                .iter()
                .any(|p| p.name == package.name && p.path == package.path && p.to == package.to)
        })
        .filter_map(|package| {
            let to = package.shown.map(|(_, to)| to).or(package.to)?;
            Some(Waiting {
                name: package.name,
                version: to,
                provider: Some(req.provider.clone()),
                platforms: BTreeSet::new(),
            })
        })
        .collect();
    Some(waiting)
}

/// The single package updated across `packages`, if every entry names the same
/// provider, package (not the `*` whole-lockfile marker), and target `to`.
fn single_package(packages: &[Package]) -> Option<&Package> {
    let first = packages.first().filter(|p| p.name != "*")?;
    packages
        .iter()
        .all(|p| p.provider == first.provider && p.name == first.name && p.to == first.to)
        .then_some(first)
}

/// The title of a pull request that updates `package` alone.
fn package_title(package: &Package) -> String {
    // The version of an action, or an image's tag without its digest.
    if let Some((from, to)) = &package.shown {
        let version = |shown: &str| shown.split(' ').next().unwrap_or_default().to_string();
        let to = version(to);
        return match version(from) == to {
            true => format!("Update {}", package.name),
            false => format!("Update {} to {to}", package.name),
        };
    }
    match (&package.to, package.provider.as_str()) {
        // A requirement reads well in a title; what another provider moves to
        // may be a digest.
        (Some(to), "cargo" | "npm" | "go") => format!("Update {} to {to}", package.name),
        _ => format!("Update {}", package.name),
    }
}

/// How a group's commit message starts: its `commit_message` template, and
/// what the template can name besides the summary.
#[derive(Debug)]
pub(super) struct Subject {
    pub template: String,
    pub group: String,
    pub breaking: bool,
}

impl Subject {
    /// The first line of the commit message, and the pull request's title,
    /// for mise's own `summary` of the change.
    pub(super) fn render(&self, summary: &str) -> Result<String> {
        let mut chars = summary.chars();
        let summary = match chars.next() {
            Some(first) => first.to_lowercase().chain(chars).collect(),
            None => String::new(),
        };
        let mut context = tera::Context::new();
        context.insert("summary", &summary);
        context.insert("group", &self.group);
        context.insert("breaking", &self.breaking);
        // No mise functions: the template only words the subject.
        let rendered = tera::Tera::default()
            .render_str(&self.template, &context, false)
            .map_err(|err| err!("{err}"))
            .wrap_err_with(|| {
                format!(
                    "[upgrade_prs] commit_message of group {}: {:?}",
                    self.group, self.template
                )
            })?;
        let subject = rendered.trim();
        if subject.is_empty() || subject.contains(['\n', '\r']) {
            bail!(
                "[upgrade_prs] commit_message of group {} must render one non-empty line, not {rendered:?}",
                self.group
            );
        }
        Ok(subject.to_string())
    }
}

/// What a pull request is to the group's plan.
#[derive(Default)]
struct Kind {
    /// The group no longer plans it.
    unplanned: bool,
    /// Close it once another one of the group has its update.
    retire: bool,
    /// The updates that the group's others published.
    carries: Vec<String>,
    /// Close it, as nothing in the group has an advisory any more.
    resolved: bool,
    /// The group takes packages too, also when none of them has an update.
    takes_packages: bool,
}

/// Opens or updates `job`'s pull request, or closes it once it is stale, or as
/// `kind` says.
async fn publish(
    ctx: &Context<'_>,
    name: &str,
    group: &UpgradePrGroup,
    job: Job,
    kind: Kind,
) -> Result<Outcome> {
    let result = publish_job(ctx, name, group, job, kind).await;
    let reset = forget_upgrade().await;
    result.and_then(|outcome| reset.map(|()| outcome))
}

/// The publisher read the upgraded config before it put the files back; the
/// next pull request starts from them as they are.
async fn forget_upgrade() -> Result<()> {
    crate::lockfile::forget_config_changes();
    Config::reset().await.map(drop)
}

/// The tools among `tools`, by the names the config gives them, whose updates
/// `err` says would drop a locked platform.
fn losing_platforms(err: &jdx_err::Report, tools: &[String]) -> Result<Vec<HeldTool>> {
    let in_tasks = || err.downcast_ref().map(|LostTaskPlatforms(lost)| lost);
    let Some(LostPlatforms(lost)) = err.downcast_ref().or_else(in_tasks) else {
        return Ok(vec![]);
    };
    let mut held = vec![];
    for name in tools {
        let tool = name.parse::<ToolArg>()?;
        let short = state_short(&tool.ba.short);
        let mut releases: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for lost in lost.iter().filter(|lost| lost.short == short) {
            let platforms = releases.entry(&lost.version).or_default();
            platforms.insert(lost.platform.clone());
        }
        held.extend(releases.into_iter().map(|(version, platforms)| HeldTool {
            name: name.clone(),
            short: short.to_string(),
            version: version.to_string(),
            platforms,
        }));
    }
    Ok(held)
}

/// `tools`, by the names the config gives them, as the ones that `unchecked` has
/// and the others.
fn split_unchecked(
    unchecked: &UncheckedTools,
    tools: &[String],
) -> Result<(Vec<String>, Vec<String>)> {
    let (mut held, mut rest) = (vec![], vec![]);
    for name in tools {
        let tool = name.parse::<ToolArg>()?;
        match unchecked.tools.contains(&tool.ba.short) {
            true => held.push(name.clone()),
            false => rest.push(name.clone()),
        }
    }
    Ok((held, rest))
}

/// A tool a group leaves at its locked version, because the version it would
/// move to has no build for a platform the lockfile has.
#[derive(Debug, PartialEq, Eq)]
struct HeldTool {
    /// Its name in the config.
    name: String,
    /// Its name in the lockfile, which is the one shown.
    short: String,
    version: String,
    platforms: BTreeSet<String>,
}

async fn publish_job(
    ctx: &Context<'_>,
    name: &str,
    group: &UpgradePrGroup,
    job: Job,
    kind: Kind,
) -> Result<Outcome> {
    let tools = !job.tools.is_empty() || !job.task_tools.is_empty() || job.skills;
    let updates = update_ids(&job.packages);
    let is_mixed = kind.takes_packages;
    let branch = job.branch.clone();
    let rebase = ctx
        .rebase
        .filter(|rebase| rebase.branch == job.branch)
        .map(|rebase| rebase.asked());
    let rebases = rebase.is_some();
    // The branches split off are for breaking updates, also one that a run no longer
    // plans. On the group's own, what it publishes decides.
    let own = group_branch(ctx.config, name);
    let automerge_breaking = ctx.config.automerge_breaking(group);
    let automerge = if job.branch == own || job.branch == security_branch(&own) {
        ctx.config.automerge(group)
    } else {
        automerge_breaking
    };
    let only = ctx
        .conflicting
        .as_ref()
        .and_then(|branches| branches.get(&job.branch).copied());
    let mut other_paired_crates = ctx.paired_crates.clone();
    let same_version = group.same_version.then(|| {
        let package = group.providers["cargo"][0].clone();
        // Only this group may move the crate. claim rejects overlapping pairs.
        other_paired_crates.remove(&package);
        (group.tools[0].clone(), package)
    });
    let opts = super::upgrade_pr::PrOptions {
        branch: Some(job.branch),
        base: ctx.args.base.clone(),
        verify: group.verify.clone(),
        verify_task_only: ctx.shared_verify.contains(name),
        title: job.title,
        subject: Some(Subject {
            template: ctx.config.commit_message(group).to_string(),
            group: name.to_string(),
            breaking: job.breaking,
        }),
        scope: Some(ConfigScope::LocalOnly),
        defer_lazy: true,
        tools,
        same_version,
        other_paired_crates,
        task_tools: !job.task_tools.is_empty() || (group.same_version && group.include_task_tools),
        upgrades: job.upgrades,
        unplanned: kind.unplanned,
        retire: kind.retire,
        carries: kind.carries,
        resolved: kind.resolved,
        label: ctx.security.then_some(SECURITY),
        updates,
        group: Some(name.to_string()),
        rebase,
        only,
        fixup_authors: ctx.config.fixup_authors.clone(),
        // Only the requested pull request answers the request.
        published: match rebases {
            true => ctx.rebased.clone(),
            false => Default::default(),
        },
        automerge,
        automerge_breaking,
        release_notes: Some(ctx.config.release_notes()),
    };
    if !tools {
        return super::upgrade_pr::run(&opts, async { Ok(()) }).await;
    }
    // The group's release age is the project's word, which safe mode does not
    // let shorten the operator's.
    let minimum_release_age = group
        .minimum_release_age
        .clone()
        .or_else(|| ctx.config.minimum_release_age.clone())
        .filter(|age| {
            let applies = crate::install_before::project_minimum_release_age_applies(age);
            if !applies {
                warn!(
                    "ignoring the minimum_release_age {age} of upgrade group {name}: safe mode does not let a project shorten the operator's"
                );
            }
            applies
        });
    let requirement_only = job
        .requirement_only
        .iter()
        .map(|tool| tool.parse::<ToolArg>())
        .collect::<Result<Vec<_>>>()?;
    let mut take = job.tools;
    let mut take_from_tasks = job.task_tools;
    loop {
        let exclude = ctx
            .all_tools
            .iter()
            .filter(|tool| !take.contains(tool))
            .map(|tool| tool.parse::<ToolArg>())
            .collect::<Result<Vec<_>>>()?;
        let upgrade = super::upgrade::Upgrade::for_group(super::upgrade::GroupUpgrade {
            exclude,
            bump: group.bump || group.pin,
            pin: group.pin,
            requirement_only: requirement_only.clone(),
            task_tools: take_from_tasks.clone(),
            task_requirement_only: job.task_requirement_only.clone(),
            skills: job.skills,
            skill_names: ctx.skill_names.clone(),
            jobs: ctx.args.jobs,
            raw: ctx.args.raw,
        });
        // The group's age applies below a tool's own minimum_release_age, not as
        // --minimum-release-age does, which would override it. It is set only
        // while the group's tools upgrade, not while the publisher reads the
        // versions before and after, which may include tools of other groups.
        let age = minimum_release_age.clone();
        let tools = async move {
            let _age = age.map(GroupReleaseAge::set);
            upgrade.run_tools().await
        };
        let err = match super::upgrade_pr::run(&opts, Box::pin(tools)).await {
            Ok(outcome) => return Ok(outcome),
            Err(err) => err,
        };
        let in_tasks = || err.downcast_ref().map(|UncheckedTaskTools(tools)| tools);
        if let Some(unchecked) = err.downcast_ref::<UncheckedTools>().or_else(in_tasks) {
            let (from, other) = match err.is::<UncheckedTaskTools>() {
                true => (&mut take_from_tasks, &take),
                false => (&mut take, &take_from_tasks),
            };
            let (held, rest) = split_unchecked(unchecked, from)?;
            let is_alone = rest.is_empty() && other.is_empty() && !job.skills;
            // What a group takes from several places can belong together.
            if held.is_empty() || is_alone || is_mixed || has_open_pull(ctx, &branch).await? {
                return Err(err);
            }
            ctx.unchecked.borrow_mut().push(format!("{err:#}"));
            *from = rest;
            forget_upgrade().await?;
            continue;
        }
        // A release can come out before all of its builds. Its tool waits for
        // them at the version it has, and the group updates the others.
        // The same tool in the other place can move to another version.
        let take = match err.is::<LostTaskPlatforms>() {
            true => &mut take_from_tasks,
            false => &mut take,
        };
        let held = losing_platforms(&err, take)?;
        if held.is_empty() {
            return Err(err);
        }
        for tool in &held {
            warn!(
                "upgrade group {name} leaves {} as it is: mise found no build of {} for {}, which the lockfile has",
                tool.short,
                tool.version,
                tool.platforms.iter().join(", ")
            );
            dashboard::note_missing_builds(&tool.short, &tool.version, tool.platforms.clone());
        }
        // Every round leaves out at least one more tool.
        take.retain(|tool| !held.iter().any(|held| held.name == *tool));
        // The checkout is back as it was.
        forget_upgrade().await?;
    }
}

/// The release age a group gives its tools while they upgrade, put back as
/// it was when dropped.
struct GroupReleaseAge {
    previous: Option<String>,
}

impl GroupReleaseAge {
    fn set(age: String) -> Self {
        Self {
            previous: crate::install_before::set_group_minimum_release_age(Some(age)),
        }
    }
}

impl Drop for GroupReleaseAge {
    fn drop(&mut self) {
        crate::install_before::set_group_minimum_release_age(self.previous.take());
    }
}

/// Runs the group `name` in `dir` through a child mise, which reads that
/// directory's config as a run there would, but keeps this run's groups.
fn run_child(
    args: &Args,
    mut declared: Declared,
    name: &str,
    dir: &Path,
    delegated: &std::cell::Cell<bool>,
    status_for: Option<&mut Status>,
) -> Result<Vec<Report>> {
    // The child publishes from the checkout it runs in, which must be this
    // one: a dir in another repository, or a submodule, is not this run's.
    let repository = |dir: &Path| -> Result<PathBuf> {
        let mut git = Command::new("git");
        // GIT_DIR and the like from this process would answer for any dir.
        crate::git::sanitize_git_command(&mut git);
        let out = git
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", "--show-toplevel"])
            .stderr(Stdio::null())
            .output()
            .wrap_err_with(|| format!("running git in {}", dir.display()))?;
        if !out.status.success() {
            bail!("{} is not in a git repository", dir.display());
        }
        Ok(canonical(Path::new(
            String::from_utf8_lossy(&out.stdout).trim(),
        )))
    };
    let ours = repository(&std::env::current_dir()?)?;
    let theirs = repository(dir)?;
    if ours != theirs {
        bail!(
            "{} is in the git repository at {}, not this one at {}; a group's dir must be in the repository its pull requests go to",
            dir.display(),
            theirs.display(),
            ours.display()
        );
    }
    let status_dir = match status_for {
        Some(_) => tempfile::tempdir()
            .inspect_err(|err| warn!("could not ask the {name} group for its status: {err}"))
            .ok(),
        None => None,
    };
    let status_report = status_dir.as_ref().map(|dir| dir.path().join("status"));
    declared.status_report.clone_from(&status_report);
    let table = serde_json::to_string(&declared)?;
    let mut cmd = Command::new(&*crate::env::MISE_BIN);
    cmd.arg("--cd")
        .arg(dir)
        .args(["upgrade", "--pr", "--upgrade-prs-json"])
        .arg(table)
        .envs(crate::env::mise_env_for_child());
    // The pull request names the group and its base; --pr-rebase cannot be
    // given with --group or --pr-base.
    // The child writes this once it has published the request.
    let report_dir = match args.rebase {
        Some(_) => Some(tempfile::tempdir()?),
        None => None,
    };
    let report = report_dir.as_ref().map(|dir| dir.path().join("rebase"));
    match args.rebase {
        Some(number) => {
            cmd.args(["--pr-rebase", &number.to_string()]);
            if let Some(report) = &report {
                cmd.arg("--pr-rebase-report").arg(report);
            }
        }
        None => {
            cmd.args(["--group", name]);
            if let Some(base) = &args.base {
                cmd.args(["--pr-base", base]);
            }
            if args.conflicts {
                cmd.arg("--pr-conflicts");
            }
        }
    }
    if args.dry_run {
        cmd.arg("--dry-run");
    }
    if let Some(jobs) = args.jobs {
        cmd.arg(format!("--jobs={jobs}"));
    }
    if args.raw {
        cmd.arg("--raw");
    }
    if Settings::no_hooks() || Settings::get().no_hooks.unwrap_or(false) {
        cmd.env("MISE_NO_HOOKS", "1");
    }
    if !args.json {
        let status = cmd.status();
        if report.as_ref().is_some_and(|report| report.exists()) {
            delegated.set(true);
        }
        // One that failed can still say what it found before that.
        if let Some(status) = status_for {
            let found = status_report
                .and_then(|report| std::fs::read_to_string(report).ok())
                .and_then(|text| serde_json::from_str(&text).ok());
            *status = found.unwrap_or_else(|| Status {
                unknown: true,
                ..Default::default()
            });
        }
        let status =
            status.wrap_err_with(|| format!("running the {name} group in {}", dir.display()))?;
        if !status.success() {
            bail!("the {name} group failed in {}", dir.display());
        }
        return Ok(vec![]);
    }
    let output = cmd
        .arg("--json")
        .stderr(Stdio::inherit())
        .output()
        .wrap_err_with(|| format!("running the {name} group in {}", dir.display()))?;
    if !output.status.success() {
        bail!("the {name} group failed in {}", dir.display());
    }
    serde_json::from_slice(&output.stdout).map_err(|err| {
        err!(
            "reading the {name} group's plan from {}: {err}",
            dir.display()
        )
    })
}

fn print_report(report: &Report) -> Result<()> {
    miseprintln!(
        "{} (group {}, in {})",
        report.branch,
        report.group,
        report.dir
    );
    for tool in &report.tools {
        miseprintln!("  tool {tool}");
    }
    for tool in &report.task_tools {
        miseprintln!("  tool {tool} (in tasks)");
    }
    if report.skills {
        miseprintln!("  skills");
    }
    for package in &report.packages {
        let breaking = if package.breaking { " (breaking)" } else { "" };
        let shown = package.shown.as_ref();
        let from = shown.map(|(from, _)| from).or(package.from.as_ref());
        let to = shown.map(|(_, to)| to).or(package.to.as_ref());
        match (from, to) {
            (Some(from), Some(to)) => miseprintln!(
                "  {} {} {from} -> {to}{breaking}",
                package.provider,
                package.name
            ),
            _ => miseprintln!("  {} {}", package.provider, package.name),
        }
    }
    if report.tools.is_empty()
        && report.task_tools.is_empty()
        && !report.skills
        && report.packages.is_empty()
    {
        miseprintln!("  nothing to update");
    }
    if let Some(condition) = &report.bump_waits_for {
        miseprintln!("  no bump until {condition}");
    }
    Ok(())
}

/// `dir` relative to `root`, as `--dry-run` shows it.
fn display_dir(root: &Path, dir: &Path) -> String {
    match dir.strip_prefix(root) {
        Ok(path) if path.as_os_str().is_empty() => ".".into(),
        Ok(path) => path.display().to_string(),
        Err(_) => dir.display().to_string(),
    }
}

fn canonical(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn releases_that_run_code_are_not_looked_at_early() {
        for provider in ["uv", "poetry", "pip"] {
            let req = Request {
                provider: provider.into(),
                selection: Selection::All,
                bump: true,
                minimum_release_age: Some("7d".into()),
                age_exclude: vec![],
                exclude_paths: vec![],
                exclude_packages: vec![],
                allowed_versions: Default::default(),
                keep_tags: false,
                dry_run: true,
                breaking: None,
                held: vec![],
                security: false,
            };
            // There is no such project here, so looking would fail.
            let waiting = waiting(req, &[]).await;
            assert!(
                waiting.is_some_and(|waiting| waiting.is_empty()),
                "{provider}"
            );
        }
    }

    #[test]
    fn a_group_that_is_not_due_takes_only_fixes() {
        let config: UpgradePrsConfig = toml::from_str(
            r#"
            schedule = "tuesday"
            [groups.weekly]
            cargo = ["a"]
            [groups.daily]
            cargo = ["b"]
            schedule = "daily"
            [groups.quiet]
            cargo = ["c"]
            security = false
            "#,
        )
        .unwrap();
        let on = |today| {
            let mut selected = config.groups.keys().cloned().collect_vec();
            let fixes = leave_for_later(&config, &mut selected, today);
            (selected.join(" "), fixes.iter().join(" "))
        };
        assert_eq!(
            on(ScheduleDay::Tuesday),
            ("weekly daily quiet".into(), "".into())
        );
        assert_eq!(
            on(ScheduleDay::Friday),
            ("weekly daily".into(), "weekly".into())
        );
    }

    #[test]
    fn a_commit_message_template_words_the_subject() {
        let subject = |template: &str, breaking| Subject {
            template: template.to_string(),
            group: "cargo".to_string(),
            breaking,
        };
        let default = mise_config::upgrade_prs::DEFAULT_COMMIT_MESSAGE;
        assert_eq!(
            subject(default, false)
                .render("Update serde to 1.0.200")
                .unwrap(),
            "chore(deps): update serde to 1.0.200"
        );
        let typed = "{% if breaking %}feat(deps)!{% else %}chore(deps){% endif %}: {{ summary }} ({{ group }})";
        assert_eq!(
            subject(typed, true).render("Update clap to 5").unwrap(),
            "feat(deps)!: update clap to 5 (cargo)"
        );
        assert_eq!(
            subject("{{ summary | capitalize }}", false)
                .render("Upgrade node to 26")
                .unwrap(),
            "Upgrade node to 26"
        );
        assert!(subject("{{ summary", false).render("x").is_err());
        assert!(subject("{{ nope }}", false).render("x").is_err());
        assert!(
            subject("{% if false %}x{% endif %}", false)
                .render("x")
                .is_err()
        );
        assert!(subject("a\nb", false).render("x").is_err());
        // Each value of `breaking` is checked on its own.
        let breaking_only = "{% if breaking %}{% else %}chore: {{ summary }}{% endif %}";
        assert!(subject(breaking_only, false).render("x").is_ok());
        assert!(subject(breaking_only, true).render("x").is_err());
    }

    use super::super::lock::LostPlatform;
    use super::*;

    fn group(toml: &str) -> UpgradePrGroup {
        toml::from_str(toml).unwrap()
    }

    fn universe() -> Universe {
        Universe {
            tools: vec!["node".into(), "aube".into(), "python".into()],
            task_tools: vec![],
            providers: BTreeMap::from([
                (
                    "cargo".into(),
                    Some(BTreeSet::from(
                        ["aube", "aube-lock", "serde", "tokio"].map(String::from),
                    )),
                ),
                ("hex".into(), None),
                (
                    "docker".into(),
                    Some(BTreeSet::from(["node", "postgres"].map(String::from))),
                ),
            ]),
            excluding: BTreeMap::from([(
                ("docker".into(), vec!["benchmarks".into()]),
                BTreeSet::from(["node".to_string()]),
            )]),
            refreshable: BTreeMap::new(),
            // As a provider's `plan` command can list fewer packages with a
            // bump: here aube-lock is not one of them.
            bumpable: BTreeMap::from([(
                "cargo".into(),
                BTreeSet::from(["aube", "serde", "tokio"].map(String::from)),
            )]),
            failed: BTreeMap::new(),
            bump_failed: BTreeMap::new(),
            locked: BTreeMap::new(),
            sources: BTreeMap::from([(
                "cargo".into(),
                [
                    ("aube", "https://github.com/endevco/aube"),
                    ("aube-lock", "https://github.com/endevco/aube"),
                    ("serde", "https://github.com/serde-rs/serde"),
                    ("tokio", "https://github.com/tokio-rs/tokio"),
                    ("tokio", "https://github.com/endevco/tokio-fork"),
                ]
                .into_iter()
                .fold(BTreeMap::new(), |mut urls, (name, url)| {
                    urls.entry(name.to_string())
                        .or_insert_with(BTreeSet::new)
                        .insert(url.to_string());
                    urls
                }),
            )]),
            sources_failed: BTreeMap::new(),
        }
    }

    fn only(names: &[&str]) -> Selection {
        Selection::Only(names.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn the_first_matching_group_claims_a_package() {
        let aube = group(
            r#"
            cargo = ["aube", "aube-*"]
            tools = ["aube"]
            "#,
        );
        let cargo = group(r#"cargo = ["*"]"#);
        let tools = group(r#"tools = ["*"]"#);
        let claims = claim(
            &[("aube", &aube), ("cargo", &cargo), ("tools", &tools)],
            &universe(),
        );
        // One group takes both the tool and its crates.
        assert_eq!(claims[0].tools, ["aube"]);
        assert_eq!(claims[0].providers["cargo"], only(&["aube", "aube-lock"]));
        // The catch-all gets only what is left.
        assert_eq!(claims[1].providers["cargo"], only(&["serde", "tokio"]));
        assert!(claims[1].tools.is_empty());
        assert_eq!(claims[2].tools, ["node", "python"]);
        assert!(claims[2].providers.is_empty());
    }

    #[test]
    fn a_group_that_takes_everything_first_takes_it_whole() {
        let cargo = group(r#"cargo = ["*"]"#);
        let later = group(r#"cargo = ["serde"]"#);
        let claims = claim(&[("cargo", &cargo), ("later", &later)], &universe());
        assert_eq!(claims[0].providers["cargo"], Selection::All);
        assert!(claims[1].providers.is_empty());
    }

    #[test]
    fn source_urls_take_the_packages_of_those_repositories() {
        let endev = group(
            r#"
            cargo = ["*"]
            source_urls = ["HTTPS://github.com/endevco/*.git"]
            "#,
        );
        let cargo = group(r#"cargo = ["*"]"#);
        let claims = claim(&[("endev", &endev), ("cargo", &cargo)], &universe());
        assert_eq!(claims[0].providers["cargo"], only(&["aube", "aube-lock"]));
        assert!(claims[0].error.is_none());
        // tokio is also locked from a repository elsewhere, so only a group
        // without source_urls takes it.
        assert_eq!(claims[1].providers["cargo"], only(&["serde", "tokio"]));
        // Matching every name still names them, rather than updating cargo whole.
        let all = group(
            r#"
            cargo = ["*"]
            source_urls = ["https://github.com/*"]
            "#,
        );
        let claims = claim(&[("all", &all)], &universe());
        assert_eq!(
            claims[0].providers["cargo"],
            only(&["aube", "aube-lock", "serde", "tokio"])
        );
        // A copy that names no repository matches nothing, not even "*".
        let mut unnamed = universe();
        unnamed
            .sources
            .get_mut("cargo")
            .unwrap()
            .get_mut("serde")
            .unwrap()
            .insert(String::new());
        unnamed
            .sources
            .get_mut("cargo")
            .unwrap()
            .insert("aube-lock".into(), BTreeSet::from([String::new()]));
        let any = group(
            r#"
            cargo = ["*"]
            source_urls = ["*"]
            "#,
        );
        let claims = claim(&[("any", &any)], &unnamed);
        assert_eq!(claims[0].providers["cargo"], only(&["aube", "tokio"]));
        // Only cargo packages have one.
        let docker = group(
            r#"
            cargo = ["*"]
            docker = ["*"]
            source_urls = ["https://github.com/*"]
            "#,
        );
        let claims = claim(&[("docker", &docker)], &universe());
        assert!(
            claims[0]
                .error
                .as_ref()
                .unwrap()
                .contains("also takes docker")
        );
        // When they cannot be read, the group fails and keeps what its other
        // globs match from later groups.
        let mut universe = universe();
        universe
            .sources_failed
            .insert("cargo".into(), "cargo metadata failed".into());
        let claims = claim(&[("endev", &endev), ("cargo", &cargo)], &universe);
        assert!(
            claims[0]
                .error
                .as_ref()
                .unwrap()
                .contains("cargo metadata failed")
        );
        assert!(claims[1].providers.is_empty());
    }

    #[test]
    fn excluded_packages_go_to_no_group() {
        let first = group(
            r#"
            cargo = ["aube*"]
            exclude_packages = ["aube-*", "serde"]
            "#,
        );
        let rest = group(
            r#"
            cargo = ["*"]
            exclude_packages = ["tokio"]
            "#,
        );
        let claims = claim(&[("aube", &first), ("rest", &rest)], &universe());
        assert_eq!(claims[0].providers["cargo"], only(&["aube"]));
        assert!(claims[0].withheld.is_empty());
        // aube-lock was the first group's to leave out; serde never was.
        assert_eq!(claims[1].providers["cargo"], only(&["serde"]));
        assert_eq!(claims[1].withheld["cargo"], ["aube-lock"]);
        // A group that takes the provider whole still does, but for them.
        let claims = claim(&[("rest", &rest)], &universe());
        assert_eq!(claims[0].providers["cargo"], Selection::All);
        // What a bump has nothing for, and what only other packages require,
        // is left out for the later group too.
        let bump = group(
            r#"
            cargo = ["aube*"]
            bump = true
            exclude_packages = ["aube-lock", "once_cell"]
            "#,
        );
        let mut universe = universe();
        let claims = claim(&[("bump", &bump), ("rest", &rest)], &universe);
        assert_eq!(claims[1].providers["cargo"], only(&["serde"]));
        assert_eq!(claims[1].withheld["cargo"], ["aube-lock"]);
        let npm = [("npm".to_string(), Some(BTreeSet::from(["vue".to_string()])))];
        universe.providers.extend(npm);
        let locked = BTreeSet::from(["vue", "vue-core", "csstype"].map(String::from));
        universe.locked.insert("npm".into(), locked);
        let first = group("npm = [\"vue*\"]\nexclude_packages = [\"*-core\", \"csstype\"]");
        let rest = group("npm = [\"*\"]\nbump = true");
        let claims = claim(&[("vue", &first), ("rest", &rest)], &universe);
        assert_eq!(claims[1].withheld["npm"], ["vue-core"]);
        // So is a crate from git, which no group can name but an update of all
        // crates moves.
        let locked = BTreeSet::from(["serde", "from-git"].map(String::from));
        universe.locked.insert("cargo".into(), locked);
        let first = group("cargo = [\"from-*\"]\nexclude_packages = [\"from-git\"]");
        let rest = group("cargo = [\"*\"]");
        let claims = claim(&[("git", &first), ("rest", &rest)], &universe);
        assert_eq!(claims[1].providers["cargo"], Selection::All);
        assert_eq!(claims[1].withheld["cargo"], ["from-git"]);
        // uv.lock has the names in one way, however a group writes them.
        let uv = Some(BTreeSet::from(["flask-login".to_string()]));
        universe.providers.insert("uv".into(), uv);
        let first = group("uv = [\"flask*\"]\nexclude_packages = [\"Flask_Login\"]");
        let rest = group("uv = [\"*\"]");
        let claims = claim(&[("flask", &first), ("rest", &rest)], &universe);
        assert!(claims[0].providers.is_empty());
        assert_eq!(claims[1].withheld["uv"], ["flask-login"]);
        // One that leaves out all it matches takes nothing.
        let none = group(
            r#"
            cargo = ["serde"]
            exclude_packages = ["*"]
            "#,
        );
        let claims = claim(&[("none", &none)], &universe);
        assert!(claims[0].providers.is_empty() && claims[0].error.is_none());
    }

    #[test]
    fn a_limit_a_provider_cannot_keep_fails_the_group() {
        for (toml, why) in [
            (
                r#"
                npm = ["*"]
                docker = ["*"]
                allowed_versions = { node = "<25" }
                "#,
                "not docker",
            ),
            (
                r#"
                cargo = ["*"]
                allowed_versions = { serde = "<2 || 3" }
                "#,
                "is not a cargo range",
            ),
            (
                r#"
                tools = ["*"]
                allowed_versions = { node = "<25" }
                "#,
                "this group takes none",
            ),
            (
                r#"
                uv = ["*"]
                age_exclude = ["django"]
                "#,
                "age_exclude does not apply to uv",
            ),
        ] {
            let claims = claim(&[("limited", &group(toml))], &universe());
            let err = claims[0].error.as_deref().unwrap_or_default();
            assert!(err.contains(why), "{err}");
        }
        // It is for the other provider here.
        let mut both = group("npm = ['*']\nuv = ['*']\nage_exclude = ['react']");
        let error = claim(&[("both", &both)], &universe())[0].error.clone();
        assert!(!error.unwrap_or_default().contains("age_exclude"));
        // A shared group can lose that one.
        both.providers.shift_remove("npm");
        clear_unused(&mut both, &["age_exclude".to_string()]);
        assert!(both.age_exclude.is_empty());
        // Names of actions and images are not globs.
        let docker = group(
            r#"
            docker = ["*"]
            exclude_packages = ["postgres:16"]
            "#,
        );
        assert!(
            claim(&[("docker", &docker)], &universe())[0]
                .error
                .is_none()
        );
    }

    #[test]
    fn only_a_lost_platform_of_the_groups_own_tools_holds_them_back() {
        let lost = |short: &str, platform: &str| LostPlatform {
            short: short.into(),
            version: "2.0".into(),
            platform: platform.into(),
            locked: vec!["1.0".into()],
            no_build: true,
        };
        let err: jdx_err::Report = LostPlatforms(vec![
            lost("lychee", "macos-arm64"),
            lost("lychee", "linux-arm64"),
            lost("other", "macos-arm64"),
        ])
        .into();
        let err = err.wrap_err("while locking");
        let tools = ["jq".to_string(), "lychee".to_string()];
        assert_eq!(
            losing_platforms(&err, &tools).unwrap(),
            [HeldTool {
                name: "lychee".into(),
                short: "lychee".into(),
                version: "2.0".into(),
                platforms: ["linux-arm64".to_string(), "macos-arm64".to_string()].into(),
            }]
        );
        assert_eq!(losing_platforms(&err, &tools[..1]).unwrap(), []);
        assert_eq!(losing_platforms(&err!("{err}"), &tools).unwrap(), []);
        assert!(!err.is::<LostTaskPlatforms>());
        let in_tasks = LostTaskPlatforms(LostPlatforms(vec![lost("jq", "linux-x64")]));
        let err = jdx_err::Report::from(in_tasks).wrap_err("while locking");
        assert!(err.is::<LostTaskPlatforms>());
        assert_eq!(losing_platforms(&err, &tools).unwrap()[0].short, "jq");
    }

    #[test]
    fn paired_crates_are_local_to_the_groups_here() {
        let pair = group(
            r#"tools = ["cli"]
            cargo = ["lib"]
            same_version = true"#,
        );
        let ordinary = group(r#"cargo = ["lib"]"#);
        assert!(paired_crates(&[("root", &ordinary)]).is_empty());
        assert_eq!(
            paired_crates(&[("first", &pair)]),
            BTreeSet::from(["lib".to_string()])
        );
    }

    #[test]
    fn overlapping_pairs_fail_for_both_owners() {
        let pair = group(
            r#"tools = ["cli"]
            cargo = ["lib"]
            same_version = true"#,
        );
        for (tool, package) in [("other", "lib"), ("cli", "other")] {
            let other = group(&format!(
                r#"tools = ["{tool}"]
                cargo = ["{package}"]
                same_version = true"#
            ));
            let claims = claim(&[("first", &pair), ("second", &other)], &universe());
            for owner in claims {
                assert!(owner.error.unwrap().contains("cannot share"));
            }
        }
    }

    #[test]
    fn same_version_reserves_both_kinds_of_tool_update() {
        let mut pair = group(
            r#"
            tools = ["aube"]
            cargo = ["aube"]
            same_version = true
            include_task_tools = true
        "#,
        );
        let mut rest = group(
            r#"tools = ["*"]
            include_task_tools = true"#,
        );
        let universe = Universe {
            task_tools: vec!["aube".into()],
            ..universe()
        };
        for bump in [true, false] {
            pair.bump = bump;
            rest.bump = !bump;
            let claims = claim(&[("pair", &pair), ("rest", &rest)], &universe);
            assert!(claims[0].error.is_none());
            assert_eq!(claims[0].tools, ["aube"]);
            assert_eq!(claims[0].task_tools, ["aube"]);
            assert!(claims[0].requirement_only.is_empty());
            assert!(claims[0].task_requirement_only.is_empty());
            assert!(!claims[1].tools.iter().any(|name| name == "aube"));
            assert!(claims[1].task_tools.is_empty());
            let reversed = claim(&[("rest", &rest), ("pair", &pair)], &universe);
            assert_eq!(reversed[1].tools, ["aube"]);
            assert_eq!(reversed[1].task_tools, ["aube"]);
            assert!(!reversed[0].tools.iter().any(|name| name == "aube"));
            assert!(reversed[0].task_tools.is_empty());
        }
    }

    #[test]
    fn a_group_takes_the_tools_of_tasks_only_when_it_says_so() {
        let plain = group(r#"tools = ["*"]"#);
        let tasks = group(
            r#"
            tools = ["*"]
            exclude_tools = ["node"]
            include_task_tools = true
            "#,
        );
        let major = group(
            r#"
            tools = ["jq"]
            include_task_tools = true
            bump = true
            "#,
        );
        let universe = Universe {
            task_tools: vec!["jq".into(), "node".into(), "python".into()],
            ..universe()
        };
        let groups = [("plain", &plain), ("tasks", &tasks), ("major", &major)];
        let claims = claim(&groups, &universe);
        assert!(claims[0].task_tools.is_empty());
        assert!(claims[1].tools.is_empty());
        assert_eq!(claims[1].task_tools, ["jq", "python"]);
        assert_eq!(claims[2].task_tools, ["jq"]);
        assert_eq!(claims[2].task_requirement_only, ["jq"]);

        let none = group("include_task_tools = true");
        let claims = claim(&[("none", &none)], &universe);
        assert!(claims[0].error.as_deref().unwrap().contains("takes none"));
    }

    #[test]
    fn exclude_tools_leaves_a_tool_to_a_later_group() {
        let first = group(
            r#"
            tools = ["*"]
            exclude_tools = ["node"]
            "#,
        );
        let node = group(r#"tools = ["node"]"#);
        let claims = claim(&[("tools", &first), ("node", &node)], &universe());
        assert_eq!(claims[0].tools, ["aube", "python"]);
        assert_eq!(claims[1].tools, ["node"]);
    }

    #[test]
    fn a_bump_group_and_a_refresh_group_each_take_a_tool() {
        let major = group(
            r#"
            tools = ["node"]
            bump = true
            "#,
        );
        let tools = group(r#"tools = ["*"]"#);
        let later = group(r#"tools = ["node"]"#);
        let pinned = group(
            r#"
            tools = ["python"]
            pin = true
            "#,
        );
        // Declared first or not, the bump group changes node's requirement
        // only, as the refresh group takes node too.
        let claims = claim(
            &[
                ("major", &major),
                ("tools", &tools),
                ("later", &later),
                ("pinned", &pinned),
            ],
            &universe(),
        );
        assert_eq!(claims[0].tools, ["node"]);
        assert_eq!(claims[0].requirement_only, ["node"]);
        assert_eq!(claims[1].tools, ["node", "aube", "python"]);
        assert!(claims[1].requirement_only.is_empty());
        // Each kind of group still takes a tool once.
        assert!(claims[2].tools.is_empty());
        assert_eq!(claims[3].tools, ["python"]);
        assert_eq!(claims[3].requirement_only, ["python"]);
        // Without a refresh group, the bump group takes every update.
        let claims = claim(&[("major", &major)], &universe());
        assert!(claims[0].requirement_only.is_empty());
    }

    #[test]
    fn a_whole_provider_goes_to_the_first_group_with_a_star() {
        let first = group(r#"hex = ["*"]"#);
        let second = group(r#"hex = ["*"]"#);
        let claims = claim(&[("a", &first), ("b", &second)], &universe());
        assert_eq!(claims[0].providers["hex"], Selection::All);
        assert!(claims[1].providers.is_empty());
        let named = group(r#"hex = ["phoenix"]"#);
        let claims = claim(&[("named", &named)], &universe());
        let err = claims[0].error.as_deref().unwrap();
        assert!(err.contains("takes it whole"), "{err}");
    }

    #[test]
    fn a_provider_that_could_not_be_listed_claims_nothing() {
        let mut universe = universe();
        universe.providers.remove("cargo");
        universe
            .failed
            .insert(Universe::key("cargo", &[]), "crates.io is down".into());
        let both = group(
            r#"
            tools = ["node"]
            cargo = ["serde"]
            "#,
        );
        let claims = claim(&[("both", &both)], &universe);
        assert_eq!(claims[0].tools, ["node"]);
        assert!(claims[0].providers.is_empty());
        assert!(
            claims[0]
                .error
                .as_deref()
                .unwrap()
                .contains("crates.io is down")
        );
    }

    #[test]
    fn a_failed_bump_listing_fails_only_the_groups_with_bump() {
        let mut universe = universe();
        universe.bumpable.remove("cargo");
        universe
            .bump_failed
            .insert("cargo".into(), "the bump plan failed".into());
        let bump = group(
            r#"
            cargo = ["serde"]
            bump = true
            "#,
        );
        let refresh = group(r#"cargo = ["*"]"#);
        let claims = claim(&[("bump", &bump), ("refresh", &refresh)], &universe);
        assert!(claims[0].error.as_deref().unwrap().contains("bump plan"));
        assert_eq!(claims[1].error, None);
        // serde stays the failed group's, so the catch-all does not take it.
        assert_eq!(
            claims[1].providers["cargo"],
            only(&["aube", "aube-lock", "tokio"])
        );
    }

    #[test]
    fn a_group_whose_share_is_unknown_leaves_the_provider_to_no_one() {
        let mut universe = universe();
        universe.providers.remove("cargo");
        universe
            .failed
            .insert(Universe::key("cargo", &[]), "crates.io is down".into());
        universe
            .bumpable
            .insert("cargo".into(), BTreeSet::from(["serde".to_string()]));
        let refresh = group(r#"cargo = ["serde"]"#);
        let bump = group(
            r#"
            cargo = ["*"]
            bump = true
            "#,
        );
        let claims = claim(&[("refresh", &refresh), ("bump", &bump)], &universe);
        assert!(claims[0].error.as_deref().unwrap().contains("crates.io"));
        // serde could be refresh's, so bump takes nothing.
        assert_eq!(claims[1].error, None);
        assert!(claims[1].providers.is_empty());
        // A broken selector could match anything.
        let broken = group(r#"cargo = ["serde-{"]"#);
        let claims = claim(&[("broken", &broken), ("bump", &bump)], &universe);
        assert!(claims[0].error.is_some());
        let err = claims[1].error.as_deref().unwrap();
        assert!(err.contains("group broken failed"), "{err}");
        assert!(claims[1].providers.is_empty());
    }

    #[test]
    fn a_failed_listing_keeps_from_later_groups_only_what_its_selector_matches() {
        let mut universe = universe();
        universe.providers.remove("docker");
        universe.failed.insert(
            Universe::key("docker", &[]),
            "benchmarks/Dockerfile is not UTF-8".into(),
        );
        let postgres = group(r#"docker = ["postgres"]"#);
        let node = group(
            r#"
            docker = ["*"]
            exclude_paths = ["benchmarks"]
            "#,
        );
        let claims = claim(&[("postgres", &postgres), ("node", &node)], &universe);
        assert!(claims[0].error.as_deref().unwrap().contains("not UTF-8"));
        assert_eq!(claims[1].error, None);
        // Not the whole lockfile: postgres may still be the first group's.
        assert_eq!(claims[1].providers["docker"], only(&["node"]));
    }

    #[test]
    fn a_file_one_group_skips_fails_only_the_groups_that_read_it() {
        let mut universe = universe();
        universe.failed.insert(
            Universe::key("docker", &[]),
            "benchmarks/Dockerfile is not UTF-8".into(),
        );
        let skips = group(
            r#"
            docker = ["node"]
            exclude_paths = ["benchmarks"]
            "#,
        );
        let reads = group(r#"docker = ["*"]"#);
        let claims = claim(&[("skips", &skips), ("reads", &reads)], &universe);
        assert_eq!(claims[0].error, None);
        assert_eq!(claims[0].providers["docker"], Selection::All);
        assert!(claims[1].error.as_deref().unwrap().contains("not UTF-8"));
    }

    #[test]
    fn invalid_globs_name_the_group() {
        let bad = group(r#"cargo = ["aube-{"]"#);
        let claims = claim(&[("bad", &bad)], &universe());
        let err = claims[0].error.as_deref().unwrap();
        assert!(err.contains("[upgrade_prs.groups.bad] cargo"), "{err}");
    }

    #[test]
    fn a_broken_group_keeps_its_claims_and_later_groups_still_match() {
        let broken = group(
            r#"
            cargo = ["aube"]
            hex = ["phoenix"]
            "#,
        );
        let rest = group(r#"cargo = ["*"]"#);
        let claims = claim(&[("broken", &broken), ("rest", &rest)], &universe());
        assert!(claims[0].error.is_some());
        // aube stays with the broken group rather than moving to the next.
        assert_eq!(claims[0].providers["cargo"], only(&["aube"]));
        assert_eq!(
            claims[1].providers["cargo"],
            only(&["aube-lock", "serde", "tokio"])
        );
        assert!(claims[1].error.is_none());
    }

    #[test]
    fn an_image_a_group_skips_goes_to_a_later_group() {
        let app = group(
            r#"
            docker = ["*"]
            exclude_paths = ["benchmarks"]
            "#,
        );
        let benchmarks = group(r#"docker = ["*"]"#);
        let claims = claim(&[("app", &app), ("benchmarks", &benchmarks)], &universe());
        assert_eq!(claims[0].providers["docker"], Selection::All);
        assert_eq!(claims[1].providers["docker"], only(&["postgres"]));
    }

    #[test]
    fn a_package_that_only_a_bump_moves_goes_to_a_group_with_bump() {
        let mut universe = universe();
        let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        let key = Universe::key("terraform", &[]);
        let all = names(&["acme/vpc/aws", "hashicorp/aws"]);
        universe.excluding.insert(key.clone(), all);
        universe.refreshable.insert(key, names(&["hashicorp/aws"]));
        let refresh = group(r#"terraform = ["*"]"#);
        let bump = group("terraform = [\"*\"]\nbump = true");
        let claims = claim(&[("refresh", &refresh), ("bump", &bump)], &universe);
        assert_eq!(claims[0].providers["terraform"], Selection::All);
        assert_eq!(claims[1].providers["terraform"], only(&["acme/vpc/aws"]));
        let claims = claim(&[("bump", &bump), ("refresh", &refresh)], &universe);
        assert_eq!(claims[0].providers["terraform"], Selection::All);
        assert!(claims[1].providers.is_empty());
    }

    #[test]
    fn a_title_names_the_version_of_an_action_or_image() {
        let title = |from: &str, to: &str| {
            package_title(&Package {
                shown: Some((from.into(), to.into())),
                ..package("docker", "python", false)
            })
        };
        assert_eq!(title("v5.0.0", "v6.0.0"), "Update python to v6.0.0");
        assert_eq!(title("3.12", "3.14 (0123456)"), "Update python to 3.14");
        // Only the digest moved.
        assert_eq!(title("3.12 (abcdef0)", "3.12 (0123456)"), "Update python");
    }

    fn package(provider: &str, name: &str, breaking: bool) -> Package {
        Package {
            provider: provider.into(),
            path: None,
            name: name.into(),
            from: Some("1".into()),
            to: Some("2".into()),
            breaking,
            shown: None,
        }
    }

    #[test]
    fn separate_gives_each_breaking_package_a_branch() {
        let packages = [
            package("cargo", "serde", false),
            package("cargo", "tokio", true),
            package("npm", "@types/node", true),
        ];
        let Split { separate, together } =
            split_breaking("mise/upgrade-deps", Breaking::Separate, &packages);
        let types_node = split_branch("mise/upgrade-deps", "npm", "@types/node");
        assert!(
            types_node.starts_with("mise/upgrade-deps--npm/types-node-"),
            "{types_node}"
        );
        assert_eq!(
            separate.keys().collect_vec(),
            ["mise/upgrade-deps--cargo/tokio", types_node.as_str()]
        );
        assert_eq!(
            separate[&types_node],
            [("npm".to_string(), "@types/node".to_string())]
        );
        assert_eq!(together["cargo"], ["serde"]);
        assert!(!together.contains_key("npm"));
    }

    #[test]
    fn a_breaking_update_is_split_by_provider_and_package() {
        let packages = [
            package("cargo", "foo", true),
            package("npm", "foo", false),
            package("npm", "@scope/bar", true),
            package("npm", "scope-bar", true),
        ];
        let Split { separate, together } =
            split_breaking("mise/upgrade-deps", Breaking::Separate, &packages);
        // The same name in another provider stays where it is.
        assert_eq!(together["npm"], ["foo"]);
        let branches = separate.keys().collect_vec();
        assert_eq!(branches.len(), 3);
        assert_eq!(branches[0], "mise/upgrade-deps--cargo/foo");
        // A name branch_part changes gets a hash of itself, so it cannot take
        // the branch of a name it does not change.
        assert!(
            branches[1].starts_with("mise/upgrade-deps--npm/scope-bar-"),
            "{}",
            branches[1]
        );
        assert_eq!(branches[2], "mise/upgrade-deps--npm/scope-bar");
    }

    #[test]
    fn updates_for_advisories_have_branches_of_their_own() {
        let group = "mise/upgrade-deps";
        let own = security_branch(group);
        assert_eq!(own, "mise/upgrade-deps--security");
        assert!(is_security_branch(group, &own));
        let split = split_branch(&own, "npm", "vite");
        assert_eq!(split, "mise/upgrade-deps--security--npm/vite");
        assert!(is_security_branch(group, &split));

        assert!(!is_security_branch(group, group));
        assert!(!is_security_branch(
            group,
            &split_branch(group, "npm", "vite")
        ));
        // Git takes no branch below the one for advisories.
        let custom = split_branch(group, SECURITY, "vite");
        assert!(!is_security_branch(group, &custom), "{custom}");
        assert!(!custom.starts_with(&format!("{own}/")), "{custom}");
    }

    #[test]
    fn a_breaking_branch_depends_only_on_its_provider_and_package() {
        // `foo` updating `bar-baz` and `foo-bar` updating `baz`.
        assert_ne!(
            split_branch("mise/upgrade-deps", "foo", "bar-baz"),
            split_branch("mise/upgrade-deps", "foo-bar", "baz")
        );
        assert!(valid_branch(&split_branch(
            "mise/upgrade-deps",
            "docker",
            "ghcr.io/jdx/mise"
        )));
        // A name that already reads like a hashed one is hashed too.
        let hashed = split_branch("mise/upgrade-deps", "npm", "@scope/bar");
        let suffix = hashed.rsplit('/').next().unwrap();
        assert_ne!(
            hashed,
            split_branch("mise/upgrade-deps", "npm", suffix),
            "{suffix}"
        );
        // So is the bare hash of a name branch_part empties.
        let empty = branch_key(".");
        assert_eq!(empty.len(), 8, "{empty}");
        assert_ne!(branch_key(&empty), empty);
    }

    #[test]
    fn a_bump_group_leaves_what_it_cannot_raise_to_a_later_group() {
        let bump = group(
            r#"
            cargo = ["*"]
            bump = true
            "#,
        );
        let refresh = group(r#"cargo = ["*"]"#);
        let claims = claim(&[("bump", &bump), ("refresh", &refresh)], &universe());
        assert_eq!(claims[0].providers["cargo"], Selection::All);
        assert_eq!(claims[1].providers["cargo"], only(&["aube-lock"]));
    }

    #[test]
    fn a_built_in_group_has_a_name_a_group_can_have() {
        let pattern = regex::Regex::new(GROUP_NAME_PATTERN).unwrap();
        let mut taken = IndexMap::new();
        taken.insert("tools".to_string(), UpgradePrGroup::default());
        let providers = [
            "cargo",
            "github-actions",
            "foo__bar",
            "foo_bar",
            "foo/bar",
            "foo-bar",
            "_x_",
            "a._b",
            "Cargo",
            "Tools",
            "...",
            "__",
        ];
        for provider in providers {
            let name = group_name(provider, &taken);
            assert!(pattern.is_match(&name), "{provider}: {name}");
            assert!(
                !taken.keys().any(|other| other.eq_ignore_ascii_case(&name)),
                "{provider}: {name}"
            );
            taken.insert(name, UpgradePrGroup::default());
        }
        assert!(taken.contains_key("cargo"));
        assert!(taken.contains_key("github-actions"));
        assert!(taken.contains_key("foo_bar"));
    }

    #[test]
    fn no_group_branch_is_another_groups_breaking_branch() {
        let pattern = regex::Regex::new(GROUP_NAME_PATTERN).unwrap();
        // A group named like another's breaking branch is no group.
        assert!(!pattern.is_match("deps--cargo-tokio"));
        for name in ["tools", "cargo-aube", "node_22", "v1.2"] {
            assert!(pattern.is_match(name), "{name}");
        }
        for name in ["a--b", "a..b", "a-", "-a", "a.", "a/b", ""] {
            assert!(!pattern.is_match(name), "{name}");
        }
        // `deps` and `deps-api` keep `api-client` and `client` apart.
        assert_ne!(
            split_branch("mise/upgrade-deps", "npm", "api-client"),
            split_branch("mise/upgrade-deps-api", "npm", "client")
        );
    }

    #[test]
    fn a_rebased_branch_runs_the_group_it_belongs_to() {
        let config = UpgradePrsConfig {
            groups: IndexMap::from([
                ("deps".to_string(), UpgradePrGroup::default()),
                ("deps-api".to_string(), UpgradePrGroup::default()),
            ]),
            ..Default::default()
        };
        let owner = |branch: &str| owning_group(&config, branch).ok();
        assert_eq!(owner("mise/upgrade-deps").as_deref(), Some("deps"));
        assert_eq!(owner("mise/upgrade-deps-api").as_deref(), Some("deps-api"));
        let split = split_branch("mise/upgrade-deps-api", "npm", "client");
        assert_eq!(owner(&split).as_deref(), Some("deps-api"));
        let split = split_branch("mise/upgrade-deps", "npm", "api-client");
        assert_eq!(owner(&split).as_deref(), Some("deps"));
        assert_eq!(owner("mise/upgrade-dep"), None);
        assert_eq!(owner("mise/upgrade"), None);
        assert_eq!(owner("main"), None);
    }

    #[test]
    fn branches_are_checked_as_git_checks_them() {
        assert!(valid_branch("mise/upgrade-deps--npm/types-node"));
        for name in [
            "mise/upgrade-a.lock",
            "mise/upgrade-a.",
            "mise/upgrade-a..b",
            "mise//upgrade",
            "-mise",
            "mise/.upgrade",
            "mise upgrade",
            "mise/upgrade-a@{b}",
        ] {
            assert!(!valid_branch(name), "{name}");
        }
    }

    #[test]
    fn together_keeps_breaking_packages_in_the_group() {
        let packages = [
            package("cargo", "serde", false),
            package("cargo", "tokio", true),
        ];
        let Split { separate, together } =
            split_breaking("mise/upgrade-cargo", Breaking::Together, &packages);
        assert!(separate.is_empty());
        assert_eq!(together["cargo"], ["serde", "tokio"]);
    }

    #[test]
    fn grouped_puts_every_breaking_package_on_one_branch() {
        let packages = [
            package("cargo", "serde", false),
            package("cargo", "sigstore-types", true),
            package("cargo", "sigstore-verify", true),
        ];
        let group = "mise/upgrade-deps";
        let Split { separate, together } = split_breaking(group, Breaking::Grouped, &packages);
        assert_eq!(
            separate.keys().collect_vec(),
            ["mise/upgrade-deps--breaking"]
        );
        assert_eq!(separate[0].len(), 2);
        assert_eq!(together["cargo"], ["serde"]);
        // Git takes no branch below it, such as a provider of that name would get.
        let custom = split_branch(group, BREAKING, "vite");
        assert!(
            !custom.starts_with("mise/upgrade-deps--breaking/"),
            "{custom}"
        );
        // The one for advisories is still one for advisories.
        let own = security_branch(group);
        let Split { separate, .. } = split_breaking(&own, Breaking::Grouped, &packages);
        assert!(
            separate
                .keys()
                .all(|branch| is_security_branch(group, branch))
        );
    }

    #[test]
    fn a_package_breaking_in_one_manifest_moves_as_a_whole() {
        // The same crate in two workspace members, breaking in one.
        let packages = [
            package("cargo", "tokio", false),
            package("cargo", "tokio", true),
        ];
        let Split { separate, together } =
            split_breaking("mise/upgrade-cargo", Breaking::Separate, &packages);
        assert_eq!(separate.len(), 1);
        assert!(together["cargo"].is_empty());
    }

    #[test]
    fn branch_parts_keep_only_safe_characters() {
        assert_eq!(branch_part("@types/node"), "types-node");
        assert_eq!(branch_part("ghcr.io/jdx/mise"), "ghcr.io-jdx-mise");
        assert_eq!(branch_part("serde_json"), "serde_json");
        assert_eq!(branch_part(".-weird..name.lock"), "weird.name-lock");
    }

    #[test]
    fn groups_are_selected_by_glob_in_written_order() {
        let names = ["tools", "cargo-aube", "cargo-usage", "cargo"].map(String::from);
        let none = BTreeSet::new();
        let picked = select(names.iter(), &none, &["cargo-*".into()]).unwrap();
        assert_eq!(picked, ["cargo-aube", "cargo-usage"]);
        assert_eq!(select(names.iter(), &none, &[]).unwrap().len(), 4);
        assert!(select(names.iter(), &none, &["nope".into()]).is_err());
        // Every group, also in a project that has none.
        assert_eq!(select(names.iter(), &none, &["*".into()]).unwrap().len(), 4);
        assert!(select([].iter(), &none, &["*".into()]).unwrap().is_empty());
        // A group that was left out can be named, and gives nothing.
        let left_out = BTreeSet::from(["nope".to_string()]);
        let picked = select(names.iter(), &left_out, &["nope".into()]).unwrap();
        assert!(picked.is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn an_escaped_brace_does_not_end_an_alternation() {
        assert_eq!(split_globs(r"{cargo,\},tools}"), [r"{cargo,\},tools}"]);
    }

    #[test]
    fn a_group_pattern_can_be_a_comma_separated_list() {
        let names = ["tools", "cargo-aube", "cargo-usage", "cargo"].map(String::from);
        let none = BTreeSet::new();
        let picked = select(names.iter(), &none, &["cargo, tools".into()]).unwrap();
        assert_eq!(picked, ["tools", "cargo"]);
        let picked = select(names.iter(), &none, &["cargo-{aube,usage},tools".into()]).unwrap();
        assert_eq!(picked, ["tools", "cargo-aube", "cargo-usage"]);
        assert!(select(names.iter(), &none, &["tools,nope".into()]).is_err());
        assert_eq!(split_globs(" a ,, {b,c} ,"), ["a", "{b,c}"]);
        // A value with no globs in it fails rather than select every group.
        assert!(select(names.iter(), &none, &[",".into()]).is_err());
        assert!(select(names.iter(), &none, &["tools".into(), " ".into()]).is_err());
        // A comma inside a character class belongs to the glob.
        assert_eq!(split_globs("cargo-[a,u]*,tools"), ["cargo-[a,u]*", "tools"]);
        let picked = select(names.iter(), &none, &["cargo-[a,u]*".into()]).unwrap();
        assert_eq!(picked, ["cargo-aube", "cargo-usage"]);
        // So does one after a class's literal `]`, and an unfinished glob
        // is kept whole for globset to reject.
        assert_eq!(split_globs("cargo-[]a,]*,tools"), ["cargo-[]a,]*", "tools"]);
        assert_eq!(split_globs("tools,cargo-{a,b"), ["tools", "cargo-{a,b"]);
        assert!(select(names.iter(), &none, &["tools,cargo-{a,b".into()]).is_err());
    }

    #[test]
    fn single_package_matches_one_package_across_manifests() {
        let pkg = |provider: &str, name: &str, to: Option<&str>| Package {
            provider: provider.to_string(),
            path: None,
            name: name.to_string(),
            from: None,
            to: to.map(str::to_string),
            breaking: false,
            shown: None,
        };
        let same = [
            pkg("cargo", "serde", Some("1.0.200")),
            pkg("cargo", "serde", Some("1.0.200")),
        ];
        assert_eq!(
            single_package(&same).map(package_title).as_deref(),
            Some("Update serde to 1.0.200")
        );
        let diff_to = [
            pkg("cargo", "serde", Some("1.0.200")),
            pkg("cargo", "serde", Some("2.0.0")),
        ];
        assert!(single_package(&diff_to).is_none());
        let diff_name = [
            pkg("cargo", "serde", Some("1.0.200")),
            pkg("cargo", "tokio", Some("1.0.200")),
        ];
        assert!(single_package(&diff_name).is_none());
        let wildcard = [pkg("go", "*", None)];
        assert!(single_package(&wildcard).is_none());
        assert!(single_package(&[]).is_none());
    }
}
