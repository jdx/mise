//! Updates the versions of NuGet packages in project files, shared MSBuild
//! files, global.json and the manifest of .NET tools. mise asks the package
//! sources itself, so .NET is needed only for a packages.lock.json.
mod config;
mod feed;
mod lock;
mod project;
mod version;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use jdx_err::{OptionExt, Result, ensure};

use self::config::Settings;
use self::project::Project;
use self::version::Version;
use super::DepsUpgrade;
use super::pins::{self, Choice, Pin, Registry, Release, Rules};
use super::planner::{Plan, Planner, Takes};
use super::tools::Tools;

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

    async fn names(&self, root: &Path, opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
        Ok(Project::read(root, &opts.exclude_path)?.names())
    }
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
}

#[async_trait(?Send)]
impl Registry for Sources {
    async fn releases(&self, pin: &Pin, package: &str) -> Result<Option<Vec<Release>>> {
        let settings = self.settings.get(&package.to_ascii_lowercase());
        match settings.wrap_err("the package has no sources")? {
            Some(settings) => feed::releases(settings, package, &pin.version).await,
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
    let rules = Rules::new(opts)?;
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
            let releases = feed::releases(&settings, package, &moved.version).await?;
            let mut releases = releases.unwrap_or_default().into_iter();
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
