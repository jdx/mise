//! The built-in providers that plan their edits before writing any: they read
//! the project's files, look up releases, and hand back whole-file edits or
//! new gitlinks. mise previews, applies, groups and publishes those the same
//! way for every provider, so a new one only has to implement [`Planner`].
//!
//! To add one, write its module, add it to [`PLANNERS`], and add its name to
//! `UPGRADE_PROVIDERS` in `crates/mise-config/src/deps.rs`. The tests here
//! fail while the two lists disagree.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use itertools::Itertools;
use jdx_err::{Result, bail};
use jiff::Timestamp;
use serde::Serialize;

use super::known::{InUse, ReadAt};
use super::submodules::{self, Gitlinks};
use super::{
    DepsUpgrade, PlannedChange, Settings, SettingsExt, bump, ci, composer, flakes, gradle, helm,
    maven, nuget, requirements, terraform,
};

/// Every planner, in the order mise's own groups run them.
const PLANNERS: &[&dyn Planner] = &[
    &composer::Composer,
    &nuget::NuGet,
    &maven::Maven,
    &gradle::Gradle,
    &ci::actions::Actions,
    &ci::docker::Docker,
    &ci::docker::Kubernetes,
    &helm::Helm,
    &submodules::Submodules,
    &flakes::Flake,
    &terraform::Terraform,
    &requirements::Pip,
];

/// A provider that works out its edits ahead.
#[async_trait(?Send)]
pub(super) trait Planner: Sync {
    /// What `mise deps upgrade <name>` and a group call it.
    fn name(&self) -> &'static str;

    /// The title of a pull request with only its updates.
    fn title(&self) -> &'static str;

    /// The options it can honor. The others are refused before it plans.
    fn takes(&self) -> Takes;

    /// Whether the project at `root` has anything it updates, which gives the
    /// project a group of mise's own. It only reads the repository: nothing is
    /// downloaded, and no tool of the project's is run.
    fn used(&self, root: &Path) -> Result<bool>;

    /// Whether the project at `root` has anything a group that names this
    /// provider updates, where that is more than mise's own group does. Like
    /// `used`, it only reads the repository.
    fn used_by_name(&self, root: &Path) -> Result<bool> {
        self.used(root)
    }

    /// Whether `--all` leaves it out, because a project can have files like
    /// those it updates that are not its own to change.
    fn only_by_name(&self) -> bool {
        false
    }

    /// The files at `root` that hold the versions it moves, if it has files of
    /// its own for that. When the project's own provider updates one of them,
    /// mise's groups leave this one out.
    fn locks(&self, _root: &Path) -> Result<Vec<PathBuf>> {
        Ok(vec![])
    }

    /// What to change at `root`, which is canonical. It writes nothing there.
    async fn plan(&self, root: &Path, opts: &DepsUpgrade) -> Result<Plan>;

    /// Whether there are packages that only move with `--bump`, which `names`
    /// then leaves out without it.
    fn has_bump_only(&self) -> bool {
        false
    }

    /// The packages it moves whose advisories mise can look up, for a provider that
    /// [`super::group::has_advisories`] names and that has no lookup of its own.
    async fn in_use(&self, _root: &Path, _opts: &DepsUpgrade) -> Result<InUse> {
        bail!("mise cannot look up advisories for {}", self.name())
    }

    /// The versions of `name` in the files as `read` has them, or None when that
    /// is not known. OSV can be asked about each of them.
    async fn versions_at(
        &self,
        _root: &Path,
        _exclude: &[PathBuf],
        _name: &str,
        _read: ReadAt<'_>,
    ) -> Result<Option<BTreeSet<String>>> {
        Ok(None)
    }

    /// The names of the packages an update could move, which the globs of a
    /// group match. One that can read them from the files does so here.
    async fn names(&self, root: &Path, opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
        let plan = self.plan(root, opts).await?;
        // The names of the others are not known.
        plan.ensure_verified()?;
        Ok(plan.changes.into_iter().map(|change| change.name).collect())
    }
}

/// The options a planner honors, besides `--package` and `--exclude-package`,
/// which each one does.
#[derive(Debug, Clone, Copy)]
pub(super) struct Takes {
    /// `--bump`: there are updates it makes only when asked.
    pub bump: bool,
    /// `--minimum-release-age` and `--age-exclude`: it can tell when what it
    /// moves to was published.
    pub release_age: bool,
    /// `--exclude-path`.
    pub exclude_path: bool,
}

/// One package or reference a plan moves.
#[derive(Serialize)]
pub(super) struct Change {
    /// The file it is in, relative to the project.
    pub path: PathBuf,
    pub name: String,
    pub from: String,
    pub to: String,
    pub breaking: bool,
    /// Whether it stays as it is because no newer release is old enough.
    pub deferred: bool,
    /// Whether that is because nothing says when the newer release came out.
    #[serde(skip)]
    pub undated: bool,
    /// See `PlannedChange::shown`.
    #[serde(skip)]
    pub shown: Option<(String, String)>,
    /// See `PlannedChange::release`.
    #[serde(skip)]
    pub release: Option<String>,
}

impl Change {
    /// The version it moves to, as a description names it.
    pub(super) fn shown_to(&self) -> &str {
        self.shown.as_ref().map_or(&self.to, |(_, to)| to)
    }

    fn into_planned(self, planner: &'static str) -> PlannedChange {
        PlannedChange {
            path: self.path,
            name: self.name,
            from: self.from,
            to: self.to,
            shown: self.shown,
            release: self.release,
            planner: Some(planner),
        }
    }
}

/// What a planner wants to change.
#[derive(Default)]
pub(super) struct Plan {
    pub changes: Vec<Change>,
    edits: BTreeMap<PathBuf, (String, String)>,
    links: BTreeMap<PathBuf, PathBuf>,
    /// The commits to record for submodules, for a plan at the root of the
    /// repository.
    pub gitlinks: Gitlinks,
    /// Why some packages stay as they are: their releases could not be read, so
    /// nothing says whether they are up to date.
    pub unverified: Vec<String>,
}

impl Plan {
    /// Replaces the contents of `path`, relative to `root`. An edit that
    /// changes nothing marks an input: a file the plan depends on, which has
    /// to be the same when the plan is applied.
    pub(super) fn edit(&mut self, root: &Path, path: &Path, before: String, after: String) {
        self.edits.insert(root.join(path), (before, after));
    }

    /// Marks the symlink at `path`, relative to `root`, as an input that has to
    /// lead to `target` when the plan is applied.
    pub(super) fn link(&mut self, root: &Path, path: &Path, target: &Path) {
        self.links.insert(root.join(path), root.join(target));
    }

    /// Fails unless every package could be looked up.
    fn ensure_verified(&self) -> Result<()> {
        if self.unverified.is_empty() {
            return Ok(());
        }
        bail!("{}", self.unverified.join("; "))
    }

    fn into_planned(self, planner: &'static str) -> super::Planned {
        let changes = self.changes.into_iter().filter(|change| !change.deferred);
        let changes = changes.map(|change| change.into_planned(planner)).collect();
        super::Planned {
            links: self.links,
            ..super::Planned::files(changes, self.edits, self.gitlinks)
        }
    }
}

/// The planner named `name`, if it is one of them.
pub(super) fn find(name: &str) -> Option<&'static dyn Planner> {
    PLANNERS.iter().copied().find(|p| p.name() == name)
}

/// The names of the planners `which` holds for, as a message lists them.
fn names_of(which: impl Fn(Takes) -> bool, or: &str) -> String {
    let names = PLANNERS.iter().filter(|p| which(p.takes()));
    names.map(|p| p.name()).join(or)
}

/// The names of the planners that take `--exclude-path`.
pub(super) fn excluding_paths() -> String {
    names_of(|takes| takes.exclude_path, " or ")
}

/// What planners are looked for.
#[derive(Debug, Clone, Copy)]
pub(super) enum Wanted<'a> {
    /// The ones that get a group of mise's own.
    Own,
    /// These, which groups name.
    Named(&'a BTreeSet<String>),
    /// The ones that `mise deps upgrade --all` runs.
    All,
}

/// The planners `--all` leaves out that have something to update at `root`.
pub(super) fn found_only_by_name(root: &Path) -> Vec<&'static str> {
    let planners = PLANNERS.iter().filter(|planner| planner.only_by_name());
    // This is for a hint, so files that cannot be read do not matter.
    let used = planners.filter(|planner| planner.used_by_name(root).unwrap_or(false));
    used.map(|planner| planner.name()).collect()
}

/// The planners with something to update at `root` that are `wanted`. Not the ones
/// with a lock file that is `owned` by a provider of the project's.
pub(super) fn found(
    root: &Path,
    wanted: Wanted,
    owned: impl Fn(&Path) -> bool,
) -> Result<Vec<(&'static str, Takes)>> {
    let root = dunce::canonicalize(root)?;
    let used = |planner: &&&dyn Planner| {
        if let Ok(locks) = planner.locks(&root)
            && locks.iter().any(|lock| owned(&root.join(lock)))
        {
            return false;
        }
        // Files that cannot be read still get their group, which reports that
        // and leaves the others to run.
        let used = match wanted {
            Wanted::Own => planner.used(&root),
            Wanted::Named(named) if !named.contains(planner.name()) => return false,
            Wanted::All if planner.only_by_name() => return false,
            Wanted::Named(_) | Wanted::All => planner.used_by_name(&root),
        };
        used.unwrap_or_else(|err| {
            debug!("looking for {} updates: {err:#}", planner.name());
            true
        })
    };
    let found = PLANNERS.iter().filter(used);
    Ok(found.map(|p| (p.name(), p.takes())).collect())
}

/// The newest release the options allow, or None when any will do.
pub(super) fn cutoff(opts: &DepsUpgrade) -> Result<Option<Timestamp>> {
    let age = opts.minimum_release_age.as_deref();
    if age.is_some_and(|age| crate::duration::parse_duration(age).is_ok_and(|d| d.is_zero())) {
        return Ok(None);
    }
    crate::install_before::resolve_cli_minimum_release_age(age)
}

/// Refuses an option `planner` would have to ignore.
fn check_options(planner: &dyn Planner, opts: &DepsUpgrade) -> Result<()> {
    let (name, takes) = (planner.name(), planner.takes());
    if opts.bump && !takes.bump {
        bail!("{name} has nothing to bump; leave out --bump, or `bump = true` in its group");
    }
    if !takes.release_age && cutoff(opts)?.is_some() {
        bail!(
            "{name} cannot enforce a minimum release age; use --minimum-release-age 0s, or `minimum_release_age = \"0s\"` in a group of its own"
        );
    }
    Ok(())
}

/// Refuses to plan at all where the settings do.
pub(super) fn ensure_allowed() -> Result<()> {
    Settings::get().ensure_experimental("project dependency upgrades")?;
    Settings::ensure_not_safe("project dependency upgrades")
}

async fn plan(planner: &dyn Planner, opts: &DepsUpgrade) -> Result<Plan> {
    ensure_allowed()?;
    check_options(planner, opts)?;
    planner.plan(&dunce::canonicalize(".")?, opts).await
}

/// The names of the packages the update could move.
pub(super) async fn names(planner: &dyn Planner, opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
    ensure_allowed()?;
    planner.names(&dunce::canonicalize(".")?, opts).await
}

/// Plans the update without printing or writing it, for a pull request
/// group: each change with whether it is breaking, the edits to write, and why
/// some packages could not be looked up.
pub(super) async fn plan_group(
    planner: &dyn Planner,
    opts: &DepsUpgrade,
) -> Result<(Vec<(PlannedChange, bool)>, super::Planned, Vec<String>)> {
    let mut plan = plan(planner, opts).await?;
    let unverified = std::mem::take(&mut plan.unverified);
    let breaking = plan.changes.iter().filter(|change| !change.deferred);
    let breaking = breaking.map(|change| change.breaking).collect_vec();
    let planned = plan.into_planned(planner.name());
    let changes = planned.changes.iter().cloned().zip(breaking).collect();
    Ok((changes, planned, unverified))
}

/// Plans and prints the update. With `--pr`, or as one of several providers, it
/// returns the edits for the caller to write; otherwise it writes them, or only previews.
pub(super) async fn run(
    planner: &dyn Planner,
    opts: &DepsUpgrade,
) -> Result<Option<super::Planned>> {
    if opts.json && !opts.dry_run {
        bail!("--json requires --dry-run")
    }
    let plan = plan(planner, opts).await?;
    plan.ensure_verified()?;
    if opts.json {
        miseprintln!("{}", serde_json::to_string(&plan.changes)?);
        return Ok(None);
    }
    for change in &plan.changes {
        let path = change.path.display();
        if change.deferred {
            // An image is written with its name, and a chart's version is not.
            let kept = match change.from.starts_with(&change.name) {
                true => change.from.clone(),
                false => format!("{} {}", change.name, change.from),
            };
            let why = match change.undated {
                true => "its release age could not be checked",
                false => "no eligible release found",
            };
            info!("{path}: keeping {kept}: {why}");
            continue;
        }
        let Change { name, from, to, .. } = change;
        miseprintln!("{path}: {name} {from} -> {to}");
    }
    // A preview of several providers also checks that they fit together.
    if opts.all || opts.listed {
        return Ok(Some(plan.into_planned(planner.name())));
    }
    if opts.dry_run {
        return Ok(None);
    }
    if opts.pr {
        return Ok(Some(plan.into_planned(planner.name())));
    }
    bump::check_links(&plan.links)?;
    bump::commit(&plan.edits)?;
    if !plan.gitlinks.is_empty() {
        submodules::apply(&dunce::canonicalize(".")?, &plan.gitlinks)?;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_upgrade_provider_is_listed_in_the_config_schema() {
        let managers = super::super::BUILT_IN.iter().map(|(name, _, _)| *name);
        let ours = managers.chain(PLANNERS.iter().map(|p| p.name()));
        let listed = mise_config::deps::UPGRADE_PROVIDERS.iter().copied();
        assert_eq!(
            ours.collect::<BTreeSet<_>>(),
            listed.collect::<BTreeSet<_>>()
        );
    }
}
