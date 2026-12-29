//! `[bootstrap.plugins]` entries with a `version`: the git tag it selects, and
//! what the installed plugin is checked out at.
//!
//! Only tags that are the prefix, an optional `v` and dot-separated numbers are
//! ordered. Any other tag is selected only by naming it in full, so no ordering
//! is assumed of pre-release suffixes or names.

use heck::ToKebabCase;
use jdx_err::{Result, WrapErr, bail, err};

use super::{
    PluginSource, PluginTable, git_plugin_drift, local_plugin_source_path,
    managed_git_plugin_repo_path,
};
use crate::config::{Settings, SettingsExt};
use crate::git::Git;
use crate::system::PluginVersion;
use crate::{dirs, git};

/// A tag and the commit it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    pub commit: String,
}

fn bare(version: &str) -> &str {
    version
        .strip_prefix('v')
        .filter(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        .unwrap_or(version)
}

fn numbers(version: &str) -> Option<Vec<u64>> {
    bare(version)
        .split('.')
        // `parse` alone would also take a sign
        .map(|n| {
            n.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| n.parse().ok())?
        })
        .collect()
}

/// The release among `tags` that `spec` selects.
pub fn select(tags: &[Release], spec: &PluginVersion) -> Option<Release> {
    let prefix = spec.version_prefix.as_deref().unwrap_or_default();
    let query = spec.version.as_str();
    let wanted = numbers(query);
    if query != "latest" && wanted.is_none() {
        // as written, or with the `v` that `query` may leave out
        return [format!("{prefix}{query}"), format!("{prefix}v{query}")]
            .iter()
            .find_map(|full| tags.iter().find(|r| r.tag == *full))
            .cloned();
    }
    tags.iter()
        .filter_map(|r| Some((numbers(r.tag.strip_prefix(prefix)?)?, r)))
        .filter(|(found, _)| wanted.as_ref().is_none_or(|w| found.starts_with(w)))
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, r)| r.clone())
}

/// The `version` that keeps the precision of `old` and reaches `tag`, if that
/// is a newer release.
pub fn bumped_version(old: &str, tag: &str, version_prefix: Option<&str>) -> Option<String> {
    let old_numbers = numbers(old)?;
    let tag = tag.strip_prefix(version_prefix.unwrap_or_default())?;
    let mut new = numbers(tag)?;
    new.truncate(old_numbers.len());
    // a tag with fewer numbers can't be written at the old precision, and a
    // shorter `version` would follow more releases than the old one
    if new.len() < old_numbers.len() || new <= old_numbers {
        return None;
    }
    // as the tag spells them, so a date keeps its leading zeros
    let new = bare(tag)
        .split('.')
        .take(new.len())
        .collect::<Vec<_>>()
        .join(".");
    Some(if bare(old) == old {
        new
    } else {
        format!("v{new}")
    })
}

/// `url` with `commit` as its ref.
pub fn pinned_url(url: &str, commit: &str) -> String {
    if url.starts_with("git::") {
        format!("{url}?ref={commit}")
    } else {
        format!("{url}#{commit}")
    }
}

/// The repository to list the tags of. A `version` chooses the ref, so the
/// source cannot name one too.
fn repository(url: &str) -> Result<String> {
    match PluginSource::parse(url) {
        PluginSource::Git {
            url: repo,
            git_ref: None,
            ..
        } if !url.starts_with("packslip:") && local_plugin_source_path(url).is_none() => Ok(repo),
        PluginSource::Git {
            git_ref: Some(_), ..
        } => bail!("a plugin with a `version` cannot also name a ref in its url"),
        _ => bail!("`version` needs a git repository as the plugin's url"),
    }
}

/// Fails on a source that a `version` cannot be resolved against.
pub fn check_source(url: &str) -> Result<()> {
    repository(url).map(|_| ())
}

/// Every tag of the repository `url` names.
pub async fn remote_tags(url: &str) -> Result<Vec<Release>> {
    let repo = repository(url)?;
    if Settings::get().offline() {
        bail!("offline mode is on, so the plugin's tags cannot be listed");
    }
    let listing = git::ls_remote(&["--tags"], &repo, &[])
        .await
        .wrap_err("failed to list the plugin repository's tags")?;
    Ok(parse_tags(&listing))
}

fn parse_tags(listing: &str) -> Vec<Release> {
    // an annotated tag is listed as itself and, suffixed, as its commit
    const PEELED: &str = concat!("^{", "}");
    let mut tags = indexmap::IndexMap::new();
    for line in listing.lines() {
        let Some((sha, name)) = line.split_once('\t') else {
            continue;
        };
        let Some(name) = name.strip_prefix("refs/tags/") else {
            continue;
        };
        match name.strip_suffix(PEELED) {
            Some(name) => {
                tags.insert(name.to_string(), sha.to_string());
            }
            None => {
                tags.entry(name.to_string())
                    .or_insert_with(|| sha.to_string());
            }
        }
    }
    tags.into_iter()
        .map(|(tag, commit)| Release { tag, commit })
        .collect()
}

/// The release `spec` selects from the repository now.
pub async fn resolve(url: &str, spec: &PluginVersion) -> Result<Release> {
    select(&remote_tags(url).await?, spec).ok_or_else(|| {
        err!(
            "no tag matches version {} with prefix {:?}",
            spec.version,
            spec.version_prefix.as_deref().unwrap_or_default()
        )
    })
}

pub(super) fn installed_clone(name: &str) -> Result<Option<Git>> {
    let plugin_path = dirs::PLUGINS.join(name.to_kebab_case());
    if !plugin_path.exists() {
        return Ok(None);
    }
    let repo_path = match managed_git_plugin_repo_path(name, &plugin_path)? {
        Some(repo_path) => repo_path,
        None if plugin_path.is_symlink() => return Ok(None),
        None => plugin_path,
    };
    let git = Git::new(repo_path);
    Ok(git.is_repo().then_some(git))
}

/// The commit the installed plugin is checked out at, for a git clone.
pub fn installed_commit(name: &str) -> Result<Option<String>> {
    installed_clone(name)?
        .map(|git| git.current_sha())
        .transpose()
}

/// Names the installed checkout of `release` with its tag. A plugin is installed
/// from the commit alone, and without a lockfile the tag is what says that
/// `version` accepts it.
///
/// Offline, a missing tag is left for a later run to fetch: nothing that gets
/// here needs it, and a stand-in would outlast the offline run.
pub fn tag_installed(name: &str, release: &Release) -> Result<()> {
    if !Settings::get().offline()
        && let Some(git) = installed_clone(name)?
        && git.current_sha()?.eq_ignore_ascii_case(&release.commit)
        && !git.tags_at_head()?.contains(&release.tag)
    {
        // The remote's own tag if it can be had: git refuses to fetch an
        // annotated tag over a lightweight stand-in.
        if let Err(err) = git.fetch_tag(&release.tag) {
            debug!("could not fetch tag {}: {err:#}", release.tag);
        }
        if !git.tags_at_head()?.contains(&release.tag) {
            git.tag_head(&release.tag)?;
        }
    }
    Ok(())
}

/// The release the installed plugin is checked out at, if `spec` accepts one of
/// the tags that name it.
pub fn installed_release(name: &str, spec: &PluginVersion) -> Result<Option<Release>> {
    let Some(git) = installed_clone(name)? else {
        return Ok(None);
    };
    let commit = git.current_sha()?;
    let tags = git
        .tags_at_head()?
        .into_iter()
        .map(|tag| Release {
            tag,
            commit: commit.clone(),
        })
        .collect::<Vec<_>>();
    Ok(select(&tags, spec))
}

/// How the installed plugin differs from a `version` entry, from local state
/// only. `locked` is the release it has to be at, if one is recorded.
pub fn drift(
    name: &str,
    url: &str,
    spec: &PluginVersion,
    locked: Option<&Release>,
) -> Result<Option<String>> {
    // Another repository or subdirectory, whatever the version says.
    if let Some(reason) = git_plugin_drift(name, url, PluginTable::BootstrapPlugins, None)? {
        return Ok(Some(reason));
    }
    let Some(head) = installed_commit(name)? else {
        return Ok(None);
    };
    let head_short = head.get(..7).unwrap_or(&head);
    if let Some(locked) = locked {
        let short = locked.commit.get(..7).unwrap_or(&locked.commit);
        return Ok((!head.eq_ignore_ascii_case(&locked.commit)).then(|| {
            format!(
                "is checked out at {head_short}, but mise.lock records {short} for {}",
                locked.tag
            )
        }));
    }
    if installed_release(name, spec)?.is_some() {
        return Ok(None);
    }
    Ok(Some(format!(
        "is checked out at {head_short}, which no tag matching version {} names",
        spec.version
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(version: &str, prefix: Option<&str>) -> PluginVersion {
        PluginVersion {
            version: version.into(),
            version_prefix: prefix.map(Into::into),
        }
    }

    fn tags(names: &[&str]) -> Vec<Release> {
        names
            .iter()
            .map(|tag| Release {
                tag: tag.to_string(),
                commit: "0".repeat(40),
            })
            .collect()
    }

    fn selected(names: &[&str], version: &str, prefix: Option<&str>) -> Option<String> {
        select(&tags(names), &spec(version, prefix)).map(|r| r.tag)
    }

    #[test]
    fn selects_the_newest_tag_of_a_version() {
        let names = [
            "v0.2.9",
            "v0.3.0",
            "v0.3.10",
            "v0.3.9",
            "v0.30.0",
            "v1.0.0-rc1",
        ];
        assert_eq!(selected(&names, "0.3", None).as_deref(), Some("v0.3.10"));
        assert_eq!(selected(&names, "latest", None).as_deref(), Some("v0.30.0"));
        assert_eq!(
            selected(&names, "1.0.0-rc1", None).as_deref(),
            Some("v1.0.0-rc1")
        );
        assert_eq!(selected(&names, "2", None), None);
        assert_eq!(
            selected(&["v+9.0.0", "v1.0.0"], "latest", None).as_deref(),
            Some("v1.0.0")
        );
    }

    #[test]
    fn a_prefix_separates_plugins_of_one_repository() {
        let names = ["ps5-v0.9.0", "ps5-config-v0.3.0"];
        assert_eq!(
            selected(&names, "latest", Some("ps5-config-v")).as_deref(),
            Some("ps5-config-v0.3.0")
        );
        assert_eq!(selected(&names, "latest", None), None);
        assert_eq!(
            selected(&["plugin-v1.0.0-rc1"], "1.0.0-rc1", Some("plugin-")).as_deref(),
            Some("plugin-v1.0.0-rc1")
        );
    }

    #[test]
    fn bumps_at_the_written_precision() {
        assert_eq!(
            bumped_version("0.3", "v0.4.1", None).as_deref(),
            Some("0.4")
        );
        assert_eq!(bumped_version("v1", "v2.0.0", None).as_deref(), Some("v2"));
        assert_eq!(bumped_version("0.3", "v0.3.5", None), None);
        assert_eq!(bumped_version("latest", "v2.0.0", None), None);
        assert_eq!(bumped_version("1.2.3", "v2", None), None);
        assert_eq!(
            bumped_version("2024.01", "2024.02.15", None).as_deref(),
            Some("2024.02")
        );
    }

    #[test]
    fn an_annotated_tag_names_its_commit() {
        let listing = format!(
            "{a}\trefs/tags/v1\n{b}\trefs/tags/v1^{peeled}\n",
            a = "a".repeat(40),
            b = "b".repeat(40),
            peeled = "{}"
        );
        assert_eq!(parse_tags(&listing)[0].commit, "b".repeat(40));
    }
}
