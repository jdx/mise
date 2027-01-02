//! Known vulnerabilities in the packages a lockfile holds, looked up in
//! [OSV.dev](https://osv.dev): which ones an update fixes, for the pull
//! request's description, and which releases fix one, which do not have to
//! reach the release age. Only packages from public registries are looked up.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, LazyLock as Lazy, Mutex};

use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail};
use regex::Regex;
use semver::{Version, VersionReq};

use super::{PlannedChange, ProjectLock, group::planning_env, nuget};
use crate::audit::{self, Advisory, OsvPackage, Release};
use crate::backend::{go_private_modules, public_npm_names};
use crate::cli::upgrade_pr::links::Source;
use crate::cli::upgrade_pr::lock_changes::{all_packages, public_packages};
use crate::config::Settings;

/// The most advisories a pull request lists.
const MAX_LISTED: usize = 50;

/// What OSV knows about the packages in a lockfile.
#[derive(Debug, Clone, Default)]
pub(super) struct Fixes {
    /// For each package, the releases that fix an advisory for a version the
    /// lockfile holds.
    pub releases: BTreeMap<String, BTreeSet<Release>>,
    /// The same with the locked version that each release fixes an advisory for,
    /// which comes first.
    pub(super) by_version: BTreeMap<String, BTreeSet<(Release, Release)>>,
    /// For npm, the locked versions of packages with an advisory that an older one
    /// cannot be better than, such as a fix that an earlier run took.
    pub(super) kept: BTreeMap<String, BTreeSet<Release>>,
    /// The locked versions with an advisory.
    pub affected: BTreeSet<(String, String)>,
    /// The ones of those that an older version may be better than.
    pub worse: BTreeSet<(String, String)>,
    /// Whether every public package was looked up.
    pub is_complete: bool,
}

impl Fixes {
    /// Whether no release is excepted from the release age.
    pub(super) fn is_empty(&self) -> bool {
        self.releases.is_empty() && self.kept.is_empty()
    }

    /// Whether `version` of `name` has an advisory that an older one may not have,
    /// as a compromised release does.
    pub(super) fn is_worse(&self, name: &str, version: &str) -> bool {
        self.worse
            .contains(&(name.to_string(), version.to_string()))
    }

    /// What OSV knows about `locked`, all public packages if it `is_complete`.
    pub(super) async fn look_up(locked: &[Locked], is_complete: bool) -> Result<Self> {
        let ids = audit::advisory_ids(locked).await?;
        let known = details(&ids).await?;
        let held = |ids: &Vec<String>| -> Vec<Advisory> {
            ids.iter().filter_map(|id| known.get(id).cloned()).collect()
        };
        let mut versions: HashMap<OsvPackage, Vec<Held>> = HashMap::new();
        for ((package, version), ids) in locked.iter().zip(&ids) {
            if let Some(version) = Release::parse(&package.ecosystem, version) {
                let versions = versions.entry(package.clone()).or_default();
                versions.push((version, held(ids)));
            }
        }
        // A fix can have an advisory that the version before it had too.
        let is_worse = |package: &OsvPackage, version: &str, ids: &Vec<String>| {
            !ids.is_empty()
                && Release::parse(&package.ecosystem, version).is_none_or(|version| {
                    let advisories = held(ids);
                    // One whose details are missing says nothing.
                    advisories.len() < ids.len()
                        || !advisories
                            .iter()
                            .all(|a| a.affects_all_until(package, &version))
                })
        };
        let affected = locked.iter().zip(&ids).filter(|(_, ids)| !ids.is_empty());
        let affected = affected
            .map(|((package, version), _)| (package.name.clone(), version.clone()))
            .collect();
        let worse = locked.iter().zip(&ids);
        let worse = worse.filter(|((package, version), ids)| is_worse(package, version, ids));
        let worse: BTreeSet<_> = worse
            .map(|((package, version), _)| (package.name.clone(), version.clone()))
            .collect();
        let found = locked.iter().cloned().zip(&ids);
        let candidates = found.filter_map(|((package, version), ids)| {
            let locked = versions.get(&package).cloned().unwrap_or_default();
            Candidate::new(package, version, held(ids), locked)
        });
        let mut candidates = candidates.collect_vec();
        let mut fixes = Fixes {
            affected,
            worse,
            is_complete,
            ..Default::default()
        };
        for _ in 0..MAX_ROUNDS {
            if candidates.is_empty() {
                break;
            }
            let releases = candidates.iter();
            let releases = releases
                .map(|c| (c.package.clone(), c.fix.to_string()))
                .collect_vec();
            let ids = audit::advisory_ids(&releases).await?;
            let known = details(&ids).await?;
            let checked = std::mem::take(&mut candidates).into_iter().zip(&ids);
            for (candidate, ids) in checked {
                let name = candidate.package.name.clone();
                let fix = candidate.fix.clone();
                let version = candidate.version.clone();
                match candidate.check(ids.iter().filter_map(|id| known.get(id))) {
                    Checked::Safe => {
                        debug!("{name} {fix} fixes an advisory for a locked version");
                        let by_version = fixes.by_version.entry(name.clone()).or_default();
                        by_version.insert((version, fix.clone()));
                        fixes.releases.entry(name).or_default().insert(fix);
                    }
                    Checked::Later(candidate) => candidates.push(*candidate),
                    Checked::Unsafe(id) => debug!("{name} {fix} has {id}, so it waits"),
                }
            }
        }
        Ok(fixes)
    }
}

/// An advisory an update of a lockfile fixes.
pub(in crate::cli) struct Fixed {
    pub advisory: Advisory,
    pub package: String,
    /// The version that had it.
    pub version: String,
}

/// A locked version of a package, as OSV names it.
pub(super) type Locked = (OsvPackage, String);

/// The versions the lockfile at `path` holds of packages from public
/// registries, whose names OSV can be asked about. Only the packages `wanted`
/// names, if it names any. Also whether that is all of them: false when nothing said
/// whether some are public.
async fn locked(
    path: &Path,
    contents: &str,
    wanted: Option<&BTreeSet<String>>,
) -> Result<(BTreeSet<(String, String, &'static str)>, bool)> {
    let packages = public_packages(path, contents)?
        .into_iter()
        .filter(|(name, ..)| wanted.is_none_or(|wanted| wanted.contains(name)))
        .collect_vec();
    let has = |wanted| packages.iter().any(|(_, _, source)| *source == wanted);
    let (env, removed) = match has(Source::Npm) || has(Source::Go) {
        true => planning_env().await?,
        false => Default::default(),
    };
    // Without an answer from Go, any module could be private.
    let private = match has(Source::Go) {
        true => go_private_modules(&env, &removed).await,
        false => None,
    };
    let private = private.and_then(|patterns| module_globs(&patterns));
    let knows_modules = !has(Source::Go) || private.is_some();
    let npm = packages
        .iter()
        .filter(|(.., source)| *source == Source::Npm);
    let npm: BTreeSet<_> = npm.map(|(name, ..)| name.clone()).collect();
    let (npm, knows_npm) = match npm.is_empty() {
        true => (npm, true),
        false => public_npm_names(&env, &removed, path, npm).await?,
    };
    let ecosystem = |name: &str, source| match source {
        Source::CratesIo => Some("crates.io"),
        Source::PyPi => Some("PyPI"),
        Source::RubyGems => Some("RubyGems"),
        Source::Go => {
            let is_private = |globs: &Vec<_>| is_private_module(name, globs);
            private
                .as_ref()
                .is_some_and(|globs| !is_private(globs))
                .then_some("Go")
        }
        Source::Npm => npm.contains(name).then_some("npm"),
        Source::Packagist => Some("Packagist"),
        Source::GitHub => None,
    };
    let packages = packages.into_iter().filter_map(|(name, version, source)| {
        let ecosystem = ecosystem(&name, source)?;
        Some((name, version, ecosystem))
    });
    Ok((packages.collect(), knows_modules && knows_npm))
}

/// How many elements of a module's path a pattern is for, and what they match.
pub(in crate::cli) type ModuleGlob = (usize, Regex);

/// The patterns of private modules, or none when one is no glob and so could
/// be for any module.
pub(in crate::cli) fn module_globs(patterns: &[String]) -> Option<Vec<ModuleGlob>> {
    let globs = patterns.iter().map(|pattern| {
        let elements = pattern.split('/').count();
        Some((elements, go_glob(pattern)?))
    });
    globs.collect()
}

/// Whether one of `globs` matches `module`, as Go does it: each is for the
/// first elements of a module's path.
pub(in crate::cli) fn is_private_module(module: &str, globs: &[ModuleGlob]) -> bool {
    globs.iter().any(|(elements, glob)| {
        let prefix = module.split('/').take(*elements).join("/");
        glob.is_match(&prefix)
    })
}

/// What a pattern of Go's `path.Match` matches, which is not what a shell glob
/// does: `[!a]` is a `!` or an `a`, and `{` and `**` mean nothing special.
fn go_glob(pattern: &str) -> Option<Regex> {
    let mut chars = pattern.chars().peekable();
    let mut regex = String::from(r"\A(?s:");
    let literal = |c: char| format!(r"\x{{{:x}}}", c as u32);
    while let Some(c) = chars.next() {
        match c {
            '*' => regex.push_str("[^/]*"),
            '?' => regex.push_str("[^/]"),
            '\\' => regex.push_str(&literal(chars.next()?)),
            '[' => {
                regex.push('[');
                if chars.next_if_eq(&'^').is_some() {
                    regex.push('^');
                }
                loop {
                    regex.push_str(&literal(class_char(&mut chars)?));
                    if chars.next_if_eq(&'-').is_some() {
                        regex.push('-');
                        regex.push_str(&literal(class_char(&mut chars)?));
                    }
                    if chars.next_if_eq(&']').is_some() {
                        break;
                    }
                }
                regex.push(']');
            }
            c => regex.push_str(&literal(c)),
        }
    }
    regex.push_str(r")\z");
    Regex::new(&regex).ok()
}

/// The next character of a class such as `[a-z]`, either end of a range.
fn class_char(chars: &mut impl Iterator<Item = char>) -> Option<char> {
    match chars.next()? {
        '-' | ']' => None,
        '\\' => chars.next(),
        c => Some(c),
    }
}

/// The packages as OSV names them and their versions.
fn osv(packages: impl IntoIterator<Item = (String, String, &'static str)>) -> Vec<Locked> {
    let locked = packages.into_iter();
    locked
        .map(|(name, version, ecosystem)| {
            let version = osv_version(ecosystem, &version).to_string();
            (OsvPackage::new(ecosystem, name), version)
        })
        .unique()
        .collect()
}

/// A version from a lockfile as OSV writes it.
fn osv_version<'a>(ecosystem: &str, version: &'a str) -> &'a str {
    match ecosystem {
        // Go modules have no `v` there.
        "Go" => version.trim_start_matches('v'),
        // A gem's platform is no part of its version: `1.18.9-arm64-darwin`.
        "RubyGems" => version.split('-').next().unwrap_or_default(),
        _ => version,
    }
}

pub(super) fn offline() -> bool {
    mise_util::network::offline(&Settings::get())
}

/// The advisories for the versions `before` holds and `after` does not, but for
/// the ones that also affect a version `after` holds of the same package.
pub(in crate::cli) async fn fixed(path: &Path, before: &str, after: &str) -> Result<Vec<Fixed>> {
    if offline() {
        return Ok(vec![]);
    }
    // The packages that stay as they are need no lookup.
    let old: BTreeSet<_> = public_packages(path, before)?.into_iter().collect();
    let new: BTreeSet<_> = public_packages(path, after)?.into_iter().collect();
    let moved = old.symmetric_difference(&new);
    let moved = moved.map(|(name, ..)| name.clone()).collect();
    let (old, _) = locked(path, before, Some(&moved)).await?;
    let (new, _) = locked(path, after, Some(&moved)).await?;
    // One that now comes from elsewhere cannot be looked up, so nothing says that
    // it does not have the advisory too.
    let known: BTreeSet<_> = new
        .iter()
        .map(|(name, version, _)| (name, version))
        .collect();
    let all = all_packages(path, after)?;
    let unknown = all
        .iter()
        .filter(|(name, version)| !known.contains(&(name, version)));
    let unknown: BTreeSet<_> = unknown.map(|(name, _)| name).collect();
    let gone = old
        .difference(&new)
        .filter(|(name, ..)| !unknown.contains(name))
        .cloned()
        .collect_vec();
    if gone.is_empty() {
        return Ok(vec![]);
    }
    let names: BTreeSet<_> = gone.iter().map(|(name, ..)| name.clone()).collect();
    let still = new.into_iter().filter(|(name, ..)| names.contains(name));
    fixed_between(osv(gone), osv(still)).await
}

/// The advisories that updates of NuGet packages fix, in the project at `root`
/// after them.
pub(in crate::cli) async fn fixed_nuget(
    root: &Path,
    changes: &[PlannedChange],
) -> Result<Vec<Fixed>> {
    let changes = changes.iter();
    let changes = changes.filter(|change| change.planner == Some("nuget"));
    let changes = changes.collect_vec();
    if changes.is_empty() || offline() {
        return Ok(vec![]);
    }
    let (gone, still) = nuget::moved(root, &changes).await?;
    let named = |(name, version)| (name, version, "NuGet");
    fixed_between(
        osv(gone.into_iter().map(named)),
        osv(still.into_iter().map(named)),
    )
    .await
}

/// The advisories for the versions in `gone`, but for the ones that also affect a
/// version in `still` of the same package.
async fn fixed_between(gone: Vec<Locked>, still: Vec<Locked>) -> Result<Vec<Fixed>> {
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
        let has_exceptions = matches!(self.provider, "cargo" | "npm" | "uv" | "bundler" | "go");
        if self.cutoff.is_none() || !has_exceptions || offline() {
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

    /// The file that names the versions in use.
    pub(super) fn listing(&self) -> &Path {
        match self.provider {
            "go" => &self.manifest,
            _ => &self.lockfile,
        }
    }

    /// Has the update move only packages with an advisory. Unlike for the release
    /// age, a failed lookup is an error: nothing says there are none.
    pub(super) async fn only_vulnerable(&mut self) -> Result<()> {
        if offline() {
            bail!("mise is offline, so it cannot look up advisories");
        }
        self.fixes = self
            .look_up_fixes()
            .await
            .wrap_err_with(|| format!("looking up advisories for {}", self.lockfile.display()))?;
        self.security = Some(BTreeSet::new());
        Ok(())
    }

    /// The names of the packages with an advisory.
    pub(super) fn vulnerable(&self) -> BTreeSet<String> {
        let affected = self.fixes.affected.iter();
        affected.map(|(name, _)| name.clone()).collect()
    }

    /// The releases of `name` that fix an advisory.
    pub(super) fn fixes_of(&self, name: &str) -> impl Iterator<Item = &Release> {
        self.fixes.releases.get(name).into_iter().flatten()
    }

    /// Whether a bump may raise the requirement `current` of `name` to `version`. An
    /// update for advisories raises only one that a version with an advisory is
    /// locked for, to a fix later than that version or past it, and stays with the
    /// version's own line when that has one. With several such versions, one that needs
    /// another line is enough to leave it. What else is locked, for other packages, says
    /// nothing about it.
    pub(super) fn may_bump_to(&self, name: &str, current: &str, version: &str) -> bool {
        if self.security.is_none() {
            return true;
        }
        let is_for = |version: &str| {
            let Ok(Version {
                major,
                minor,
                patch,
                ..
            }) = Version::parse(version)
            else {
                return false;
            };
            // `1.2.3` is only that version for npm, and `^1.2.3` for Cargo.
            if self.provider == "npm" {
                nodejs_semver::Range::parse(current)
                    .is_ok_and(|range| range.satisfies(&(major, minor, patch).into()))
            } else {
                VersionReq::parse(current)
                    .is_ok_and(|range| range.matches(&Version::new(major, minor, patch)))
            }
        };
        let Some(version) = self.release(version) else {
            return false;
        };
        let has_fix = |locked: &Release| {
            // An older fix is one for another locked version.
            let later = || self.fixes_of(name).filter(|fix| *fix > locked);
            let is_near = later().any(|fix| fix.is_same_line(locked));
            later().any(|fix| *fix <= version) && (!is_near || version.is_same_line(locked))
        };
        let affected = self.fixes.affected.iter();
        let mut affected = affected
            .filter(|(n, locked)| n == name && is_for(locked))
            .filter_map(|(_, version)| self.release(version));
        affected.any(|locked| has_fix(&locked))
    }

    /// Has an update for advisories, which Cargo or embedded aube makes, not move
    /// `names` to a release that has one itself. They would take the newest that the
    /// requirement lets in, also past the fix.
    pub(super) async fn refuse_vulnerable(&mut self, names: &[String]) -> Result<()> {
        let (env, removed) = planning_env().await?;
        let registry_root = self.dependencies()?.registry_root;
        let mut releases = vec![];
        for name in names {
            let locked = self.fixes.affected.iter().filter(|(n, _)| n == name);
            let Some(oldest) = locked.filter_map(|(_, v)| self.release(v)).min() else {
                continue;
            };
            let versions = self
                .eligible_versions(name, &env, &removed, &registry_root)
                .await?;
            // A fix was checked: what it has, if anything, the locked version has too.
            let later = versions.into_iter().filter(|version| {
                !self.is_fix(name, version) && self.release(version).is_some_and(|v| v > oldest)
            });
            let package = OsvPackage::new(self.ecosystem(), name.clone());
            releases.extend(later.map(|version| (package.clone(), version)));
        }
        let ids = audit::advisory_ids(&releases).await?;
        let vulnerable = releases.into_iter().zip(ids);
        let vulnerable = vulnerable.filter(|(_, ids)| !ids.is_empty());
        Arc::make_mut(&mut self.limits)
            .refuse(vulnerable.map(|((package, version), _)| (package.name, version)));
        Ok(())
    }

    /// Whether every version of `name` in `contents`, a later version of its
    /// lockfile, is a fix or has no advisory.
    pub(in crate::cli) async fn is_fixed_in(&self, name: &str, contents: &str) -> Result<bool> {
        let Some(others) = self.others_in(name, contents) else {
            return Ok(false);
        };
        if others.is_empty() {
            return Ok(true);
        }
        // They can have an advisory that no version in the checkout has.
        let wanted = BTreeSet::from([name.to_string()]);
        let (known, _) = locked(self.listing(), contents, Some(&wanted)).await?;
        let known = osv(known).into_iter().filter(|(_, v)| others.contains(v));
        let known = known.collect_vec();
        // One that is not public cannot be looked up.
        let is_public = |version: &String| known.iter().any(|(_, v)| v == version);
        if !others.iter().all(is_public) {
            return Ok(false);
        }
        let ids = audit::advisory_ids(&known).await?;
        Ok(ids.iter().all(Vec::is_empty))
    }

    /// The versions of `name` in `contents` that are not known to be fixes. None
    /// when one is known to have an advisory, or it cannot be read.
    pub(super) fn others_in(&self, name: &str, contents: &str) -> Option<BTreeSet<String>> {
        let packages = all_packages(self.listing(), contents).ok()?;
        let versions = packages.iter().filter(|(package, _)| package == name);
        let versions = versions.map(|(_, version)| version).collect_vec();
        if versions.iter().any(|v| self.is_vulnerable(name, v)) {
            return None;
        }
        // Another registry can have a version that is not the release with the fix.
        let public = public_packages(self.listing(), contents).ok()?;
        let is_public = |version: &str| {
            let mut public = public.iter();
            public.any(|(package, v, _)| package == name && v == version)
        };
        let others = versions
            .into_iter()
            .filter(|v| !(self.is_fix(name, v) && is_public(v)));
        let others = others.map(|v| osv_version(self.ecosystem(), v).to_string());
        Some(others.collect())
    }

    fn is_vulnerable(&self, name: &str, version: &str) -> bool {
        let version = osv_version(self.ecosystem(), version);
        self.fixes
            .affected
            .contains(&(name.to_string(), version.to_string()))
    }

    /// Warns about the fixes that an update for advisories could not take.
    pub(super) fn report_left(&self) -> Result<()> {
        let Some(names) = &self.security else {
            return Ok(());
        };
        let path = self.listing();
        for (name, version) in all_packages(path, &std::fs::read_to_string(path)?)? {
            if !names.contains(&name) || !self.is_vulnerable(&name, &version) {
                continue;
            }
            let locked = self.release(&version);
            let fix = self
                .fixes_of(&name)
                .find(|fix| Some(*fix) > locked.as_ref());
            if let Some(fix) = fix {
                warn!(
                    "{name} {version} has an advisory that {fix} fixes, but a requirement or the release age holds that back"
                );
            }
        }
        Ok(())
    }

    /// Why the limits hold back every fix of `name`, if they do.
    pub(super) fn limited(&self, name: &str) -> Option<&'static str> {
        if self.limits.excludes(name) {
            return Some("exclude_packages leaves it out");
        }
        let mut fixes = self.fixes_of(name).peekable();
        let is_limited =
            fixes.peek().is_some() && !fixes.any(|fix| self.limits.allows_from(name, fix));
        is_limited.then_some("allowed_versions does not take that release")
    }

    async fn look_up_fixes(&self) -> Result<Arc<Fixes>> {
        // Planning a group reads the same lockfile for each of its pull requests.
        static FOUND: Lazy<Mutex<HashMap<String, Arc<Fixes>>>> = Lazy::new(Default::default);
        let path = self.listing();
        let contents = std::fs::read_to_string(path)?;
        let key = crate::hash::hash_to_str(&(path, &contents));
        if let Some(fixes) = FOUND.lock().unwrap().get(&key) {
            return Ok(fixes.clone());
        }
        let (locked, is_complete) = locked(path, &contents, None).await?;
        let locked = osv(locked);
        let mut fixes = Fixes::look_up(&locked, is_complete).await?;
        // Embedded aube moves a version back that is too young, but for these. The
        // others keep them, or say when one was published.
        if self.provider == "npm" {
            let packages = locked.iter().map(|(package, _)| package.clone());
            let packages = audit::known_packages(packages.unique().collect()).await;
            // The fixes do not depend on it.
            let packages = packages.unwrap_or_else(|err| {
                warn!(
                    "could not look up which packages in {} have advisories, so versions that are younger than the release age may move back: {err:#}",
                    self.lockfile.display()
                );
                Default::default()
            });
            for (package, version) in &locked {
                if !fixes
                    .worse
                    .contains(&(package.name.clone(), version.clone()))
                    && packages.contains(package)
                    && let Some(version) = self.release(version)
                {
                    let versions = fixes.kept.entry(package.name.clone()).or_default();
                    versions.insert(version);
                }
            }
        }
        let fixes = Arc::new(fixes);
        FOUND.lock().unwrap().insert(key, fixes.clone());
        Ok(fixes)
    }

    /// The project's `own` exceptions to aube's release age, as aube prints
    /// them, the packages exempt from it, the releases that fix an advisory, and
    /// the locked ones it must not move back.
    pub(super) fn aube_exceptions(&self, own: &str) -> String {
        let mut releases = self.fixes.releases.clone();
        for (name, versions) in &self.fixes.kept {
            let releases = releases.entry(name.clone()).or_default();
            releases.extend(versions.iter().cloned());
        }
        let fixes = releases.iter().map(|(name, versions)| {
            let versions = versions.iter().join(" || ");
            format!("{name}@{versions}")
        });
        let own = Some(own.to_string()).filter(|own| !matches!(own.trim(), "" | "undefined"));
        let exempt = self.age_exclude.iter().cloned();
        own.into_iter().chain(exempt).chain(fixes).join(",")
    }

    /// Whether `version` of `name` is a release that need not reach the
    /// release age.
    pub(super) fn is_fix(&self, name: &str, version: &str) -> bool {
        let fixes = self.fixes.releases.get(name);
        fixes.is_some_and(|fixes| self.release(version).is_some_and(|v| fixes.contains(&v)))
    }

    /// A version from the lockfile, to compare with others.
    pub(super) fn release(&self, version: &str) -> Option<Release> {
        let ecosystem = self.ecosystem();
        Release::parse(ecosystem, osv_version(ecosystem, version))
    }

    /// OSV's name for the ecosystem of its packages.
    pub(super) fn ecosystem(&self) -> &'static str {
        match self.provider {
            "cargo" => "crates.io",
            "uv" => "PyPI",
            "bundler" => "RubyGems",
            "go" => "Go",
            _ => "npm",
        }
    }
}

/// How many releases of a package are tried, each with an advisory of its own.
const MAX_ROUNDS: usize = 5;

/// A locked version and the advisories for it.
type Held = (Release, Vec<Advisory>);

/// A release that fixes what a locked version has an advisory for.
struct Candidate {
    package: OsvPackage,
    /// The locked version.
    version: Release,
    /// The advisories for the locked version.
    held: Vec<Advisory>,
    /// Every version of the package that the lockfile holds.
    locked: Vec<Held>,
    /// The ones for the releases tried since.
    new: Vec<Advisory>,
    fix: Release,
}

enum Checked {
    Safe,
    /// It has an advisory of its own, which a later release fixes.
    Later(Box<Candidate>),
    /// It has an advisory, with this id, that nothing fixes or that it was meant
    /// to fix.
    Unsafe(String),
}

impl Candidate {
    fn new(
        package: OsvPackage,
        version: String,
        held: Vec<Advisory>,
        locked: Vec<Held>,
    ) -> Option<Self> {
        let version = Release::parse(&package.ecosystem, &version)?;
        let candidate = Self {
            fix: version.clone(),
            new: vec![],
            package,
            version,
            held,
            locked,
        };
        candidate.with_first_fix()
    }

    fn with_first_fix(mut self) -> Option<Self> {
        let advisories = || self.held.iter().chain(&self.new);
        let fix_after = |version: &Release| {
            let fixes = advisories().filter_map(|a| a.fix_after(&self.package, version));
            fixes.max()
        };
        self.fix = first_fix(&self.version, fix_after)?;
        Some(self)
    }

    /// Whether the release may skip the release age, given its `advisories`.
    /// The wait is what keeps a compromised release out, so one with an advisory
    /// that the locked version does not have must not skip it. One that the
    /// locked version has too is no reason to wait: updating makes it no worse.
    /// That goes for each version in the lockfile that can move to the release: an
    /// older one, or a newer one that is itself too young and moves back. One that
    /// still has every advisory of the locked version fixes nothing, so it waits.
    fn check<'a>(mut self, advisories: impl Iterator<Item = &'a Advisory>) -> Checked {
        let advisories = advisories.cloned().collect_vec();
        let has = |held: &[Advisory], new: &Advisory| held.iter().any(|held| held.is_same(new));
        if self.held.iter().all(|held| has(&advisories, held)) {
            return Checked::Unsafe(self.held[0].id.clone());
        }
        let can_move = |version: &Release| *version < self.fix || version.is_same_line(&self.fix);
        let locked = self.locked.iter().filter(|(version, _)| can_move(version));
        let others = locked.map(|(_, held)| held).collect_vec();
        let is_held = |advisory: &Advisory| {
            has(&self.held, advisory) && others.iter().all(|held| has(held, advisory))
        };
        let new = advisories.into_iter().filter(|a| !is_held(a)).collect_vec();
        if new.is_empty() {
            return Checked::Safe;
        }
        let has_no_fix = |a: &&Advisory| {
            let next = a.fix_after(&self.package, &self.fix);
            next.is_none_or(|next| next <= self.fix)
        };
        if let Some(advisory) = new.iter().find(has_no_fix) {
            return Checked::Unsafe(advisory.id.clone());
        }
        let id = new[0].id.clone();
        self.new.extend(new);
        self.with_first_fix()
            .map_or(Checked::Unsafe(id), |later| Checked::Later(later.into()))
    }
}

/// The first release after `version` with every fix there is for it, given the
/// release that fixes a version, if one does. That release can need another.
fn first_fix(
    version: &Release,
    fix_after: impl Fn(&Release) -> Option<Release>,
) -> Option<Release> {
    let mut fix = version.clone();
    while let Some(next) = fix_after(&fix).filter(|next| *next > fix) {
        fix = next;
    }
    (fix != *version).then_some(fix)
}

/// OSV's name for the ecosystem of actions.
pub(super) const ACTIONS: &str = "GitHub Actions";

/// What OSV knows about actions. It does not match their versions itself, so
/// this holds every advisory there is, which also tells it no action's name.
pub(super) struct ActionAdvisories(Vec<Advisory>);

impl ActionAdvisories {
    /// None when offline. Planning several pull requests reads them once.
    pub(super) async fn read() -> Result<Option<Arc<Self>>> {
        static READ: Lazy<tokio::sync::Mutex<Option<Arc<ActionAdvisories>>>> =
            Lazy::new(Default::default);
        if offline() {
            return Ok(None);
        }
        let mut read = READ.lock().await;
        if read.is_none() {
            *read = Some(Arc::new(Self(audit::ecosystem_advisories(ACTIONS).await?)));
        }
        Ok(read.clone())
    }

    /// The advisories for an action at `version`, as its tag or the comment next
    /// to its commit gives it. A short one such as `v4` is a tag that moves, so
    /// only what affects every release it can stand for counts.
    fn affecting(&self, package: &OsvPackage, version: &str) -> Vec<Advisory> {
        self.of(package, version, Advisory::affects_all)
    }

    /// The advisories that an action at `version` can have: for a tag that moves,
    /// also what affects some of the releases it can stand for.
    fn possible(&self, package: &OsvPackage, version: &str) -> Vec<Advisory> {
        self.of(package, version, Advisory::affects_any)
    }

    /// The advisories for an action at `version`, which `affects` tells for a tag
    /// that moves, given the first and last release it can stand for.
    fn of(
        &self,
        package: &OsvPackage,
        version: &str,
        affects: impl Fn(&Advisory, &OsvPackage, &Release, &Release) -> bool,
    ) -> Vec<Advisory> {
        let Some(first) = Release::parse(ACTIONS, version) else {
            return vec![];
        };
        let numbers = version.trim_start_matches('v');
        let last = match numbers.matches('.').count() {
            _ if numbers.contains(['-', '+']) => None,
            0 => Some(format!("{numbers}.{0}.{0}", u32::MAX)),
            1 => Some(format!("{numbers}.{}", u32::MAX)),
            _ => None,
        };
        let last = last.and_then(|last| Release::parse(ACTIONS, &last));
        let affects = |advisory: &&Advisory| match &last {
            Some(last) => affects(advisory, package, &first, last),
            None => advisory.affects(package, &first),
        };
        self.0.iter().filter(affects).cloned().collect()
    }

    /// Whether it cannot be told if an action at `version`, such as a commit without a
    /// comment, has one of the advisories there are for it.
    pub(super) fn is_unknown(&self, name: &str, version: &str) -> bool {
        let package = action_package(name);
        Release::parse(ACTIONS, version).is_none() && self.0.iter().any(|a| a.is_about(&package))
    }

    /// Whether `version` of the action `name` has an advisory.
    pub(super) fn is_affected(&self, name: &str, version: &str) -> bool {
        !self.affecting(&action_package(name), version).is_empty()
    }

    /// What [`fixed_actions`] tells.
    fn fixed(
        &self,
        moved: Vec<(&str, &str, &str)>,
        used: &BTreeSet<(String, String)>,
    ) -> Vec<Fixed> {
        let mut fixed = vec![];
        for (name, from, to) in moved {
            let package = action_package(name);
            let others = used
                .iter()
                .filter(|(other, _)| action_repo(other).eq_ignore_ascii_case(&package.name));
            let versions = others.map(|(_, version)| version.as_str()).chain([to]);
            let versions = versions.collect_vec();
            // Nothing says what a commit without a version has.
            if versions
                .iter()
                .any(|version| Release::parse(ACTIONS, version).is_none())
            {
                continue;
            }
            let left = versions
                .iter()
                .flat_map(|version| self.possible(&package, version));
            let left = left.collect_vec();
            for advisory in self.affecting(&package, from) {
                if !left.iter().any(|left| left.is_same(&advisory)) {
                    fixed.push(Fixed {
                        advisory,
                        package: package.name.clone(),
                        version: from.to_string(),
                    });
                }
            }
        }
        fixed
    }

    /// For each repository of actions, as `used` spells it, the release that fixes an
    /// advisory for a version in `used`, and that version.
    pub(super) fn fixes(
        &self,
        used: &BTreeSet<(String, String)>,
    ) -> BTreeSet<(String, String, String)> {
        // GitHub ignores the case of a repository's name.
        type Used = Vec<(OsvPackage, String, Vec<Advisory>)>;
        let mut repos: BTreeMap<String, Used> = BTreeMap::new();
        for (name, version) in used {
            let package = action_package(name);
            let affecting = self.affecting(&package, version);
            repos
                .entry(package.name.to_ascii_lowercase())
                .or_default()
                .push((package, version.clone(), affecting));
        }
        let mut fixes = BTreeSet::new();
        for versions in repos.into_values() {
            let locked = versions.iter().filter_map(|(_, version, held)| {
                Some((Release::parse(ACTIONS, version)?, held.clone()))
            });
            let locked: Vec<Held> = locked.collect();
            for (package, version, held) in &versions {
                let mut candidate = Candidate::new(
                    package.clone(),
                    version.clone(),
                    held.clone(),
                    locked.clone(),
                );
                for _ in 0..MAX_ROUNDS {
                    let Some(tried) = candidate.take() else { break };
                    let fix = tried.fix.to_string();
                    match tried.check(self.affecting(package, &fix).iter()) {
                        Checked::Safe => {
                            fixes.insert((package.name.clone(), version.clone(), fix));
                        }
                        Checked::Later(later) => candidate = Some(*later),
                        Checked::Unsafe(id) => {
                            debug!("{} {fix} has {id}, so it waits", package.name)
                        }
                    }
                }
            }
        }
        fixes
    }
}

/// The repository an action is in, which is what advisories name:
/// `github/codeql-action` for `github/codeql-action/init`.
pub(super) fn action_repo(name: &str) -> &str {
    let end = name.match_indices('/').nth(1).map(|(at, _)| at);
    &name[..end.unwrap_or(name.len())]
}

fn action_package(name: &str) -> OsvPackage {
    OsvPackage::new(ACTIONS, action_repo(name))
}

/// The advisories that updates of actions fix, given each one's name and the
/// versions it moves from and to, and all that are in use after them. One that
/// another use of the action still has, or can have, is not fixed.
pub(in crate::cli) async fn fixed_actions<'a>(
    moved: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>,
    used: &BTreeSet<(String, String)>,
) -> Result<Vec<Fixed>> {
    let moved = moved.into_iter().collect_vec();
    if moved.is_empty() {
        return Ok(vec![]);
    }
    let Some(known) = ActionAdvisories::read().await? else {
        return Ok(vec![]);
    };
    let mut fixed = known.fixed(moved, used);
    fixed.truncate(MAX_LISTED);
    Ok(fixed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_fix_covers_every_advisory() {
        // Each advisory affects the versions from one to another, which fixes it.
        let fix = |version: &str, advisories: &[(&str, &str)]| {
            let parse = |v: &str| Release::parse("npm", v).unwrap();
            let fix_after = |version: &Release| {
                let ranges = advisories.iter().map(|(from, to)| (parse(from), parse(to)));
                let mut inside = ranges.filter(|(from, to)| from <= version && version < to);
                inside.next().map(|(_, to)| to)
            };
            first_fix(&parse(version), fix_after).map(|fix| fix.to_string())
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
    }

    #[test]
    fn private_modules_are_told_as_go_does() {
        let private = |module: &str| {
            let patterns = ["github.com/acme", "*.corp.example"].map(str::to_string);
            is_private_module(module, &module_globs(&patterns).unwrap())
        };
        assert!(private("github.com/acme/app"));
        assert!(private("git.corp.example/team/lib"));
        assert!(!private("github.com/acme-tools/app"));
        assert!(!private("corp.example/lib"));
        // The syntax is that of Go's `path.Match`, not a shell's.
        let matches = |pattern: &str| {
            let globs = module_globs(&[pattern.to_string()]);
            globs.map(|globs| is_private_module("github.com/acme/lib", &globs))
        };
        // What stands for every module.
        assert_eq!(matches("*"), Some(true));
        for pattern in [
            "[!a]cme", "[ab]cme", "[a-c]cme", "[^b]cme", "?cme", r"\acme", "a*", "**/lib",
        ] {
            assert_eq!(
                matches(&format!("github.com/{pattern}")),
                Some(true),
                "{pattern}"
            );
        }
        for pattern in ["[^a]cme", "{acme,b}", "acm", "acme."] {
            assert_eq!(
                matches(&format!("github.com/{pattern}")),
                Some(false),
                "{pattern}"
            );
        }
        for pattern in ["[a", "[]a]", "[a-]", r"acme\"] {
            assert_eq!(matches(&format!("github.com/{pattern}")), None, "{pattern}");
        }
    }

    #[test]
    fn versions_are_named_as_osv_does() {
        let osv = |version: &str, ecosystem| {
            let packages = osv([("a".to_string(), version.to_string(), ecosystem)]);
            packages[0].1.clone()
        };
        assert_eq!(osv("v1.2.3", "Go"), "1.2.3");
        assert_eq!(osv("1.18.9-x86_64-linux-gnu", "RubyGems"), "1.18.9");
        assert_eq!(osv("1.0.0-rc.1", "npm"), "1.0.0-rc.1");
        // Each platform of a gem is locked on its own.
        let gems = ["1.18.9", "1.18.9-arm64-darwin"].map(|v| ("a".into(), v.into(), "RubyGems"));
        assert_eq!(super::osv(gems).len(), 1);
    }

    #[test]
    fn a_fix_with_an_advisory_of_its_own_waits() {
        // Each advisory affects the versions from one to another, which fixes it.
        let advisory = |id: &str, from: &str, to: Option<&str>| -> Advisory {
            let mut events = vec![serde_json::json!({ "introduced": from })];
            events.extend(to.map(|to| serde_json::json!({ "fixed": to })));
            let package = serde_json::json!({ "ecosystem": "npm", "name": "a" });
            let ranges = serde_json::json!([{ "type": "SEMVER", "events": events }]);
            let affected = serde_json::json!([{ "package": package, "ranges": ranges }]);
            serde_json::from_value(serde_json::json!({ "id": id, "affected": affected })).unwrap()
        };
        let held = advisory("OSV-1", "1.0.0", Some("1.0.1"));
        let unfixed = advisory("OSV-2", "1.0.0", None);
        let candidate_with = |locked: Vec<Held>| {
            let package = OsvPackage::new("npm", "a");
            let held = vec![held.clone(), unfixed.clone()];
            Candidate::new(package, "1.0.0".into(), held, locked).unwrap()
        };
        let candidate = || candidate_with(vec![]);
        assert_eq!(candidate().fix.to_string(), "1.0.1");
        let check = |new: &[Advisory]| candidate().check(new.iter());
        assert!(matches!(check(&[]), Checked::Safe));
        // The locked version has this one too.
        assert!(matches!(
            check(std::slice::from_ref(&unfixed)),
            Checked::Safe
        ));
        // It fixes nothing if it still has them all.
        let still = check(&[held.clone(), unfixed.clone()]);
        assert!(matches!(still, Checked::Unsafe(id) if id == "OSV-1"));
        // An older version in the lockfile does not, and could move there too.
        let check_with = |version: &str| {
            let version = Release::parse("npm", version).unwrap();
            let locked = candidate_with(vec![(version, vec![])]);
            locked.check(std::iter::once(&unfixed))
        };
        let older = check_with("0.9.0");
        assert!(matches!(older, Checked::Unsafe(id) if id == "OSV-2"));
        // Nor does a newer one that the same requirement accepts, but one that
        // stays on its own major version doesn't count.
        let newer = check_with("1.2.0");
        assert!(matches!(newer, Checked::Unsafe(id) if id == "OSV-2"));
        assert!(matches!(check_with("2.0.0"), Checked::Safe));
        let compromised = advisory("MAL-1", "1.0.1", None);
        assert!(matches!(check(&[compromised]), Checked::Unsafe(id) if id == "MAL-1"));
        let regression = advisory("OSV-3", "1.0.1", Some("1.0.3"));
        let Checked::Later(later) = check(&[regression]) else {
            panic!("1.0.3 fixes both");
        };
        assert_eq!(later.fix.to_string(), "1.0.3");
        assert!(matches!(later.check([].iter()), Checked::Safe));
    }
    #[test]
    fn a_vulnerable_action_moves_to_its_fix() {
        let advisory = |id: &str, name: &str, from: &str, to: Option<&str>| -> Advisory {
            let mut events = vec![serde_json::json!({ "introduced": from })];
            events.extend(to.map(|to| serde_json::json!({ "fixed": to })));
            serde_json::from_value(serde_json::json!({ "id": id, "affected": [{
                "package": { "ecosystem": ACTIONS, "name": name },
                "ranges": [{ "type": "ECOSYSTEM", "events": events }],
            }] }))
            .unwrap()
        };
        let known = ActionAdvisories(vec![
            advisory("A", "acme/files", "0", Some("46.0.1")),
            advisory("B", "acme/scan", "3.26.11", Some("3.28.3")),
            advisory("C", "acme/bad", "0", Some("2")),
            advisory("D", "acme/bad", "2.0.0", None),
            advisory("E", "acme/two", "0", Some("1.5.0")),
            advisory("F", "acme/two", "1.0.0", None),
        ]);
        let fix = |name: &str, version: &str| {
            let used = BTreeSet::from([(name.to_string(), version.to_string())]);
            let fixes = known.fixes(&used).into_iter();
            fixes
                .map(|(repo, _, fix)| format!("{repo}@{fix}"))
                .join(" ")
        };
        assert_eq!(fix("acme/files", "v45.0.7"), "acme/files@46.0.1");
        assert_eq!(fix("acme/files", "v46.0.1"), "");
        // Every release that `v45` can stand for has it, but not that `v46` can.
        assert_eq!(fix("acme/files", "v45"), "acme/files@46.0.1");
        assert_eq!(fix("acme/files", "v46"), "");
        assert_eq!(fix("acme/scan", "v3"), "");
        // GitHub ignores the case of a name, and advisories are for repositories.
        assert_eq!(fix("Acme/Scan/init", "v3.27.0"), "Acme/Scan@3.28.3");
        assert_eq!(fix("acme/files", "main"), "");
        assert!(known.is_unknown("Acme/files", "main"));
        assert!(!known.is_unknown("acme/files", "v45"));
        // There is nothing to know about one without advisories.
        assert!(!known.is_unknown("acme/other", "main"));
        // The fix has an advisory of its own.
        assert_eq!(fix("acme/bad", "v1.0.0"), "");
        // So it has for an older version in use, however that one spells the name.
        assert_eq!(fix("acme/two", "v1.1.0"), "acme/two@1.5.0");
        for older in ["acme/two", "Acme/Two"] {
            let used = [("acme/two", "v1.1.0"), (older, "v0.9.0")];
            let used = used.map(|(n, v)| (n.to_string(), v.to_string()));
            assert!(known.fixes(&used.into()).is_empty(), "{older}");
        }
        // An update fixes an advisory only when no other use still has it.
        let fixed = |used: &[(&str, &str)]| {
            let used = used.iter().map(|(n, v)| (n.to_string(), v.to_string()));
            let moved = vec![("acme/scan/init", "v3.27.0", "v3.28.3")];
            let fixed = known.fixed(moved, &used.collect()).into_iter();
            fixed.map(|fixed| fixed.advisory.id).join(" ")
        };
        let init = ("acme/scan/init", "v3.28.3");
        assert_eq!(fixed(&[init, ("acme/files", "v45.0.7")]), "B");
        assert_eq!(fixed(&[init, ("Acme/scan/analyze", "v3.27.0")]), "");
        // Nor when nothing says which version another use has.
        let commit = "a".repeat(40);
        assert_eq!(fixed(&[init, ("acme/scan/analyze", &commit)]), "");
        assert_eq!(fixed(&[init, ("acme/files", &commit)]), "B");
    }
    #[test]
    fn aube_takes_fixes_and_keeps_the_ones_it_took() {
        let releases = |versions: &[(&str, &str)]| {
            let mut releases: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
            for (name, version) in versions {
                let version = Release::parse("npm", version).unwrap();
                let versions = releases.entry(name.to_string()).or_default();
                versions.insert(version);
            }
            releases
        };
        let lock = ProjectLock {
            provider: "npm",
            manifest: "package.json".into(),
            lockfile: "package-lock.json".into(),
            age_exclude: BTreeSet::from(["own".to_string()]),
            fixes: Arc::new(Fixes {
                releases: releases(&[("a", "1.0.1")]),
                kept: releases(&[("a", "2.0.0"), ("b", "3.0.1")]),
                ..Default::default()
            }),
            cutoff: None,
            security: None,
            limits: Default::default(),
            selected: vec![],
            within_major: false,
            majors: None,
            raised: None,
            command: crate::deps::DepsCommand {
                program: "aube".into(),
                args: vec![],
                env: Default::default(),
                env_remove: Default::default(),
                cwd: None,
                description: String::new(),
                inline: false,
            },
        };
        assert_eq!(
            lock.aube_exceptions("undefined"),
            "own,a@1.0.1 || 2.0.0,b@3.0.1"
        );
        assert_eq!(lock.aube_exceptions("c"), "c,own,a@1.0.1 || 2.0.0,b@3.0.1");
    }
}
