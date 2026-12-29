//! What the providers for NuGet, Maven and Gradle share. Their files name one
//! version of each package, which is what the project gets, so an update is
//! another version in the same place. Several packages can take theirs from one
//! place, such as a property, and then move together.
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use eyre::{Result, bail};
use futures_util::{StreamExt, TryStreamExt, stream};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use itertools::Itertools;
use jiff::Timestamp;

use super::DepsUpgrade;
use super::known::Known;
use super::planner::{Change, Plan, cutoff};

/// How many packages to look up at a time.
pub(super) const LOOKUPS: usize = 8;

/// A version in a file, and the packages that take theirs from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Pin {
    pub path: PathBuf,
    pub span: Range<usize>,
    pub version: String,
    pub packages: BTreeSet<String>,
}

/// `pins` with the ones for the same place as one, in order.
pub(super) fn merged(pins: impl IntoIterator<Item = Pin>) -> Vec<Pin> {
    let mut merged: BTreeMap<(PathBuf, usize), Pin> = BTreeMap::new();
    for pin in pins {
        match merged.entry((pin.path.clone(), pin.span.start)) {
            std::collections::btree_map::Entry::Occupied(entry) => {
                entry.into_mut().packages.extend(pin.packages);
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(pin);
            }
        }
    }
    merged.into_values().collect()
}

/// A place in a file, by where it starts.
pub(super) type Spot = (PathBuf, usize);

/// Where a name is set, with the others that its value names.
pub(super) type Setting = (Spot, Vec<String>);

/// Where the versions behind `uses`, names that files use in a way mise cannot
/// follow, come from. An update there would change what mise does not check.
/// `defined` says where a name that a file uses is set, and which others that names.
pub(super) fn behind(
    uses: impl IntoIterator<Item = (PathBuf, String)>,
    defined: &dyn Fn(&Path, &str) -> Vec<Setting>,
) -> BTreeSet<Spot> {
    let mut next: Vec<_> = uses.into_iter().collect();
    let (mut known, mut spots) = (BTreeSet::new(), BTreeSet::new());
    while let Some((user, name)) = next.pop() {
        if !known.insert((user.clone(), name.clone())) {
            continue;
        }
        for (spot, names) in defined(&user, &name) {
            spots.insert(spot);
            next.extend(names.into_iter().map(|name| (user.clone(), name)));
        }
    }
    spots
}

/// Every package in `pins`: a group can name any of those that share a version.
pub(super) fn names(pins: &[Pin]) -> BTreeSet<String> {
    let packages = pins.iter().flat_map(|pin| &pin.packages);
    packages.cloned().collect()
}

/// A version a repository has.
#[derive(Debug, Clone)]
pub(super) struct Release {
    pub version: String,
    /// When it was published, for a repository whose list says so.
    pub published: Option<Timestamp>,
    /// Whether its publisher took it off the list, which keeps it for those who
    /// have it already.
    pub withdrawn: bool,
    /// The page about it.
    pub page: Option<String>,
}

/// The status a server answered with, if `err` is about that. Not from what it
/// says: the name of a package in it can have a number too.
pub(super) fn status(err: &eyre::Report) -> Option<u16> {
    let mut statuses = err
        .chain()
        .filter_map(|err| err.downcast_ref::<reqwest::Error>()?.status());
    Some(statuses.next()?.as_u16())
}

/// Where an ecosystem's packages come from, and how it reads their versions.
#[async_trait(?Send)]
pub(super) trait Registry {
    /// The versions there are of `package`, or None to leave it alone: no
    /// repository has it, or one that may cannot be asked. That is reported.
    async fn releases(&self, pin: &Pin, package: &str) -> Result<Option<Vec<Release>>>;

    /// When `release` was published, or None when nothing says so.
    async fn published(
        &self,
        _pin: &Pin,
        _package: &str,
        release: &Release,
    ) -> Result<Option<Timestamp>> {
        Ok(release.published)
    }

    fn compare(&self, a: &str, b: &str) -> Ordering;

    /// Whether a version that one package lists as `a` and another as `b` can be
    /// written as either.
    fn same(&self, a: &str, b: &str) -> bool {
        self.compare(a, b).is_eq()
    }

    /// Whether `to` is something to update `from` to: newer, and no less of a
    /// release.
    fn follows(&self, from: &str, to: &str) -> bool;

    fn breaking(&self, from: &str, to: &str) -> bool;
}

/// What becomes of a pin.
#[derive(Debug, Clone)]
pub(super) enum Choice {
    /// It was not asked for, or there is nothing newer.
    Stay,
    /// There is something newer, and none of it is old enough.
    Wait,
    Move(Release),
}

/// The options that say which packages may move, and to what.
pub(super) struct Rules {
    named: BTreeSet<String>,
    excluded: GlobSet,
    exempt: GlobSet,
    deadline: Option<Timestamp>,
    bump: bool,
    /// Whether to update only what has an advisory, and only to its fix or later.
    security: bool,
    /// The releases that fix an advisory, which need not be old enough.
    pub known: Known,
}

/// A set of `patterns` for names that ignore case.
pub(super) fn globs(patterns: &[String]) -> Result<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        set.add(GlobBuilder::new(pattern).case_insensitive(true).build()?);
    }
    Ok(set.build()?)
}

impl Rules {
    pub(super) fn new(opts: &DepsUpgrade) -> Result<Self> {
        Ok(Self {
            named: opts
                .package
                .iter()
                .map(|p| p.to_ascii_lowercase())
                .collect(),
            excluded: globs(&opts.exclude_package)?,
            exempt: globs(&opts.age_exclude)?,
            deadline: cutoff(opts)?.filter(|cutoff| *cutoff < crate::duration::process_now()),
            bump: opts.bump,
            security: opts.security,
            known: Known::default(),
        })
    }

    /// Fails for a package that was asked for and is in none of `pins`.
    pub(super) fn check_named(&self, pins: &[Pin]) -> Result<()> {
        let packages = pins.iter().flat_map(|pin| &pin.packages);
        let known: BTreeSet<_> = packages.map(|p| p.to_ascii_lowercase()).collect();
        if let Some(name) = self.named.difference(&known).next() {
            bail!("the project has no version of {name} that mise can update");
        }
        Ok(())
    }

    pub(super) fn excludes(&self, package: &str) -> bool {
        self.excluded.is_match(package)
    }

    pub(super) fn has_deadline(&self) -> bool {
        self.deadline.is_some()
    }

    /// Whether a release from `published` is old enough to take. One without a
    /// date is not.
    pub(super) fn is_ripe(&self, package: &str, published: Option<Timestamp>) -> bool {
        self.deadline.is_none_or(|deadline| {
            self.exempt.is_match(package) || published.is_some_and(|date| date <= deadline)
        })
    }

    /// The package that stands for all of `pin`: one that was asked for, so that
    /// asking for it by this name again brings no others along.
    fn name<'a>(&self, pin: &'a Pin) -> &'a str {
        let mut packages = pin.packages.iter();
        let named = packages.find(|package| self.named.contains(&package.to_ascii_lowercase()));
        named.or(pin.packages.first()).map_or("", String::as_str)
    }

    /// One package that must stay keeps the others with its version.
    pub(super) fn selects(&self, pin: &Pin) -> bool {
        let mut packages = pin.packages.iter();
        let named = self.named.is_empty()
            || packages.any(|package| self.named.contains(&package.to_ascii_lowercase()));
        named && !pin.packages.iter().any(|package| self.excludes(package))
    }

    /// The newest version that every package of `pin` has and that is old enough.
    async fn choose(&self, pin: &Pin, registry: &dyn Registry) -> Result<Choice> {
        if !self.selects(pin) {
            return Ok(Choice::Stay);
        }
        let from = &pin.version;
        let is_affected = |package: &str| !self.known.fixes_for(package, from).is_empty();
        if self.security && !pin.packages.iter().any(|package| is_affected(package)) {
            return Ok(Choice::Stay);
        }
        let mut listed = vec![];
        for package in &pin.packages {
            let Some(mut releases) = registry.releases(pin, package).await? else {
                return Ok(Choice::Stay);
            };
            let needs_fix = self.security && is_affected(package);
            releases.retain(|release| {
                let to = &release.version;
                !release.withdrawn
                    && registry.follows(from, to)
                    && (self.bump || !registry.breaking(from, to))
                    && (!needs_fix || self.known.is_fixed(package, from, to))
            });
            releases.sort_by(|a, b| registry.compare(&b.version, &a.version));
            listed.push((package, releases));
        }
        let Some((_, candidates)) = listed.first() else {
            return Ok(Choice::Stay);
        };
        let mut choice = Choice::Stay;
        'candidates: for candidate in candidates {
            let mut all = vec![];
            for (package, releases) in &listed {
                let same = |release: &&Release| registry.same(&release.version, &candidate.version);
                let Some(release) = releases.iter().find(same) else {
                    continue 'candidates;
                };
                all.push((package, release));
            }
            let named = all
                .iter()
                .find(|(package, _)| package.as_str() == self.name(pin));
            let page = named.and_then(|(_, release)| release.page.clone());
            for (package, release) in all {
                // The others with this version have to be old enough all the same.
                if self.is_ripe(package, None) || self.known.is_fix(package, from, &release.version)
                {
                    continue;
                }
                let published = registry.published(pin, package, release).await?;
                if !self.is_ripe(package, published) {
                    choice = Choice::Wait;
                    continue 'candidates;
                }
            }
            // A later release than the fix can have an advisory of its own, and so
            // can one of a package that shares the version.
            let public = pin.packages.iter();
            let public = public.filter(|package| self.known.is_public(package));
            for package in public.filter(|_| self.security) {
                let version = [candidate.version.clone()].into();
                if !self.known.are_fixed(package, version).await? {
                    continue 'candidates;
                }
            }
            return Ok(Choice::Move(Release {
                page,
                ..candidate.clone()
            }));
        }
        Ok(choice)
    }

    /// What becomes of each of `pins`.
    pub(super) async fn choices(
        &self,
        pins: &[Pin],
        registry: &dyn Registry,
    ) -> Result<Vec<Choice>> {
        stream::iter(pins)
            .map(|pin| self.choose(pin, registry))
            .buffered(LOOKUPS)
            .try_collect()
            .await
    }

    /// Warns about the fixes that `choices` does not reach. An update for advisories
    /// reports those itself.
    pub(super) fn warn_unfixed(&self, pins: &[Pin], choices: &[Choice]) {
        for (pin, choice) in pins.iter().zip(choices) {
            if self.security || !self.selects(pin) {
                continue;
            }
            let to = match choice {
                Choice::Move(release) => &release.version,
                Choice::Stay | Choice::Wait => &pin.version,
            };
            for package in &pin.packages {
                if let Some(fix) = self.known.fixes_for(package, &pin.version).first()
                    && !self.known.is_fixed(package, &pin.version, to)
                {
                    warn_once!(
                        "{package} {fix} fixes an advisory, but is not taken: a breaking update, another package or the release age holds it back"
                    );
                }
            }
        }
    }
}

/// `files` with the versions `choices` has for `pins`, the changed ones only.
pub(super) fn edited(
    files: &BTreeMap<PathBuf, String>,
    pins: &[Pin],
    choices: &[Choice],
) -> BTreeMap<PathBuf, String> {
    let mut edited = BTreeMap::new();
    let moves = pins.iter().zip(choices).filter_map(|(pin, choice)| {
        let Choice::Move(release) = choice else {
            return None;
        };
        Some((pin, release))
    });
    // From the end of a file, so that the places before keep theirs.
    for (pin, release) in moves.sorted_by_key(|(pin, _)| std::cmp::Reverse(pin.span.start)) {
        let text = edited
            .entry(pin.path.clone())
            .or_insert_with(|| files[&pin.path].clone());
        text.replace_range(pin.span.clone(), &release.version);
    }
    edited
}

/// The plan for `choices`.
pub(super) fn plan(
    root: &Path,
    files: &BTreeMap<PathBuf, String>,
    pins: &[Pin],
    choices: &[Choice],
    rules: &Rules,
    registry: &dyn Registry,
) -> Plan {
    let mut plan = Plan::default();
    for (pin, choice) in pins.iter().zip(choices) {
        let (to, release) = match choice {
            Choice::Stay => continue,
            Choice::Wait => (&pin.version, None),
            Choice::Move(release) => (&release.version, release.page.clone()),
        };
        plan.changes.push(Change {
            path: pin.path.clone(),
            name: rules.name(pin).to_string(),
            from: pin.version.clone(),
            to: to.clone(),
            breaking: registry.breaking(&pin.version, to),
            deferred: matches!(choice, Choice::Wait),
            shown: None,
            release,
        });
    }
    let mut edited = edited(files, pins, choices);
    if edited.is_empty() {
        return plan;
    }
    // The other files say what uses each version, so they have to stay as well.
    for (path, before) in files {
        let after = edited.remove(path).unwrap_or_else(|| before.clone());
        plan.edit(root, path, before.clone(), after);
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_package_that_was_asked_for_names_the_update() {
        let pin = Pin {
            path: "a".into(),
            span: 0..1,
            version: "1".into(),
            packages: ["A".into(), "B".into()].into(),
        };
        let rules = |named: &[&str]| Rules {
            named: named.iter().map(|name| name.to_string()).collect(),
            excluded: GlobSet::empty(),
            exempt: GlobSet::empty(),
            deadline: None,
            bump: false,
            security: false,
            known: Known::default(),
        };
        assert_eq!(rules(&[]).name(&pin), "A");
        assert_eq!(rules(&["b"]).name(&pin), "B");
    }

    /// A repository that has these versions of any package, with the day of each.
    struct Versions(&'static [(&'static str, i64)]);

    #[async_trait(?Send)]
    impl Registry for Versions {
        async fn releases(&self, _: &Pin, _: &str) -> Result<Option<Vec<Release>>> {
            let releases = self.0.iter().map(|(version, day)| Release {
                version: version.to_string(),
                published: Some(Timestamp::from_second(day * 86_400).unwrap()),
                withdrawn: false,
                page: None,
            });
            Ok(Some(releases.collect()))
        }

        fn compare(&self, a: &str, b: &str) -> Ordering {
            a.cmp(b)
        }

        fn follows(&self, from: &str, to: &str) -> bool {
            from < to
        }

        fn breaking(&self, from: &str, to: &str) -> bool {
            from[..1] != to[..1]
        }
    }

    #[tokio::test]
    async fn only_a_fix_need_not_be_old_enough() {
        let registry = Versions(&[("1.0.1", 1), ("1.0.2", 20), ("1.0.3", 21), ("2.0.0", 1)]);
        let known =
            |affected: &[(&str, &str)], fixes: &[(&str, &str)]| Known::of("NuGet", affected, fixes);
        let one = known(&[("A", "1.0.0")], &[("A", "1.0.2")]);
        let both = known(
            &[("A", "1.0.0"), ("B", "1.0.0")],
            &[("A", "1.0.2"), ("B", "1.0.2")],
        );
        let far = known(&[("A", "1.0.0")], &[("A", "2.0.0")]);
        let old = known(&[("A", "1.0.0")], &[("A", "1.0.1")]);
        // The newest one that is old enough has an advisory for B.
        let companion = known(&[("A", "1.0.0"), ("B", "1.0.1")], &[("A", "1.0.1")]);
        for (packages, known, security, expected) in [
            (&["A"][..], Known::default(), false, "1.0.1"),
            // Not the later 1.0.3, which is as young.
            (&["A"], one.clone(), false, "1.0.2"),
            (&["A"], one.clone(), true, "1.0.2"),
            // B has to take the same version, and nothing says it fixes that.
            (&["A", "B"], one.clone(), false, "1.0.1"),
            (&["A", "B"], one.clone(), true, "wait"),
            (&["A", "B"], both, true, "1.0.2"),
            // Without --bump there is no fix to take.
            (&["A"], far.clone(), false, "1.0.1"),
            (&["A"], far, true, "stay"),
            (&["A"], old, true, "1.0.1"),
            (&["B"], one, true, "stay"),
            (&["A"], companion.clone(), true, "1.0.1"),
            (&["A", "B"], companion, true, "wait"),
        ] {
            let rules = Rules {
                named: BTreeSet::new(),
                excluded: GlobSet::empty(),
                exempt: GlobSet::empty(),
                deadline: Some(Timestamp::from_second(10 * 86_400).unwrap()),
                bump: false,
                security,
                known,
            };
            let pin = Pin {
                path: "a".into(),
                span: 0..1,
                version: "1.0.0".into(),
                packages: packages.iter().map(|name| name.to_string()).collect(),
            };
            let found = match rules.choose(&pin, &registry).await.unwrap() {
                Choice::Stay => "stay".to_string(),
                Choice::Wait => "wait".to_string(),
                Choice::Move(release) => release.version,
            };
            assert_eq!(found, expected, "{packages:?} {security}");
        }
    }

    #[test]
    fn a_number_in_a_message_is_no_status() {
        let err = eyre::eyre!("https://a.example/acme.404/index.json timed out");
        assert_eq!(status(&err), None);
    }
}
