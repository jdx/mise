//! Known vulnerabilities in the packages a lockfile holds, looked up in
//! [OSV.dev](https://osv.dev): which ones an update fixes, for the pull
//! request's description, and which releases fix one, which do not have to
//! reach the release age. Only packages from public registries are looked up.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, LazyLock as Lazy, Mutex};

use eyre::Result;
use itertools::Itertools;
use regex::Regex;
use semver::Version;

use super::{ProjectLock, group::planning_env};
use crate::audit::{self, Advisory, OsvPackage};
use crate::backend::{go_private_modules, public_npm_names};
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
/// registries, whose names OSV can be asked about. Only the packages `wanted`
/// names, if it names any.
async fn locked(
    path: &Path,
    contents: &str,
    wanted: Option<&BTreeSet<String>>,
) -> Result<BTreeSet<(String, String, &'static str)>> {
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
    let npm = packages
        .iter()
        .filter(|(.., source)| *source == Source::Npm);
    let npm: BTreeSet<_> = npm.map(|(name, ..)| name.clone()).collect();
    let npm = match npm.is_empty() {
        true => npm,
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
        Source::GitHub => None,
    };
    Ok(packages
        .into_iter()
        .filter_map(|(name, version, source)| {
            let ecosystem = ecosystem(&name, source)?;
            Some((name, version, ecosystem))
        })
        .collect())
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
            let version = match ecosystem {
                // Go modules have no `v` there.
                "Go" => version.trim_start_matches('v'),
                // A gem's platform is no part of its version: `1.18.9-arm64-darwin`.
                "RubyGems" => version.split('-').next().unwrap_or_default(),
                _ => &version,
            };
            (OsvPackage::new(ecosystem, name), version.to_string())
        })
        .unique()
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
    // The packages that stay as they are need no lookup.
    let old: BTreeSet<_> = public_packages(path, before)?.into_iter().collect();
    let new: BTreeSet<_> = public_packages(path, after)?.into_iter().collect();
    let moved = old.symmetric_difference(&new);
    let moved = moved.map(|(name, ..)| name.clone()).collect();
    let old = locked(path, before, Some(&moved)).await?;
    let new = locked(path, after, Some(&moved)).await?;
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
        let locked = osv(locked(&self.lockfile, &contents, None).await?);
        let ids = audit::advisory_ids(&locked).await?;
        let known = details(&ids).await?;
        let held = |ids: &Vec<String>| -> Vec<Advisory> {
            ids.iter().filter_map(|id| known.get(id).cloned()).collect()
        };
        let mut versions: HashMap<OsvPackage, Vec<Held>> = HashMap::new();
        for ((package, version), ids) in locked.iter().zip(&ids) {
            if let Ok(version) = Version::parse(version) {
                let versions = versions.entry(package.clone()).or_default();
                versions.push((version, held(ids)));
            }
        }
        let found = locked.into_iter().zip(&ids);
        let candidates = found.filter_map(|((package, version), ids)| {
            let locked = versions.get(&package).cloned().unwrap_or_default();
            Candidate::new(package, version, held(ids), locked)
        });
        let mut candidates = candidates.collect_vec();
        let mut fixes = Fixes::new();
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
                match candidate.check(ids.iter().filter_map(|id| known.get(id))) {
                    Checked::Safe => {
                        debug!("{name} {fix} fixes an advisory for a locked version");
                        fixes.entry(name).or_default().insert(fix);
                    }
                    Checked::Later(candidate) => candidates.push(candidate),
                    Checked::Unsafe(id) => debug!("{name} {fix} has {id}, so it waits"),
                }
            }
        }
        let fixes = Arc::new(fixes);
        FOUND.lock().unwrap().insert(key, fixes.clone());
        Ok(fixes)
    }

    /// The project's `own` exceptions to aube's release age, as aube prints
    /// them, the packages exempt from it, and the releases that fix an advisory.
    pub(super) fn aube_exceptions(&self, own: &str) -> String {
        let fixes = self.fixes.iter().map(|(name, versions)| {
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
        self.fixes.get(name).is_some_and(|fixes| {
            Version::parse(version).is_ok_and(|version| fixes.contains(&plain(version)))
        })
    }
}

/// How many releases of a package are tried, each with an advisory of its own.
const MAX_ROUNDS: usize = 5;

/// A locked version and the advisories for it.
type Held = (Version, Vec<Advisory>);

/// A release that fixes what a locked version has an advisory for.
struct Candidate {
    package: OsvPackage,
    /// The locked version.
    version: String,
    /// The advisories for the locked version.
    held: Vec<Advisory>,
    /// Every version of the package that the lockfile holds.
    locked: Vec<Held>,
    /// The ones for the releases tried since.
    new: Vec<Advisory>,
    fix: Version,
}

enum Checked {
    Safe,
    /// It has an advisory of its own, which a later release fixes.
    Later(Candidate),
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
        let candidate = Self {
            fix: Version::new(0, 0, 0),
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
        let fix_after = |version: &Version| {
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
        let can_move = |version: &Version| *version < self.fix || same_line(version, &self.fix);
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
            .map_or(Checked::Unsafe(id), Checked::Later)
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

/// Whether a requirement for one of two versions usually accepts the other: they
/// have the same major version, or the same minor version before 1.0.
fn same_line(a: &Version, b: &Version) -> bool {
    a.major == b.major && (a.major > 0 || a.minor == b.minor)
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
        assert_eq!(candidate().fix, Version::new(1, 0, 1));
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
        let check_with = |version: Version| {
            let locked = candidate_with(vec![(version, vec![])]);
            locked.check(std::iter::once(&unfixed))
        };
        let older = check_with(Version::new(0, 9, 0));
        assert!(matches!(older, Checked::Unsafe(id) if id == "OSV-2"));
        // Nor does a newer one that the same requirement accepts, but one that
        // stays on its own major version doesn't count.
        let newer = check_with(Version::new(1, 2, 0));
        assert!(matches!(newer, Checked::Unsafe(id) if id == "OSV-2"));
        assert!(matches!(check_with(Version::new(2, 0, 0)), Checked::Safe));
        let compromised = advisory("MAL-1", "1.0.1", None);
        assert!(matches!(check(&[compromised]), Checked::Unsafe(id) if id == "MAL-1"));
        let regression = advisory("OSV-3", "1.0.1", Some("1.0.3"));
        let Checked::Later(later) = check(&[regression]) else {
            panic!("1.0.3 fixes both");
        };
        assert_eq!(later.fix, Version::new(1, 0, 3));
        assert!(matches!(later.check([].iter()), Checked::Safe));
    }
}
