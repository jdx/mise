//! A project on gitlab.com or a self-managed GitLab server.

use std::process::Command;
use std::sync::LazyLock;
use std::time::Duration;

use async_trait::async_trait;
use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail, err};
use regex::Regex;
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::api::Api;
use super::forge::{
    Address, Comment, Forge, Identity, PullBranches, PullCommit, PullEdit, PullRequest, User,
    is_mise_body, missing_identity,
};
use super::{REMOTE, Target, notes, sign_in};

/// Where the documentation says how to set this up.
const DOCS: &str = "https://mise.jdx.dev/dev-tools/upgrade-prs.html#gitlab";

/// The user name of the token that GitLab gives a CI job.
const JOB_TOKEN_USER: &str = "gitlab-ci-token";

/// The role from which on someone can push to the project: Developer.
const DEVELOPER: u64 = 30;

/// How many items a page of a list has at most.
const PAGE: usize = 100;

/// The environment variables that can hold a GitLab token. mise reads the
/// first three.
pub(super) const TOKEN_VARS: &[&str] = &[
    "GITLAB_TOKEN",
    "MISE_GITLAB_TOKEN",
    "MISE_GITLAB_ENTERPRISE_TOKEN",
    "GITLAB_ACCESS_TOKEN",
];

/// Fails when the environment should name the GitLab server and does not.
pub(super) fn check_env_server() -> Result<()> {
    if let Some((name, value)) = crate::gitlab::misnamed_env_server() {
        bail!("{name} is `{value}`, which is not a host or an http(s) URL; see {DOCS}");
    }
    Ok(())
}

/// A GitLab project, as named by a git remote URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GitlabRepo {
    address: Address,
}

/// A user as GitLab's API has them.
#[derive(Debug, Deserialize)]
struct ApiUser {
    id: u64,
    username: String,
    #[serde(default)]
    name: String,
    /// Only the token's own user has one.
    #[serde(default)]
    commit_email: Option<String>,
}

impl From<ApiUser> for User {
    fn from(user: ApiUser) -> Self {
        Self {
            login: user.username,
            kind: String::new(),
            id: Some(user.id),
        }
    }
}

/// A merge request as GitLab's API has it.
#[derive(Debug, Deserialize)]
struct MergeRequest {
    iid: u64,
    #[serde(default)]
    author: Option<ApiUser>,
    web_url: String,
    #[serde(default)]
    description: Option<String>,
    state: String,
    source_branch: String,
    target_branch: String,
    /// None once a fork is deleted.
    #[serde(default)]
    source_project_id: Option<u64>,
    target_project_id: u64,
    /// The commit it is at, which follows a push after a while.
    #[serde(default)]
    sha: Option<String>,
    /// Whether auto-merge is on. Newer versions of GitLab wait for more than
    /// the pipeline and kept the name.
    #[serde(default)]
    merge_when_pipeline_succeeds: bool,
    #[serde(default)]
    merge_status: String,
    #[serde(default)]
    has_conflicts: bool,
}

impl MergeRequest {
    /// Whether it comes from a branch of the project it is in.
    fn same_project(&self) -> bool {
        self.source_project_id == Some(self.target_project_id)
    }
}

impl From<MergeRequest> for PullRequest {
    fn from(request: MergeRequest) -> Self {
        Self {
            number: request.iid,
            user: request.author.map(Into::into),
            html_url: request.web_url,
            body: request.description,
            id: None,
            merges_automatically: request.merge_when_pipeline_succeeds,
        }
    }
}

impl From<MergeRequest> for PullBranches {
    fn from(request: MergeRequest) -> Self {
        Self {
            // Not a merged one, or a `locked` one, which is being merged.
            open: request.state == "opened",
            same_repository: request.same_project(),
            body: request.description.unwrap_or_default(),
            user: request.author.map(Into::into),
            branch: request.source_branch,
            base: request.target_branch,
        }
    }
}

/// A note, which is what GitLab calls a comment.
#[derive(Debug, Deserialize)]
struct Note {
    id: u64,
    body: Option<String>,
    author: Option<ApiUser>,
    updated_at: Option<String>,
    /// GitLab's own, such as for a push.
    #[serde(default)]
    system: bool,
}

impl From<Note> for Comment {
    fn from(note: Note) -> Self {
        Self {
            id: note.id,
            body: note.body,
            user: note.author.map(Into::into),
            association: String::new(),
            updated_at: note.updated_at,
        }
    }
}

#[derive(Debug, Deserialize)]
struct Issue {
    iid: u64,
    description: Option<String>,
    author: Option<ApiUser>,
}

#[derive(Debug, Deserialize)]
struct Commit {
    id: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    author_email: String,
}

/// What came of asking GitLab to merge once the pipeline passes.
enum AutoMerge {
    On,
    /// It had passed already, so GitLab merged at once.
    Merged,
}

impl GitlabRepo {
    /// Reads the forms of URL that [`Address::parse`] does. A project can be in
    /// groups within groups.
    pub(super) fn from_remote_url(remote: &str) -> Result<Self> {
        Self::read(remote, crate::gitlab::env_server().as_ref())
    }

    /// `known` is the server the environment names. An ssh remote does not say
    /// where the web server of its host is, and that may.
    fn read(remote: &str, known: Option<&url::Url>) -> Result<Self> {
        let address = Address::parse(remote).filter(|address| {
            let names = address.path.split('/').collect_vec();
            names.len() >= 2 && names.iter().all(|n| !matches!(*n, "" | "." | ".."))
        });
        let Some(mut address) = address else {
            // The URL can carry a token, which must not reach a log.
            let shown = mise_util::redactions::redact_url_userinfo_in_arg(remote);
            bail!("cannot read a GitLab project from the {REMOTE} remote URL {shown}");
        };
        address.learn_server(known);
        Ok(Self { address })
    }

    fn server(&self) -> Result<url::Url> {
        Ok(url::Url::parse(&self.address.server)?)
    }

    fn token(&self) -> Option<String> {
        let server = self.server().ok()?;
        let (token, _) = crate::gitlab::resolve_token_to_write(&server)?;
        Some(token)
    }

    /// The API's address of `path` in this project, or of the project itself.
    fn url(&self, path: &str) -> Result<url::Url> {
        let project = urlencoding::encode(&self.address.path);
        let slash = if path.is_empty() { "" } else { "/" };
        self.api(&format!("projects/{project}{slash}{path}"))
    }

    fn api(&self, path: &str) -> Result<url::Url> {
        let base = &self.address.server;
        Ok(url::Url::parse(&format!(
            "{base}{}/{path}",
            crate::gitlab::API_PATH
        ))?)
    }

    fn api_client(&self) -> Result<Api<'static>> {
        let token = self.token();
        let token =
            token.ok_or_else(|| err!("there is no GitLab token for {}", self.address.server))?;
        Ok(Api {
            service: "GitLab",
            token,
        })
    }

    async fn send(
        &self,
        method: Method,
        url: url::Url,
        body: Option<Value>,
    ) -> Result<(StatusCode, String)> {
        self.api_client()?.send(method, url, body).await
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        url: url::Url,
        body: Option<Value>,
    ) -> Result<T> {
        self.api_client()?.request(method, url, body).await
    }

    /// Page `page` of the list at `path`, and whether there can be more.
    async fn list_page<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        page: usize,
    ) -> Result<(Vec<T>, bool)> {
        let mut url = self.url(path)?;
        url.query_pairs_mut()
            .extend_pairs(query)
            .append_pair("per_page", &PAGE.to_string())
            .append_pair("page", &page.to_string());
        let items: Vec<T> = self.request(Method::GET, url, None).await?;
        let more = items.len() >= PAGE;
        Ok((items, more))
    }

    async fn all<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<Vec<T>> {
        let mut found = vec![];
        for page in 1.. {
            let (items, more) = self.list_page(path, query, page).await?;
            found.extend(items);
            if !more {
                break;
            }
        }
        Ok(found)
    }

    async fn merge_request(&self, number: u64) -> Result<MergeRequest> {
        let url = self.url(&format!("merge_requests/{number}"))?;
        self.request(Method::GET, url, None).await
    }

    /// The open merge requests from `branch` of this project.
    async fn open_from(&self, branch: &str) -> Result<Vec<MergeRequest>> {
        let query = [("state", "opened"), ("source_branch", branch)];
        let mut open: Vec<MergeRequest> = self.all("merge_requests", &query).await?;
        // A fork can have a branch of the same name.
        open.retain(|request| request.source_branch == branch && request.same_project());
        Ok(open)
    }

    async fn this_user(&self) -> Result<ApiUser> {
        let url = self.api("user")?;
        self.request(Method::GET, url, None).await
    }

    /// Whether `user` can push to the project, by a role in it or in a group
    /// that gives them one.
    async fn is_member(&self, user: Option<&User>) -> Result<bool> {
        #[derive(Deserialize)]
        struct Member {
            access_level: u64,
        }
        let Some(id) = user.and_then(|user| user.id) else {
            return Ok(false);
        };
        let url = self.url(&format!("members/all/{id}"))?;
        let (status, text) = self.send(Method::GET, url.clone(), None).await?;
        if status == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if !status.is_success() {
            bail!("GitLab answered {status} to GET {url}: {text}");
        }
        let member: Member = serde_json::from_str(&text)?;
        Ok(member.access_level >= DEVELOPER)
    }

    /// Has GitLab merge merge request `number` once the pipeline of `head`
    /// passes.
    async fn merge_after_pipeline(&self, number: u64, head: &str) -> Result<AutoMerge> {
        #[derive(Deserialize)]
        struct Project {
            only_allow_merge_if_pipeline_succeeds: Option<bool>,
            #[serde(default)]
            allow_merge_on_skipped_pipeline: Option<bool>,
        }
        let project: Project = self.request(Method::GET, self.url("")?, None).await?;
        // Without it GitLab merges a merge request that has no pipeline yet at
        // once, as one just pushed to has none.
        if project.only_allow_merge_if_pipeline_succeeds != Some(true) {
            bail!(
                "the project does not require a pipeline to succeed before a merge, so GitLab could merge it untested (Settings, Merge requests, Merge checks, Pipelines must succeed)"
            );
        }
        if project.allow_merge_on_skipped_pipeline == Some(true) {
            bail!(
                "the project takes a skipped pipeline for a successful one, so GitLab could merge it untested (Settings, Merge requests, Merge checks, Skipped pipelines are considered successful)"
            );
        }
        // GitLab reads a push in the background: until then the merge request
        // is at the commit before, and has no pipeline for this one.
        let mut refused = String::new();
        for wait in [0, 1, 2, 4, 8, 16] {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            let request = self.merge_request(number).await?;
            if request.sha.as_deref() != Some(head) {
                refused = format!("GitLab does not have it at {head}");
                continue;
            }
            // What an earlier run turned on goes off when GitLab gets to the
            // push, which can be after this.
            if request.merge_when_pipeline_succeeds {
                self.cancel_auto_merge(number).await?;
            }
            let url = self.url(&format!("merge_requests/{number}/merge"))?;
            // Older versions of GitLab know only the longer name.
            let wanted = json!({
                "auto_merge": true,
                "merge_when_pipeline_succeeds": true,
                "sha": head,
            });
            let (status, text) = self.send(Method::PUT, url, Some(wanted)).await?;
            match status {
                _ if status.is_success() => {
                    let request: MergeRequest = serde_json::from_str(&text)?;
                    if request.state == "merged" {
                        return Ok(AutoMerge::Merged);
                    }
                    if request.merge_when_pipeline_succeeds {
                        return Ok(AutoMerge::On);
                    }
                    refused = "GitLab did not turn it on".to_string();
                }
                // It can't be merged yet, or GitLab is still looking.
                StatusCode::METHOD_NOT_ALLOWED
                | StatusCode::NOT_ACCEPTABLE
                | StatusCode::CONFLICT
                | StatusCode::UNPROCESSABLE_ENTITY => {
                    refused = format!("GitLab answered {status}: {text}");
                }
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => bail!(
                    "the token's user may not merge into {} (GitLab answered {status}: {text})",
                    request.target_branch
                ),
                _ => bail!("GitLab answered {status}: {text}"),
            }
        }
        bail!(refused)
    }

    async fn cancel_auto_merge(&self, number: u64) -> Result<()> {
        let path = format!("merge_requests/{number}/cancel_merge_when_pipeline_succeeds");
        let (status, text) = self.send(Method::POST, self.url(&path)?, None).await?;
        // GitLab answers alike when there was nothing to cancel, so ask.
        if self
            .merge_request(number)
            .await?
            .merge_when_pipeline_succeeds
        {
            bail!("GitLab answered {status}: {text}");
        }
        Ok(())
    }
}

#[async_trait(?Send)]
impl Forge for GitlabRepo {
    fn host(&self) -> &str {
        &self.address.host
    }

    fn path(&self) -> String {
        self.address.path.clone()
    }

    fn page(&self) -> String {
        format!("{}/{}", self.address.server, self.address.path)
    }

    fn reference(&self, number: u64) -> String {
        format!("!{number}")
    }

    fn label(&self, number: u64) -> String {
        format!("merge request !{number}")
    }

    fn harmless(&self, text: &str) -> String {
        let text = without_quick_actions(text);
        match text.starts_with(notes::MARKER) {
            true => without_references(&text),
            false => text,
        }
    }

    fn rebase_setup(&self) -> &'static str {
        "needs a pipeline that [runs `--pr-rebase`](https://mise.jdx.dev/dev-tools/upgrade-prs.html#gitlab-rebase-box)"
    }

    fn token_vars(&self) -> &'static [&'static str] {
        TOKEN_VARS
    }

    /// The token's user, whose commits GitLab then shows as theirs.
    async fn ci_identity(&self) -> Result<Identity> {
        if std::env::var_os("GITLAB_CI").is_none() {
            return Ok(vec![]);
        }
        let user = self.this_user().await?;
        let email = user.commit_email.filter(|email| !email.is_empty());
        let email = email.unwrap_or_else(|| {
            let (id, name, host) = (user.id, &user.username, &self.address.host);
            format!("{id}-{name}@users.noreply.{host}")
        });
        let name = match user.name.is_empty() {
            true => user.username,
            false => user.name,
        };
        Ok(missing_identity(&name, &email))
    }

    fn is_at(&self, remote: &str) -> bool {
        Self::from_remote_url(remote)
            .is_ok_and(|other| self.address.same_repository(&other.address))
    }

    fn check_token(&self, what: &str) -> Result<()> {
        // Git would sign in as the job, which may not push, and never ask for
        // another token.
        if self.address.user.as_deref() == Some(JOB_TOKEN_USER) {
            bail!(
                "the {REMOTE} remote signs in with the token of the CI job, which {what} cannot use; run `git remote set-url {REMOTE} \"$CI_PROJECT_URL.git\"` first, see {DOCS}"
            );
        }
        check_env_server()?;
        if self.token().is_some() {
            return Ok(());
        }
        let server = self.server()?;
        if crate::gitlab::is_in_the_clear(&server) {
            bail!(
                "{0} has no https, so anyone on the way could read a token that {what} sends there; use an https remote, or set GITLAB_HOST={0} to do it anyway, see {DOCS}",
                self.address.server
            );
        }
        let set = self
            .token_vars()
            .iter()
            .take(3)
            .find(|name| std::env::var(name).is_ok_and(|token| !token.trim().is_empty()));
        match set {
            Some(name) if !crate::gitlab::env_tokens_are_for(&server) => bail!(
                "{what} needs a GitLab token for {0}, and nothing says that {name} is for that server; set GITLAB_HOST={0} if it is, see {DOCS}",
                self.address.server
            ),
            _ if server.port().is_some() => bail!(
                "{what} needs a GitLab token for {}, stored for its host and port; see {DOCS}",
                self.address.server
            ),
            _ => bail!(
                "{what} needs a GitLab token for {}; see {DOCS}",
                self.address.server
            ),
        }
    }

    fn authenticate(&self, cmd: &mut Command, reset: bool) {
        // An ssh remote signs in with a key.
        if !self.address.web {
            return;
        }
        if reset {
            cmd.args(["-c", "credential.helper="]);
        }
        if let Some(token) = self.token() {
            sign_in(cmd, &self.address.server, &token);
        }
    }

    /// The id of the GitLab CI job this is, if it is one of this project's.
    fn ci_run(&self) -> Option<u64> {
        let var = |name| std::env::var(name).ok();
        let server = url::Url::parse(&var("CI_SERVER_URL")?).ok()?;
        let ours = var("CI_PROJECT_PATH")?.eq_ignore_ascii_case(&self.address.path)
            && server.host_str() == Some(self.address.host.as_str());
        var("CI_JOB_ID")?.parse().ok().filter(|_| ours)
    }

    fn ci_runs_page(&self) -> String {
        format!("{}/-/jobs", self.page())
    }

    async fn enable_auto_merge(&self, pull: &PullRequest, head: &str) {
        let label = self.label(pull.number);
        match self.merge_after_pipeline(pull.number, head).await {
            Ok(AutoMerge::On) => info!("{label} merges once its pipeline succeeds"),
            Ok(AutoMerge::Merged) => info!("merged {label}: its pipeline had succeeded"),
            Err(err) => warn!("could not turn on auto-merge for {label}: {err:#}"),
        }
    }

    async fn disable_auto_merge(&self, pull: &PullRequest) -> Result<()> {
        if !pull.merges_automatically {
            return Ok(());
        }
        let label = self.label(pull.number);
        self.cancel_auto_merge(pull.number)
            .await
            .wrap_err_with(|| format!("turning off auto-merge for {label}"))?;
        info!("turned off auto-merge for {label}");
        Ok(())
    }

    async fn pull(&self, number: u64) -> Result<PullRequest> {
        Ok(self.merge_request(number).await?.into())
    }

    async fn pull_branches(&self, number: u64) -> Result<PullBranches> {
        Ok(self.merge_request(number).await?.into())
    }

    async fn open_new_pull(
        &self,
        Target { branch, base }: &Target,
        title: &str,
        body: &str,
    ) -> Result<PullRequest> {
        let request = json!({
            "title": title,
            "description": self.harmless(body),
            "source_branch": branch,
            "target_branch": base,
        });
        let request: MergeRequest = self
            .request(Method::POST, self.url("merge_requests")?, Some(request))
            .await?;
        Ok(request.into())
    }

    async fn edit_pull(&self, number: u64, edit: PullEdit<'_>) -> Result<PullRequest> {
        let url = self.url(&format!("merge_requests/{number}"))?;
        let mut change = json!({});
        if let Some(title) = edit.title {
            change["title"] = title.into();
        }
        if let Some(body) = edit.body {
            change["description"] = self.harmless(body).into();
        }
        if let Some(open) = edit.open {
            change["state_event"] = if open { "reopen" } else { "close" }.into();
        }
        let request: MergeRequest = self.request(Method::PUT, url, Some(change)).await?;
        Ok(request.into())
    }

    async fn add_label(&self, number: u64, label: &str) {
        let added = async {
            let url = self.url(&format!("merge_requests/{number}"))?;
            let change = json!({ "add_labels": label });
            self.request::<Value>(Method::PUT, url, Some(change)).await
        };
        if let Err(err) = added.await {
            warn!("could not label {} {label}: {err:#}", self.label(number));
        }
    }

    async fn open_pull(&self, branch: &str, base: &str) -> Result<Option<PullRequest>> {
        let open = self.open_from(branch).await?;
        let ours = open.into_iter().find(|r| r.target_branch == base);
        Ok(ours.map(Into::into))
    }

    async fn other_base(&self, branch: &str, base: &str) -> Result<Option<String>> {
        let open = self.open_from(branch).await?;
        let mut bases = open.into_iter().map(|request| request.target_branch);
        Ok(bases.find(|other| other != base))
    }

    async fn open_mise_pulls(&self, base: &str) -> Result<Vec<(u64, String)>> {
        let query = [("state", "opened"), ("target_branch", base)];
        let open: Vec<MergeRequest> = self.all("merge_requests", &query).await?;
        Ok(open
            .into_iter()
            .filter(|r| r.same_project() && r.description.as_deref().is_some_and(is_mise_body))
            .map(|r| (r.iid, r.source_branch))
            .collect())
    }

    async fn closed_pulls(
        &self,
        branch: &str,
        base: &str,
        page: usize,
    ) -> Result<(Vec<PullRequest>, bool)> {
        // A merged one has a state of its own.
        let query = [
            ("state", "closed"),
            ("source_branch", branch),
            ("target_branch", base),
            ("order_by", "created_at"),
            ("sort", "desc"),
        ];
        let (mut closed, more): (Vec<MergeRequest>, _) =
            self.list_page("merge_requests", &query, page).await?;
        closed.retain(|request| request.state == "closed" && request.same_project());
        Ok((closed.into_iter().map(Into::into).collect(), more))
    }

    async fn pull_commits(&self, number: u64) -> Result<Option<Vec<PullCommit>>> {
        let path = format!("merge_requests/{number}/commits");
        let (commits, more): (Vec<Commit>, _) = self.list_page(&path, &[], 1).await?;
        Ok((!more).then(|| {
            commits
                .into_iter()
                .map(|commit| PullCommit {
                    sha: commit.id,
                    message: commit.message,
                    author: commit.author_email,
                    // GitLab says neither here.
                    tree: None,
                    parents: 0,
                })
                .collect()
        }))
    }

    /// Counted on the branch: the merge request itself follows a push after a
    /// while.
    async fn commit_count(&self, number: u64, head: &str) -> Result<u64> {
        #[derive(Deserialize)]
        struct Comparison {
            commits: Vec<serde::de::IgnoredAny>,
        }
        let request = self.merge_request(number).await?;
        // Of the commit it is to merge, as the branch can move meanwhile.
        let mut url = self.url("repository/compare")?;
        url.query_pairs_mut()
            .append_pair("from", &request.target_branch)
            .append_pair("to", head);
        let comparison: Comparison = self.request(Method::GET, url, None).await?;
        Ok(comparison.commits.len() as u64)
    }

    /// Where the branch is, for the same reason.
    async fn head(&self, number: u64) -> Result<String> {
        #[derive(Deserialize)]
        struct Branch {
            commit: Commit,
        }
        let request = self.merge_request(number).await?;
        let name = urlencoding::encode(&request.source_branch).into_owned();
        let url = self.url(&format!("repository/branches/{name}"))?;
        let branch: Branch = self.request(Method::GET, url, None).await?;
        Ok(branch.commit.id)
    }

    /// GitLab works that out when it is asked, in the background.
    async fn has_conflicts(&self, number: u64) -> Result<bool> {
        for wait in [1, 2, 4, 8, 16, 0] {
            let request = self.merge_request(number).await?;
            match request.merge_status.as_str() {
                "can_be_merged" => return Ok(false),
                "cannot_be_merged" => return Ok(request.has_conflicts),
                _ => tokio::time::sleep(Duration::from_secs(wait)).await,
            }
        }
        warn!(
            "GitLab has not worked out whether {} has merge conflicts",
            self.label(number)
        );
        Ok(false)
    }

    /// GitLab has no token that may push everything but its CI configuration,
    /// which is what this is asked for.
    async fn changes_workflows(&self, _number: u64) -> Result<bool> {
        Ok(false)
    }

    async fn contains(&self, base: &str, commit: &str) -> Result<bool> {
        let mut url = self.url("repository/merge_base")?;
        url.query_pairs_mut()
            .append_pair("refs[]", commit)
            .append_pair("refs[]", base);
        let common: Commit = self.request(Method::GET, url, None).await?;
        Ok(common.id == commit)
    }

    async fn comments(&self, number: u64) -> Result<Vec<Comment>> {
        let path = format!("merge_requests/{number}/notes");
        let query = [("order_by", "created_at"), ("sort", "asc")];
        let notes: Vec<Note> = self.all(&path, &query).await?;
        Ok(notes
            .into_iter()
            .filter(|note| !note.system)
            .map(Into::into)
            .collect())
    }

    async fn read_comment(&self, number: u64, id: u64) -> Result<Comment> {
        let url = self.url(&format!("merge_requests/{number}/notes/{id}"))?;
        let note: Note = self.request(Method::GET, url, None).await?;
        Ok(note.into())
    }

    async fn edit_comment(&self, number: u64, id: u64, body: &str) -> Result<()> {
        let url = self.url(&format!("merge_requests/{number}/notes/{id}"))?;
        let body = json!({ "body": self.harmless(body) });
        let _: Value = self.request(Method::PUT, url, Some(body)).await?;
        Ok(())
    }

    async fn comment(&self, number: u64, body: &str) -> Result<()> {
        let url = self.url(&format!("merge_requests/{number}/notes"))?;
        let body = json!({ "body": self.harmless(body) });
        let _: Value = self.request(Method::POST, url, Some(body)).await?;
        Ok(())
    }

    async fn is_trusted(&self, comment: &Comment) -> Result<bool> {
        self.is_member(comment.user.as_ref()).await
    }

    async fn comments_as(&self, user: Option<&User>) -> Result<bool> {
        let own = self.this_user().await?;
        Ok(user.is_some_and(|user| user.id == Some(own.id)))
    }

    async fn dashboard(&self, marker: &str) -> Result<Option<(u64, String)>> {
        let query = [
            ("state", "opened"),
            ("order_by", "created_at"),
            ("sort", "desc"),
        ];
        for page in 1.. {
            let (issues, more): (Vec<Issue>, _) = self.list_page("issues", &query, page).await?;
            for issue in issues {
                let text = issue.description.unwrap_or_default();
                if !text.starts_with(marker) {
                    continue;
                }
                let author = issue.author.map(User::from);
                if self.is_member(author.as_ref()).await? {
                    return Ok(Some((issue.iid, text)));
                }
            }
            if !more {
                break;
            }
        }
        Ok(None)
    }

    async fn open_issue(&self, title: &str, body: &str) -> Result<()> {
        let body = json!({ "title": title, "description": self.harmless(body) });
        let url = self.url("issues")?;
        let _: Value = self.request(Method::POST, url, Some(body)).await?;
        Ok(())
    }

    async fn edit_issue(&self, number: u64, body: &str) -> Result<()> {
        let url = self.url(&format!("issues/{number}"))?;
        let body = json!({ "description": self.harmless(body) });
        let _: Value = self.request(Method::PUT, url, Some(body)).await?;
        Ok(())
    }
}

/// `text` without a line that begins with `/`. GitLab runs such a line of a
/// description or a comment as a command, like `/merge`, with the rights of
/// whoever writes it.
fn without_quick_actions(text: &str) -> String {
    static COMMAND: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^([^\S\n]*)/").unwrap());
    COMMAND.replace_all(text, "$1&#47;").into_owned()
}

/// `html`, the release notes mise wrote, without what GitLab reads as a
/// reference besides what GitHub does: `!1` is a merge request, `&1` an epic,
/// `~bug` a label, `%"1.0"` a milestone, `$1` a snippet, `GL-1` an issue and
/// `[issue:1]` one too. Each would show up on the page of what it names.
fn without_references(html: &str) -> String {
    static PARTS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<!--.*?-->|<code>.*?</code>|<[^>]*>|(?:&amp;|[!~%$])(?:&quot;|[\p{L}\p{N}_])|\bGL-[0-9]|\[[a-z_]+:[^\s\]&]")
            .unwrap()
    });
    let parts = PARTS.replace_all(html, |found: &regex::Captures| {
        let part = &found[0];
        if part.starts_with('<') {
            return part.to_string();
        }
        // After the sign, before what it names.
        let at = match part.starts_with("&amp;") {
            true => "&amp;".len(),
            false => part.find(['-', ':']).map_or(1, |at| at + 1),
        };
        format!("{}&#8203;{}", &part[..at], &part[at..])
    });
    parts.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(remote: &str) -> GitlabRepo {
        GitlabRepo::read(remote, None).unwrap()
    }

    #[test]
    fn only_an_opened_merge_request_can_be_closed() {
        for (state, open) in [
            ("opened", true),
            ("closed", false),
            ("merged", false),
            ("locked", false),
        ] {
            let request: MergeRequest = serde_json::from_value(serde_json::json!({
                "iid": 1,
                "web_url": "https://gitlab.com/g/p/-/merge_requests/1",
                "state": state,
                "source_branch": "mise/upgrade-tools",
                "target_branch": "main",
                "source_project_id": 1,
                "target_project_id": 1,
            }))
            .unwrap();
            assert_eq!(PullBranches::from(request).open, open, "{state}");
        }
    }

    #[test]
    fn reads_gitlab_remote_urls() {
        for (remote, server, path) in [
            ("https://gitlab.com/g/p.git", "https://gitlab.com", "g/p"),
            ("git@gitlab.com:g/s/p.git", "https://gitlab.com", "g/s/p"),
            (
                "ssh://git@altssh.gitlab.com:443/g/p.git",
                "https://gitlab.com",
                "g/p",
            ),
            (
                "https://u:secret@git.example.com:8443/g/s/t/p",
                "https://git.example.com:8443",
                "g/s/t/p",
            ),
        ] {
            let repo = repo(remote);
            assert_eq!(repo.address.server, server, "{remote}");
            assert_eq!(repo.path(), path, "{remote}");
        }
        assert_eq!(
            repo("https://gitlab.com/g/s/p")
                .url("issues")
                .unwrap()
                .path(),
            "/api/v4/projects/g%2Fs%2Fp/issues"
        );
    }

    #[test]
    fn an_ssh_remote_takes_the_web_server_the_environment_names() {
        let known = url::Url::parse("http://git.example.com:8080/").unwrap();
        let read = |remote| GitlabRepo::read(remote, Some(&known)).unwrap();
        let ours = read("ssh://git@git.example.com:2222/g/p.git");
        assert_eq!(ours.address.server, "http://git.example.com:8080");
        for other in ["git@other.example.com:g/p", "https://git.example.com/g/p"] {
            assert_ne!(read(other).address.server, ours.address.server, "{other}");
        }
    }

    #[test]
    fn rejects_remotes_that_name_no_project() {
        for remote in [
            "https://gitlab.com/g",
            "https://u:secret@gitlab.com/g//p",
            "https://gitlab.com/g/../p",
            "/srv/git/p.git",
        ] {
            let err = GitlabRepo::read(remote, None).unwrap_err().to_string();
            assert!(!err.contains("secret"), "{err}");
        }
    }

    #[test]
    fn no_line_is_a_command() {
        let text = "/merge\r\nsee a/b\n  /close\n\n/ \nend";
        let harmless = "&#47;merge\r\nsee a/b\n  &#47;close\n\n&#47; \nend";
        assert_eq!(without_quick_actions(text), harmless);
        assert_eq!(without_quick_actions(harmless), harmless);
    }

    #[test]
    fn notes_reference_nothing() {
        for (html, expected) in [
            ("<p>g/p!12</p>", "<p>g/p!&#8203;12</p>"),
            ("A&amp;1 R&amp;D", "A&amp;&#8203;1 R&amp;&#8203;D"),
            (
                "~bug ~&quot;a b&quot;",
                "~&#8203;bug ~&#8203;&quot;a b&quot;",
            ),
            ("GL-1 gl-2", "GL-&#8203;1 gl-&#8203;2"),
            ("[issue:1]", "[issue:&#8203;1]"),
            ("50% $5!", "50% $&#8203;5!"),
            (
                "<a href=\"https://e.com/%20a?b&amp;c\">x</a>",
                "<a href=\"https://e.com/%20a?b&amp;c\">x</a>",
            ),
            ("<code>!1</code>", "<code>!1</code>"),
            (
                "<!-- mise {\"a\":\"!1\"} -->",
                "<!-- mise {\"a\":\"!1\"} -->",
            ),
        ] {
            assert_eq!(without_references(html), expected);
            assert_eq!(without_references(expected), expected);
        }
    }
}
