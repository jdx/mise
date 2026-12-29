//! The fixes for the packages of a planner that chooses among releases itself:
//! what it uses is looked up in OSV.dev, and each release it could take is held
//! against the answer. See [`super::advisories`].
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail};

use super::DepsUpgrade;
use super::advisories::{self, Fixes};
use super::pins::Pin;
use super::planner::cutoff;
use crate::audit::{self, OsvPackage, Release};

/// The packages a project uses that OSV can be asked about.
#[derive(Debug, Clone, Default)]
pub(super) struct InUse {
    /// OSV's name for where they come from.
    pub ecosystem: &'static str,
    /// Each public one with a version it is used at.
    pub packages: BTreeSet<(String, String)>,
    /// Whether that is all of them: false when it is not known if one is public.
    pub is_complete: bool,
    /// The places that have their versions, where several can share one.
    pub pins: Vec<Pin>,
}

/// Reads a file as another commit has it, given its absolute path.
pub(super) type ReadAt<'a> = &'a dyn Fn(&Path) -> Option<String>;

/// What OSV knows about the packages in use.
#[derive(Debug, Clone, Default)]
pub(super) struct Known {
    ecosystem: &'static str,
    /// The packages that OSV was asked about, and so can be again.
    public: BTreeSet<String>,
    fixes: Arc<Fixes>,
}

impl Known {
    /// For the plan of `provider`. Where only the release age needs it, a failed
    /// lookup means that every release waits.
    pub(super) async fn find(
        provider: &str,
        opts: &DepsUpgrade,
        in_use: impl Future<Output = Result<InUse>>,
    ) -> Result<Self> {
        if !opts.security && (cutoff(opts)?.is_none() || advisories::offline()) {
            return Ok(Self::default());
        }
        match Self::look_up(provider, &in_use.await?).await {
            Err(err) if !opts.security => {
                warn_once!(
                    "could not look up advisories for {provider}, so releases that fix one wait for the release age too: {err:#}"
                );
                Ok(Self::default())
            }
            known => known,
        }
    }

    pub(super) async fn look_up(provider: &str, in_use: &InUse) -> Result<Self> {
        // Planning a group looks up the same packages for each pull request.
        type Key = (&'static str, BTreeSet<(String, String)>);
        static FOUND: LazyLock<Mutex<HashMap<Key, Arc<Fixes>>>> = LazyLock::new(Default::default);
        if advisories::offline() {
            bail!("mise is offline, so it cannot look up advisories");
        }
        let ecosystem = in_use.ecosystem;
        let key = (ecosystem, in_use.packages.clone());
        let found = FOUND.lock().unwrap().get(&key).cloned();
        let fixes = match found {
            Some(fixes) => fixes,
            None => {
                let packages = in_use.packages.iter().cloned();
                let locked = packages
                    .map(|(name, version)| (OsvPackage::new(ecosystem, name), version))
                    .collect_vec();
                let fixes = Fixes::look_up(&locked, true).await;
                let fixes =
                    fixes.wrap_err_with(|| format!("looking up advisories for {provider}"))?;
                let fixes = Arc::new(fixes);
                FOUND.lock().unwrap().insert(key, fixes.clone());
                fixes
            }
        };
        let names = in_use.packages.iter().map(|(name, _)| name.clone());
        Ok(Self {
            ecosystem,
            public: names.collect(),
            fixes,
        })
    }

    /// Each package in use at a version with an advisory.
    pub(super) fn affected(&self) -> impl Iterator<Item = &(String, String)> {
        self.fixes.affected.iter()
    }

    /// The releases that fix an advisory for `version` of `name`, the first one
    /// first. One that only fixes another version in use is none of them.
    pub(super) fn fixes_for(&self, name: &str, version: &str) -> Vec<&Release> {
        let Some(from) = self.release(version) else {
            return vec![];
        };
        let fixes = self.fixes.by_version.get(name).into_iter().flatten();
        let fixes = fixes.filter(|(version, _)| *version == from);
        fixes.map(|(_, fix)| fix).collect()
    }

    /// Whether going from `from` to `to` need not wait for the release age: that
    /// is the very release that fixes an advisory.
    pub(super) fn is_fix(&self, name: &str, from: &str, to: &str) -> bool {
        let to = self.release(to);
        to.is_some_and(|to| self.fixes_for(name, from).contains(&&to))
    }

    /// Whether `to` is a fix for `from`, or comes after one.
    pub(super) fn is_fixed(&self, name: &str, from: &str, to: &str) -> bool {
        let first = self.fixes_for(name, from).into_iter().next();
        first.is_some_and(|fix| self.release(to).is_some_and(|to| to >= *fix))
    }

    /// Whether OSV can be asked about `name`.
    pub(super) fn is_public(&self, name: &str) -> bool {
        self.public.contains(name)
    }

    /// Whether each of `versions` of `name`, a public package, is a fix or has no
    /// advisory. They can have one that no version in the checkout has.
    pub(super) async fn are_fixed(&self, name: &str, versions: BTreeSet<String>) -> Result<bool> {
        let fixes = self.fixes.releases.get(name);
        let is_fix = |version: &str| {
            let version = self.release(version);
            fixes.is_some_and(|fixes| version.is_some_and(|v| fixes.contains(&v)))
        };
        let is_affected = |version: &String| {
            let key = (name.to_string(), version.clone());
            self.fixes.affected.contains(&key)
        };
        let others = versions.into_iter();
        let others = others.filter(|version| is_affected(version) || !is_fix(version));
        self.are_clean(name, others.collect()).await
    }

    /// Whether an update for advisories can take `to` in place of `from`: it is the
    /// fix for that very version, or has no advisory.
    pub(super) async fn is_safe(&self, name: &str, from: &str, to: &str) -> Result<bool> {
        Ok(self.is_fix(name, from, to) || self.are_clean(name, vec![to.to_string()]).await?)
    }

    /// Whether `version` of `name`, a public package that the project can be without,
    /// has no advisory.
    pub(super) async fn is_clean(&self, name: &str, version: &str) -> Result<bool> {
        self.are_clean(name, vec![version.to_string()]).await
    }

    /// Whether none of `versions` of `name`, a public package, has an advisory.
    async fn are_clean(&self, name: &str, versions: Vec<String>) -> Result<bool> {
        let is_affected = |version: &String| {
            let key = (name.to_string(), version.clone());
            self.fixes.affected.contains(&key)
        };
        if versions.iter().any(is_affected) {
            return Ok(false);
        }
        if versions.is_empty() {
            return Ok(true);
        }
        let versions = versions.into_iter();
        let versions = versions.map(|version| (OsvPackage::new(self.ecosystem, name), version));
        let ids = audit::advisory_ids(&versions.collect_vec()).await?;
        Ok(ids.iter().all(Vec::is_empty))
    }

    fn release(&self, version: &str) -> Option<Release> {
        Release::parse(self.ecosystem, version)
    }

    /// As if OSV had answered that each of `affected` has an advisory without a
    /// fix, and that each of `fixed` has one that its last version fixes.
    #[cfg(test)]
    pub(super) fn of(
        ecosystem: &'static str,
        affected: &[(&str, &str)],
        fixed: &[(&str, &str, &str)],
    ) -> Self {
        let mut fixes = Fixes::default();
        let with_fix = fixed.iter().map(|(name, version, _)| (name, version));
        let without = affected.iter().map(|(name, version)| (name, version));
        for (name, version) in without.chain(with_fix) {
            let key = (name.to_string(), version.to_string());
            fixes.affected.insert(key);
        }
        for (name, version, fix) in fixed {
            let [version, fix] = [version, fix].map(|v| Release::parse(ecosystem, v).unwrap());
            let known = fixes.releases.entry(name.to_string()).or_default();
            known.insert(fix.clone());
            let known = fixes.by_version.entry(name.to_string()).or_default();
            known.insert((version, fix));
        }
        let names = fixes.affected.iter().map(|(name, _)| name.clone());
        Self {
            ecosystem,
            public: names.collect(),
            fixes: Arc::new(fixes),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_fix_for_the_version_in_use_skips_the_age() {
        let known = Known::of(
            "NuGet",
            &[("Acme", "1.0.0")],
            &[
                ("Acme", "1.2.0", "1.2.4"),
                ("Acme", "2.0.0", "2.1.0"),
                ("Old", "1.0.0", "3.0.0"),
            ],
        );
        for (name, from, to, is_fix, is_fixed) in [
            ("Acme", "1.2.0", "1.2.4", true, true),
            // The same version, written another way.
            ("Acme", "1.2.0", "1.2.4.0", true, true),
            // A later one, an earlier one, and the fix for another line.
            ("Acme", "1.2.0", "1.2.5", false, true),
            ("Acme", "1.2.0", "1.2.3", false, false),
            ("Acme", "1.2.0", "2.1.0", false, true),
            ("Acme", "2.0.0", "2.1.0", true, true),
            // Nothing fixes this one, only later versions that are in use too.
            ("Acme", "1.0.0", "1.2.4", false, false),
            // A fix in a later line.
            ("Old", "1.0.0", "3.0.0", true, true),
            // One that is used without an advisory.
            ("Acme", "2.0.5", "2.1.0", false, false),
            ("Other", "1.0.0", "1.2.4", false, false),
        ] {
            assert_eq!(known.is_fix(name, from, to), is_fix, "{name} {from} {to}");
            assert_eq!(
                known.is_fixed(name, from, to),
                is_fixed,
                "{name} {from} {to}"
            );
        }
        assert!(!Known::default().is_fix("Acme", "1.2.0", "1.2.4"));
    }
}
