//! Holds a `[bootstrap.plugins]` entry that pins a tag, or has a `version`, to
//! the commit recorded in `mise.lock`, so a tag moved or added upstream doesn't
//! change what gets installed. Branches are meant to move and a full commit SHA
//! already says where it is, so neither is recorded.

use std::path::PathBuf;

use jdx_err::{Result, WrapErr, bail, err};

use super::versioned::{self, Release};
use super::{PluginSource, PluginTable, git_plugin_drift, local_plugin_source_path, lock_plugin};
use crate::backend::tool_directory_name;
use crate::config::{Config, Settings, is_global_config};
use crate::file::display_path;
use crate::lockfile::Lockfile;
use crate::lockfile::bootstrap_plugins::{LockedPlugin, update_plugins};
use crate::system::{DeclaredPlugin, PluginVersion};
use crate::toolset::ToolSource;
use crate::{dirs, github, lockfile};

/// What an entry asks for, which is what gets locked to a commit.
enum Follows {
    /// A tag named in the source.
    Ref(String),
    /// The newest tag its `version` selects.
    Version(PluginVersion),
}

/// A `[bootstrap.plugins]` entry whose commit a lockfile can hold.
pub struct PluginPin {
    name: String,
    /// The config's entry.
    source: String,
    /// The config file that declares it.
    config_path: PathBuf,
    lockfile: PathBuf,
    follows: Follows,
    /// What the lockfile records for this entry, named by its tag.
    pub locked: Option<Release>,
}

impl PluginPin {
    /// `None` for an entry with nothing to lock, or with lockfiles off. Fails
    /// if the lockfile can't be read, since it may hold this entry's commit.
    pub fn new(config: &Config, name: &str, declared: &DeclaredPlugin) -> Result<Option<Self>> {
        let source = declared.url.as_str();
        if !Settings::get().lockfile_enabled()
            || source.starts_with("packslip:")
            || local_plugin_source_path(source).is_some()
        {
            return Ok(None);
        }
        let PluginSource::Git { git_ref, .. } = PluginSource::parse(source) else {
            return Ok(None);
        };
        let follows = match (&declared.version, git_ref) {
            (Some(spec), None) => Follows::Version(spec.clone()),
            (None, Some(git_ref))
                if !github::is_full_commit_sha(&git_ref) && !git_ref.starts_with("refs/heads/") =>
            {
                Follows::Ref(git_ref)
            }
            _ => return Ok(None),
        };
        let config_path = declared.config.as_path();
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
        let (version, version_prefix) = version_key(&follows);
        let locked = lockfile::read_lockfile_for_config_path(config, config_path)
            .locked_plugin(name, &without_credentials(source), version, version_prefix)
            .map(|entry| Release {
                tag: match &follows {
                    Follows::Ref(git_ref) => git_ref.clone(),
                    Follows::Version(_) => entry.tag.clone().unwrap_or_default(),
                },
                commit: entry.commit.clone(),
            });
        Ok(Some(Self {
            name: name.to_string(),
            source: source.to_string(),
            config_path: config_path.to_path_buf(),
            lockfile,
            follows,
            locked,
        }))
    }

    /// What to install for an entry that names a tag: the config's entry, with
    /// a locked commit in place of the ref it was locked from.
    pub fn install_source(&self) -> Result<String> {
        let (Follows::Ref(git_ref), Some(locked)) = (&self.follows, &self.locked) else {
            return Ok(self.source.clone());
        };
        with_ref(&self.source, git_ref, &locked.commit).ok_or_else(|| {
            err!(
                "cannot install the locked commit of plugin {}: its ref {git_ref} can't be replaced",
                self.name,
            )
        })
    }

    /// Locks the commit of an installed entry that has none yet. `release` is
    /// what was installed for a `version` entry. True when another process
    /// locked a different commit first, so the checkout has to be replaced
    /// with that one.
    pub async fn record(&self, config: &Config, release: Option<&Release>) -> Result<bool> {
        if self.locked.is_some() {
            return Ok(false);
        }
        Ok(self.write(config, release, false).await? == Written::Superseded)
    }

    /// Locks `release` in place of what the entry is locked to, once an upgrade
    /// has installed it.
    pub async fn replace(&self, config: &Config, release: &Release) -> Result<()> {
        if self.write(config, Some(release), true).await? == Written::Changed {
            bail!(
                "plugin {} was replaced while it was upgraded, so mise.lock was not updated",
                self.name
            );
        }
        Ok(())
    }

    fn can_write(&self, config: &Config) -> bool {
        !Settings::get().locked
            && (lockfile::lockfile_exists(&self.lockfile)
                || config.lockfile_creation_enabled() && !is_global_config(&self.config_path))
    }

    /// A mixed legacy lockfile can still supply a pin when its native
    /// packages prevent migration to a missing or older shared lockfile.
    pub fn ensure_replaceable(&self, config: &Config) -> Result<()> {
        if self.locked.is_none() {
            return Ok(());
        }
        if !self.can_write(config) {
            bail!(
                "cannot update the existing pin for plugin {} in {}",
                self.name,
                display_path(&self.lockfile)
            );
        }
        if lockfile::lockfile_exists(&self.lockfile)
            && !Lockfile::read(&self.lockfile)?.can_record_plugins()
        {
            bail!(
                "{} cannot record plugins in its lockfile revision; run `mise lock --upgrade`",
                display_path(&self.lockfile)
            );
        }
        Ok(())
    }

    /// Writes what `[skills]` would: an existing lockfile, or a project's that
    /// `lockfile = true` asks for, and nothing under `--locked`.
    async fn write(
        &self,
        config: &Config,
        release: Option<&Release>,
        replace: bool,
    ) -> Result<Written> {
        if replace {
            self.ensure_replaceable(config)?;
        }
        if !self.can_write(config) {
            return Ok(Written::NotKept);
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
            return Ok(Written::Changed);
        }
        let (commit, tag) = match &self.follows {
            Follows::Ref(git_ref) => match self.tagged_commit(git_ref)? {
                Some(commit) => (commit, None),
                None => return Ok(Written::Changed),
            },
            Follows::Version(_) => {
                let Some(release) = release else {
                    return Ok(Written::Changed);
                };
                if versioned::installed_commit(&self.name)?.as_deref()
                    != Some(release.commit.as_str())
                {
                    return Ok(Written::Changed);
                }
                (release.commit.clone(), Some(release.tag.clone()))
            }
        };
        // The subprojects of a monorepo share one lockfile, so one of them
        // cannot say which of a name's other entries are stale.
        let shared = config.monorepo_lockfile_root().is_some();
        let (version, version_prefix) = version_key(&self.follows);
        let entry = LockedPlugin {
            url: without_credentials(&self.source),
            version: version.map(str::to_string),
            version_prefix: version_prefix.map(str::to_string),
            tag,
            commit,
        };
        let mut superseded = false;
        update_plugins(&self.lockfile, |lockfile| {
            // Another process locked this entry first.
            if !replace
                && let Some(locked) =
                    lockfile.locked_plugin(&self.name, &entry.url, version, version_prefix)
            {
                superseded = !locked.commit.eq_ignore_ascii_case(&entry.commit);
                return;
            }
            if !shared {
                lockfile.unlock_plugin(&self.name);
            }
            lockfile.lock_plugin(&self.name, entry);
        })?;
        Ok(if superseded {
            Written::Superseded
        } else {
            Written::Done
        })
    }

    /// The installed commit, if it is checked out from the tag the entry names.
    fn tagged_commit(&self, git_ref: &str) -> Result<Option<String>> {
        // A linked local plugin says nothing about the entry's repository.
        let Some(git) = versioned::installed_clone(&self.name)? else {
            return Ok(None);
        };
        let tag = git_ref.strip_prefix("refs/tags/").unwrap_or(git_ref);
        // A branch wins over a tag of the same name.
        if tag == git_ref && git.current_branch()? == tag {
            return Ok(None);
        }
        let head = git.current_sha()?;
        let tagged = git.resolve_commit(&format!("refs/tags/{tag}"))?;
        Ok((tagged.as_deref() == Some(head.as_str())).then_some(head))
    }
}

/// What became of a write to the lockfile.
#[derive(Debug, PartialEq, Eq)]
enum Written {
    Done,
    /// Another process had locked a different commit.
    Superseded,
    /// No lockfile is maintained for this entry, or `locked` forbids writing.
    NotKept,
    /// The checkout is no longer what was to be recorded.
    Changed,
}

/// The `version` and `version_prefix` that identify a lock entry.
fn version_key(follows: &Follows) -> (Option<&str>, Option<&str>) {
    match follows {
        Follows::Ref(_) => (None, None),
        Follows::Version(spec) => (Some(&spec.version), spec.version_prefix.as_deref()),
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
