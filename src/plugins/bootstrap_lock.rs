//! Holds a `[bootstrap.plugins]` entry that pins a tag to the commit recorded in
//! `mise.lock`, so a tag moved upstream doesn't change what gets installed.
//! Branches are meant to move and a full commit SHA already says where it is,
//! so neither is recorded.

use std::path::{Path, PathBuf};

use eyre::{Result, WrapErr, eyre};
use heck::ToKebabCase;

use super::{
    PluginSource, PluginTable, git_plugin_drift, local_plugin_source_path, lock_plugin,
    managed_git_plugin_repo_path,
};
use crate::backend::tool_directory_name;
use crate::config::{Config, Settings, is_global_config};
use crate::file::display_path;
use crate::git::Git;
use crate::lockfile::Lockfile;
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
    /// `None` for an entry with nothing to lock, or with lockfiles off. Fails
    /// if the lockfile can't be read, since it may hold this entry's commit.
    pub fn new(
        config: &Config,
        name: &str,
        source: &str,
        config_path: &Path,
    ) -> Result<Option<Self>> {
        if !Settings::get().lockfile_enabled()
            || source.starts_with("packslip:")
            || local_plugin_source_path(source).is_some()
        {
            return Ok(None);
        }
        let PluginSource::Git {
            git_ref: Some(git_ref),
            ..
        } = PluginSource::parse(source)
        else {
            return Ok(None);
        };
        if github::is_full_commit_sha(&git_ref) || git_ref.starts_with("refs/heads/") {
            return Ok(None);
        }
        let Some((lockfile, _)) = lockfile::lockfile_path_for_tool_source(
            config,
            &ToolSource::MiseToml(config_path.to_path_buf()),
        ) else {
            return Ok(None);
        };
        // The merged read below only warns about a file it can't parse.
        let legacy = lockfile::legacy_lockfile_path(config, config_path);
        for file in std::iter::once(&lockfile).chain(&legacy) {
            Lockfile::read(file)
                .wrap_err_with(|| format!("failed to read {}", display_path(file)))?;
        }
        let locked = lockfile::read_lockfile_for_config_path(config, config_path)
            .locked_plugin(name, &without_credentials(source))
            .map(|entry| entry.commit.clone());
        Ok(Some(Self {
            name: name.to_string(),
            source: source.to_string(),
            config_path: config_path.to_path_buf(),
            lockfile,
            git_ref,
            locked,
        }))
    }

    /// What to install: the config's entry, with a locked commit in place of
    /// the ref it was locked from.
    pub fn install_source(&self) -> Result<String> {
        let Some(commit) = &self.locked else {
            return Ok(self.source.clone());
        };
        with_ref(&self.source, &self.git_ref, commit).ok_or_else(|| {
            eyre!(
                "cannot install the locked commit of plugin {}: its ref {} can't be replaced",
                self.name,
                self.git_ref
            )
        })
    }

    /// Locks the commit of an installed tag that has none yet. Writes what
    /// `[skills]` would: an existing lockfile, or a project's that
    /// `lockfile = true` asks for, and nothing under `--locked`. True when
    /// another process locked a different commit first, so the checkout has
    /// to be replaced with that one.
    pub async fn record(&self, config: &Config) -> Result<bool> {
        if self.locked.is_some()
            || Settings::get().locked
            || !(self.lockfile.exists()
                || config.lockfile_creation_enabled() && !is_global_config(&self.config_path))
        {
            return Ok(false);
        }
        // Projects share a plugin of the same name, so another `apply` may
        // have replaced the checkout since it was installed. Hold the lock the
        // installer takes, and record only a checkout of this entry.
        let plugin_path = dirs::PLUGINS.join(tool_directory_name(&self.name));
        let _lock = lock_plugin(&plugin_path).await?;
        if git_plugin_drift(
            &self.name,
            &self.source,
            PluginTable::BootstrapPlugins,
            None,
        )?
        .is_some()
        {
            return Ok(false);
        }
        let Some(commit) = self.tagged_commit()? else {
            return Ok(false);
        };
        // The subprojects of a monorepo share one lockfile, so one of them
        // cannot say which of a name's other entries are stale.
        let shared = config.monorepo_lockfile_root().is_some();
        let entry = LockedPlugin {
            url: without_credentials(&self.source),
            commit,
        };
        let mut superseded = false;
        update_plugins(&self.lockfile, |lockfile| {
            // Another process locked this entry first.
            if let Some(locked) = lockfile.locked_plugin(&self.name, &entry.url) {
                superseded = !locked.commit.eq_ignore_ascii_case(&entry.commit);
                return;
            }
            if !shared {
                lockfile.unlock_plugin(&self.name);
            }
            lockfile.lock_plugin(&self.name, entry);
        })?;
        Ok(superseded)
    }

    /// The installed commit, if it is checked out from the tag the entry names.
    fn tagged_commit(&self) -> Result<Option<String>> {
        let plugin_path = dirs::PLUGINS.join(self.name.to_kebab_case());
        let repo_path = match managed_git_plugin_repo_path(&self.name, &plugin_path)? {
            Some(repo_path) => repo_path,
            // A linked local plugin says nothing about the entry's repository.
            None if plugin_path.is_symlink() => return Ok(None),
            None => plugin_path,
        };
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

/// `source` with `commit` in place of `git_ref`, where [`PluginSource::parse`]
/// reads it from: `?ref=` of a `git::` source with a subdirectory, else the
/// fragment.
fn with_ref(source: &str, git_ref: &str, commit: &str) -> Option<String> {
    let marker = match PluginSource::parse(source) {
        PluginSource::Git {
            subdir: Some(_), ..
        } => "?ref=",
        _ => "#",
    };
    let (prefix, rest) = source.split_once(marker)?;
    let rest = rest.strip_prefix(git_ref)?;
    (rest.is_empty() || (marker == "?ref=" && rest.starts_with('&')))
        .then(|| format!("{prefix}{marker}{commit}{rest}"))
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
    fn the_ref_is_replaced_wherever_the_entry_spells_it() {
        for (source, expected) in [
            ("https://h/r.git#v1", Some("https://h/r.git#abc")),
            (
                "git::https://h/v1.git//v1?ref=v1",
                Some("git::https://h/v1.git//v1?ref=abc"),
            ),
            (
                "git::https://h/r.git//sub?ref=v1&depth=1",
                Some("git::https://h/r.git//sub?ref=abc&depth=1"),
            ),
            (
                "https://h/r.git?ref=v1#v1",
                Some("https://h/r.git?ref=v1#abc"),
            ),
            ("https://h/r.git#v10", None),
        ] {
            assert_eq!(with_ref(source, "v1", "abc").as_deref(), expected);
        }
    }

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
