//! `[[bootstrap-plugins.<name>]]`: the commit each `[bootstrap.plugins]` entry
//! that pins a tag is locked to.
//!
//! A name can hold more than one entry, since the subprojects of a monorepo
//! write one lockfile and may declare a name differently.

use std::collections::BTreeMap;
use std::path::Path;

use eyre::{Result, bail};
use serde::{Deserialize, Serialize};

use super::Lockfile;
use crate::file::display_path;
use crate::github;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedPlugin {
    /// The config's entry, ref and subdirectory included, without credentials.
    pub url: String,
    pub commit: String,
}

pub(super) type LockedPlugins = BTreeMap<String, Vec<LockedPlugin>>;

pub(super) fn parse(value: toml::Value) -> Result<LockedPlugins> {
    let plugins: LockedPlugins = value.try_into()?;
    // The commit is handed to git as a ref to check out.
    for (name, entries) in &plugins {
        if entries
            .iter()
            .any(|entry| !github::is_full_commit_sha(&entry.commit))
        {
            bail!("plugin {name} is locked to something that is not a commit SHA");
        }
    }
    Ok(plugins)
}

/// Add the entries of `other` that `root` has no answer of its own for.
pub(super) fn merge(root: &mut LockedPlugins, other: LockedPlugins) {
    for (name, entries) in other {
        let kept = root.entry(name).or_default();
        for entry in entries {
            if !kept.iter().any(|k| k.url == entry.url) {
                kept.push(entry);
            }
        }
    }
}

impl Lockfile {
    /// The entry that answers `name` as declared with `url`. A changed
    /// declaration is locked afresh.
    pub fn locked_plugin(&self, name: &str, url: &str) -> Option<&LockedPlugin> {
        self.bootstrap_plugins
            .get(name)?
            .iter()
            .find(|entry| entry.url == url)
    }

    /// Record `entry` for `name`, in place of the one that answered the same
    /// declaration.
    pub fn lock_plugin(&mut self, name: &str, entry: LockedPlugin) {
        let entries = self.bootstrap_plugins.entry(name.to_string()).or_default();
        entries.retain(|e| e.url != entry.url);
        entries.push(entry);
        entries.sort_by(|a, b| a.url.cmp(&b.url));
    }

    /// Drop every entry recorded for `name`.
    pub fn unlock_plugin(&mut self, name: &str) {
        self.bootstrap_plugins.remove(name);
    }

    /// Whether this lockfile's revision has room for plugins. An older one is
    /// only moved forward by `mise lock --upgrade`.
    pub fn can_record_plugins(&self) -> bool {
        self.lockfile_version >= super::CURRENT_LOCKFILE_VERSION
    }
}

/// Apply `change` to the lockfile at `path` under its lock, writing it if that
/// changed its plugins. Returns whether it did.
pub fn update_plugins(path: &Path, change: impl FnOnce(&mut Lockfile)) -> Result<bool> {
    let guard = super::transaction::GuardedLockfile::lock(path, None)?;
    let mut lockfile = guard.read()?;
    let before = lockfile.bootstrap_plugins.clone();
    change(&mut lockfile);
    if lockfile.bootstrap_plugins == before {
        return Ok(false);
    }
    if !lockfile.can_record_plugins() {
        warn!(
            "{} cannot record plugins in its lockfile revision; run `mise lock --upgrade`",
            display_path(path)
        );
        return Ok(false);
    }
    guard.write(&lockfile)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0fcd81954543cce79e4777fda01ad3d32872efcf";

    fn entry(url: &str) -> LockedPlugin {
        LockedPlugin {
            url: url.into(),
            commit: SHA.into(),
        }
    }

    #[test]
    fn a_changed_declaration_is_not_answered() {
        let mut lockfile = Lockfile::default();
        lockfile.lock_plugin("a", entry("git::https://h/r?ref=v1"));
        assert!(
            lockfile
                .locked_plugin("a", "git::https://h/r?ref=v1")
                .is_some()
        );
        assert!(
            lockfile
                .locked_plugin("a", "git::https://h/r?ref=v2")
                .is_none()
        );
    }

    #[test]
    fn a_commit_that_is_not_a_sha_is_refused() {
        let value: toml::Value =
            toml::from_str("[[a]]\nurl = 'u'\ncommit = '--upload-pack=x'").expect("valid toml");
        assert!(parse(value).is_err());
    }
}
