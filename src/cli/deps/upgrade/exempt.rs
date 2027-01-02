//! How uv and Bundler take one release that fixes an advisory before it is old
//! enough. Neither can name that release: uv moves one package's cutoff, and
//! Bundler shortens its cooldown for a whole run. Both let in what else was
//! published by then, so what they lock is checked, and put back when it is too
//! young.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use futures_util::{StreamExt, stream};
use itertools::Itertools;
use jdx_err::{Result, bail, err};
use jiff::Timestamp;
use serde::Deserialize;

use super::uv_ages::Ages;
use super::{DepsCommand, ProjectLock, bump};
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

/// A version in uv.lock and the index it is from. Another version of a package, or the
/// same one from another index, is another release.
type LockedRelease = (String, String, Option<String>);

/// A lockfile before and after a lookup of newer releases for `--bump`.
#[derive(Debug)]
pub(super) struct Raised {
    pub before: String,
    pub after: String,
}

/// What uv may take of each package.
type Exemptions = BTreeMap<String, Exemption>;

/// What uv made of uv.lock.
struct UvUpdate {
    contents: String,
    /// What it brought that is too young, and not a fix.
    young: BTreeSet<LockedRelease>,
}

impl ProjectLock {
    /// Runs `cmd`, uv, with a later cutoff for the packages that have a fix, and
    /// for the ones the lockfile already holds in a younger version. Without the
    /// second, the run after a fix would move it back.
    pub(super) async fn update_uv(
        &self,
        cmd: &DepsCommand,
        ages: &Ages,
        execute: impl Fn(&DepsCommand) -> Result<()>,
    ) -> Result<()> {
        let cmd = &ages.apply(cmd);
        if !ages.has_limit() {
            return self.update_within_limits(|| execute(cmd));
        }
        let before = std::fs::read_to_string(&self.lockfile)?;
        let mut held = self.locked_after(&before, ages).unwrap_or_else(|err| {
            // uv says itself what is wrong with it.
            debug!("could not read {}: {err:#}", self.lockfile.display());
            Default::default()
        });
        let locked = all_packages(&self.lockfile, &before).unwrap_or_default();
        let public = public_packages(&self.lockfile, &before).unwrap_or_default();
        let mut raised = BTreeSet::new();
        if let Some(lookup) = &self.raised {
            // uv cannot do without these, as the project now requires them.
            for (name, mut fix) in self.locked_after(&lookup.after, ages)? {
                let package = (name, fix.version.clone());
                let Some(release) = self.release(&fix.version) else {
                    continue;
                };
                if !self.is_fix(&package.0, &package.1) || locked.contains(&package) {
                    continue;
                }
                let name = package.0;
                fix.is_locked = false;
                fix.can_pin = self.can_pin(&locked, &name, &release);
                if let Some(kept) = held.get(&name) {
                    fix.published = fix.published.max(kept.published);
                }
                raised.insert(name.clone());
                held.insert(name, fix);
            }
        }
        let mut fixes = BTreeMap::<String, Vec<Exemption>>::new();
        for (name, releases) in &self.fixes.releases {
            if raised.contains(name) || !upgrades(cmd, name) || !self.is_affected(&public, name) {
                continue;
            }
            let Some(cutoff) = ages.cutoff(name) else {
                continue;
            };
            for fix in releases {
                let can_pin = self.can_pin(&locked, name, fix);
                let version = fix.to_string();
                match pypi_release(name, &version).await {
                    Ok((first, _)) if first <= cutoff => {}
                    Ok((_, published)) => {
                        // A young version of it that uv.lock has stays possible.
                        let kept = held.get(name).map(|held| held.published);
                        fixes.entry(name.clone()).or_default().push(Exemption {
                            version,
                            published: kept.map_or(published, |kept| kept.max(published)),
                            pinned: false,
                            can_pin,
                            is_locked: false,
                        });
                    }
                    Err(err) => warn!(
                        "{name} {version} fixes an advisory, but waits for the release age, as mise cannot tell when it was published: {err:#}"
                    ),
                }
            }
        }
        self.run_uv(cmd, &before, ages, held, fixes, execute)
    }

    /// What the update after `plan` needs of the lookup that went from `before` to
    /// `after`: something when that raises a requirement to a fix.
    pub(super) fn raised(
        &self,
        plan: &bump::Plan,
        before: &str,
        after: &str,
    ) -> Result<Option<Arc<Raised>>> {
        let old = all_packages(&self.lockfile, before)?;
        let new = all_packages(&self.lockfile, after)?;
        let has_fix = new.difference(&old).any(|(name, version)| {
            let mut changes = plan.changes.iter();
            self.is_fix(name, version) && changes.any(|change| change.name == *name)
        });
        let raised = || Raised {
            before: before.to_string(),
            after: after.to_string(),
        };
        Ok(has_fix.then(|| Arc::new(raised())))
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

    /// Runs uv with the `held` versions, which uv.lock has already, and the `fixes` of
    /// each package, the newest last. This is the rule:
    ///
    /// 1. All fixes go together, the newest of each package. Mostly that works.
    /// 2. Otherwise uv runs without any. What is too young there comes in any case.
    /// 3. Then the fixes go one at a time, by package name, and the newest of a package
    ///    first. One that uv can take with those before it stays.
    /// 4. Any other waits for the release age. It is not tried again, so one that needs
    ///    a later one waits too.
    ///
    /// Nothing else that is too young gets in, unless step 2 has the same release.
    fn run_uv(
        &self,
        cmd: &DepsCommand,
        before: &str,
        ages: &Ages,
        held: Exemptions,
        fixes: BTreeMap<String, Vec<Exemption>>,
        execute: impl Fn(&DepsCommand) -> Result<()>,
    ) -> Result<()> {
        if held.is_empty() && fixes.is_empty() {
            return self.update_within_limits(|| execute(cmd));
        }
        let locked = all_packages(&self.lockfile, before).unwrap_or_default();
        let locked = locked.into_iter().map(|(name, _)| name).collect();
        // Runs uv from the lockfile `before`, which it leaves in place. A package that
        // moves to another young release is pinned and tried again.
        let attempt = |exemptions: &mut Exemptions| -> Result<Result<UvUpdate>> {
            loop {
                let result = execute(&exempted(cmd, exemptions, &locked));
                self.check_files()?;
                let contents = std::fs::read_to_string(&self.lockfile)?;
                if contents != before {
                    crate::file::write_atomic(&self.lockfile, before)?;
                }
                let is_allowed = || self.limits.check(&self.lockfile, before, &contents);
                if let Err(err) = result.and_then(|()| is_allowed()) {
                    return Ok(Err(err));
                }
                let young = self.too_young(before, &contents, ages)?;
                let mut has_new_pin = false;
                for (name, ..) in &young {
                    if let Some(exemption) = exemptions.get_mut(name)
                        && exemption.can_pin
                        && !exemption.pinned
                    {
                        exemption.pinned = true;
                        has_new_pin = true;
                    }
                }
                if !has_new_pin {
                    return Ok(Ok(UvUpdate { contents, young }));
                }
            }
        };
        let finish = |update: UvUpdate| -> Result<()> {
            if update.contents != before {
                crate::file::write_atomic(&self.lockfile, update.contents)?;
            }
            Ok(())
        };

        let newest = fixes.iter();
        let newest = newest.filter_map(|(name, known)| Some((name.clone(), known.last()?.clone())));
        let mut all = held.clone();
        all.extend(newest);
        let mut together = None;
        if !fixes.is_empty() {
            match attempt(&mut all.clone())? {
                Ok(update) if update.young.is_empty() => return finish(update),
                result => together = Some(result),
            }
        }

        let mut kept = held.clone();
        let mut result = loop {
            let result = attempt(&mut kept)?;
            // uv may not be able to hold a version, or not know the option.
            let has_pin = kept.values().any(|e| e.pinned);
            let count = kept.len();
            match &result {
                Ok(update) => kept.retain(|name, _| update.young.iter().all(|(n, ..)| n != name)),
                Err(_) => kept.retain(|_, e| has_pin && !e.pinned),
            }
            if kept.len() == count {
                break result;
            }
        };
        if result.is_err() {
            // The project may need a fix, so the held versions need not be the reason.
            kept = held;
        }
        let usual = match &result {
            Ok(update) => update.young.clone(),
            Err(_) => Default::default(),
        };
        if let Some(Ok(update)) = together.take_if(|together| {
            let together = together.as_ref();
            together.is_ok_and(|update| update.young.is_subset(&usual))
        }) {
            return finish(update);
        }

        for (name, known) in fixes {
            let mut waits = None;
            for fix in known.into_iter().rev() {
                let version = fix.version.clone();
                let mut more = kept.clone();
                more.insert(name.clone(), fix);
                let tried = match together.take_if(|_| more == all) {
                    Some(tried) => tried,
                    None => attempt(&mut more)?,
                };
                let why = match tried {
                    Ok(update) if update.young.is_subset(&usual) => {
                        kept = more;
                        result = Ok(update);
                        waits = None;
                        break;
                    }
                    Ok(_) => {
                        "uv cannot take it without another release that is too young".to_string()
                    }
                    Err(err) => format!("uv failed with it: {err:#}"),
                };
                waits.get_or_insert((version, why));
            }
            if let Some((version, why)) = waits {
                warn!(
                    "{name} {version} fixes an advisory, but waits for the release age, as {why}"
                );
            }
        }
        finish(result?)
    }

    /// The versions that uv.lock holds although they are too young for `ages`. Not one with an advisory that an older one may not have, which may
    /// move back.
    fn locked_after(&self, contents: &str, ages: &Ages) -> Result<Exemptions> {
        let mut exemptions = Exemptions::new();
        for package in uv_packages(contents)? {
            let (name, version) = (package.name, package.version);
            let (Some((first, published)), Some(cutoff)) = (package.dates, ages.cutoff(&name))
            else {
                continue;
            };
            if first <= cutoff || self.fixes.is_worse(&name, &version) {
                continue;
            }
            // Of several versions, the last cutoff lets in the others too.
            let known = exemptions.get(&name);
            if known.is_none_or(|known| known.published < published) {
                let exemption = Exemption {
                    version,
                    published,
                    pinned: false,
                    can_pin: true,
                    is_locked: true,
                };
                exemptions.insert(name, exemption);
            }
        }
        Ok(exemptions)
    }

    /// The versions in uv.lock that are neither old enough, nor a fix, nor were there
    /// `before`. An advisory is about the release on PyPI, so one from another index is
    /// not known to have the fix. One without a date is not known to be old enough.
    fn too_young(&self, before: &str, after: &str, ages: &Ages) -> Result<BTreeSet<LockedRelease>> {
        let before = uv_packages(before)?;
        // The same version from another index is another release.
        let before: BTreeSet<_> = before.iter().map(UvPackage::id).collect();
        let is_fix = |package: &UvPackage| {
            package.registry.as_deref() == Some("https://pypi.org/simple")
                && self.is_fix(&package.name, &package.version)
        };
        let is_young = |package: &UvPackage| match (ages.cutoff(&package.name), package.dates) {
            (None, _) => false,
            (Some(cutoff), Some((first, _))) => first > cutoff,
            (Some(_), None) => package.registry.is_some(),
        };
        let young = uv_packages(after)?.into_iter().filter(is_young);
        let young = young.filter(|package| !before.contains(&package.id()) && !is_fix(package));
        Ok(young.map(|p| (p.name, p.version, p.registry)).collect())
    }

    /// This update, without the gems it names that Gemfile.lock has no longer since a
    /// bump ran. None when it was only for those.
    pub(super) fn without_gone_gems(mut self) -> Result<Option<Self>> {
        let locked = std::fs::read_to_string(&self.lockfile)?;
        let locked = all_packages(&self.lockfile, &locked)?;
        let is_gone = |gem: &&str| !locked.iter().any(|(name, _)| name == gem);
        let gone = named_gems(&self.command).filter(is_gone);
        let gone: BTreeSet<_> = gone.map(String::from).collect();
        if gone.is_empty() {
            return Ok(Some(self));
        }
        if named_gems(&self.command).count() == gone.len() {
            return Ok(None);
        }
        self.command = without_gems(&self.command, &gone);
        Ok(Some(self))
    }

    /// Runs `cmd`, a Bundler update, for the lockfile at `copy`, and takes the gems
    /// with a fix.
    pub(super) async fn update_gems(
        &self,
        cmd: &DepsCommand,
        copy: &Path,
        execute: impl Fn(&DepsCommand) -> Result<()>,
    ) -> Result<()> {
        match &self.raised {
            // Bundler takes a release that is too young when the lockfile has it, but
            // not when only the Gemfile requires it, or when it is to update the gem.
            // The lookup has updated these.
            Some(raised) if std::fs::read_to_string(copy)? == raised.before => {
                crate::file::write(copy, &raised.after)?;
                let named = named_gems(cmd).map(String::from).collect();
                execute(&without_gems(cmd, &named))?;
            }
            _ => self.update_locked_gems(cmd, copy, &execute).await?,
        }
        self.take_gem_fixes(cmd, copy, execute).await
    }

    /// Runs `cmd`, a Bundler update, for the lockfile at `copy`. When that fails, a
    /// gem that is locked at a release that is too young can be why: Bundler leaves
    /// that release out when it is told to update the gem, and a requirement can rule
    /// the older ones out. Then the other gems are updated, and such a gem stays.
    pub(super) async fn update_locked_gems(
        &self,
        cmd: &DepsCommand,
        copy: &Path,
        execute: impl Fn(&DepsCommand) -> Result<()>,
    ) -> Result<()> {
        let before = std::fs::read_to_string(copy)?;
        let Err(err) = execute(cmd) else {
            return Ok(());
        };
        let Some(cutoff) = self.cutoff else {
            return Err(err);
        };
        let locked = all_packages(copy, &before)?;
        let cmd = &naming_gems(cmd, locked.into_iter().map(|(name, _)| name).collect());
        let public = public_packages(copy, &before)?;
        let named: BTreeSet<_> = named_gems(cmd).collect();
        let versions = public
            .iter()
            .filter(|(name, _, source)| {
                named.contains(name.as_str()) && *source == Source::RubyGems
            })
            .map(|(name, version, _)| (name.clone(), split_platform(version).0.to_string()))
            .into_group_map();
        // It can be every gem of the project.
        let young: BTreeMap<String, Timestamp> = stream::iter(versions)
            .map(|(name, versions): (String, Vec<String>)| async move {
                let dates = gem_dates(&name).await;
                let dates = dates.inspect_err(|err| debug!("{err:#}")).ok()?;
                let dates = versions.iter().filter_map(|version| dates.get(version));
                let last = dates.max().filter(|date| **date > cutoff)?;
                Some((name, *last))
            })
            .buffer_unordered(8)
            .filter_map(std::future::ready)
            .collect()
            .await;
        if young.is_empty() {
            return Err(err);
        }
        crate::file::write(copy, &before)?;
        execute(&without_gems(cmd, &young.keys().cloned().collect()))?;
        // Any of them can have another release, so each gets its own try.
        let mut stay = vec![];
        for (name, published) in &young {
            let before = std::fs::read_to_string(copy)?;
            // Bundler fails for a gem that an update before this one removed.
            let locked = all_packages(copy, &before)?;
            if !locked.iter().any(|(gem, _)| gem == name) {
                continue;
            }
            let others = named_gems(cmd).filter(|other| other != name);
            let update = without_gems(cmd, &others.map(String::from).collect());
            let Err(err) = execute(&update) else {
                continue;
            };
            // Age was the reason when it works at the age of the locked release, and
            // still not without that. It can also have failed only once.
            crate::file::write(copy, &before)?;
            let days = Timestamp::now().duration_since(*published).as_hours() / 24;
            if execute(&with_cooldown(&update, name, days)).is_err() {
                return Err(err);
            }
            crate::file::write(copy, &before)?;
            let Err(err) = execute(&update) else {
                continue;
            };
            debug!("{name} stays as locked: {err:#}");
            crate::file::write(copy, &before)?;
            stay.push(name);
        }
        if !stay.is_empty() {
            info!(
                "leaving {} as locked: Bundler finds no other release that is old enough",
                stay.iter().join(", ")
            );
        }
        Ok(())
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
        let only: BTreeSet<_> = named_gems(cmd).collect();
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
                || !(only.is_empty() || only.contains(name.as_str()))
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
        if !self.dates.contains_key(name) {
            self.dates.insert(name.to_string(), gem_dates(name).await?);
        }
        let date = self.dates[name].get(version).copied();
        date.ok_or_else(|| err!("rubygems.org does not say when {name} {version} was published"))
    }
}

/// When rubygems.org got each version of a gem.
async fn gem_dates(name: &str) -> Result<BTreeMap<String, Timestamp>> {
    #[derive(Deserialize)]
    struct Gem {
        number: String,
        created_at: Timestamp,
    }
    let url = format!("https://rubygems.org/api/v1/versions/{name}.json");
    let gems: Vec<Gem> = HTTP.json(url).await?;
    let mut dates = BTreeMap::new();
    for gem in gems {
        // Each platform has its own date. All have to be old enough.
        let date = dates.entry(gem.number).or_insert(gem.created_at);
        *date = gem.created_at.max(*date);
    }
    Ok(dates)
}

/// `cmd`, a Bundler update, with the names of all `locked` gems when it has none.
fn naming_gems(cmd: &DepsCommand, locked: BTreeSet<String>) -> DepsCommand {
    let mut cmd = cmd.clone();
    if named_gems(&cmd).next().is_none()
        && let Some(at) = cmd.args.iter().position(|arg| arg == "--update")
    {
        cmd.args.splice(at + 1..at + 1, locked);
    }
    cmd
}

/// The gems that `cmd`, a Bundler update, names. None when it is for all.
fn named_gems(cmd: &DepsCommand) -> impl Iterator<Item = &str> {
    let args = cmd.args.iter().map(String::as_str);
    let named = args.skip_while(|arg| *arg != "--update").skip(1);
    named.filter(|arg| !arg.starts_with('-'))
}

/// `cmd`, a Bundler update of some gems, without those in `names`. With none left it
/// only makes the lockfile match the Gemfile.
fn without_gems(cmd: &DepsCommand, names: &BTreeSet<String>) -> DepsCommand {
    let left = named_gems(cmd).filter(|name| !names.contains(*name));
    let left = left.map(String::from).collect_vec();
    let mut without = cmd.clone();
    let at = cmd.args.iter().position(|arg| arg == "--update");
    let mut options = without.args.split_off(at.unwrap_or(cmd.args.len()));
    options.retain(|arg| arg.starts_with('-') && arg != "--update");
    if !left.is_empty() {
        without.args.push("--update".into());
        without.args.extend(left.iter().cloned());
    }
    without.args.extend(options);
    let cutoff = cmd.description.find(" (release cutoff");
    let cutoff = cutoff.map_or("", |at| &cmd.description[at..]);
    let update = match left.is_empty() {
        true => String::new(),
        false => format!(" --update {}", left.join(" ")),
    };
    without.description = format!("bundle lock{update}{cutoff}");
    without
}

/// `cmd`, a Bundler update of `name` that failed, with a cooldown of `days` and no
/// other change.
fn with_cooldown(cmd: &DepsCommand, name: &str, days: i64) -> DepsCommand {
    let mut cmd = cmd.clone();
    for arg in &mut cmd.args {
        if arg.starts_with("--cooldown=") {
            *arg = format!("--cooldown={days}");
        }
    }
    cmd.description = format!("bundle lock --update {name} (to see why that failed)");
    cmd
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

/// Whether `cmd`, an update with uv, is to update `name`, rather than only others.
fn upgrades(cmd: &DepsCommand, name: &str) -> bool {
    let mut args = cmd.args.iter();
    args.any(|arg| arg == "--upgrade" || arg.strip_prefix("--upgrade-package=") == Some(name))
}

/// `cmd`, an update with uv, with `exemptions` from its cutoff. The lockfile has
/// the packages `locked`.
fn exempted(cmd: &DepsCommand, exemptions: &Exemptions, locked: &BTreeSet<String>) -> DepsCommand {
    let mut cmd = cmd.clone();
    let is_held = |name: &str| {
        let current = exemptions.get(name);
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
    for (name, exemption) in exemptions {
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
    use crate::cli::deps::upgrade::limits::Limits;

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
            raised: None,
            command: DepsCommand {
                program: "uv".into(),
                args: vec!["lock".into(), "--upgrade".into()],
                env: Default::default(),
                env_remove: Default::default(),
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

    /// The fixes of each package, the newest last.
    fn fixes(fixes: &[(&str, &str, &str)]) -> BTreeMap<String, Vec<Exemption>> {
        let fixes = fixes.iter();
        fixes
            .map(|(name, version, date)| (name.to_string(), exemption(version, date)))
            .into_group_map()
            .into_iter()
            .collect()
    }

    /// A package from an index that gives no dates, so it may be too young.
    const UNDATED: &str = "[[package]]\nname = \"d\"\nversion = \"1.0.0\"\nsource = { registry = \"https://example.com/simple\" }\n";

    /// The cutoffs of a project that has none of its own.
    fn ages(lock: &ProjectLock) -> Ages {
        Ages::of_mise(lock.cutoff.unwrap(), Timestamp::now())
    }

    fn read(lock: &ProjectLock) -> String {
        std::fs::read_to_string(&lock.lockfile).unwrap()
    }

    /// Runs uv, which locks what `resolve` gives for its arguments, and returns
    /// the arguments of each run.
    fn run(
        lock: &ProjectLock,
        before: &str,
        held: Exemptions,
        fixes: BTreeMap<String, Vec<Exemption>>,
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
        lock.run_uv(&lock.command, before, &ages(lock), held, fixes, execute)
            .unwrap();
        runs.into_inner()
    }

    #[test]
    fn uv_takes_a_fix_and_no_other_young_release() {
        let dir = tempfile::tempdir().unwrap();
        let lock = lock(dir.path(), &[("a", "1.0.1")]);
        let before = uv_lock(&[("a", "1.0.0", "2025-01-01")]);
        let fixed = uv_lock(&[("a", "1.0.1", "2026-01-12")]);
        let fixes = || fixes(&[("a", "1.0.1", "2026-01-12")]);
        let until = "--exclude-newer-package=a=2026-01-12T00:00:01Z";
        let read = || read(&lock);
        let run =
            |lock: &ProjectLock, before: &str, fixes, resolve: &dyn Fn(&str) -> Result<String>| {
                run(lock, before, Default::default(), fixes, resolve)
            };

        assert_eq!(
            run(&lock, &before, fixes(), &|_| Ok(fixed.clone())),
            [until]
        );
        assert_eq!(read(), fixed);

        // Another young release comes first, until uv has to take the fix.
        let other = uv_lock(&[("a", "2.0.0", "2026-01-11")]);
        let pinned = format!("{until} --upgrade-package=a==1.0.1");
        let runs = run(&lock, &before, fixes(), &|args| {
            Ok(match args.contains("==") {
                true => fixed.clone(),
                false => other.clone(),
            })
        });
        assert_eq!(runs, [until, &pinned]);
        assert_eq!(read(), fixed);

        // A requirement rules the fix out, so it waits like any other release.
        let runs = run(&lock, &before, fixes(), &|args| match args {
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
            ("registry = \"https://example.com/simple\"", vec![until, ""]),
            ("git = \"https://example.com/b\"", vec![until]),
        ] {
            let along = format!("{along}source = {{ {source} }}\n");
            let runs = run(&lock, &before, fixes(), &|args| {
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
        let runs = run(&lock, &before, fixes(), &|args| {
            Ok(match args {
                "" => before.clone(),
                _ => elsewhere.clone(),
            })
        });
        assert_eq!(runs, [until, &pinned, ""]);
        assert_eq!(read(), before);
    }

    #[test]
    fn a_fix_waits_when_it_would_move_an_excluded_package() {
        let dir = tempfile::tempdir().unwrap();
        let mut lock = lock(dir.path(), &[("a", "1.0.1")]);
        lock.limits = Limits::new("uv", &["b".into()], &Default::default())
            .unwrap()
            .into();
        let before = uv_lock(&[("a", "1.0.0", "2025-01-01"), ("b", "1.0.0", "2025-01-01")]);
        let moved = uv_lock(&[("a", "1.0.1", "2026-01-12"), ("b", "2.0.0", "2025-01-02")]);
        let until = "--exclude-newer-package=a=2026-01-12T00:00:01Z";
        let fixes = fixes(&[("a", "1.0.1", "2026-01-12")]);
        let runs = run(&lock, &before, Default::default(), fixes, |args| {
            Ok(match args {
                "" => before.clone(),
                _ => moved.clone(),
            })
        });
        assert_eq!(runs, [until, ""]);
        assert_eq!(read(&lock), before);
    }

    #[tokio::test]
    async fn uv_takes_the_fixes_that_the_project_now_requires() {
        let dir = tempfile::tempdir().unwrap();
        let mut lock = lock(dir.path(), &[("a", "1.0.1"), ("b", "1.0.1")]);
        let before = uv_lock(&[("a", "1.0.0", "2025-01-01"), ("b", "1.0.0", "2025-01-01")]);
        let after = uv_lock(&[("a", "1.0.1", "2026-01-12"), ("b", "1.0.0", "2025-01-01")]);
        std::fs::write(&lock.manifest, "").unwrap();
        std::fs::write(&lock.lockfile, &before).unwrap();
        lock.raised = Some(Arc::new(Raised {
            before: before.clone(),
            after: after.clone(),
        }));
        let runs = RefCell::new(vec![]);
        let execute = |cmd: &DepsCommand| {
            runs.borrow_mut().push(cmd.args[2..].join(" "));
            Ok(std::fs::write(&lock.lockfile, &after)?)
        };
        lock.update_uv(&lock.command, &ages(&lock), execute)
            .await
            .unwrap();
        // Only the one that the lookup moved, in every run.
        assert_eq!(
            runs.into_inner(),
            [format!(
                "--exclude-newer={CUTOFF} --exclude-newer-package=a=2026-01-12T00:00:01Z"
            )]
        );
        assert_eq!(read(&lock), after);
    }

    #[test]
    fn only_packages_to_update_get_a_fix() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = lock(dir.path(), &[]).command;
        assert!(upgrades(&cmd, "a"));
        cmd.args = vec!["lock".into(), "--upgrade-package=a".into()];
        assert!(upgrades(&cmd, "a") && !upgrades(&cmd, "b"));
        cmd.args.pop();
        assert!(!upgrades(&cmd, "a"));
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
        // The advisory lets `c` move back to an older version.
        let locked = Exemption {
            is_locked: true,
            ..exemption("1.0.1", "2026-01-12")
        };
        assert_eq!(
            lock.locked_after(&contents, &ages(&lock)).unwrap(),
            Exemptions::from([("a".into(), locked)])
        );
    }

    #[test]
    fn uv_keeps_the_locked_versions_when_a_fix_fails() {
        let dir = tempfile::tempdir().unwrap();
        let lock = lock(dir.path(), &[("a", "1.0.1")]);
        let before = uv_lock(&[("a", "1.0.0", "2025-01-01"), ("b", "1.0.1", "2026-01-11")]);
        let held = lock.locked_after(&before, &ages(&lock)).unwrap();
        let fixes = || fixes(&[("a", "1.0.1", "2026-01-12")]);
        let fix = "--exclude-newer-package=a=2026-01-12T00:00:01Z";
        let kept = "--exclude-newer-package=b=2026-01-11T00:00:01Z";
        let both = format!("{fix} {kept}");
        // uv fails with it, or takes another young release along.
        for brings_another in [false, true] {
            let runs = run(&lock, &before, held.clone(), fixes(), |args| {
                match args.contains(fix) {
                    true if brings_another => Ok(format!("{before}{UNDATED}")),
                    true => bail!("no solution"),
                    false => Ok(before.clone()),
                }
            });
            assert_eq!(runs, [both.as_str(), kept]);
            assert_eq!(read(&lock), before);
        }
        // A young release of `a` in uv.lock stays too, so what only comes when that moves
        // back does not come in any case.
        let lock = self::lock(dir.path(), &[("a", "1.0.2")]);
        let before = uv_lock(&[("a", "1.0.1", "2026-01-11")]);
        let held = lock.locked_after(&before, &ages(&lock)).unwrap();
        let fixes = self::fixes(&[("a", "1.0.2", "2026-01-12")]);
        run(&lock, &before, held, fixes, |args| {
            Ok(match args {
                "" => format!("{}{UNDATED}", uv_lock(&[("a", "1.0.0", "2025-01-01")])),
                args if args.contains("=2026-01-11") => before.clone(),
                _ => format!("{}{UNDATED}", uv_lock(&[("a", "1.0.2", "2026-01-12")])),
            })
        });
        assert_eq!(read(&lock), before);
    }

    #[test]
    fn uv_takes_the_fixes_that_work() {
        let dir = tempfile::tempdir().unwrap();
        let names = ["a", "b", "c"];
        let lock = lock(dir.path(), &names.map(|name| (name, "1.0.1")));
        let locked = |fixed: &[&str]| {
            uv_lock(&names.map(|name| match fixed.contains(&name) {
                true => (name, "1.0.1", "2026-01-12"),
                false => (name, "1.0.0", "2025-01-01"),
            }))
        };
        let before = locked(&[]);
        // What is locked when `resolve` gets the packages that uv may take a fix of, and
        // how often uv runs.
        let check = |resolve: &dyn Fn(&[&str]) -> Result<String>| {
            let fixes = fixes(&names.map(|name| (name, "1.0.1", "2026-01-12")));
            let runs = run(&lock, &before, Default::default(), fixes, |args| {
                let has = |name: &&str| args.contains(&format!("-package={name}="));
                resolve(&names.into_iter().filter(has).collect_vec())
            });
            (read(&lock), runs.len())
        };
        assert_eq!(check(&|fixed| Ok(locked(fixed))), (locked(&names), 1));
        // uv fails with the one for b, or takes another young release along.
        let fails = check(&|fixed| match fixed.contains(&"b") {
            true => bail!("no solution"),
            false => Ok(locked(fixed)),
        });
        assert_eq!(fails, (locked(&["a", "c"]), 5));
        let brings_another = check(&|fixed| match fixed.contains(&"b") {
            true => Ok(format!("{}{UNDATED}", locked(fixed))),
            false => Ok(locked(fixed)),
        });
        assert_eq!(brings_another, (locked(&["a", "c"]), 5));
        // The same release comes without them too, so it is no reason to drop any.
        let along = check(&|fixed| Ok(format!("{}{UNDATED}", locked(fixed))));
        assert_eq!(along, (format!("{}{UNDATED}", locked(&names)), 2));
        // Another version of it does not.
        let other = UNDATED.replace("1.0.0", "2.0.0");
        let changes = check(&|fixed| match fixed.contains(&"b") {
            true => Ok(format!("{}{other}", locked(fixed))),
            false => Ok(format!("{}{UNDATED}", locked(fixed))),
        });
        assert_eq!(changes.0, format!("{}{UNDATED}", locked(&["a", "c"])));
        // The project needs the one for a, so uv fails without any too.
        let needed = check(
            &|fixed| match (fixed.contains(&"a"), fixed.contains(&"b")) {
                (true, false) => Ok(locked(fixed)),
                _ => bail!("no solution"),
            },
        );
        assert_eq!(needed.0, locked(&["a", "c"]));
        // Each is tried once, so one that needs a later one waits when another fails.
        let needs_later = check(&|fixed| match fixed {
            [] | ["c"] => Ok(locked(fixed)),
            _ => bail!("no solution"),
        });
        assert_eq!(needs_later, (locked(&["c"]), 5));
        // When none works, the update goes on without them.
        let offline = check(&|fixed| match fixed {
            [] => Ok(before.clone()),
            _ => bail!("offline"),
        });
        assert_eq!(offline, (before.clone(), 5));
    }

    #[test]
    fn uv_updates_without_the_held_versions_when_it_cannot_hold_them() {
        let dir = tempfile::tempdir().unwrap();
        let lock = lock(dir.path(), &[]);
        let before = uv_lock(&[("a", "1.0.1", "2026-01-11")]);
        let held = lock.locked_after(&before, &ages(&lock)).unwrap();
        let after = uv_lock(&[("a", "1.0.0", "2025-01-01")]);
        let runs = run(
            &lock,
            &before,
            held,
            Default::default(),
            |args| match args {
                "" => Ok(after.clone()),
                _ => bail!("unexpected argument"),
            },
        );
        assert_eq!(runs.len(), 2);
        assert_eq!(read(&lock), after);

        // Or it fails only once told to leave `a` alone. What comes along without that
        // comes in any case, so the fix for b is taken with it.
        let lock = self::lock(dir.path(), &[("b", "1.0.1")]);
        let before = uv_lock(&[("a", "1.0.1", "2026-01-11"), ("b", "1.0.0", "2025-01-01")]);
        let held = lock.locked_after(&before, &ages(&lock)).unwrap();
        let update = |a, b| format!("{}{UNDATED}", uv_lock(&[a, b]));
        let (old_a, old_b) = (("a", "1.0.0", "2025-01-01"), ("b", "1.0.0", "2025-01-01"));
        let (other_a, new_b) = (("a", "1.0.2", "2026-01-11"), ("b", "1.0.1", "2026-01-12"));
        let fixes = fixes(&[("b", "1.0.1", "2026-01-12")]);
        run(&lock, &before, held, fixes, |args| {
            let b = match args.contains("-package=b=2026") {
                true => new_b,
                false => old_b,
            };
            match args {
                args if args.contains("--upgrade-package=") => bail!("no solution"),
                args if args.contains("-package=a=") => Ok(update(other_a, b)),
                _ => Ok(update(old_a, b)),
            }
        });
        assert_eq!(read(&lock), update(old_a, new_b));
    }

    #[test]
    fn the_same_version_from_another_index_is_another_release() {
        let dir = tempfile::tempdir().unwrap();
        let lock = lock(dir.path(), &[]);
        let after = uv_lock(&[("a", "1.0.0", "2026-01-12")]);
        let before = after.replace("https://pypi.org/simple", "https://example.com/simple");
        let young = |before: &str| lock.too_young(before, &after, &ages(&lock)).unwrap();
        assert!(young(&after).is_empty());
        let pypi = Some("https://pypi.org/simple".to_string());
        let release = ("a".to_string(), "1.0.0".to_string(), pypi);
        assert_eq!(young(&before), BTreeSet::from([release]));
        // One for each platform: only the one from PyPI is known to have the fix.
        let lock = self::lock(dir.path(), &[("a", "1.0.0")]);
        let both = format!("{after}{before}");
        let young = lock.too_young("", &both, &ages(&lock)).unwrap();
        let other = Some("https://example.com/simple".to_string());
        let release = ("a".to_string(), "1.0.0".to_string(), other);
        assert_eq!(young, BTreeSet::from([release]));
    }

    #[test]
    fn a_fix_can_bring_a_package_that_the_project_exempts() {
        let dir = tempfile::tempdir().unwrap();
        let lock = lock(dir.path(), &[("a", "1.0.1")]);
        let before = uv_lock(&[("a", "1.0.0", "2025-01-01")]);
        let after = uv_lock(&[
            ("a", "1.0.1", "2026-01-12"),
            ("child", "1.0.0", "2026-01-12"),
        ]);
        // What uv records for the settings, although uv.lock has no `child` yet.
        let own = "[options]\n\n[options.exclude-newer-package]\nchild = false\n";
        let ages = |own| Ages::new(own, lock.cutoff.unwrap(), Timestamp::now()).unwrap();
        let young = |own| lock.too_young(&before, &after, &ages(own)).unwrap();
        assert!(young(own).is_empty());
        assert_eq!(young("").len(), 1);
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
        let known = [("a", "1.0.1"), ("a", "2.0.1"), ("b", "1.0.1")];
        let lock = lock(dir.path(), &known);
        let before = uv_lock(&[("a", "1.0.0", "2025-01-01"), ("b", "1.0.0", "2025-01-01")]);
        let fixed = uv_lock(&[("a", "1.0.1", "2026-01-11"), ("b", "1.0.1", "2026-01-12")]);
        let fixes = fixes(&[
            ("a", "1.0.1", "2026-01-11"),
            ("a", "2.0.1", "2026-01-13"),
            ("b", "1.0.1", "2026-01-12"),
        ]);
        // The fix for b needs one for a.
        run(&lock, &before, Default::default(), fixes, |args| {
            let (has_a, has_b) = (args.contains("a=2026-01-11"), args.contains("b=2026-01-12"));
            match (has_a, has_b) {
                _ if args.contains("2026-01-13") => bail!("no solution"),
                (true, true) => Ok(fixed.clone()),
                (false, true) => bail!("no solution"),
                _ => Ok(before.clone()),
            }
        });
        assert_eq!(read(&lock), fixed);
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
        let held = lock.locked_after(&before, &ages(&lock)).unwrap();
        let mut fixes = fixes(&[("a", "1.0.1", "2026-01-13")]);
        fixes.get_mut("a").unwrap()[0].can_pin = false;
        let until = "--exclude-newer-package=a=2026-01-13T00:00:01Z";
        // Both fit before the later date.
        let both = uv_lock(&[("a", "1.0.1", "2026-01-12"), ("a", "2.0.0", "2026-01-13")]);
        assert_eq!(
            run(&lock, &before, held.clone(), fixes.clone(), |_| Ok(
                both.clone()
            )),
            [until]
        );
        // With another young release in the way, it leaves the package alone.
        let runs = run(&lock, &before, held, fixes, |args| {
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
    fn bundler_updates_the_gems_that_are_left() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = lock(dir.path(), &[]).command;
        let args = [
            "lock",
            "--cooldown=7",
            "--update",
            "a",
            "b",
            "--conservative",
        ];
        cmd.args = args.map(str::to_string).to_vec();
        cmd.description = "bundle lock --update a b (release cutoff x)".into();
        let without = |names: &[&str]| {
            let names = names.iter().map(|name| name.to_string()).collect();
            let cmd = without_gems(&cmd, &names);
            format!("{} | {}", cmd.args.join(" "), cmd.description)
        };
        assert_eq!(
            without(&["a"]),
            "lock --cooldown=7 --update b --conservative | bundle lock --update b (release cutoff x)"
        );
        let naming = |cmd: &DepsCommand, locked: &[&str]| {
            let locked = locked.iter().map(|name| name.to_string()).collect();
            naming_gems(cmd, locked).args.join(" ")
        };
        // Bundler says that it does not know a.
        assert_eq!(naming(&cmd, &["b", "c"]), cmd.args.join(" "));
        let mut all = cmd.clone();
        all.args = ["lock", "--cooldown=7", "--update"]
            .map(str::to_string)
            .to_vec();
        assert_eq!(naming(&all, &["b", "c"]), "lock --cooldown=7 --update b c");
        // Without a name, --update is for every gem.
        assert_eq!(
            without(&["a", "b"]),
            "lock --cooldown=7 --conservative | bundle lock (release cutoff x)"
        );
    }

    #[test]
    fn a_refresh_after_a_bump_leaves_out_the_gems_that_are_gone() {
        let dir = tempfile::tempdir().unwrap();
        let mut gems = lock(dir.path(), &[]);
        gems.provider = "bundler";
        gems.lockfile = dir.path().join("Gemfile.lock");
        let text = "GEM\n  remote: https://rubygems.org/\n  specs:\n    a (1.0)\n    b (1.0)\n";
        std::fs::write(&gems.lockfile, text).unwrap();
        let left = |names: &[&str]| {
            let mut gems = gems.clone();
            let args = ["lock", "--update"].iter().chain(names);
            gems.command.args = args.map(|arg| arg.to_string()).collect();
            let left = gems.without_gone_gems().unwrap();
            left.map(|gems| gems.command.args.join(" "))
        };
        assert_eq!(left(&["a", "c"]).as_deref(), Some("lock --update a"));
        assert_eq!(left(&["c"]), None);
        assert_eq!(left(&[]).as_deref(), Some("lock --update"));
    }

    #[test]
    fn a_bump_to_a_young_gem_goes_before_a_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let mut gems = lock(dir.path(), &[]);
        gems.provider = "bundler";
        let bump = |raised| {
            let mut plan = bump::Plan::default();
            plan.raised = raised;
            super::super::Planned::bump(gems.clone(), plan, vec![])
        };
        let raised = Raised {
            before: String::new(),
            after: String::new(),
        };
        let early = bump(Some(Arc::new(raised)));
        assert!(early.goes_before(&gems));
        assert!(!bump(None).goes_before(&gems));
        let mut other = gems.clone();
        other.lockfile = dir.path().join("other/Gemfile.lock");
        assert!(!early.goes_before(&other));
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
