//! `[[bootstrap-plugins.<name>]]`: the commit each `[bootstrap.plugins]` entry
//! that pins a tag, or has a `version`, is locked to.
//!
//! A name can hold more than one entry, since the subprojects of a monorepo
//! write one lockfile and may declare a name differently.

use std::collections::BTreeMap;
use std::path::Path;

use jdx_err::{Result, bail};
use serde::{Deserialize, Serialize};

use super::Lockfile;
use crate::file::display_path;
use crate::github;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedPlugin {
    /// The config's entry, ref and subdirectory included, without credentials.
    pub url: String,
    /// The entry's `version`, for one that follows the repository's tags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The entry's `version_prefix`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_prefix: Option<String>,
    /// The tag `version` selected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    pub commit: String,
}

impl LockedPlugin {
    /// Whether both entries answer the same declaration.
    fn declares_the_same(&self, other: &Self) -> bool {
        self.answers(
            &other.url,
            other.version.as_deref(),
            other.version_prefix.as_deref(),
        )
    }

    fn answers(&self, url: &str, version: Option<&str>, version_prefix: Option<&str>) -> bool {
        self.url == url
            && self.version.as_deref() == version
            && self.version_prefix.as_deref() == version_prefix
    }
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
            if !kept.iter().any(|k| k.declares_the_same(&entry)) {
                kept.push(entry);
            }
        }
    }
}

impl Lockfile {
    /// The entry that answers `name` as declared with `url`, `version` and
    /// `version_prefix`. A changed declaration is locked afresh.
    pub fn locked_plugin(
        &self,
        name: &str,
        url: &str,
        version: Option<&str>,
        version_prefix: Option<&str>,
    ) -> Option<&LockedPlugin> {
        self.bootstrap_plugins
            .get(name)?
            .iter()
            .find(|entry| entry.answers(url, version, version_prefix))
    }

    /// Record `entry` for `name`, in place of the one that answered the same
    /// declaration.
    pub fn lock_plugin(&mut self, name: &str, entry: LockedPlugin) {
        let entries = self.bootstrap_plugins.entry(name.to_string()).or_default();
        entries.retain(|e| !e.declares_the_same(&entry));
        entries.push(entry);
        entries.sort_by(|a, b| {
            (&a.url, &a.version, &a.version_prefix).cmp(&(&b.url, &b.version, &b.version_prefix))
        });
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
            version: None,
            version_prefix: None,
            tag: None,
            commit: SHA.into(),
        }
    }

    #[test]
    fn a_changed_declaration_is_not_answered() {
        let mut lockfile = Lockfile::default();
        lockfile.lock_plugin("a", entry("git::https://h/r?ref=v1"));
        assert!(
            lockfile
                .locked_plugin("a", "git::https://h/r?ref=v1", None, None)
                .is_some()
        );
        assert!(
            lockfile
                .locked_plugin("a", "git::https://h/r?ref=v2", None, None)
                .is_none()
        );
    }

    #[test]
    fn a_changed_version_is_not_answered() {
        let mut lockfile = Lockfile::default();
        lockfile.lock_plugin(
            "a",
            LockedPlugin {
                version: Some("1".into()),
                tag: Some("v1.0".into()),
                ..entry("https://h/r")
            },
        );
        let answered = |version, prefix| {
            lockfile
                .locked_plugin("a", "https://h/r", version, prefix)
                .is_some()
        };
        assert!(answered(Some("1"), None));
        assert!(!answered(Some("2"), None));
        assert!(!answered(Some("1"), Some("a-v")));
        assert!(!answered(None, None));
    }

    #[test]
    fn a_commit_that_is_not_a_sha_is_refused() {
        let value: toml::Value =
            toml::from_str("[[a]]\nurl = 'u'\ncommit = '--upload-pack=x'").expect("valid toml");
        assert!(parse(value).is_err());
    }
}
