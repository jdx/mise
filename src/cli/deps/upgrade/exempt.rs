//! How uv and Bundler take one release that fixes an advisory before it is old
//! enough. Neither can name that release: uv moves one package's cutoff, and
//! Bundler shortens its cooldown for a whole run. Both let in what else was
//! published by then, so what they lock is checked, and put back when it is too
//! young.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use eyre::{Result, bail, eyre};
use itertools::Itertools;
use jiff::Timestamp;
use serde::Deserialize;

use super::{DepsCommand, ProjectLock};
use crate::audit::Release;
use crate::cli::upgrade_pr::links::Source;
use crate::cli::upgrade_pr::lock_changes::{all_packages, public_packages};
use crate::http::HTTP;

/// What uv may take of one package after the cutoff.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Exemption {
    version: String,
    /// When the last file of that version was published.
    published: Timestamp,
    /// Whether uv is told to take no other version, or to leave the package alone
    /// when uv.lock has this one. That can conflict with a requirement, so only
    /// when it took one that is too young.
    pinned: bool,
    /// Whether uv may be told that. Not for a fix when uv.lock also has a version
    /// that is newer or has no advisory, which a pin would remove.
    can_pin: bool,
    /// Whether uv.lock has the version already.
    is_locked: bool,
}

/// Why a fix is not taken that uv could lock.
const TAKES_ANOTHER: &str = "uv cannot take it without another release that is too young";

/// A version in uv.lock and the index it is from. Another version of a package, or the
/// same one from another index, is another release.
type LockedRelease = (String, String, Option<String>);

/// For each package, what to try, the last one first.
type Exemptions = BTreeMap<String, Vec<Exemption>>;

impl ProjectLock {
    /// Runs `cmd`, uv, with a later cutoff for the packages that have a fix, and
    /// for the ones the lockfile already holds in a younger version. Without the
    /// second, the run after a fix would move it back.
    pub(super) async fn update_uv(
        &self,
        cmd: &DepsCommand,
        execute: impl Fn(&DepsCommand) -> Result<()>,
    ) -> Result<()> {
        let Some(cutoff) = self.cutoff else {
            return execute(cmd);
        };
        let before = std::fs::read_to_string(&self.lockfile)?;
        let mut exemptions = self.locked_after(&before, cutoff).unwrap_or_else(|err| {
            // uv says itself what is wrong with it.
            debug!("could not read {}: {err:#}", self.lockfile.display());
            Default::default()
        });
        let locked = all_packages(&self.lockfile, &before).unwrap_or_default();
        let public = public_packages(&self.lockfile, &before).unwrap_or_default();
        for (name, fixes) in &self.fixes.releases {
            if !self.is_affected(&public, name) {
                continue;
            }
            // The newest fix last, to be tried first.
            for fix in fixes {
                let can_pin = self.can_pin(&locked, name, fix);
                let version = fix.to_string();
                match pypi_release(name, &version).await {
                    Ok((first, _)) if first <= cutoff => {}
                    Ok((_, published)) => {
                        add_fix(&mut exemptions, name, version, published, can_pin)
                    }
                    Err(err) => warn!(
                        "{name} {version} fixes an advisory, but waits for the release age, as mise cannot tell when it was published: {err:#}"
                    ),
                }
            }
        }
        self.run_uv(cmd, &before, cutoff, exemptions, execute)
    }

    /// Whether the `public` packages of the lockfile still have a version of `name`
    /// with an advisory. What ran since the lookup can have moved it, and then nothing
    /// needs the fix early.
    fn is_affected(&self, public: &[(String, String, Source)], name: &str) -> bool {
        let affected = self.fixes.affected.iter().filter(|(n, _)| n == name);
        let affected: BTreeSet<_> = affected.filter_map(|(_, v)| self.release(v)).collect();
        let mut locked = public.iter().filter(|(n, ..)| n == name);
        locked.any(|(_, v, _)| self.release(v).is_some_and(|v| affected.contains(&v)))
    }

    /// Whether uv may be told to take no other version of `name` than `fix`, which
    /// removes every one that is `locked`: they all have an advisory, and none is
    /// newer.
    fn can_pin(&self, locked: &BTreeSet<(String, String)>, name: &str, fix: &Release) -> bool {
        let mut locked = locked.iter().filter(|(n, _)| n == name);
        locked.all(|package| {
            let version = Release::parse("PyPI", &package.1);
            self.fixes.affected.contains(package) && version.is_some_and(|v| v <= *fix)
        })
    }

    /// Runs uv until every version it locks is old enough or one of `exemptions`,
    /// with fewer of them each time. The fixes go first: without the others, a release
    /// that uv.lock has already would move back.
    fn run_uv(
        &self,
        cmd: &DepsCommand,
        before: &str,
        cutoff: Timestamp,
        mut exemptions: Exemptions,
        execute: impl Fn(&DepsCommand) -> Result<()>,
    ) -> Result<()> {
        let locked = all_packages(&self.lockfile, before).unwrap_or_default();
        let locked = locked.into_iter().map(|(name, _)| name).collect();
        loop {
            let result = execute(&exempted(cmd, &exemptions, &locked));
            if exemptions.is_empty() {
                return result;
            }
            // What to try no more, and why.
            let dropped: BTreeMap<String, String> = match result {
                // A pin that no requirement takes, or a uv without the option.
                Err(err) => {
                    // Or anything else. The other updates go on without the fix, and
                    // the next run tries it again.
                    let why = format!("uv failed with it: {err:#}");
                    let rank = |e: &[Exemption]| e.last().map(|e| (e.is_locked, !e.pinned));
                    let first = exemptions.values().map(|e| rank(e)).min();
                    let names = exemptions.iter().filter(|(_, e)| Some(rank(e)) == first);
                    let names: Vec<_> = names.map(|(name, _)| name.clone()).collect();
                    let mut dropped = BTreeMap::new();
                    if names.len() > 1 {
                        dropped =
                            self.blamed(&names, Err(&why), &exemptions, before, cutoff, |e| {
                                execute(&exempted(cmd, e, &locked))
                            })?;
                    }
                    if dropped.is_empty() {
                        dropped.extend(names.into_iter().map(|name| (name, why.clone())));
                    }
                    dropped
                }
                Ok(()) => {
                    let after = std::fs::read_to_string(&self.lockfile)?;
                    let young = self.too_young(before, &after, cutoff)?;
                    if young.is_empty() {
                        return Ok(());
                    }
                    // Whatever is too young came with an exemption: its own, or
                    // else that of a package it is not known to belong to.
                    let (own, other): (BTreeSet<_>, BTreeSet<_>) = young
                        .into_iter()
                        .partition(|(name, ..)| exemptions.contains_key(name));
                    let own: BTreeSet<_> = own.into_iter().map(|(name, ..)| name).collect();
                    let mut dropped = BTreeMap::new();
                    let mut has_new_pin = false;
                    for name in own {
                        match exemptions.get_mut(&name).and_then(|e| e.last_mut()) {
                            Some(e) if e.can_pin && !e.pinned => {
                                e.pinned = true;
                                has_new_pin = true;
                            }
                            _ => {
                                dropped.insert(name, TAKES_ANOTHER.into());
                            }
                        }
                    }
                    // A pin can keep the others out too, so that goes first.
                    if !has_new_pin && dropped.is_empty() && !other.is_empty() {
                        let fixes = exemptions.iter();
                        let fixes = fixes.filter(|(_, e)| e.last().is_some_and(|e| !e.is_locked));
                        let fixes: Vec<_> = fixes.map(|(name, _)| name.clone()).collect();
                        dropped =
                            self.blamed(&fixes, Ok(&other), &exemptions, before, cutoff, |e| {
                                execute(&exempted(cmd, e, &locked))
                            })?;
                        // No fix brought it, so uv takes it in any case.
                        if dropped.is_empty() {
                            crate::file::write_atomic(&self.lockfile, after)?;
                            return self.check_files();
                        }
                    }
                    if std::fs::read_to_string(&self.lockfile)? == after {
                        crate::file::write_atomic(&self.lockfile, before)?;
                    }
                    dropped
                }
            };
            self.check_files()?;
            for (name, why) in dropped {
                let Some(rest) = exemptions.get_mut(&name) else {
                    continue;
                };
                let tried = rest.pop();
                let has_other = rest.iter().any(|e| self.is_fix(&name, &e.version));
                if rest.is_empty() {
                    exemptions.remove(&name);
                }
                if let Some(exemption) = tried
                    && !has_other
                    && self.is_fix(&name, &exemption.version)
                {
                    warn!(
                        "{name} {} fixes an advisory, but waits for the release age, as {why}",
                        exemption.version
                    );
                }
            }
        }
    }

    /// Which of `names`, whose exemptions did not all work, are to blame, and why.
    /// `along` are the young releases that came with all of them, or why uv failed.
    /// Leaves the lockfile as it was `before`.
    fn blamed(
        &self,
        names: &[String],
        along: Result<&BTreeSet<LockedRelease>, &str>,
        exemptions: &Exemptions,
        before: &str,
        cutoff: Timestamp,
        run: impl Fn(&Exemptions) -> Result<()>,
    ) -> Result<BTreeMap<String, String>> {
        if names.is_empty() {
            return Ok(Default::default());
        }
        let restore = || -> Result<()> {
            if std::fs::read_to_string(&self.lockfile)? != before {
                crate::file::write_atomic(&self.lockfile, before)?;
            }
            Ok(())
        };
        // The young releases that come with some exemptions, or why uv failed. One of a
        // package that has an exemption counts too, unless a pin keeps it out.
        let attempt =
            |exemptions: &mut Exemptions| -> Result<Result<BTreeSet<LockedRelease>, String>> {
                loop {
                    let result = match run(exemptions) {
                        Ok(()) => {
                            let after = std::fs::read_to_string(&self.lockfile)?;
                            Ok(self.too_young(before, &after, cutoff)?)
                        }
                        Err(err) => Err(format!("uv failed with it: {err:#}")),
                    };
                    self.check_files()?;
                    restore()?;
                    let mut has_new_pin = false;
                    for (name, ..) in result.iter().flatten() {
                        if let Some(e) = exemptions.get_mut(name).and_then(|e| e.last_mut())
                            && e.can_pin
                            && !e.pinned
                        {
                            e.pinned = true;
                            has_new_pin = true;
                        }
                    }
                    if !has_new_pin {
                        return Ok(result);
                    }
                }
            };
        let blame = |names: &[String], why: &str| -> BTreeMap<String, String> {
            let names = names.iter();
            names.map(|name| (name.clone(), why.to_string())).collect()
        };
        // What uv wrote with all of them.
        restore()?;
        let mut kept = exemptions.clone();
        for name in names {
            leave_out(&mut kept, name);
        }
        // When uv fails without them too, one of them may be what it needs.
        let usual = attempt(&mut kept)?.unwrap_or_default();
        if along.is_ok_and(|along| along.is_subset(&usual)) {
            return Ok(Default::default());
        }
        if names.len() == 1 {
            return Ok(blame(names, along.err().unwrap_or(TAKES_ANOTHER)));
        }
        // How many exemptions of a package there are without its fixes.
        let least = |kept: &Exemptions, name: &str| kept.get(name).map_or(0, |known| known.len());
        // Mostly it is one of them. The others can need each other, or an older fix of it,
        // which is what is tried next. That goes last, as it can keep out the one that fails.
        let without = names.iter().map(|name| (name, least(&kept, name)));
        let older = names.iter().flat_map(|name| {
            let lens = least(&kept, name) + 1..exemptions[name].len();
            lens.rev().map(move |len| (name, len))
        });
        for (name, len) in without.chain(older) {
            let mut others = exemptions.clone();
            match len {
                0 => others.remove(name),
                _ => others.insert(name.clone(), exemptions[name][..len].to_vec()),
            };
            if attempt(&mut others)?.is_ok_and(|young| young.is_subset(&usual)) {
                let why = along.err().unwrap_or(TAKES_ANOTHER);
                return Ok(blame(std::slice::from_ref(name), why));
            }
        }
        // Otherwise add them one by one. One that uv cannot take yet can need a later one.
        let mut blamed = blame(names, "");
        loop {
            let mut has_added = false;
            for name in names {
                if !blamed.contains_key(name) {
                    continue;
                }
                let known = &exemptions[name];
                for len in (least(&kept, name) + 1..=known.len()).rev() {
                    let mut more = kept.clone();
                    more.insert(name.clone(), known[..len].to_vec());
                    let is_newest = len == known.len();
                    let why = match attempt(&mut more)? {
                        Ok(young) if young.is_subset(&usual) => {
                            kept = more;
                            has_added = true;
                            if is_newest {
                                blamed.remove(name);
                            }
                            break;
                        }
                        Ok(_) => TAKES_ANOTHER.to_string(),
                        Err(why) => why,
                    };
                    if is_newest {
                        blamed.insert(name.clone(), why);
                    }
                }
            }
            if blamed.is_empty() || !has_added {
                return Ok(blamed);
            }
        }
    }

    /// The versions that uv.lock holds although they were published after
    /// `cutoff`. Not one with an advisory that an older one may not have, which may
    /// move back.
    fn locked_after(&self, contents: &str, cutoff: Timestamp) -> Result<Exemptions> {
        let mut exemptions = Exemptions::new();
        for package in uv_packages(contents)? {
            let (name, version) = (package.name, package.version);
            let Some((first, published)) = package.dates else {
                continue;
            };
            if first <= cutoff || self.fixes.is_worse(&name, &version) {
                continue;
            }
            // Of several versions, the last cutoff lets in the others too.
            let known = exemptions.get(&name).and_then(|known| known.last());
            if known.is_none_or(|known| known.published < published) {
                let exemption = Exemption {
                    version,
                    published,
                    pinned: false,
                    can_pin: true,
                    is_locked: true,
                };
                exemptions.insert(name, vec![exemption]);
            }
        }
        Ok(exemptions)
    }

    /// The versions in uv.lock that are neither old enough, nor a fix, nor were there
    /// `before`. An advisory is about the release on PyPI, so one from another index is
    /// not known to have the fix. One without a date is not known to be old enough.
    fn too_young(
        &self,
        before: &str,
        after: &str,
        cutoff: Timestamp,
    ) -> Result<BTreeSet<LockedRelease>> {
        let before = uv_packages(before)?;
        // The same version from another index is another release.
        let before: BTreeSet<_> = before.iter().map(UvPackage::id).collect();
        let public = public_packages(&self.lockfile, after)?;
        let is_fix = |UvPackage { name, version, .. }: &UvPackage| {
            let mut public = public.iter();
            self.is_fix(name, version)
                && public.any(|(n, v, source)| (n, v) == (name, version) && *source == Source::PyPi)
        };
        let is_young = |package: &UvPackage| match package.dates {
            Some((first, _)) => first > cutoff,
            None => package.registry.is_some(),
        };
        let young = uv_packages(after)?.into_iter().filter(is_young);
        let young = young.filter(|package| !before.contains(&package.id()) && !is_fix(package));
        Ok(young.map(|p| (p.name, p.version, p.registry)).collect())
    }

    /// Moves the gems with a fix that `cmd`, an ordinary Bundler update, left at
    /// an older version in the lockfile at `copy`. Each goes on its own, with a
    /// cooldown that ends when the fix was published.
    pub(super) async fn take_gem_fixes(
        &self,
        cmd: &DepsCommand,
        copy: &Path,
        execute: impl Fn(&DepsCommand) -> Result<()>,
    ) -> Result<()> {
        let Some(cutoff) = self.cutoff else {
            return Ok(());
        };
        let named = cmd.args.iter().skip_while(|arg| *arg != "--update").skip(1);
        let only: BTreeSet<_> = named.filter(|arg| !arg.starts_with('-')).collect();
        // Not the copy, which the update has moved already.
        let locked = std::fs::read_to_string(&self.lockfile)?;
        let public = public_packages(&self.lockfile, &locked)?;
        let mut gems = Gems {
            lock: self,
            cmd,
            copy,
            cutoff,
            checked: &public,
            dates: Default::default(),
        };
        for (name, fixes) in &self.fixes.releases {
            if self.limits.excludes(name)
                || !(only.is_empty() || only.contains(name))
                || !self.is_affected(&public, name)
            {
                continue;
            }
            let mut before = std::fs::read_to_string(copy)?;
            let current = all_packages(copy, &before)?
                .into_iter()
                .filter(|(gem, _)| gem == name)
                .filter_map(|(_, version)| self.release(&version))
                .min();
            let mut left = None;
            let mut vulnerable = vec![];
            for fix in fixes
                .iter()
                .filter(|fix| current.as_ref().is_some_and(|at| *fix > at))
            {
                let reason = match gems.take(name, fix, &before, &execute).await {
                    Ok(Taken::Yes) => {
                        left = None;
                        vulnerable.clear();
                        break;
                    }
                    // Another fix can be for the others.
                    Ok(Taken::Partly(others)) => {
                        left = None;
                        vulnerable = others;
                        before = std::fs::read_to_string(copy)?;
                        continue;
                    }
                    // Its age did not hold it back, so nothing here can move it.
                    Ok(Taken::IsOld) => continue,
                    Ok(Taken::No) => "Bundler cannot take it without another release that is too young, or a requirement rules it out".to_string(),
                    Err(err) => format!("{err:#}"),
                };
                crate::file::write(copy, &before)?;
                left = Some((fix, reason));
            }
            if !vulnerable.is_empty() {
                warn!(
                    "{name} moved to a release that fixes an advisory, but {} stays locked for another platform and can have one",
                    vulnerable.join(", ")
                );
            } else if let Some((fix, reason)) = left {
                warn!(
                    "{name} {fix} fixes an advisory, but is not taken before the release age: {reason}"
                );
            }
        }
        Ok(())
    }
}

/// A gem's release and its platform, which is empty for any: `1.18.9-arm64-darwin`.
fn split_platform(version: &str) -> (&str, &str) {
    version.split_once('-').unwrap_or((version, ""))
}

/// The release of a gem that each platform has an entry for, and whether it can be
/// vulnerable. A platform with none has the entry for any, which is under "".
type ByPlatform<'a> = BTreeMap<&'a str, (&'a str, bool)>;

fn by_platform<'a>(
    packages: &'a BTreeSet<(String, String)>,
    name: &str,
    vulnerable: &[String],
) -> ByPlatform<'a> {
    let versions = packages.iter().filter(|(gem, _)| gem == name);
    let entries = versions.map(|(_, version)| {
        let (release, platform) = split_platform(version);
        (platform, (release, vulnerable.contains(version)))
    });
    entries.collect()
}

/// Whether a platform is no longer on a vulnerable release, and none moved to one.
fn is_better(old: &ByPlatform, new: &ByPlatform) -> bool {
    let find = |entries: &ByPlatform, platform: &str| {
        let entry = entries.get(platform).or_else(|| entries.get(""));
        entry.map(|(release, vulnerable)| (release.to_string(), *vulnerable))
    };
    // Bundler can name a platform otherwise than before, which does not show. So a new
    // vulnerable entry can be for one whose safe entry is gone.
    let is_safe_gone = old.iter().any(|(p, e)| !e.1 && new.get(*p) != Some(e));
    let has_new = new.iter().any(|(p, e)| e.1 && old.get(*p) != Some(e));
    if is_safe_gone && has_new {
        return false;
    }
    // One whose vulnerable entry is gone can have this one now.
    let has_new_safe = new.iter().any(|(p, e)| !e.1 && old.get(*p) != Some(e));
    let can_have_moved = has_new_safe && !is_safe_gone && !has_new;
    let is_gone = |release: &str| new.values().all(|(r, _)| *r != release);
    let mut has_progress = false;
    for platform in old.keys().chain(new.keys()) {
        match (find(old, platform), find(new, platform)) {
            (Some((from, _)), Some((to, true))) if from != to => return false,
            (None, Some((_, true))) if old.values().any(|(_, vulnerable)| !vulnerable) => {
                return false;
            }
            (Some((_, true)), Some((_, false))) => has_progress = true,
            (Some((release, true)), None) => has_progress |= can_have_moved || is_gone(&release),
            _ => {}
        }
    }
    has_progress
}

/// Whether Bundler took a fix.
#[derive(Debug, PartialEq, Eq)]
enum Taken {
    Yes,
    /// It did, but these versions for other platforms can still have an advisory.
    Partly(Vec<String>),
    No,
    /// It has reached the release age, so an ordinary update could take it.
    IsOld,
}

/// Gems that move before the release age, in a copy of Gemfile.lock.
struct Gems<'a> {
    lock: &'a ProjectLock,
    cmd: &'a DepsCommand,
    copy: &'a Path,
    cutoff: Timestamp,
    /// The gems whose advisories were looked up: those in Gemfile.lock.
    checked: &'a [(String, String, Source)],
    /// When each version of a gem was published.
    dates: BTreeMap<String, BTreeMap<String, Timestamp>>,
}

impl Gems<'_> {
    /// Updates `name` to `fix`, and whatever that needs. When Bundler does not, that
    /// leaves something else in the lockfile.
    async fn take(
        &mut self,
        name: &str,
        fix: &Release,
        before: &str,
        execute: impl Fn(&DepsCommand) -> Result<()>,
    ) -> Result<Taken> {
        let published = self.published(name, &fix.to_string()).await?;
        if published <= self.cutoff {
            return Ok(Taken::IsOld);
        }
        let days = Timestamp::now().duration_since(published).as_hours() / 24;
        // The first keeps to the locked version's own line where it can. Several
        // lines often get a fix on the same day.
        let mut partly: Option<(String, Vec<String>)> = None;
        for level in ["--patch", "--minor", "--major"] {
            crate::file::write(self.copy, before)?;
            if let Err(err) = execute(&gem_update(self.cmd, name, level, days)) {
                debug!("bundler did not update {name}: {err:#}");
                continue;
            }
            let after = std::fs::read_to_string(self.copy)?;
            let Some(left) = self.left(name, before, &after).await? else {
                continue;
            };
            if left.is_empty() {
                return Ok(Taken::Yes);
            }
            if partly.as_ref().is_none_or(|(_, l)| left.len() < l.len()) {
                partly = Some((after, left));
            }
        }
        let Some((after, left)) = partly else {
            return Ok(Taken::No);
        };
        crate::file::write(self.copy, after)?;
        Ok(Taken::Partly(left))
    }

    /// The versions of `name` in `public` that have an advisory, or that nobody looked
    /// up, as the ordinary update moved to them. A fix does not count, though it can
    /// have an advisory that nothing fixes.
    fn vulnerable(&self, public: &[(String, String, Source)], name: &str) -> Vec<String> {
        let is_checked = |(_, version, source): &(String, String, Source)| {
            let release = split_platform(version).0;
            let mut checked = self.checked.iter();
            checked.any(|(n, v, s)| n == name && s == source && split_platform(v).0 == release)
        };
        let is_vulnerable = |package: &&(String, String, Source)| {
            package.0 == name
                && !self.lock.is_fix(name, &package.1)
                && (!is_checked(package)
                    || self.lock.is_affected(std::slice::from_ref(*package), name))
        };
        let vulnerable = public.iter().filter(is_vulnerable);
        vulnerable.map(|(_, version, _)| version.clone()).collect()
    }

    /// The versions of `name` that still have an advisory `after` others moved to a
    /// fix. None when none did, when one moved to another version, or when something
    /// else moved that is neither a fix nor old enough.
    /// A gem can be locked at another version for another platform.
    async fn left(&mut self, name: &str, before: &str, after: &str) -> Result<Option<Vec<String>>> {
        if let Err(err) = self.lock.limits.check(self.copy, before, after) {
            debug!("{err:#}");
            return Ok(None);
        }
        let had = self.vulnerable(&public_packages(self.copy, before)?, name);
        let before = all_packages(self.copy, before)?;
        let public = public_packages(self.copy, after)?;
        let after = all_packages(self.copy, after)?;
        for (gem, version) in after.difference(&before) {
            // Nothing says how old one from elsewhere is, or whether it has the fix,
            // and rubygems.org is not told its name.
            let is_public = public
                .iter()
                .any(|(n, v, source)| (n, v) == (gem, version) && *source == Source::RubyGems);
            if !is_public {
                return Ok(None);
            }
            if self.lock.is_fix(gem, version) {
                continue;
            }
            let release = split_platform(version).0;
            if gem == name {
                // Only what was locked has been looked up, so another release can have
                // an advisory.
                let mut versions = before.iter().filter(|(gem, _)| gem == name);
                if !versions.any(|(_, version)| split_platform(version).0 == release) {
                    debug!("bundler moved {name} to {version}, which is not a fix");
                    return Ok(None);
                }
            }
            match self.published(gem, release).await {
                Ok(published) if published <= self.cutoff => {}
                Ok(_) => return Ok(None),
                Err(err) => {
                    debug!("{err:#}");
                    return Ok(None);
                }
            }
        }
        let left = self.vulnerable(&public, name);
        // Another platform can have the fix already.
        let mut versions = public.iter().filter(|(gem, ..)| gem == name);
        let has_fix = versions.any(|(_, version, _)| self.lock.is_fix(name, version));
        let is_better = is_better(
            &by_platform(&before, name, &had),
            &by_platform(&after, name, &left),
        );
        Ok((has_fix && is_better).then_some(left))
    }

    async fn published(&mut self, name: &str, version: &str) -> Result<Timestamp> {
        #[derive(Deserialize)]
        struct Gem {
            number: String,
            created_at: Timestamp,
        }
        if !self.dates.contains_key(name) {
            let url = format!("https://rubygems.org/api/v1/versions/{name}.json");
            let gems: Vec<Gem> = HTTP.json(url).await?;
            let mut dates = BTreeMap::new();
            for gem in gems {
                // Each platform has its own date. All have to be old enough.
                let date = dates.entry(gem.number).or_insert(gem.created_at);
                *date = gem.created_at.max(*date);
            }
            self.dates.insert(name.to_string(), dates);
        }
        let date = self.dates[name].get(version).copied();
        date.ok_or_else(|| eyre!("rubygems.org does not say when {name} {version} was published"))
    }
}

/// `cmd`, a Bundler update, for `name` alone, with a cooldown of `days`.
fn gem_update(cmd: &DepsCommand, name: &str, level: &str, days: i64) -> DepsCommand {
    let mut cmd = cmd.clone();
    let options = cmd.args.iter().take_while(|arg| *arg != "--update");
    let options = options.filter(|arg| !arg.starts_with("--cooldown="));
    let mut args = options.cloned().collect_vec();
    args.push(format!("--cooldown={days}"));
    args.extend(["--update", name, "--conservative", level].map(str::to_string));
    cmd.description =
        format!("bundle lock --update {name} --conservative {level} (fixes an advisory)");
    cmd.args = args;
    cmd
}

/// Adds a fix of `name` to what to try before anything else. A young version of
/// it that uv.lock has stays possible.
fn add_fix(
    exemptions: &mut Exemptions,
    name: &str,
    version: String,
    published: Timestamp,
    can_pin: bool,
) {
    let known = exemptions.entry(name.to_string()).or_default();
    // Fixes come after it.
    let kept = known.first().filter(|first| first.is_locked);
    let fix = Exemption {
        version,
        published: kept.map_or(published, |kept| kept.published.max(published)),
        pinned: false,
        can_pin,
        is_locked: false,
    };
    known.push(fix);
}

/// Leaves out what is tried of `name`. Without a fix, uv may still keep the young
/// version that uv.lock has, which would move back otherwise.
fn leave_out(exemptions: &mut Exemptions, name: &str) {
    let Some(known) = exemptions.get_mut(name) else {
        return;
    };
    if known.last().is_some_and(|last| last.is_locked) {
        known.clear();
    }
    known.retain(|e| e.is_locked);
    if known.is_empty() {
        exemptions.remove(name);
    }
}

/// `cmd`, an update with uv, with `exemptions` from its cutoff. The lockfile has
/// the packages `locked`.
fn exempted(cmd: &DepsCommand, exemptions: &Exemptions, locked: &BTreeSet<String>) -> DepsCommand {
    let mut cmd = cmd.clone();
    let is_held = |name: &str| {
        let current = exemptions.get(name).and_then(|e| e.last());
        current.is_some_and(|e| e.pinned && e.is_locked)
    };
    // uv leaves a package alone when it is told which others to upgrade. A pin
    // would remove other versions of it, for other platforms.
    if exemptions.keys().any(|name| is_held(name)) {
        let all = cmd.args.iter().any(|arg| arg == "--upgrade");
        cmd.args.retain(|arg| {
            let named = arg.strip_prefix("--upgrade-package=");
            arg != "--upgrade" && !named.is_some_and(is_held)
        });
        if all {
            let others = locked.iter().filter(|name| !is_held(name));
            let others = others.map(|name| format!("--upgrade-package={name}"));
            cmd.args.extend(others);
        }
    }
    let current = exemptions.iter();
    for (name, exemption) in current.filter_map(|(name, e)| Some((name, e.last()?))) {
        let version = &exemption.version;
        // The whole second after it: uv records this in uv.lock, and an index and
        // the lockfile give a date with a different precision.
        let until = Timestamp::from_second(exemption.published.as_second() + 1)
            .unwrap_or(exemption.published);
        cmd.args
            .push(format!("--exclude-newer-package={name}={until}"));
        if exemption.pinned && !exemption.is_locked {
            cmd.args
                .push(format!("--upgrade-package={name}=={version}"));
        }
    }
    cmd
}

/// When PyPI got the first and the last file of a version.
async fn pypi_release(name: &str, version: &str) -> Result<(Timestamp, Timestamp)> {
    #[derive(Deserialize)]
    struct Project {
        urls: Vec<File>,
    }
    #[derive(Deserialize)]
    struct File {
        upload_time_iso_8601: Timestamp,
    }
    let url = format!("https://pypi.org/pypi/{name}/{version}/json");
    let project: Project = HTTP.json(url).await?;
    let dates = project.urls.iter().map(|file| file.upload_time_iso_8601);
    match dates.minmax().into_option() {
        Some(dates) => Ok(dates),
        None => bail!("PyPI has no files of it"),
    }
}

/// A version in uv.lock.
struct UvPackage {
    name: String,
    version: String,
    /// The index it is from, if it is from one.
    registry: Option<String>,
    /// When its first and last files were published, if the index said so.
    dates: Option<(Timestamp, Timestamp)>,
}

impl UvPackage {
    fn id(&self) -> (&str, &str, Option<&str>) {
        (&self.name, &self.version, self.registry.as_deref())
    }
}

fn uv_packages(contents: &str) -> Result<Vec<UvPackage>> {
    #[derive(Deserialize)]
    struct Lock {
        #[serde(default)]
        package: Vec<Package>,
    }
    #[derive(Deserialize)]
    struct Package {
        name: String,
        version: Option<String>,
        #[serde(default)]
        source: BTreeMap<String, toml::Value>,
        sdist: Option<File>,
        #[serde(default)]
        wheels: Vec<File>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "kebab-case")]
    struct File {
        upload_time: Option<String>,
    }
    let lock: Lock = toml::from_str(contents)?;
    let packages = lock.package.into_iter().filter_map(|package| {
        let files = package.sdist.iter().chain(&package.wheels);
        let dates = files.filter_map(|file| file.upload_time.as_ref()?.parse().ok());
        let dates = dates.minmax().into_option();
        let registry = package.source.get("registry");
        let registry = registry.map(|url| match url.as_str() {
            Some(url) => url.trim_end_matches('/').to_string(),
            None => url.to_string(),
        });
        Some(UvPackage {
            name: package.name,
            version: package.version?,
            registry,
            dates,
        })
    });
    Ok(packages.collect())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::cli::deps::upgrade::advisories::Fixes;

    const CUTOFF: &str = "2026-01-10T00:00:00Z";

    fn uv_lock(packages: &[(&str, &str, &str)]) -> String {
        let packages = packages.iter().map(|(name, version, date)| {
            format!(
                "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = {{ registry = \"https://pypi.org/simple\" }}\nsdist = {{ url = \"x\", upload-time = \"{date}T00:00:00Z\" }}\n"
            )
        });
        packages.collect()
    }

    fn lock(dir: &Path, fixes: &[(&str, &str)]) -> ProjectLock {
        let mut found = Fixes::default();
        for (name, version) in fixes {
            let release = Release::parse("PyPI", version).unwrap();
            let releases = found.releases.entry(name.to_string()).or_default();
            releases.insert(release);
        }
        ProjectLock {
            provider: "uv",
            manifest: dir.join("pyproject.toml"),
            lockfile: dir.join("uv.lock"),
            age_exclude: Default::default(),
            fixes: found.into(),
            cutoff: Some(CUTOFF.parse().unwrap()),
            security: None,
            limits: Default::default(),
            selected: vec![],
            within_major: false,
            majors: None,
            command: DepsCommand {
                program: "uv".into(),
                args: vec!["lock".into(), "--upgrade".into()],
                env: Default::default(),
                cwd: None,
                description: String::new(),
                inline: false,
            },
        }
    }

    fn exemption(version: &str, date: &str) -> Exemption {
        Exemption {
            version: version.into(),
            published: format!("{date}T00:00:00Z").parse().unwrap(),
            pinned: false,
            can_pin: true,
            is_locked: false,
        }
    }

    /// Runs uv, which locks what `resolve` gives for its arguments, and returns
    /// the arguments of each run.
    fn run(
        lock: &ProjectLock,
        before: &str,
        exemptions: Exemptions,
        resolve: impl Fn(&str) -> Result<String>,
    ) -> Vec<String> {
        std::fs::write(&lock.manifest, "").unwrap();
        std::fs::write(&lock.lockfile, before).unwrap();
        let runs = RefCell::new(vec![]);
        let execute = |cmd: &DepsCommand| {
            // Each starts from the same lockfile.
            assert_eq!(std::fs::read_to_string(&lock.lockfile)?, before);
            let args = cmd.args[1..].join(" ").replace("--upgrade ", "");
            let args = args.trim_end_matches("--upgrade").to_string();
            runs.borrow_mut().push(args.clone());
            Ok(std::fs::write(&lock.lockfile, resolve(&args)?)?)
        };
        let cutoff = lock.cutoff.unwrap();
        lock.run_uv(&lock.command, before, cutoff, exemptions, execute)
            .unwrap();
        runs.into_inner()
    }

    #[test]
    fn uv_takes_a_fix_and_no_other_young_release() {
        let dir = tempfile::tempdir().unwrap();
        let lock = lock(dir.path(), &[("a", "1.0.1")]);
        let before = uv_lock(&[("a", "1.0.0", "2025-01-01")]);
        let fixed = uv_lock(&[("a", "1.0.1", "2026-01-12")]);
        let fixes = || Exemptions::from([("a".into(), vec![exemption("1.0.1", "2026-01-12")])]);
        let until = "--exclude-newer-package=a=2026-01-12T00:00:01Z";
        let read = || std::fs::read_to_string(&lock.lockfile).unwrap();

        assert_eq!(run(&lock, &before, fixes(), |_| Ok(fixed.clone())), [until]);
        assert_eq!(read(), fixed);

        // Another young release comes first, until uv has to take the fix.
        let other = uv_lock(&[("a", "2.0.0", "2026-01-11")]);
        let pinned = format!("{until} --upgrade-package=a==1.0.1");
        let runs = run(&lock, &before, fixes(), |args| {
            Ok(match args.contains("==") {
                true => fixed.clone(),
                false => other.clone(),
            })
        });
        assert_eq!(runs, [until, &pinned]);
        assert_eq!(read(), fixed);

        // A requirement rules the fix out, so it waits like any other release.
        let runs = run(&lock, &before, fixes(), |args| match args {
            "" => Ok(before.clone()),
            args if args.contains("==") => bail!("no solution"),
            _ => Ok(other.clone()),
        });
        assert_eq!(runs, [until, &pinned, ""]);
        assert_eq!(read(), before);

        // Another package comes along without a date, so it may be too young. One that
        // is not from an index has no age.
        let along = format!("{fixed}[[package]]\nname = \"b\"\nversion = \"1.0.0\"\n");
        for (source, expected) in [
            (
                "registry = \"https://example.com/simple\"",
                vec![until, "", ""],
            ),
            ("git = \"https://example.com/b\"", vec![until]),
        ] {
            let along = format!("{along}source = {{ {source} }}\n");
            let runs = run(&lock, &before, fixes(), |args| {
                Ok(if args.is_empty() {
                    before.clone()
                } else {
                    along.clone()
                })
            });
            assert_eq!(runs, expected);
        }

        // Another index has the version, which need not be the release with the fix.
        let elsewhere = fixed.replace("https://pypi.org/simple", "https://example.com/simple");
        let runs = run(&lock, &before, fixes(), |args| {
            Ok(match args {
                "" => before.clone(),
                _ => elsewhere.clone(),
            })
        });
        assert_eq!(runs, [until, &pinned, ""]);
        assert_eq!(read(), before);
    }

    #[test]
    fn uv_keeps_a_young_version_that_is_locked() {
        let dir = tempfile::tempdir().unwrap();
        let mut lock = lock(dir.path(), &[]);
        let contents = uv_lock(&[
            ("a", "1.0.1", "2026-01-12"),
            ("b", "1.0.0", "2026-01-01"),
            ("c", "3.0.0", "2026-01-11"),
        ]);
        let mut fixes = Fixes::default();
        fixes.worse.insert(("c".into(), "3.0.0".into()));
        lock.fixes = fixes.into();
        let cutoff = lock.cutoff.unwrap();
        // The advisory lets `c` move back to an older version.
        let locked = Exemption {
            is_locked: true,
            ..exemption("1.0.1", "2026-01-12")
        };
        assert_eq!(
            lock.locked_after(&contents, cutoff).unwrap(),
            Exemptions::from([("a".into(), vec![locked])])
        );
    }

    #[test]
    fn a_fix_that_fails_does_not_move_a_young_locked_version_back() {
        let dir = tempfile::tempdir().unwrap();
        let lock = lock(dir.path(), &[("a", "1.0.1")]);
        let before = uv_lock(&[("a", "1.0.0", "2025-01-01"), ("b", "1.0.1", "2026-01-11")]);
        let mut exemptions = lock.locked_after(&before, lock.cutoff.unwrap()).unwrap();
        let published = exemption("1.0.1", "2026-01-12").published;
        add_fix(&mut exemptions, "a", "1.0.1".into(), published, true);
        let fix = "--exclude-newer-package=a=2026-01-12T00:00:01Z";
        let kept = "--exclude-newer-package=b=2026-01-11T00:00:01Z";
        let both = format!("{fix} {kept}");
        let young = "[[package]]\nname = \"c\"\nversion = \"1.0.0\"\nsource = { registry = \"https://example.com/simple\" }\n";
        // uv fails with it, or takes another young release along.
        for brings_another in [false, true] {
            let runs = run(&lock, &before, exemptions.clone(), |args| {
                match args.contains(fix) {
                    true if brings_another => Ok(format!("{before}{young}")),
                    true => bail!("no solution"),
                    false => Ok(before.clone()),
                }
            });
            // It is run without the fix once to see what comes along anyway.
            let without = if brings_another { 2 } else { 1 };
            let expected: Vec<_> = [vec![both.as_str()], vec![kept; without]].concat();
            assert_eq!(runs, expected);
        }
        // What comes without the fix as well is not held against either.
        let runs = run(&lock, &before, exemptions, |_| {
            Ok(format!("{before}{young}"))
        });
        assert_eq!(runs, [both.as_str(), kept]);
    }

    #[test]
    fn a_fix_that_uv_cannot_take_does_not_hold_back_another() {
        let dir = tempfile::tempdir().unwrap();
        let lock = lock(
            dir.path(),
            &[("a", "1.0.1"), ("b", "1.0.1"), ("c", "1.0.1")],
        );
        let locked = |fixed: &[&str]| {
            let version = |name| match fixed.contains(&name) {
                true => (name, "1.0.1", "2026-01-12"),
                false => (name, "1.0.0", "2025-01-01"),
            };
            uv_lock(&["a", "b", "c"].map(version))
        };
        let before = locked(&[]);
        let fixes = ["a", "b", "c"].map(|name| {
            let fix = exemption("1.0.1", "2026-01-12");
            (name.to_string(), vec![fix])
        });
        let young = "[[package]]\nname = \"d\"\nversion = \"1.0.0\"\nsource = { registry = \"https://example.com/simple\" }\n";
        let read = || std::fs::read_to_string(&lock.lockfile).unwrap();
        // uv fails with the fix for b, or takes another young release along.
        for brings_another in [false, true] {
            run(&lock, &before, fixes.clone().into(), |args| {
                let has = |name: &&str| args.contains(&format!("-package={name}="));
                let fixed = ["a", "b", "c"].into_iter().filter(has).collect_vec();
                match fixed.contains(&"b") {
                    true if brings_another => Ok(format!("{}{young}", locked(&fixed))),
                    true => bail!("no solution"),
                    false => Ok(locked(&fixed)),
                }
            });
            assert_eq!(read(), locked(&["a", "c"]));
        }
        // One that comes along anyway is no reason to drop any.
        let runs = run(&lock, &before, fixes.clone().into(), |args| {
            let has = |name: &&str| args.contains(&format!("-package={name}="));
            let fixed = ["a", "b", "c"].into_iter().filter(has).collect_vec();
            Ok(format!("{}{young}", locked(&fixed)))
        });
        assert_eq!(read(), format!("{}{young}", locked(&["a", "b", "c"])));
        assert_eq!(runs.len(), 2);
        // Some can need each other, or one with a later name, whatever else uv cannot take.
        for (needs, bad) in [
            (vec![("a", "c"), ("c", "a")], vec!["b"]),
            (vec![("a", "d")], vec!["b", "c"]),
        ] {
            let names = ["a", "b", "c", "d"];
            let locked = |fixed: &[&str]| {
                let version = |name| match fixed.contains(&name) {
                    true => (name, "1.0.1", "2026-01-12"),
                    false => (name, "1.0.0", "2025-01-01"),
                };
                uv_lock(&names.map(version))
            };
            let fixes =
                names.map(|name| (name.to_string(), vec![exemption("1.0.1", "2026-01-12")]));
            let lock = self::lock(dir.path(), &names.map(|name| (name, "1.0.1")));
            run(&lock, &locked(&[]), fixes.into(), |args| {
                let has = |name: &&str| args.contains(&format!("-package={name}="));
                let fixed = names.into_iter().filter(has).collect_vec();
                let lacks =
                    |(name, other): &(&str, &str)| fixed.contains(name) && !fixed.contains(other);
                if bad.iter().any(|name| fixed.contains(name)) || needs.iter().any(lacks) {
                    bail!("no solution");
                }
                Ok(locked(&fixed))
            });
            let good = names.into_iter().filter(|name| !bad.contains(name));
            assert_eq!(read(), locked(&good.collect_vec()));
        }
        // The fix brings another version of what comes along anyway, which nothing vetted.
        let fix = Exemptions::from([("a".into(), vec![exemption("1.0.1", "2026-01-12")])]);
        let old = format!("{before}{young}");
        run(&lock, &before, fix, |args| match args {
            "" => Ok(old.clone()),
            _ => Ok(format!(
                "{}{}",
                locked(&["a"]),
                young.replace("1.0.0", "2.0.0")
            )),
        });
        assert_eq!(read(), old);
        // What comes only when the young version in uv.lock moves back does not come anyway.
        let held = Exemption {
            is_locked: true,
            ..exemption("1.0.1", "2026-01-11")
        };
        let fix = Exemptions::from([("a".into(), vec![held, exemption("1.0.2", "2026-01-12")])]);
        let holds = uv_lock(&[("a", "1.0.1", "2026-01-11")]);
        let lock_a = self::lock(dir.path(), &[("a", "1.0.2")]);
        run(&lock_a, &holds, fix, |args| {
            if args.contains("=2026-01-11") {
                return Ok(holds.clone());
            }
            let moved = match args.contains("=2026-01-12") {
                true => ("a", "1.0.2", "2026-01-12"),
                false => ("a", "1.0.0", "2025-01-01"),
            };
            Ok(format!("{}{young}", uv_lock(&[moved])))
        });
        assert_eq!(read(), holds);
        // A fix can need another package's older one, when uv cannot take the newer.
        let lock_c = self::lock(
            dir.path(),
            &[
                ("a", "1.0.1"),
                ("a", "1.0.2"),
                ("b", "1.0.1"),
                ("c", "1.0.1"),
            ],
        );
        for bad_c in [false, true] {
            let mut fixes = Exemptions::from(fixes.clone());
            let newer = exemption("1.0.2", "2026-01-13");
            fixes.get_mut("a").unwrap().push(newer);
            run(&lock_c, &before, fixes, |args| {
                let has = |name: &&str| args.contains(&format!("-package={name}="));
                let fixed = ["a", "b", "c"].into_iter().filter(has).collect_vec();
                let lacks_a = fixed.contains(&"b") && !fixed.contains(&"a");
                if args.contains("a=2026-01-13") || lacks_a || bad_c && fixed.contains(&"c") {
                    bail!("no solution");
                }
                Ok(locked(&fixed))
            });
            let good: &[&str] = if bad_c { &["a", "b"] } else { &["a", "b", "c"] };
            assert_eq!(read(), locked(good));
        }
        // An older fix for a keeps out the one for b, which is what fails.
        let mut two = Exemptions::from(fixes.clone());
        two.remove("c");
        two.get_mut("a")
            .unwrap()
            .push(exemption("1.0.2", "2026-01-13"));
        let with_a = |version, date| {
            let rest = ["b", "c"].map(|name| (name, "1.0.0", "2025-01-01"));
            uv_lock(&[("a", version, date), rest[0], rest[1]])
        };
        run(&lock_c, &before, two, |args| {
            let (older, newer) = (args.contains("a=2026-01-12"), args.contains("a=2026-01-13"));
            match args.contains("-package=b=") {
                true if !older => bail!("no solution"),
                _ if newer => Ok(with_a("1.0.2", "2026-01-13")),
                _ if older => Ok(with_a("1.0.1", "2026-01-12")),
                _ => Ok(before.clone()),
            }
        });
        assert_eq!(read(), with_a("1.0.2", "2026-01-13"));
        // The fix for b does not work alone either, as uv takes another young release of it.
        let other_b = uv_lock(&[
            ("a", "1.0.0", "2025-01-01"),
            ("b", "1.0.2", "2026-01-12"),
            ("c", "1.0.0", "2025-01-01"),
        ]);
        let mut two = Exemptions::from(fixes.clone());
        two.remove("c");
        run(&lock, &before, two, |args| {
            let has = |name: &str| args.contains(&format!("-package={name}="));
            match (has("a"), has("b")) {
                (false, true) if !args.contains("==") => Ok(other_b.clone()),
                (_, true) => bail!("no solution"),
                (true, false) => Ok(locked(&["a"])),
                (false, false) => Ok(before.clone()),
            }
        });
        assert_eq!(read(), locked(&["a"]));
        // The project needs the fix for a, so uv fails without any too.
        run(&lock, &before, fixes.clone().into(), |args| {
            let has = |name: &&str| args.contains(&format!("-package={name}="));
            let fixed = ["a", "b", "c"].into_iter().filter(has).collect_vec();
            if fixed.contains(&"b") || !fixed.contains(&"a") {
                bail!("no solution");
            }
            Ok(locked(&fixed))
        });
        assert_eq!(read(), locked(&["a", "c"]));
        // When uv fails in any case, it runs once more without them, and says so.
        let runs = run(&lock, &before, fixes.into(), |args| match args {
            "" => Ok(before.clone()),
            _ => bail!("offline"),
        });
        assert_eq!(runs.last().unwrap(), "");
        assert_eq!(read(), before);
    }

    #[test]
    fn the_same_version_from_another_index_is_another_release() {
        let dir = tempfile::tempdir().unwrap();
        let lock = lock(dir.path(), &[]);
        let after = uv_lock(&[("a", "1.0.0", "2026-01-12")]);
        let before = after.replace("https://pypi.org/simple", "https://example.com/simple");
        let young = |before: &str| {
            lock.too_young(before, &after, lock.cutoff.unwrap())
                .unwrap()
        };
        assert!(young(&after).is_empty());
        let pypi = Some("https://pypi.org/simple".to_string());
        let release = ("a".to_string(), "1.0.0".to_string(), pypi);
        assert_eq!(young(&before), BTreeSet::from([release]));
    }

    #[test]
    fn a_gem_is_better_when_no_platform_gets_worse() {
        // 1 and 2 are vulnerable, 3 is safe, and 9 is a fix.
        let check = |old: &str, new: &str| {
            let parse = |text: &str| -> BTreeSet<(String, String)> {
                let versions = text.split(' ').map(|v| ("a".to_string(), v.to_string()));
                versions.collect()
            };
            let vulnerable = |packages: &BTreeSet<(String, String)>| {
                let versions = packages.iter().map(|(_, version)| version.clone());
                versions.filter(|v| v.starts_with(['1', '2'])).collect_vec()
            };
            let (old, new) = (parse(old), parse(new));
            let (had, left) = (vulnerable(&old), vulnerable(&new));
            is_better(
                &by_platform(&old, "a", &had),
                &by_platform(&new, "a", &left),
            )
        };
        for (old, new) in [
            ("1", "9"),
            ("1 2-java", "9 2-java"),
            // Entries that become one, or get another platform.
            ("9 2-java", "9"),
            ("1 2-java", "1-linux 9-java"),
            ("1-linux", "9-linux-gnu"),
            ("1-linux 1-java", "9-linux-gnu 1-java"),
            ("1 3-java", "3-linux 9-java"),
            // One platform gets a fix, and the others keep the entry for any.
            ("1", "1 9-java"),
        ] {
            assert!(check(old, new), "{old} -> {new}");
        }
        for (old, new) in [
            ("1", "1"),
            ("9 1-java", "9-linux 1-java"),
            // Another name for a platform fixes nothing.
            ("1 2-java", "1-linux 2-java"),
            ("9 2-java", "9-linux 2-jruby"),
            ("1-linux 1-java", "1-linux-gnu 1-java"),
            // Nor do two names that become one.
            ("9-arm 1-gnu 1-linux", "9-arm 1-gnu"),
            ("9-arm 1-gnu 1-linux", "9-arm64 1-gnu"),
            ("9 1-arm 1-x86", "9 1-arm 1-x64 1-x86"),
            // Linux had the safe entry for any.
            ("3 1-java", "3 1-linux 9-java"),
            // Java gets the vulnerable entry for any.
            ("1 3-java 1-arm", "1 9-arm"),
            // A safe entry is gone, and can have been for the same platform.
            ("1 3-java 3-arm", "1-x86 9-java 3-arm"),
            ("1 3-linux 2-java", "1-linux-gnu 9-java"),
            ("1-java 3-linux", "9-java 3-linux 1-arm"),
            // Another vulnerable release.
            ("1 2-java", "2 9-java"),
        ] {
            assert!(!check(old, new), "{old} -> {new}");
        }
    }

    #[tokio::test]
    async fn a_gem_moves_to_the_fixes_bundler_can_take() {
        let dir = tempfile::tempdir().unwrap();
        let mut lock = lock(dir.path(), &[]);
        lock.provider = "bundler";
        lock.lockfile = dir.path().join("Gemfile.lock");
        let mut fixes = Fixes::default();
        for (affected, fix) in [("1.0.0", "1.0.1"), ("2.0.0", "2.0.1")] {
            fixes.affected.insert(("a".into(), affected.into()));
            let releases = fixes.releases.entry("a".into()).or_default();
            releases.insert(Release::parse("RubyGems", fix).unwrap());
        }
        lock.fixes = fixes.into();
        let contents = |[ruby, java]: [&str; 2]| {
            format!(
                "GEM\n  remote: https://rubygems.org/\n  specs:\n    a ({ruby})\n    a ({java}-java)\n"
            )
        };
        let before = ["1.0.0", "2.0.0"];
        // What Bundler leaves with --patch, and with the other levels.
        let take = async |lock: &ProjectLock, before, patch, other| {
            let checked = [["1.0.0", "2.0.0"], ["3.0.0", "4.0.0"]].map(contents);
            let checked = checked.map(|text| public_packages(&lock.lockfile, &text).unwrap());
            let checked = checked.concat();
            let published = "2026-01-12T00:00:00Z".parse().unwrap();
            let old = "2025-01-01T00:00:00Z".parse().unwrap();
            let dates = [
                ("0.9.0", old),
                ("1.0.0", old),
                ("1.0.1", published),
                ("2.0.0", old),
                ("3.0.0", old),
                ("4.0.0", published),
            ];
            let dates = dates.map(|(version, date)| (version.to_string(), date));
            let dates = BTreeMap::from(dates);
            let mut gems = Gems {
                lock,
                cmd: &lock.command,
                copy: &lock.lockfile,
                cutoff: lock.cutoff.unwrap(),
                checked: &checked,
                dates: BTreeMap::from([("a".to_string(), dates)]),
            };
            let fix = Release::parse("RubyGems", "1.0.1").unwrap();
            let execute = |cmd: &DepsCommand| {
                let is_patch = cmd.args.iter().any(|arg| arg == "--patch");
                let after = contents(if is_patch { patch } else { other });
                Ok(std::fs::write(&lock.lockfile, after)?)
            };
            let taken = gems.take("a", &fix, &contents(before), execute).await;
            (
                taken.unwrap(),
                std::fs::read_to_string(&lock.lockfile).unwrap(),
            )
        };
        let (one, both) = (["1.0.1", "2.0.0"], ["1.0.1", "2.0.1"]);
        // A level that fixes both platforms goes before one that fixes one.
        let taken = take(&lock, before, one, both).await;
        assert_eq!(taken, (Taken::Yes, contents(both)));
        // Better one than none.
        let taken = take(&lock, before, one, before).await;
        assert_eq!(
            taken,
            (Taken::Partly(vec!["2.0.0-java".into()]), contents(one))
        );
        assert_eq!(take(&lock, before, before, before).await.0, Taken::No);
        // Both can end at one version.
        let same = ["1.0.1", "1.0.1"];
        assert_eq!(take(&lock, one, same, same).await.0, Taken::Yes);
        // The ordinary update can have moved it to a version that nobody looked up.
        let moved = ["0.9.9", "0.9.9"];
        assert_eq!(take(&lock, moved, same, same).await.0, Taken::Yes);
        // Bundler can write the release that stays for another platform.
        let renamed = ["1.0.0-x86_64-linux", "2.0.1"];
        assert_eq!(
            take(&lock, before, renamed, renamed).await.0,
            Taken::Partly(vec!["1.0.0-x86_64-linux".into()])
        );
        // That alone fixes nothing.
        let renamed = ["1.0.0-x86_64-linux", "2.0.0"];
        assert_eq!(take(&lock, before, renamed, renamed).await.0, Taken::No);
        // Nor when a fix that was locked already is renamed too.
        let renamed = ["1.0.1-x86_64-linux", "2.0.0-x86"];
        assert_eq!(take(&lock, one, renamed, renamed).await.0, Taken::No);
        // Not when a platform can have moved there from a release that is safe.
        // Another platform still has that one here.
        let (safe, moved) = (
            ["1.0.0", "3.0.0-arm)\n    a (3.0.0"],
            ["1.0.0-x86", "3.0.0-arm)\n    a (1.0.1"],
        );
        assert_eq!(take(&lock, safe, moved, moved).await.0, Taken::No);
        // A safe release can be renamed, unless its build is too young.
        let (safe, renamed) = (["1.0.0", "3.0.0"], ["3.0.0-x86", "1.0.1"]);
        assert_eq!(take(&lock, safe, renamed, renamed).await.0, Taken::Yes);
        let (young, renamed) = (["1.0.0", "4.0.0"], ["4.0.0-x86", "1.0.1"]);
        assert_eq!(take(&lock, young, renamed, renamed).await.0, Taken::No);
        // Not when a platform moves to the release of another one.
        let swapped = ["2.0.0", "2.0.1"];
        assert_eq!(take(&lock, before, swapped, swapped).await.0, Taken::No);
        // Nor when one moves to a version that nobody looked up now.
        let other = ["1.0.1", "0.9.0"];
        assert_eq!(take(&lock, before, other, other).await.0, Taken::No);
        // One that is locked already can have an advisory that nothing fixes.
        let mut fixes = Fixes::clone(&lock.fixes);
        fixes.affected.insert(("a".into(), "1.0.1".into()));
        lock.fixes = fixes.into();
        assert_eq!(take(&lock, one, both, both).await.0, Taken::Yes);
    }

    #[test]
    fn uv_tries_an_older_fix_when_it_cannot_take_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        let lock = lock(dir.path(), &[("a", "1.0.1"), ("a", "2.0.1")]);
        let before = uv_lock(&[("a", "1.0.0", "2025-01-01")]);
        let fixed = uv_lock(&[("a", "1.0.1", "2026-01-11")]);
        let mut fixes = Exemptions::new();
        for (version, date) in [("1.0.1", "2026-01-11"), ("2.0.1", "2026-01-12")] {
            let published = exemption(version, date).published;
            add_fix(&mut fixes, "a", version.into(), published, true);
        }
        let runs = run(&lock, &before, fixes, |args| match args {
            args if args.contains("2.0.1") => bail!("no solution"),
            args if args.contains("2026-01-12") => Ok(uv_lock(&[("a", "1.0.2", "2026-01-12")])),
            _ => Ok(fixed.clone()),
        });
        assert_eq!(runs.len(), 3);
        assert_eq!(std::fs::read_to_string(&lock.lockfile).unwrap(), fixed);
    }

    #[test]
    fn a_fix_is_pinned_only_when_it_replaces_older_vulnerable_versions() {
        let dir = tempfile::tempdir().unwrap();
        let can_pin = |versions: &[&str], affected: &[&str]| {
            let named = |versions: &[&str]| -> BTreeSet<_> {
                let versions = versions.iter();
                versions.map(|v| ("a".to_string(), v.to_string())).collect()
            };
            let fixes = Fixes {
                affected: named(affected),
                ..Default::default()
            };
            let mut lock = lock(dir.path(), &[]);
            lock.fixes = fixes.into();
            lock.can_pin(
                &named(versions),
                "a",
                &Release::parse("PyPI", "1.0.1").unwrap(),
            )
        };
        assert!(can_pin(&["1.0.0"], &["1.0.0"]));
        assert!(can_pin(&["0.9", "1.0.0"], &["0.9", "1.0.0"]));
        assert!(!can_pin(&["0.9", "1.0.0"], &["1.0.0"]));
        // It would move 2.0.0 back.
        assert!(!can_pin(&["1.0.0", "2.0.0"], &["1.0.0", "2.0.0"]));
    }

    #[test]
    fn a_fix_is_not_taken_early_once_the_vulnerable_version_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let mut lock = lock(dir.path(), &[("a", "1.0.2")]);
        let mut fixes = Fixes::clone(&lock.fixes);
        fixes.affected.insert(("a".into(), "1.0.0".into()));
        lock.fixes = fixes.into();
        let is_affected = |name: &str, version: &str| {
            let contents = uv_lock(&[(name, version, "2025-01-01")]);
            lock.is_affected(&public_packages(&lock.lockfile, &contents).unwrap(), name)
        };
        assert!(is_affected("a", "1.0.0"));
        assert!(!is_affected("a", "1.0.1"));
        assert!(!is_affected("b", "1.0.0"));
        // The same version from another index is not the one with the advisory.
        let elsewhere = uv_lock(&[("a", "1.0.0", "2025-01-01")]).replace("pypi.org", "example.com");
        let elsewhere = public_packages(&lock.lockfile, &elsewhere).unwrap();
        assert!(!lock.is_affected(&elsewhere, "a"));
    }

    #[test]
    fn a_fix_does_not_move_a_young_locked_version_back() {
        let dir = tempfile::tempdir().unwrap();
        let lock = lock(dir.path(), &[("a", "1.0.1")]);
        let before = uv_lock(&[
            ("a", "1.0.0", "2025-01-01"),
            ("a", "2.0.0", "2026-01-13"),
            ("b", "1.0.0", "2025-01-01"),
        ]);
        let mut exemptions = lock.locked_after(&before, lock.cutoff.unwrap()).unwrap();
        let published = exemption("1.0.1", "2026-01-12").published;
        add_fix(&mut exemptions, "a", "1.0.1".into(), published, false);
        let until = "--exclude-newer-package=a=2026-01-13T00:00:01Z";
        // Both fit before the later date.
        let both = uv_lock(&[("a", "1.0.1", "2026-01-12"), ("a", "2.0.0", "2026-01-13")]);
        assert_eq!(
            run(&lock, &before, exemptions.clone(), |_| Ok(both.clone())),
            [until]
        );
        // With another young release in the way, it leaves the package alone.
        let runs = run(&lock, &before, exemptions, |args| {
            match args.contains("--upgrade-package=b") {
                true => Ok(before.clone()),
                false => Ok(uv_lock(&[("a", "1.0.9", "2026-01-13")])),
            }
        });
        assert_eq!(
            runs,
            [until, until, &format!("--upgrade-package=b {until}")]
        );
    }

    #[test]
    fn bundler_updates_one_gem_with_a_shorter_cooldown() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = lock(dir.path(), &[]).command;
        let args = ["lock", "--lockfile=x", "--cooldown=7", "--update", "b"];
        cmd.args = args.map(str::to_string).to_vec();
        assert_eq!(
            gem_update(&cmd, "a", "--patch", 2).args,
            [
                "lock",
                "--lockfile=x",
                "--cooldown=2",
                "--update",
                "a",
                "--conservative",
                "--patch"
            ]
        );
    }
}
