//! The file `[upgrade_prs] extends` names, which many repositories take their
//! update groups from.
//!
//! It is read only when mise works on update pull requests, unlike an
//! `include`, which every config load reads. So nothing is cached: each run
//! reads what the reference names now, and one that cannot be read stops the
//! run. The groups decide what merges without review, so neither an old copy
//! nor mise's own groups may take their place.
//!
//! Trust works as it does for an `include`: the project's config names the file
//! and has to be trusted. Paranoid mode binds trust to content, so the reference
//! must be pinned there, and safe mode, which asks for no trust, reads only a
//! github.com file at a commit.

use jdx_err::{Result, WrapErr, bail, err};
use serde::{Deserialize, Serialize};

use mise_config::upgrade_prs::SharedUpgradePrs;

use super::remote_include::{github_repo, is_pinned};
use crate::config::{Settings, SettingsExt};
use crate::file;
use crate::git::{CloneOptions, Git};
use crate::github;
use crate::remote_source::{RemoteGitSource, RemoteSource};
use crate::task::task_file_providers::validate_remote_git_path;
use crate::tera::contains_template_syntax;

/// Where shared rules came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedSource {
    /// `extends` as the project's config has it.
    pub extends: String,
    /// The commit that was read.
    pub commit: String,
}

/// Reads the file `extends` names.
pub async fn fetch(extends: &str) -> Result<(SharedSource, SharedUpgradePrs)> {
    let source = parse(extends)?;
    let settings = Settings::get();
    let pinned = is_pinned(extends);
    if settings.paranoid.config() && !pinned {
        bail!(
            "paranoid mode binds trust to content, so upgrade_prs.extends must be pinned to a commit sha: {extends}"
        );
    }
    let repo = github_repo(&source.url);
    let safe = Settings::safe_mode();
    if safe && !(pinned && repo.is_some()) {
        bail!(
            "safe mode reads upgrade_prs.extends only from a git::https://github.com/ URL pinned to a commit sha: {extends}"
        );
    }
    if settings.offline() {
        bail!("cannot read upgrade_prs.extends, because mise is offline: {extends}");
    }
    let (commit, body) = match repo {
        Some(repo) => from_github(repo, &source).await,
        None => from_git(&source),
    }
    .wrap_err_with(|| format!("reading upgrade_prs.extends {extends}"))?;
    let shared = SharedUpgradePrs::parse(&body).map_err(|err| match safe {
        // The parser quotes the file, which only the operator's token may be
        // able to read, and the project's author may see this output.
        true => err!(
            "upgrade_prs.extends {extends} is not a valid shared file; run mise without safe mode to see why"
        ),
        false => err.wrap_err(format!(
            "upgrade_prs.extends {extends} at {commit} is not a file this mise can use"
        )),
    })?;
    let extends = extends.to_string();
    Ok((SharedSource { extends, commit }, shared))
}

/// No message here quotes the reference: it can hold a password.
fn parse(extends: &str) -> Result<RemoteGitSource> {
    const EXPECTED: &str = "upgrade_prs.extends must be a git:: URL of a .toml file, such as git::https://github.com/org/shared.git//upgrade-prs.toml?ref=main";
    if contains_template_syntax(extends) {
        bail!("{EXPECTED}; it cannot be a template");
    }
    let source = RemoteSource::parse_git(extends)
        .filter(|source| source.path.ends_with(".toml"))
        .ok_or_else(|| err!("{EXPECTED}"))?;
    // Anyone on the way could change rules that say what merges by itself.
    if source.url.starts_with("http://") {
        bail!("upgrade_prs.extends must use https:// or ssh://, not http://");
    }
    if let Ok(url) = url::Url::parse(&source.url)
        && (url.password().is_some() || (url.scheme() == "https" && !url.username().is_empty()))
    {
        bail!("upgrade_prs.extends must not hold a login; git's own credentials are used");
    }
    Ok(source)
}

/// Over GitHub's API, with the GitHub token mise uses for any other request to
/// it. Git would have no login for a private repository in a workflow that
/// keeps none in the checkout.
async fn from_github(repo: &str, source: &RemoteGitSource) -> Result<(String, String)> {
    let git_ref = source.git_ref.as_deref().unwrap_or("HEAD");
    // The project names the repository, so no netrc login goes with it.
    let read = mise_util::untrusted_hosts::with_untrusted_url_scope(async {
        let commit = github::resolve_commit(repo, git_ref).await?;
        let limit = file::CONFIG_FILE_LIMIT;
        let body = crate::packslip::fetch_github_config(repo, &commit, &source.path, limit).await?;
        Ok::<_, jdx_err::Report>((commit, body))
    });
    // Boxed for the stack, as the future of a config include is.
    Box::pin(read).await.wrap_err_with(|| {
        match github::resolve_token("github.com") {
            Some((_, from)) => format!(
                "could not read {} of {repo} with the GitHub token from {from}; if the repository is private, that token needs read access to its contents",
                source.path
            ),
            None => format!(
                "could not read {} of {repo} without a GitHub token; a private repository needs one that can read its contents",
                source.path
            ),
        }
    })
}

/// With git and the credentials it has for the host. mise sends none of its own.
fn from_git(source: &RemoteGitSource) -> Result<(String, String)> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("shared");
    let git = Git::new(&root);
    let mut options = CloneOptions::default().disable_hooks();
    if let Some(git_ref) = &source.git_ref {
        options = options.branch(git_ref);
    }
    git.clone(&source.url, options)?;
    let commit = git.current_sha()?;
    let path = root.join(&source.path);
    let metadata = validate_remote_git_path(&root, &path)
        .wrap_err_with(|| format!("{} at {commit}", source.path))?;
    if !metadata.is_file() {
        bail!("{} at {commit} is not a file", source.path);
    }
    Ok((commit, file::read_config_to_string(&path)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_a_git_url_of_a_toml_file() {
        let source = parse("git::https://github.com/org/shared.git//a/b.toml?ref=main").unwrap();
        assert_eq!(github_repo(&source.url), Some("org/shared"));
        assert_eq!(source.path, "a/b.toml");
        assert_eq!(source.git_ref.as_deref(), Some("main"));
        let source = parse("git::ssh://git@github.com/org/shared.git//b.toml").unwrap();
        assert_eq!(github_repo(&source.url), None);
        assert_eq!(source.git_ref, None);
        for (extends, expected) in [
            ("github>org/shared", "must be a git:: URL"),
            ("./shared.toml", "must be a git:: URL"),
            (
                "https://github.com/org/shared.git//b.toml",
                "must be a git:: URL",
            ),
            (
                "git::https://github.com/org/shared.git//tasks",
                "must be a git:: URL",
            ),
            (
                "git::https://github.com/{{ env.ORG }}/shared.git//b.toml",
                "cannot be a template",
            ),
            (
                "git::http://example.com/org/shared.git//b.toml",
                "must use https://",
            ),
        ] {
            let err = parse(extends).unwrap_err().to_string();
            assert!(err.contains(expected), "{extends}: {err}");
        }
    }

    #[test]
    fn a_login_is_refused_and_not_quoted() {
        for extends in [
            "git::https://s3cr3t@example.com/org/shared.git//b.toml",
            "git::https://user:s3cr3t@example.com/org/shared.git//b.toml",
            "git::ssh://git:s3cr3t@example.com/org/shared.git//b.toml",
            "https://user:s3cr3t@example.com/org/shared.git//b.toml",
        ] {
            let err = format!("{:#}", parse(extends).unwrap_err());
            assert!(!err.contains("s3cr3t"), "{err}");
        }
    }
}
