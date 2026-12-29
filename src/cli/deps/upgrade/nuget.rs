//! Updates the versions of NuGet packages in project files, shared MSBuild
//! files, global.json and the manifest of .NET tools. mise asks the package
//! sources itself, so .NET is needed only for a packages.lock.json.
mod config;
mod feed;
mod lock;
mod project;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use futures_util::{StreamExt, TryStreamExt, stream};
use itertools::Itertools;
use jdx_err::{OptionExt, Result, WrapErr, ensure};

use self::config::Settings;
use self::project::Project;
use self::version::Version;
use super::known::{InUse, Known, ReadAt};
use super::pins::{self, Choice, Pin, Registry, Release, Rules};
use super::planner::{Plan, Planner, Takes};
use super::tools::Tools;
use super::{DepsUpgrade, PlannedChange};
use crate::audit::nuget as version;

/// How often to refresh the lock files again without what turned out too new.
const ROUNDS: usize = 20;

pub(super) struct NuGet;

#[async_trait(?Send)]
impl Planner for NuGet {
    fn name(&self) -> &'static str {
        "nuget"
    }

    fn title(&self) -> &'static str {
        "Update NuGet packages"
    }

    fn takes(&self) -> Takes {
        Takes {
            bump: true,
            release_age: true,
            exclude_path: true,
        }
    }

    fn used(&self, root: &Path) -> Result<bool> {
        Ok(!Project::read(root, &[])?.pins.is_empty())
    }

    fn locks(&self, root: &Path) -> Result<Vec<PathBuf>> {
        let mut files = super::ci::included(root, &[])?;
        files.retain(|path| project::is_lock(path));
        Ok(files)
    }

    async fn plan(&self, root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
        // The project chooses the hosts, so none of them gets a netrc login.
        mise_util::untrusted_hosts::with_untrusted_url_scope(Box::pin(plan(root, opts))).await
    }

    async fn in_use(&self, root: &Path, opts: &DepsUpgrade) -> Result<InUse> {
        let found = async {
            let project = Project::read(root, &opts.exclude_path)?;
            // Without the sources, any of them could be private.
            if !project.sources.is_empty() {
                return Ok(InUse {
                    ecosystem: ECOSYSTEM,
                    ..Default::default()
                });
            }
            let tools = Tools::load(opts.pr).await?;
            let sources = Sources::read(root, &project, &tools)?;
            sources.in_use(project.pins.iter().collect()).await
        };
        mise_util::untrusted_hosts::with_untrusted_url_scope(Box::pin(found)).await
    }

    async fn versions_at(
        &self,
        root: &Path,
        exclude: &[PathBuf],
        name: &str,
        read: ReadAt<'_>,
    ) -> Result<Option<BTreeSet<String>>> {
        let copy = tempfile::tempdir()?;
        let project = Project::read(root, exclude)?;
        for path in project.files.keys() {
            let Some(text) = read(&root.join(path)) else {
                continue;
            };
            let path = copy.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap_or(copy.path()))?;
            std::fs::write(&path, text).wrap_err_with(|| format!("writing {}", path.display()))?;
        }
        let names = BTreeSet::from([name.to_string()]);
        let copied = Project::read(copy.path(), exclude)?;
        let versions = versions_in(&copied, &names);
        let current = versions_in(&project, &names);
        // The sources below are those of the project as it is now.
        if !copied.sources.is_empty() || has_other_config(root, &project, read)? {
            return Ok(None);
        }
        // Without one, it can still be there in a way mise does not read.
        if versions.is_empty() {
            return Ok(None);
        }
        let found = async {
            let sources = Sources::read(root, &project, &Tools::load(true).await?)?;
            sources.are_public(versions).await
        };
        let found = mise_util::untrusted_hosts::with_untrusted_url_scope(Box::pin(found)).await?;
        let (public, others): (Vec<_>, Vec<_>) = found
            .into_iter()
            .partition(|(_, is_public)| *is_public == Some(true));
        // The others can be private builds. One that the project has already is not
        // what an update is about, but nothing is known about a new one.
        if public.is_empty() || others.iter().any(|(used, _)| !current.contains(used)) {
            return Ok(None);
        }
        let versions = public.into_iter().map(|((_, version), _)| version);
        Ok(Some(versions.collect()))
    }

    async fn names(&self, root: &Path, opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
        Ok(Project::read(root, &opts.exclude_path)?.names())
    }
}

/// Whether a nuget.config for the files of `project` differs from what `read` has.
fn has_other_config(root: &Path, project: &Project, read: ReadAt) -> Result<bool> {
    let dirs = project
        .files
        .keys()
        .flat_map(|path| path.ancestors().skip(1));
    for dir in dirs.unique() {
        for name in config::NAMES {
            let path = root.join(dir).join(name);
            let current = path.exists().then(|| std::fs::read_to_string(&path));
            if current.transpose()? != read(&path) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// OSV's name for nuget.org.
const ECOSYSTEM: &str = "NuGet";

/// Packages, each with a version.
type Versions = BTreeSet<(String, String)>;

/// The packages that `changes` moved in the project at `root`: the versions that
/// are gone, and the ones it has of them now. A change names only one of the packages
/// that share a version. One with a version that is not known to be from nuget.org is
/// left out, as OSV can not be asked about it.
pub(super) async fn moved(root: &Path, changes: &[&PlannedChange]) -> Result<(Versions, Versions)> {
    let found = async {
        let project = Project::read(root, &[])?;
        if !project.sources.is_empty() {
            return Ok(Default::default());
        }
        let pins = project.pins.iter();
        let pins = pins.filter(|pin| changes.iter().any(|change| is_for(change, pin)));
        let pins = pins.collect_vec();
        let old = changes.iter().flat_map(|change| {
            let packages = moved_with(change, &pins).into_iter();
            packages.map(|package| (package, change.from.clone()))
        });
        let old: Versions = old.collect();
        let names = old.iter().map(|(name, _)| name.clone()).collect();
        let new = versions_in(&project, &names);
        let sources = Sources::read(root, &project, &Tools::load(true).await?)?;
        let found = sources.are_public(&old | &new).await?;
        let others = found.iter();
        let others = others.filter(|(_, is_public)| *is_public != Some(true));
        let others: BTreeSet<_> = others.map(|((name, _), _)| name).collect();
        let public = |versions: Versions| -> Versions {
            let versions = versions.into_iter();
            versions
                .filter(|(name, _)| !others.contains(name))
                .collect()
        };
        Ok((public(&old - &new), public(new)))
    };
    mise_util::untrusted_hosts::with_untrusted_url_scope(Box::pin(found)).await
}

/// Whether `change` can have been the one of `pin`, which has the new version.
fn is_for(change: &PlannedChange, pin: &Pin) -> bool {
    let has = pin.packages.contains(&change.name);
    has && pin.path == change.path && pin.version == change.to
}

/// The packages that `change` moved. Another place in the file can have had the new
/// version before, so these are only the ones in every place it can be about.
fn moved_with(change: &PlannedChange, pins: &[&Pin]) -> BTreeSet<String> {
    let pins = pins.iter().filter(|pin| is_for(change, pin));
    let packages = pins.map(|pin| pin.packages.clone());
    packages.reduce(|a, b| &a & &b).unwrap_or_default()
}

/// The versions that `project` has of `names`, each with the name as it is given.
fn versions_in(project: &Project, names: &BTreeSet<String>) -> Versions {
    let used = names.iter().flat_map(|name| {
        let has = |pin: &&Pin| pin.packages.iter().any(|p| p.eq_ignore_ascii_case(name));
        let pins = project.pins.iter().filter(has);
        pins.map(|pin| (name.clone(), pin.version.clone()))
    });
    used.collect()
}

/// The package sources of the project.
struct Sources {
    /// What applies to each package that has a pin, or None when the projects
    /// that use it do not agree.
    settings: BTreeMap<String, Option<Settings>>,
}

impl Sources {
    fn read(root: &Path, project: &Project, tools: &Tools) -> Result<Self> {
        let packages = project.pins.iter().flat_map(|pin| &pin.packages);
        let mut settings = BTreeMap::new();
        // Most packages are used in the same directories.
        for package in packages {
            let dirs = project.dirs(package);
            let found = project::settings(root, &dirs, package, &|name| tools.var(name))?;
            settings.insert(package.to_ascii_lowercase(), found);
        }
        Ok(Self { settings })
    }

    /// The packages of `pins` that are from nuget.org.
    async fn in_use(&self, pins: Vec<&Pin>) -> Result<InUse> {
        let used = pins.iter().flat_map(|pin| {
            let packages = pin.packages.iter();
            packages.map(|package| (package.clone(), pin.version.clone()))
        });
        let found = self.are_public(used.collect()).await?;
        Ok(InUse {
            ecosystem: ECOSYSTEM,
            is_complete: found.iter().all(|(_, is_public)| is_public.is_some()),
            packages: found
                .into_iter()
                .filter(|(_, is_public)| *is_public == Some(true))
                .map(|(used, _)| used)
                .collect(),
            pins: pins.into_iter().cloned().collect(),
        })
    }

    /// Whether each of `versions` is from nuget.org, or None when that is not known.
    async fn are_public(
        &self,
        versions: Versions,
    ) -> Result<Vec<((String, String), Option<bool>)>> {
        stream::iter(versions)
            .map(async |(package, version)| -> Result<_> {
                let settings = self.settings.get(&package.to_ascii_lowercase());
                let is_public = match settings.and_then(Option::as_ref) {
                    Some(settings) => {
                        let listing = feed::listing(settings, &package, &version).await?;
                        listing.is_public
                    }
                    None => None,
                };
                Ok(((package, version), is_public))
            })
            .buffered(pins::LOOKUPS)
            .try_collect()
            .await
    }
}

#[async_trait(?Send)]
impl Registry for Sources {
    async fn releases(&self, pin: &Pin, package: &str) -> Result<Option<Vec<Release>>> {
        let settings = self.settings.get(&package.to_ascii_lowercase());
        match settings.wrap_err("the package has no sources")? {
            Some(settings) => Ok(feed::listing(settings, package, &pin.version)
                .await?
                .releases),
            None => {
                warn_once!(
                    "keeping {package}: the projects that use it take it from different NuGet sources"
                );
                Ok(None)
            }
        }
    }

    fn compare(&self, a: &str, b: &str) -> Ordering {
        Version::parse(a).cmp(&Version::parse(b))
    }

    fn follows(&self, from: &str, to: &str) -> bool {
        let versions = Version::parse(from).zip(Version::parse(to));
        versions.is_some_and(|(from, to)| from.leads_to(&to))
    }

    fn breaking(&self, from: &str, to: &str) -> bool {
        let versions = Version::parse(from).zip(Version::parse(to));
        versions.is_some_and(|(from, to)| from.breaks(&to))
    }
}

async fn plan(root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
    let project = Project::read(root, &opts.exclude_path)?;
    let mut rules = Rules::new(opts)?;
    rules.check_named(&project.pins)?;
    if project.pins.is_empty() {
        return Ok(Plan::default());
    }
    if let Some(path) = project.sources.first() {
        warn_once!(
            "not updating NuGet packages: {} sets where they come from, and mise reads that only from nuget.config",
            path.display()
        );
        return Ok(Plan::default());
    }
    if let Some(path) = project.far_locks.first() {
        warn_once!(
            "not updating NuGet packages: NuGetLockFilePath in {} is not a packages.lock.json next to the project",
            path.display()
        );
        return Ok(Plan::default());
    }
    if let Some(path) = project.hidden_locks.first() {
        warn_once!(
            "not updating NuGet packages: {} is a link or ignored by Git, and mise does not refresh those; --exclude-path leaves it out",
            path.display()
        );
        return Ok(Plan::default());
    }
    let tools = Tools::load(opts.pr).await?;
    let sources = Sources::read(root, &project, &tools)?;
    let (files, pins) = (&project.files, &project.pins);
    // For the release age, only what can move counts.
    let used = pins
        .iter()
        .filter(|pin| opts.security || rules.selects(pin));
    let used = sources.in_use(used.collect_vec());
    rules.known = Known::find("nuget", opts, used).await?;
    let mut choices = rules.choices(pins, &sources).await?;
    for (pin, choice) in pins.iter().zip(&choices) {
        if matches!(choice, Choice::Move(_))
            && let Some(path) = project.unseen(&pin.path, &pin.packages)
        {
            jdx_err::bail!(
                "the lock file of {} has to change too, and it is not a packages.lock.json next to it",
                path.display()
            );
        }
    }
    let mut locks = BTreeMap::new();
    // If one changes in the project from here on, the update is refused rather
    // than that change lost.
    let before = lock::read(root, &project)?;
    // A preview does not run the project's tools.
    if !opts.dry_run && !project.locks.is_empty() {
        let mut rounds = 0;
        loop {
            let edits = pins::edited(files, pins, &choices);
            let moves = pins.iter().zip(&choices);
            let moves = moves.filter(|(_, choice)| matches!(choice, Choice::Move(_)));
            let packages = moves.flat_map(|(pin, _)| &pin.packages);
            let packages: BTreeSet<_> = packages.map(|p| p.to_ascii_lowercase()).collect();
            if packages.is_empty() {
                locks.clear();
                break;
            }
            locks = lock::refresh(root, &project, &before, &tools, &edits, &packages, opts)?;
            let moves = pins.iter().zip(&choices);
            let checked = moves.flat_map(|(pin, choice)| {
                let Choice::Move(release) = choice else {
                    return vec![];
                };
                let version = Version::parse(&release.version);
                let packages = pin.packages.iter();
                let packages = packages.map(|p| (p.to_ascii_lowercase(), version.clone()));
                packages.collect::<Vec<_>>()
            });
            let checked: Vec<_> = checked.collect();
            let given = (&project, &sources);
            let late = late(root, &tools, &rules, given, &packages, &checked, &locks).await?;
            if late.is_empty() {
                break;
            }
            rounds += 1;
            ensure!(
                rounds < ROUNDS,
                "found no update of the NuGet packages that keeps to the minimum release age"
            );
            for (pin, choice) in pins.iter().zip(&mut choices) {
                let mut packages = pin.packages.iter();
                if matches!(choice, Choice::Move(_))
                    && packages.any(|package| late.contains(&package.to_ascii_lowercase()))
                {
                    *choice = Choice::Wait;
                }
            }
        }
    }
    if let Some(path) = locks.iter().find_map(|(path, (before, after))| {
        (before != after && is_excluded(path, opts)).then_some(path)
    }) {
        jdx_err::bail!(
            "{} has to change too, and it is excluded; exclude its project as well",
            path.display()
        );
    }
    rules.warn_unfixed(pins, &choices);
    let mut plan = pins::plan(root, files, pins, &choices, &rules, &sources);
    for (path, (before, after)) in locks {
        plan.edit(root, &path, before, after);
    }
    Ok(plan)
}

fn is_excluded(path: &Path, opts: &DepsUpgrade) -> bool {
    let mut excluded = opts.exclude_path.iter();
    excluded.any(|p| path.starts_with(p.strip_prefix(".").unwrap_or(p)))
}

/// The ones of `packages` whose update brings along something too new, or that
/// is excluded. A lock has the packages that others need as well.
async fn late(
    root: &Path,
    tools: &Tools,
    rules: &Rules,
    (project, sources): (&Project, &Sources),
    packages: &BTreeSet<String>,
    checked: &[(String, Option<Version>)],
    locks: &BTreeMap<PathBuf, (String, String)>,
) -> Result<BTreeSet<String>> {
    let mut late = BTreeSet::new();
    for lock::Changed { path, moved, lost } in lock::moved(locks)? {
        if let Some(package) = lost.iter().find(|package| rules.excludes(package)) {
            jdx_err::bail!("the update removes {package}, which is excluded");
        }
        // The project next to a lock says where what is in it comes from.
        let dir = root.join(path.parent().unwrap_or(Path::new("")));
        let settings = config::read(&dir, &|name| tools.var(name))?;
        for moved in moved {
            let package = &moved.package;
            // What a version moved to is checked already. A range elsewhere can
            // give the same package another one, and another source another date.
            let version = Version::parse(&moved.version);
            let id = package.to_ascii_lowercase();
            let asked = sources.settings.get(&id).and_then(Option::as_ref);
            let same = asked
                .is_some_and(|asked| asked.sources_for(package) == settings.sources_for(package));
            if same && checked.contains(&(id, version.clone())) {
                continue;
            }
            ensure!(
                !rules.excludes(package),
                "the update needs {package} {}, which is excluded",
                moved.version
            );
            if !rules.has_deadline() {
                continue;
            }
            let listing = feed::listing(&settings, package, &moved.version).await?;
            let mut releases = listing.releases.unwrap_or_default().into_iter();
            let release = releases.find(|release| Version::parse(&release.version) == version);
            let published = release.and_then(|release| release.published);
            if rules.is_ripe(package, published) {
                continue;
            }
            let mut causes: BTreeSet<_> = moved.needed_by.intersection(packages).cloned().collect();
            // What an SDK adds has nothing in the lock that needs it.
            if causes.is_empty() {
                causes.extend(project.sdks.intersection(packages).cloned());
            }
            ensure!(
                !causes.is_empty(),
                "refreshing {} moves {package} to {}, {}",
                path.display(),
                moved.version,
                match published {
                    Some(_) => "which is newer than the minimum release age allows",
                    None => "and its sources do not say when that was released",
                }
            );
            late.extend(causes);
        }
    }
    Ok(late)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_source_makes_a_snapshot_unknown() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("lib")).unwrap();
        std::fs::write(dir.path().join("lib/a.csproj"), "<Project />").unwrap();
        let project = Project::read(dir.path(), &[]).unwrap();
        let differs = |at: &str, text: Option<&str>| {
            let at = dir.path().join(at);
            let read = |path: &Path| text.filter(|_| path == at).map(String::from);
            has_other_config(dir.path(), &project, &read).unwrap()
        };
        assert!(!differs("nuget.config", None));
        assert!(differs("nuget.config", Some("a")));
        assert!(differs("lib/NuGet.Config", Some("a")));
        assert!(!differs("other/nuget.config", Some("a")));
    }

    #[test]
    fn a_change_moves_what_shares_its_version() {
        let pin = |version: &str, packages: &[&str]| Pin {
            path: "a.csproj".into(),
            span: 0..1,
            version: version.into(),
            packages: packages.iter().map(|name| name.to_string()).collect(),
        };
        let change = PlannedChange {
            path: "a.csproj".into(),
            name: "A".into(),
            from: "0.9.0".into(),
            to: "1.0.0".into(),
            shown: None,
            release: None,
            planner: Some("nuget"),
        };
        let (shared, own, other) = (
            pin("1.0.0", &["A", "B"]),
            pin("1.0.0", &["A"]),
            pin("2.0.0", &["A", "C"]),
        );
        let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        let found = moved_with(&change, &[&shared, &other]);
        assert_eq!(found, names(&["A", "B"]));
        // B can have been at the new version all along.
        assert_eq!(moved_with(&change, &[&shared, &own]), names(&["A"]));
        assert_eq!(moved_with(&change, &[&other]), BTreeSet::new());
    }
}
