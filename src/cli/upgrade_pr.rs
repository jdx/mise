//! `mise upgrade --pr`: run the upgrade, then commit what it changed in the
//! project's config and lockfiles to a branch and open (or update) a GitHub pull
//! request for it.
//!
//! Every upgrade goes into one pull request on one branch. The config and the
//! lockfile are shared files, so one pull request per tool would leave every
//! other one conflicting as soon as the first merged. A later run force-pushes
//! the same branch and rewrites the open pull request's description instead of
//! opening another.
//!
//! The versions in the description come from the toolset before and after the
//! upgrade, compared only for equality: which version is newer is the backend's
//! business, decided during the upgrade itself.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use eyre::{Result, WrapErr, bail, eyre};
use indexmap::{IndexMap, IndexSet};
use itertools::Itertools;
use reqwest::Method;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::backend::ABackend;
use crate::config::{Config, Settings};
use crate::file::display_path;
use crate::toolset::{ConfigScope, ToolVersion, ToolsetBuilder};

/// The branch every upgrade goes to unless `--pr-branch` names another.
pub(super) const DEFAULT_BRANCH: &str = "mise/upgrade";
/// The git remote that is pushed to and whose URL names the GitHub repository.
const REMOTE: &str = "origin";
/// Marks a pull request description as written by `mise upgrade --pr`.
const BODY_MARKER: &str = "<!-- mise upgrade --pr -->";

/// What `--pr` and the flags that go with it ask for.
#[derive(Debug, Default)]
pub(super) struct PrOptions {
    pub branch: Option<String>,
    pub base: Option<String>,
    pub verify: Option<String>,
    pub title: Option<String>,
    pub scope: Option<ConfigScope>,
}

/// One tool whose resolved versions the upgrade changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ToolChange {
    pub name: String,
    pub from: Vec<String>,
    pub to: Vec<String>,
    /// Where to read about each version in `to`, when the backend knows.
    pub release_urls: Vec<Option<String>>,
}

/// An advisory that affects a version upgraded from and not the one upgraded to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FixedAdvisory {
    pub id: String,
    pub tool: String,
    pub version: String,
    pub summary: String,
    pub url: String,
}

/// The tool versions a toolset resolves, in the order it lists them.
struct Snapshot {
    items: Vec<(ABackend, ToolVersion)>,
}

impl Snapshot {
    async fn take(config: &Arc<Config>, scope: ConfigScope) -> Result<Self> {
        let ts = ToolsetBuilder::new()
            .with_scope(scope)
            .build(config)
            .await?;
        Ok(Self {
            items: ts.list_current_versions(),
        })
    }

    /// Each tool's versions, keyed by the name shown for it.
    fn versions(&self) -> IndexMap<String, IndexSet<String>> {
        let mut versions: IndexMap<String, IndexSet<String>> = IndexMap::new();
        for (_, tv) in &self.items {
            versions
                .entry(tool_name(tv))
                .or_default()
                .insert(tv.version.clone());
        }
        versions
    }

    /// The config files, version files and lockfiles the tools come from.
    fn source_paths(&self, config: &Config) -> BTreeSet<PathBuf> {
        let mut paths = BTreeSet::new();
        for (_, tv) in &self.items {
            let source = tv.request.source();
            if let Some(path) = source.path() {
                paths.insert(path.to_path_buf());
            }
            if let Some((lockfile, _)) =
                crate::lockfile::lockfile_path_for_tool_source(config, source)
            {
                paths.insert(lockfile);
            }
        }
        paths
    }
}

/// `path` with symlinks resolved, so a config path and git's root compare equal.
fn canonical(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn tool_name(tv: &ToolVersion) -> String {
    crate::toolset::install_state::state_short(&tv.ba().short).into_owned()
}

/// Runs the upgrade `run` performs, then turns what it changed into a pull request.
pub(super) async fn run<F>(opts: PrOptions, run: F) -> Result<()>
where
    F: std::future::Future<Output = Result<()>>,
{
    Settings::get().ensure_experimental("mise upgrade --pr")?;
    let root =
        crate::git::Git::get_root().wrap_err("`mise upgrade --pr` runs in a git repository")?;
    let git = GitRepo::new(root);
    let base = match opts.base.clone() {
        Some(base) => base,
        None => git.current_branch()?.ok_or_else(|| {
            eyre!("HEAD is not on a branch; pass --pr-base to name the branch the pull request targets")
        })?,
    };
    let branch = opts
        .branch
        .clone()
        .unwrap_or_else(|| DEFAULT_BRANCH.to_string());
    if branch == base {
        bail!("the pull request branch and its base are both {branch}; pass another --pr-branch");
    }
    let remote_url = git.remote_url(REMOTE)?;
    let repo = GithubRepo::from_remote_url(&remote_url)?;
    if crate::github::resolve_token_for_api_url(&repo.api_url).is_none() {
        bail!(
            "`mise upgrade --pr` needs a GitHub token for {}; set GITHUB_TOKEN or see https://mise.jdx.dev/dev-tools/github-tokens.html",
            repo.host
        );
    }
    let untracked_before = git.changed_paths()?;
    let dirty = untracked_before
        .iter()
        .filter(|(_, untracked)| !**untracked)
        .map(|(path, _)| path)
        .collect_vec();
    if !dirty.is_empty() {
        bail!(
            "commit or stash these changes before `mise upgrade --pr`, which commits what the upgrade changes:\n{}",
            dirty
                .iter()
                .map(|p| format!("  {}", p.display()))
                .join("\n")
        );
    }

    let scope = opts.scope.unwrap_or(ConfigScope::All);
    let config = Config::get().await?;
    let before = Snapshot::take(&config, scope).await?;
    let mut sources = before.source_paths(&config);

    run.await?;

    let config = Config::reset().await?;
    let after = Snapshot::take(&config, scope).await?;
    sources.extend(after.source_paths(&config));
    sources.extend(config.config_files.keys().cloned());
    let sources = sources.iter().map(|p| canonical(p)).collect::<HashSet<_>>();

    let changed = git.changed_paths()?;
    debug!("upgrade --pr: changed {changed:?}, sources {sources:?}");
    let files = changed
        .into_keys()
        .filter(|path| sources.contains(&canonical(&git.root.join(path))))
        .collect::<Vec<_>>();
    if files.is_empty() {
        info!(
            "the upgrade changed no config or lockfile, so there is no pull request to open; without a lockfile, pass --bump to write new versions to the config"
        );
        return Ok(());
    }
    let mut tools = tool_changes(&before, &after);
    for change in &mut tools {
        change.release_urls = release_urls(&config, &after, change).await;
    }
    let advisories = fixed_advisories(&before, &after, &tools).await;

    if let Some(task) = &opts.verify {
        info!("verifying the upgrade with `mise run {task}`");
        let status = Command::new(&*crate::env::MISE_BIN)
            .args(["run", task])
            .status()
            .wrap_err_with(|| format!("running `mise run {task}`"))?;
        if !status.success() {
            bail!(
                "`mise run {task}` failed, so no pull request was opened; the upgrade is left in the checkout"
            );
        }
    }

    let title = opts.title.clone().unwrap_or_else(|| default_title(&tools));
    let body = pr_body(&tools, &advisories, &files);
    let message = commit_message(&title, &tools);
    let commit = git.commit_paths(&files, &message)?;
    git.push(&repo, &commit, &branch)?;
    let pr = repo.open_or_update(&branch, &base, &title, &body).await?;
    git.restore(&files, &untracked_before)?;
    miseprintln!("{}", pr.html_url);
    Ok(())
}

/// The tools whose versions differ between the two snapshots. A version in
/// both is unchanged; nothing here decides which version is newer.
fn tool_changes(before: &Snapshot, after: &Snapshot) -> Vec<ToolChange> {
    let before = before.versions();
    let after = after.versions();
    let names = before
        .keys()
        .chain(after.keys())
        .unique()
        .cloned()
        .collect_vec();
    names
        .into_iter()
        .filter_map(|name| {
            let empty = IndexSet::new();
            let old = before.get(&name).unwrap_or(&empty);
            let new = after.get(&name).unwrap_or(&empty);
            let from = old.difference(new).cloned().collect_vec();
            let to = new.difference(old).cloned().collect_vec();
            (!from.is_empty() || !to.is_empty()).then(|| ToolChange {
                name,
                release_urls: vec![None; to.len()],
                from,
                to,
            })
        })
        .collect()
}

async fn release_urls(
    config: &Arc<Config>,
    after: &Snapshot,
    change: &ToolChange,
) -> Vec<Option<String>> {
    let mut urls = vec![];
    for version in &change.to {
        let found = after
            .items
            .iter()
            .find(|(_, tv)| tool_name(tv) == change.name && &tv.version == version);
        let url = match found {
            Some((backend, tv)) => {
                backend
                    .resolved_release_url(config, version, version, &tv.request.options())
                    .await
            }
            None => None,
        };
        urls.push(url);
    }
    urls
}

/// The advisories `mise audit` reports for a version upgraded from that it does
/// not report for the versions upgraded to. A failed lookup leaves the section
/// out rather than the pull request.
async fn fixed_advisories(
    before: &Snapshot,
    after: &Snapshot,
    tools: &[ToolChange],
) -> Vec<FixedAdvisory> {
    let pick = |snapshot: &Snapshot, versions: &dyn Fn(&ToolChange) -> &Vec<String>| {
        snapshot
            .items
            .iter()
            .filter(|(_, tv)| {
                tools
                    .iter()
                    .any(|c| c.name == tool_name(tv) && versions(c).contains(&tv.version))
            })
            .cloned()
            .collect_vec()
    };
    let old = pick(before, &|c| &c.from);
    if old.is_empty() {
        return vec![];
    }
    let new = pick(after, &|c| &c.to);
    let scan = async {
        let old = crate::audit::scan(old).await?;
        let new = crate::audit::scan(new).await?;
        Ok::<_, eyre::Report>((old, new))
    };
    let (old, new) = match scan.await {
        Ok(reports) => reports,
        Err(err) => {
            warn!("could not look up advisories for the pull request: {err:#}");
            return vec![];
        }
    };
    let still = new
        .findings
        .iter()
        .map(|f| (f.tool.clone(), f.id.clone()))
        .collect::<HashSet<_>>();
    old.findings
        .into_iter()
        .filter(|f| !still.contains(&(f.tool.clone(), f.id.clone())))
        .map(|f| FixedAdvisory {
            id: f.id,
            tool: f.tool,
            version: f.version,
            summary: f.summary,
            url: f.url,
        })
        .unique_by(|a| (a.tool.clone(), a.version.clone(), a.id.clone()))
        .collect()
}

pub(super) fn default_title(tools: &[ToolChange]) -> String {
    match tools {
        [tool] if tool.to.len() == 1 => format!("Upgrade {} to {}", tool.name, tool.to[0]),
        [tool] => format!("Upgrade {}", tool.name),
        [] => "Upgrade tools".to_string(),
        tools => format!(
            "Upgrade {} tools ({})",
            tools.len(),
            tools.iter().map(|t| t.name.as_str()).join(", ")
        ),
    }
}

fn versions_text(versions: &[String]) -> String {
    if versions.is_empty() {
        "-".to_string()
    } else {
        versions.join(", ")
    }
}

pub(super) fn commit_message(title: &str, tools: &[ToolChange]) -> String {
    let mut message = format!("{title}\n");
    if !tools.is_empty() {
        message.push('\n');
        for tool in tools {
            let _ = writeln!(
                message,
                "- {}: {} -> {}",
                tool.name,
                versions_text(&tool.from),
                versions_text(&tool.to)
            );
        }
    }
    message
}

/// Escapes what would end a Markdown table cell or start a link.
fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

pub(super) fn pr_body(
    tools: &[ToolChange],
    advisories: &[FixedAdvisory],
    files: &[PathBuf],
) -> String {
    let mut body = String::new();
    if !tools.is_empty() {
        body.push_str("| Tool | From | To | Release notes |\n| --- | --- | --- | --- |\n");
        for tool in tools {
            let notes = tool
                .to
                .iter()
                .zip(&tool.release_urls)
                .filter_map(|(version, url)| {
                    url.as_ref()
                        .map(|url| format!("[{}]({url})", cell(version)))
                })
                .join(", ");
            let _ = writeln!(
                body,
                "| {} | {} | {} | {} |",
                cell(&tool.name),
                cell(&versions_text(&tool.from)),
                cell(&versions_text(&tool.to)),
                notes
            );
        }
    }
    if !advisories.is_empty() {
        body.push_str("\n### Fixed advisories\n\n");
        for a in advisories {
            let summary = if a.summary.is_empty() {
                String::new()
            } else {
                format!(": {}", a.summary.replace('\n', " "))
            };
            let _ = writeln!(
                body,
                "- [{}]({}) in {}@{}{summary}",
                a.id, a.url, a.tool, a.version
            );
        }
    }
    body.push_str("\n### Files\n\n");
    for file in files {
        let _ = writeln!(body, "- `{}`", file.display());
    }
    let _ = write!(
        body,
        "\nOpened by `mise upgrade --pr`. A later run replaces this branch and description.\n\n{BODY_MARKER}\n"
    );
    body
}

/// A GitHub repository, as named by a git remote URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GithubRepo {
    pub host: String,
    pub owner: String,
    pub name: String,
    pub api_url: String,
}

#[derive(Debug, Deserialize)]
struct PullRequest {
    number: u64,
    html_url: String,
}

impl GithubRepo {
    /// Reads `https://host/owner/repo.git`, `ssh://git@host/owner/repo.git` and
    /// `git@host:owner/repo.git`. github.com uses api.github.com, a `*.ghe.com`
    /// host its `api.` subdomain, and any other host is taken for a GitHub
    /// Enterprise Server, whose API is under `/api/v3`.
    pub(super) fn from_remote_url(remote: &str) -> Result<Self> {
        let invalid =
            || eyre!("cannot read a GitHub repository from the {REMOTE} remote URL {remote}");
        let (scheme, authority, path) = if let Some((scheme, rest)) = remote.split_once("://") {
            let (authority, path) = rest.split_once('/').ok_or_else(invalid)?;
            (scheme.to_string(), authority.to_string(), path.to_string())
        } else if let Some((authority, path)) = remote.split_once(':') {
            ("ssh".to_string(), authority.to_string(), path.to_string())
        } else {
            return Err(invalid());
        };
        // Leave out any user name or credentials in front of the host.
        let authority = authority.rsplit('@').next().unwrap_or_default();
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => (host, Some(port)),
            _ => (authority, None),
        };
        let path = path.trim_end_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        let (owner, name) = path.split_once('/').ok_or_else(invalid)?;
        if host.is_empty() || owner.is_empty() || name.is_empty() || name.contains('/') {
            return Err(invalid());
        }
        let api_url = if host.eq_ignore_ascii_case("github.com") {
            crate::github::API_URL.to_string()
        } else if host.to_ascii_lowercase().ends_with(".ghe.com") {
            format!("https://api.{host}")
        } else {
            // ssh and git remotes name no web scheme; the server is on https.
            let scheme = if scheme == "http" { "http" } else { "https" };
            let port = if scheme == "http" {
                port.map(|p| format!(":{p}")).unwrap_or_default()
            } else {
                String::new()
            };
            format!("{scheme}://{host}{port}{}", crate::github::API_PATH)
        };
        Ok(Self {
            host: host.to_string(),
            owner: owner.to_string(),
            name: name.to_string(),
            api_url,
        })
    }

    fn url(&self, path: &str) -> Result<url::Url> {
        let base = self.api_url.trim_end_matches('/');
        Ok(url::Url::parse(&format!(
            "{base}/repos/{}/{}/{path}",
            self.owner, self.name
        ))?)
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        url: url::Url,
        body: Option<serde_json::Value>,
    ) -> Result<T> {
        let client = crate::http::HTTP.reqwest()?;
        let headers = crate::github::get_headers(url.clone(), &self.api_url)?;
        let mut request = client
            .request(method.clone(), url.clone())
            .headers(headers)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json");
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .wrap_err_with(|| format!("{method} {url}"))?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            bail!("GitHub answered {status} to {method} {url}: {text}");
        }
        Ok(response.json::<T>().await?)
    }

    /// Updates the open pull request from `branch` to `base`, or opens one.
    async fn open_or_update(
        &self,
        branch: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<PullRequest> {
        let mut url = self.url("pulls")?;
        url.query_pairs_mut()
            .append_pair("state", "open")
            .append_pair("head", &format!("{}:{branch}", self.owner))
            .append_pair("base", base);
        let open: Vec<PullRequest> = self.request(Method::GET, url, None).await?;
        if let Some(existing) = open.first() {
            info!("updating pull request #{}", existing.number);
            let url = self.url(&format!("pulls/{}", existing.number))?;
            return self
                .request(
                    Method::PATCH,
                    url,
                    Some(json!({ "title": title, "body": body })),
                )
                .await;
        }
        info!("opening a pull request from {branch} to {base}");
        self.request(
            Method::POST,
            self.url("pulls")?,
            Some(json!({ "title": title, "body": body, "head": branch, "base": base })),
        )
        .await
    }
}

/// The git commands the pull request needs, run in the repository's root.
struct GitRepo {
    root: PathBuf,
}

impl GitRepo {
    fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::new("git");
        crate::git::sanitize_git_command(&mut cmd);
        cmd.arg("-C").arg(&self.root);
        cmd
    }

    fn read(&self, mut cmd: Command, stdin: Option<&str>) -> Result<String> {
        use std::io::Write;
        let shown = format!("{cmd:?}");
        cmd.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd.spawn().wrap_err_with(|| format!("running {shown}"))?;
        if let Some(input) = stdin
            && let Some(mut pipe) = child.stdin.take()
        {
            pipe.write_all(input.as_bytes())?;
        }
        let output = child.wait_with_output()?;
        if !output.status.success() {
            bail!(
                "{shown} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        // Only the end: a status line can start with a space.
        Ok(String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_string())
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let mut cmd = self.cmd();
        cmd.args(args);
        self.read(cmd, None)
    }

    fn current_branch(&self) -> Result<Option<String>> {
        let branch = self.git(&["branch", "--show-current"])?;
        Ok((!branch.is_empty()).then_some(branch))
    }

    fn remote_url(&self, remote: &str) -> Result<String> {
        self.git(&["remote", "get-url", remote])
            .wrap_err_with(|| format!("`mise upgrade --pr` pushes to the {remote} remote"))
    }

    /// Tracked files that differ from HEAD (false) and untracked files git does
    /// not ignore (true), relative to the root.
    fn changed_paths(&self) -> Result<BTreeMap<PathBuf, bool>> {
        let out = self.git(&["status", "--porcelain=v1", "-z", "--untracked-files=all"])?;
        let mut paths = BTreeMap::new();
        let mut entries = out.split('\0');
        while let Some(entry) = entries.next() {
            if entry.len() < 4 {
                continue;
            }
            let (status, path) = entry.split_at(3);
            paths.insert(PathBuf::from(path), status.starts_with("??"));
            // A rename lists where it came from next.
            if status.starts_with('R') || status.starts_with('C') {
                entries.next();
            }
        }
        Ok(paths)
    }

    /// Commits `files` as they are in the working tree on top of HEAD, without
    /// moving HEAD, touching the index or running hooks, and returns the commit.
    fn commit_paths(&self, files: &[PathBuf], message: &str) -> Result<String> {
        let tmp = tempfile::tempdir()?;
        let index = tmp.path().join("index");
        let with_index = |args: &[&str]| {
            let mut cmd = self.cmd();
            cmd.env("GIT_INDEX_FILE", &index).args(args);
            cmd
        };
        self.read(with_index(&["read-tree", "HEAD"]), None)?;
        let mut add = with_index(&["add", "--all", "--"]);
        add.args(files);
        self.read(add, None)?;
        let tree = self.read(with_index(&["write-tree"]), None)?;
        let mut commit = self.cmd();
        commit.args(["commit-tree", &tree, "-p", "HEAD", "-F", "-"]);
        if self.git(&["config", "user.email"]).is_err()
            && std::env::var_os("GITHUB_ACTIONS").is_some()
        {
            // GitHub Actions checks out with no identity; commit as its bot.
            for (key, value) in [
                ("GIT_AUTHOR_NAME", "github-actions[bot]"),
                (
                    "GIT_AUTHOR_EMAIL",
                    "41898282+github-actions[bot]@users.noreply.github.com",
                ),
                ("GIT_COMMITTER_NAME", "github-actions[bot]"),
                (
                    "GIT_COMMITTER_EMAIL",
                    "41898282+github-actions[bot]@users.noreply.github.com",
                ),
            ] {
                commit.env(key, value);
            }
        }
        self.read(commit, Some(message))
    }

    /// Force-pushes `commit` to `branch`, which belongs to `mise upgrade --pr`.
    fn push(&self, repo: &GithubRepo, commit: &str, branch: &str) -> Result<()> {
        let mut cmd = Command::new("git");
        crate::git::sanitize_git_command(&mut cmd);
        cmd.arg("-C").arg(&self.root);
        // Lets git authenticate with mise's GitHub token when nothing else does.
        cmd.arg("-c")
            .arg(crate::git::github_credential_config(&repo.host));
        cmd.args([
            "push",
            "--force",
            "--quiet",
            REMOTE,
            &format!("{commit}:refs/heads/{branch}"),
        ]);
        info!("pushing the upgrade to {branch}");
        self.read(cmd, None)?;
        Ok(())
    }

    /// Puts `files` back as HEAD has them, and removes those the upgrade
    /// created, so the checkout is left as it was before the upgrade.
    fn restore(&self, files: &[PathBuf], before: &BTreeMap<PathBuf, bool>) -> Result<()> {
        let tracked = self.git(&["ls-files", "-z"])?;
        let tracked = tracked
            .split('\0')
            .map(PathBuf::from)
            .collect::<HashSet<_>>();
        let (tracked, untracked): (Vec<_>, Vec<_>) =
            files.iter().partition(|file| tracked.contains(*file));
        if !tracked.is_empty() {
            let mut cmd = self.cmd();
            cmd.args(["checkout", "HEAD", "--"]).args(&tracked);
            self.read(cmd, None)?;
        }
        for file in untracked.into_iter().filter(|f| !before.contains_key(*f)) {
            let path = self.root.join(file);
            if let Err(err) = std::fs::remove_file(&path) {
                warn!("could not remove {}: {err}", display_path(&path));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(remote: &str) -> GithubRepo {
        GithubRepo::from_remote_url(remote).unwrap()
    }

    #[test]
    fn reads_github_remote_urls() {
        for remote in [
            "https://github.com/jdx/mise.git",
            "https://github.com/jdx/mise",
            "https://x-access-token:secret@github.com/jdx/mise.git",
            "git@github.com:jdx/mise.git",
            "ssh://git@github.com/jdx/mise.git",
            "ssh://git@github.com:22/jdx/mise",
        ] {
            let repo = repo(remote);
            assert_eq!(repo.host, "github.com", "{remote}");
            assert_eq!((repo.owner.as_str(), repo.name.as_str()), ("jdx", "mise"));
            assert_eq!(repo.api_url, "https://api.github.com", "{remote}");
        }
    }

    #[test]
    fn reads_enterprise_remote_urls() {
        assert_eq!(
            repo("https://git.example.com/team/app.git").api_url,
            "https://git.example.com/api/v3"
        );
        assert_eq!(
            repo("git@git.example.com:team/app.git").api_url,
            "https://git.example.com/api/v3"
        );
        assert_eq!(
            repo("https://acme.ghe.com/team/app").api_url,
            "https://api.acme.ghe.com"
        );
        assert_eq!(
            repo("http://127.0.0.1:8080/team/app.git").api_url,
            "http://127.0.0.1:8080/api/v3"
        );
    }

    #[test]
    fn rejects_remotes_that_name_no_repository() {
        for remote in [
            "/srv/git/app.git",
            "https://github.com/jdx",
            "https://github.com/a/b/c",
        ] {
            assert!(GithubRepo::from_remote_url(remote).is_err(), "{remote}");
        }
    }

    fn change(name: &str, from: &[&str], to: &[&str]) -> ToolChange {
        ToolChange {
            name: name.to_string(),
            from: from.iter().map(|s| s.to_string()).collect(),
            to: to.iter().map(|s| s.to_string()).collect(),
            release_urls: vec![None; to.len()],
        }
    }

    #[test]
    fn titles_name_one_tool_or_count_several() {
        assert_eq!(
            default_title(&[change("node", &["20.1.0"], &["22.3.0"])]),
            "Upgrade node to 22.3.0"
        );
        assert_eq!(
            default_title(&[
                change("node", &["20.1.0"], &["22.3.0"]),
                change("python", &["3.12.0"], &["3.13.1"]),
            ]),
            "Upgrade 2 tools (node, python)"
        );
    }

    #[test]
    fn body_lists_versions_release_notes_advisories_and_files() {
        let mut node = change("node", &["20.1.0"], &["22.3.0"]);
        node.release_urls = vec![Some("https://example.com/v22.3.0".into())];
        let body = pr_body(
            &[node, change("a|b", &[], &["1.0.0"])],
            &[FixedAdvisory {
                id: "GHSA-1".into(),
                tool: "node".into(),
                version: "20.1.0".into(),
                summary: "bad".into(),
                url: "https://osv.dev/GHSA-1".into(),
            }],
            &[PathBuf::from("mise.toml"), PathBuf::from("mise.lock")],
        );
        assert!(
            body.contains("| node | 20.1.0 | 22.3.0 | [22.3.0](https://example.com/v22.3.0) |")
        );
        assert!(body.contains("| a\\|b | - | 1.0.0 |  |"));
        assert!(body.contains("- [GHSA-1](https://osv.dev/GHSA-1) in node@20.1.0: bad"));
        assert!(body.contains("- `mise.lock`"));
        assert!(body.ends_with(&format!("{BODY_MARKER}\n")));
    }

    #[test]
    fn commit_message_lists_each_tool() {
        assert_eq!(
            commit_message(
                "Upgrade node to 22.3.0",
                &[change("node", &["20.1.0"], &["22.3.0"])]
            ),
            "Upgrade node to 22.3.0\n\n- node: 20.1.0 -> 22.3.0\n"
        );
    }
}
