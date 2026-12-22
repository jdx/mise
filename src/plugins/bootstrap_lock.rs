//! Holds a `[bootstrap.plugins]` entry that pins a tag to the commit recorded in
//! `mise.lock`, so a tag moved upstream doesn't change what gets installed.
//! Branches are meant to move and a full commit SHA already says where it is,
//! so neither is recorded.

use std::path::{Path, PathBuf};

use eyre::Result;
use heck::ToKebabCase;

use super::{PluginSource, local_plugin_source_path, managed_git_plugin_repo_path};
use crate::config::{Config, Settings, is_global_config};
use crate::git::Git;
use crate::lockfile::bootstrap_plugins::{LockedPlugin, update_plugins};
use crate::toolset::ToolSource;
use crate::{dirs, github, lockfile};

/// A `[bootstrap.plugins]` entry whose commit a lockfile can hold.
pub struct PluginPin {
    name: String,
    /// The config's entry.
    source: String,
    /// The config file that declares it.
    config_path: PathBuf,
    lockfile: PathBuf,
    git_ref: String,
    /// The commit the lockfile records for this entry.
    pub locked: Option<String>,
}

impl PluginPin {
    /// `None` for an entry with nothing to lock, or with lockfiles off.
    pub fn new(config: &Config, name: &str, source: &str, config_path: &Path) -> Option<Self> {
        if !Settings::get().lockfile_enabled()
            || source.starts_with("packslip:")
            || local_plugin_source_path(source).is_some()
        {
            return None;
        }
        let PluginSource::Git {
            git_ref: Some(git_ref),
            ..
        } = PluginSource::parse(source)
        else {
            return None;
        };
        if github::is_full_commit_sha(&git_ref) || git_ref.starts_with("refs/heads/") {
            return None;
        }
        let (lockfile, _) = lockfile::lockfile_path_for_tool_source(
            config,
            &ToolSource::MiseToml(config_path.to_path_buf()),
        )?;
        let locked = lockfile::read_lockfile_for_config_path(config, config_path)
            .locked_plugin(name, &without_credentials(source))
            .map(|entry| entry.commit.clone());
        Some(Self {
            name: name.to_string(),
            source: source.to_string(),
            config_path: config_path.to_path_buf(),
            lockfile,
            git_ref,
            locked,
        })
    }

    pub fn git_ref(&self) -> &str {
        &self.git_ref
    }

    /// What to install: the config's entry, with a locked commit in place of
    /// the ref it was locked from.
    pub fn install_source(&self) -> String {
        match (&self.locked, self.source.strip_suffix(&self.git_ref)) {
            (Some(commit), Some(prefix)) => format!("{prefix}{commit}"),
            _ => self.source.clone(),
        }
    }

    /// Locks the commit of an installed tag that has none yet. Writes what
    /// `[skills]` would: an existing lockfile, or a project's that
    /// `lockfile = true` asks for, and nothing under `--locked`.
    pub fn record(&self, config: &Config) -> Result<()> {
        if self.locked.is_some()
            || Settings::get().locked
            || !(self.lockfile.exists()
                || config.lockfile_creation_enabled() && !is_global_config(&self.config_path))
        {
            return Ok(());
        }
        let Some(commit) = self.tagged_commit()? else {
            return Ok(());
        };
        // The subprojects of a monorepo share one lockfile, so one of them
        // cannot say which of a name's other entries are stale.
        let shared = config.monorepo_lockfile_root().is_some();
        let entry = LockedPlugin {
            url: without_credentials(&self.source),
            commit,
        };
        update_plugins(&self.lockfile, |lockfile| {
            if !shared {
                lockfile.unlock_plugin(&self.name);
            }
            lockfile.lock_plugin(&self.name, entry);
        })?;
        Ok(())
    }

    /// The installed commit, if it is checked out from the tag the entry names.
    fn tagged_commit(&self) -> Result<Option<String>> {
        let plugin_path = dirs::PLUGINS.join(self.name.to_kebab_case());
        let repo_path =
            managed_git_plugin_repo_path(&self.name, &plugin_path)?.unwrap_or(plugin_path);
        let git = Git::new(&repo_path);
        if !git.is_repo() {
            return Ok(None);
        }
        let tag = self
            .git_ref
            .strip_prefix("refs/tags/")
            .unwrap_or(&self.git_ref);
        // A branch wins over a tag of the same name.
        if tag == self.git_ref && git.current_branch()? == tag {
            return Ok(None);
        }
        let head = git.current_sha()?;
        let tagged = git.resolve_commit(&format!("refs/tags/{tag}"))?;
        Ok((tagged.as_deref() == Some(head.as_str())).then_some(head))
    }
}

/// The entry as the lockfile keys it: no password or token, which a committed
/// file must not hold.
fn without_credentials(source: &str) -> String {
    let Some((scheme, rest)) = source.split_once("://") else {
        // scp-style `user@host:path` can't carry a password.
        return source.to_string();
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let authority = match authority.rsplit_once('@') {
        // An ssh URL needs its user name.
        Some((user, host)) if scheme.ends_with("ssh") => {
            let user = user.split(':').next().unwrap_or(user);
            format!("{user}@{host}")
        }
        Some((_, host)) => host.to_string(),
        None => authority.to_string(),
    };
    // Some hosts take a token as a query parameter.
    let tail = match tail.split_once('?') {
        Some((path, query)) => {
            let (query, fragment) = match query.split_once('#') {
                Some((query, fragment)) => (query, format!("#{fragment}")),
                None => (query, String::new()),
            };
            let kept: Vec<&str> = query.split('&').filter(|p| p.starts_with("ref=")).collect();
            let query = if kept.is_empty() {
                String::new()
            } else {
                format!("?{}", kept.join("&"))
            };
            format!("{path}{query}{fragment}")
        }
        None => tail.to_string(),
    };
    format!("{scheme}://{authority}{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_locked_url_holds_no_credentials() {
        for (source, expected) in [
            ("https://u:token@h/r.git#v1", "https://h/r.git#v1"),
            (
                "git::https://token@h/r.git//sub?ref=v1",
                "git::https://h/r.git//sub?ref=v1",
            ),
            ("https://h/r.git?private_token=x#v1", "https://h/r.git#v1"),
            ("ssh://git:pw@h/r.git#v1", "ssh://git@h/r.git#v1"),
            ("git@h:org/r.git#v1", "git@h:org/r.git#v1"),
        ] {
            assert_eq!(without_credentials(source), expected);
        }
    }
}
