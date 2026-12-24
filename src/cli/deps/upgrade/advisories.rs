//! Known vulnerabilities in the packages a lockfile holds, looked up in
//! [OSV.dev](https://osv.dev): which ones an update fixes, for the pull
//! request's description, and which releases fix one, which do not have to
//! reach the release age. Only packages from public registries are looked up.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, LazyLock as Lazy, Mutex};

use eyre::Result;
use itertools::Itertools;
use semver::Version;

use super::{ProjectLock, group::planning_env};
use crate::audit::{self, Advisory, OsvPackage};
use crate::backend::{go_private_modules, npm_package_is_public};
use crate::cli::upgrade_pr::links::Source;
use crate::cli::upgrade_pr::lock_changes::{all_packages, public_packages};
use crate::config::Settings;

/// The most advisories a pull request lists.
const MAX_LISTED: usize = 50;

/// For each package, the releases that fix an advisory for a version the
/// lockfile holds.
pub(super) type Fixes = BTreeMap<String, BTreeSet<Version>>;

/// An advisory an update of a lockfile fixes.
pub(in crate::cli) struct Fixed {
    pub advisory: Advisory,
    pub package: String,
    /// The version that had it.
    pub version: String,
}

/// A locked version of a package, as OSV names it.
type Locked = (OsvPackage, String);

/// The versions the lockfile at `path` holds of packages from public
/// registries, whose names OSV can be asked about.
async fn locked(path: &Path, contents: &str) -> Result<BTreeSet<(String, String, &'static str)>> {
    let packages = public_packages(path, contents)?;
    let has = |wanted| packages.iter().any(|(_, _, source)| *source == wanted);
    let env = match has(Source::Npm) || has(Source::Go) {
        true => planning_env().await?,
        false => Default::default(),
    };
    // Without an answer from Go, any module could be private.
    let private = match has(Source::Go) {
        true => go_private_modules(&env.0).await,
        false => None,
    };
    let is_private = |module: &str| {
        let patterns = private.as_deref();
        patterns.is_none_or(|patterns| is_private_module(module, patterns))
    };
    let mut locked = BTreeSet::new();
    for (name, version, source) in packages {
        let ecosystem = match source {
            Source::CratesIo => "crates.io",
            Source::PyPi => "PyPI",
            Source::RubyGems => "RubyGems",
            Source::Go if !is_private(&name) => "Go",
            Source::Npm => {
                let root = path.parent().unwrap_or(Path::new("."));
                if !npm_package_is_public(&env.0, &env.1, root, &name).await? {
                    continue;
                }
                "npm"
            }
            Source::Go | Source::GitHub => continue,
        };
        locked.insert((name, version, ecosystem));
    }
    Ok(locked)
}

/// Whether one of `patterns` matches `module`, as Go does it: each is a glob for
/// the first elements of a module's path.
fn is_private_module(module: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| {
        let elements = pattern.split('/').count();
        let prefix = module.split('/').take(elements).join("/");
        // One that is no glob could be anything, so it counts as private.
        globset::GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_or(true, |glob| glob.compile_matcher().is_match(prefix))
    })
}

fn osv(packages: impl IntoIterator<Item = (String, String, &'static str)>) -> Vec<Locked> {
    let locked = packages.into_iter();
    locked
        // Go modules have no `v` there.
        .map(|(name, version, ecosystem)| {
            let version = match ecosystem {
                "Go" => version.trim_start_matches('v').to_string(),
                _ => version,
            };
            (OsvPackage::new(ecosystem, name), version)
        })
        .collect()
}

fn offline() -> bool {
    mise_util::network::offline(&Settings::get())
}

/// The advisories for the versions `before` holds and `after` does not, but for
/// the ones that also affect a version `after` holds of the same package.
pub(in crate::cli) async fn fixed(path: &Path, before: &str, after: &str) -> Result<Vec<Fixed>> {
    if offline() {
        return Ok(vec![]);
    }
    let old = locked(path, before).await?;
    let new = locked(path, after).await?;
    // One that now comes from elsewhere is still there.
    let all = all_packages(path, after)?;
    let gone = old
        .difference(&new)
        .filter(|(name, version, _)| !all.contains(&(name.clone(), version.clone())))
        .cloned()
        .collect_vec();
    if gone.is_empty() {
        return Ok(vec![]);
    }
    let names: BTreeSet<_> = gone.iter().map(|(name, ..)| name.clone()).collect();
    let still = new.into_iter().filter(|(name, ..)| names.contains(name));
    let (gone, still) = (osv(gone), osv(still));
    let ids = audit::advisory_ids(&gone).await?;
    if ids.iter().all(Vec::is_empty) {
        return Ok(vec![]);
    }
    let still_ids = audit::advisory_ids(&still).await?;
    let known = details(ids.iter().chain(&still_ids)).await?;
    let left: Vec<_> = still.iter().zip(&still_ids).collect();
    let mut fixed: Vec<Fixed> = vec![];
    for ((package, version), ids) in gone.iter().zip(&ids) {
        for advisory in ids.iter().filter_map(|id| known.get(id)) {
            let affects = |ids: &[String]| {
                let others = ids.iter().filter_map(|id| known.get(id));
                others.into_iter().any(|other| other.is_same(advisory))
            };
            let is_left = left
                .iter()
                .any(|((other, _), ids)| other == package && affects(ids));
            // One advisory can be in several databases, each with its own id.
            let is_listed = fixed.iter().any(|fixed| {
                fixed.package == package.name
                    && fixed.version == *version
                    && fixed.advisory.is_same(advisory)
            });
            if !is_left && !is_listed {
                fixed.push(Fixed {
                    advisory: advisory.clone(),
                    package: package.name.clone(),
                    version: version.clone(),
                });
            }
        }
    }
    fixed.truncate(MAX_LISTED);
    Ok(fixed)
}

/// The advisories with these ids, by id.
async fn details(ids: impl IntoIterator<Item = &Vec<String>>) -> Result<HashMap<String, Advisory>> {
    let ids = ids.into_iter().flatten().unique().cloned().collect_vec();
    let advisories = audit::advisories(ids.clone()).await?;
    Ok(ids.into_iter().zip(advisories).collect())
}

impl ProjectLock {
    /// Finds the releases that do not have to reach the release age: the ones
    /// that fix an advisory for a version the lockfile holds. A failed lookup
    /// only means that they wait.
    pub(super) async fn find_fixes(&mut self) {
        // The other package managers take no exception for one release.
        if self.cutoff.is_none() || !matches!(self.provider, "cargo" | "npm") || offline() {
            return;
        }
        match self.look_up_fixes().await {
            Ok(fixes) => self.fixes = fixes,
            Err(err) => warn!(
                "could not look up advisories for {}, so releases that fix one wait for the release age too: {err:#}",
                self.lockfile.display()
            ),
        }
    }

    async fn look_up_fixes(&self) -> Result<Arc<Fixes>> {
        // Planning a group reads the same lockfile for each of its pull requests.
        static FOUND: Lazy<Mutex<HashMap<String, Arc<Fixes>>>> = Lazy::new(Default::default);
        let contents = std::fs::read_to_string(&self.lockfile)?;
        let key = crate::hash::hash_to_str(&(&self.lockfile, &contents));
        if let Some(fixes) = FOUND.lock().unwrap().get(&key) {
            return Ok(fixes.clone());
        }
        let locked = osv(locked(&self.lockfile, &contents).await?);
        let ids = audit::advisory_ids(&locked).await?;
        let known = details(&ids).await?;
        let mut fixes = Fixes::new();
        for ((package, version), ids) in locked.iter().zip(&ids) {
            let advisories = ids.iter().filter_map(|id| known.get(id)).collect_vec();
            let fix_after = |version: &Version| {
                let advisories = advisories.iter();
                advisories
                    .filter_map(|a| a.fix_after(package, version))
                    .max()
            };
            if let Some(fix) = first_fix(version, fix_after) {
                debug!("{} {fix} fixes an advisory for {version}", package.name);
                fixes.entry(package.name.clone()).or_default().insert(fix);
            }
        }
        let fixes = Arc::new(fixes);
        FOUND.lock().unwrap().insert(key, fixes.clone());
        Ok(fixes)
    }

    /// The project's `own` exceptions to aube's release age, as aube prints
    /// them, and the releases that fix an advisory.
    pub(super) fn aube_exceptions(&self, own: &str) -> String {
        let fixes = self.fixes.iter().map(|(name, versions)| {
            let versions = versions.iter().join(" || ");
            format!("{name}@{versions}")
        });
        let own = Some(own.to_string()).filter(|own| !matches!(own.as_str(), "" | "undefined"));
        own.into_iter().chain(fixes).join(",")
    }

    /// Whether `version` of `name` is a release that need not reach the
    /// release age.
    pub(super) fn is_fix(&self, name: &str, version: &str) -> bool {
        self.fixes.get(name).is_some_and(|fixes| {
            Version::parse(version).is_ok_and(|version| fixes.contains(&plain(version)))
        })
    }
}

/// The first release after `version` with every fix there is for it, given the
/// release that fixes a version, if one does. That release can need another.
fn first_fix(version: &str, fix_after: impl Fn(&Version) -> Option<Version>) -> Option<Version> {
    let version = plain(Version::parse(version).ok()?);
    let mut fix = version.clone();
    while let Some(next) = fix_after(&fix).filter(|next| *next > fix) {
        fix = next;
    }
    (fix != version).then_some(fix)
}

/// `version` without its build metadata, which advisories leave out.
fn plain(mut version: Version) -> Version {
    version.build = semver::BuildMetadata::EMPTY;
    version
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_fix_covers_every_advisory() {
        // Each advisory affects the versions from one to another, which fixes it.
        let fix = |version: &str, advisories: &[(&str, &str)]| {
            let fix_after = |version: &Version| {
                let ranges = advisories.iter().map(|(from, to)| {
                    let parse = |v: &str| Version::parse(v).unwrap();
                    (parse(from), parse(to))
                });
                let mut inside = ranges.filter(|(from, to)| from <= version && version < to);
                inside.next().map(|(_, to)| to)
            };
            first_fix(version, fix_after).map(|fix| fix.to_string())
        };
        let first = ("1.0.0", "1.2.4");
        assert_eq!(fix("1.2.3", &[first]).as_deref(), Some("1.2.4"));
        // One that is fixed later, or only starts with the first fix.
        assert_eq!(
            fix("1.2.3", &[first, ("1.1.0", "1.3.0")]).as_deref(),
            Some("1.3.0")
        );
        assert_eq!(
            fix("1.2.3", &[first, ("1.2.4", "1.2.6")]).as_deref(),
            Some("1.2.6")
        );
        assert_eq!(fix("1.2.4", &[first]), None);
        assert_eq!(fix("1.2.3+build", &[first]).as_deref(), Some("1.2.4"));
        assert_eq!(fix("not semver", &[first]), None);
    }

    #[test]
    fn private_modules_are_told_as_go_does() {
        let private = |module: &str| {
            let patterns = ["github.com/acme", "*.corp.example"].map(str::to_string);
            is_private_module(module, &patterns)
        };
        assert!(private("github.com/acme/app"));
        assert!(private("git.corp.example/team/lib"));
        assert!(!private("github.com/acme-tools/app"));
        assert!(!private("corp.example/lib"));
    }
}
