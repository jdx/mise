//! A repository on a Forgejo or Gitea server, such as Codeberg.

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
use super::{REMOTE, Target, sign_in};

/// Where the documentation says how to set this up.
const DOCS: &str = "https://mise.jdx.dev/dev-tools/upgrade-prs.html#forgejo";

const API_PATH: &str = "/api/v1";

/// How many items to ask for a page of a list. A server can have a lower
/// limit, so only an empty page is the last.
const PAGE: usize = 50;

/// Fails in a job of Forgejo or Gitea Actions where `GITHUB_TOKEN` is the job's
/// own token, as runners set it: mise reads tools, shared groups and release
/// notes from GitHub, which must not get it.
pub(super) fn check_job_token() -> Result<()> {
    if crate::forgejo::in_actions()
        && let Some((token, source)) = crate::github::resolve_token("github.com")
        && source == crate::github::TokenSource::EnvVar("GITHUB_TOKEN")
        && !is_github_token(&token)
    {
        let server = crate::forgejo::actions_server().map_or("this server".into(), |url| {
            url.origin().ascii_serialization()
        });
        bail!(
            "GITHUB_TOKEN holds this job's token for {server}, not a GitHub one, and mise would send it to github.com; run `unset GITHUB_TOKEN` before mise, and set MISE_GITHUB_TOKEN if you have a GitHub token, see {DOCS}"
        );
    }
    Ok(())
}

/// Fails when the environment should name the server and does not.
pub(super) fn check_env_server() -> Result<()> {
    if let Some((name, value)) = crate::forgejo::misnamed_env_server() {
        bail!("{name} is `{value}`, which is not a host or an http(s) URL; see {DOCS}");
    }
    Ok(())
}

/// The environment variables that can hold a token for these servers. mise reads
/// the first three.
pub(super) const TOKEN_VARS: &[&str] = &[
    "FORGEJO_TOKEN",
    "MISE_FORGEJO_TOKEN",
    "MISE_FORGEJO_ENTERPRISE_TOKEN",
    "GITEA_TOKEN",
];

/// A repository on a Forgejo or Gitea server, as named by a git remote URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ForgejoRepo {
    address: Address,
}

/// A user as the API has them.
#[derive(Debug, Deserialize)]
struct ApiUser {
    id: u64,
    login: String,
    #[serde(default)]
    full_name: String,
    #[serde(default)]
    email: String,
}

impl From<ApiUser> for User {
    fn from(user: ApiUser) -> Self {
        Self {
            login: user.login,
            kind: String::new(),
            id: Some(user.id),
        }
    }
}

/// A pull request as the API has it.
#[derive(Debug, Deserialize)]
struct ApiPull {
    number: u64,
    user: Option<ApiUser>,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    state: String,
    #[serde(default)]
    merged: bool,
    /// False while the server is still looking too.
    #[serde(default)]
    mergeable: bool,
    head: ApiBranch,
    base: ApiBranch,
}

#[derive(Debug, Deserialize)]
struct ApiBranch {
    #[serde(rename = "ref")]
    name: String,
    #[serde(default)]
    sha: String,
    /// None once a fork is deleted.
    #[serde(default)]
    repo: Option<ApiRepo>,
}

#[derive(Debug, Deserialize)]
struct ApiRepo {
    full_name: String,
}

#[derive(Debug, Deserialize)]
struct ApiComment {
    id: u64,
    body: Option<String>,
    user: Option<ApiUser>,
    updated_at: Option<String>,
}

impl From<ApiComment> for Comment {
    fn from(comment: ApiComment) -> Self {
        Self {
            id: comment.id,
            body: comment.body,
            user: comment.user.map(Into::into),
            association: String::new(),
            updated_at: comment.updated_at,
        }
    }
}

#[derive(Debug, Deserialize)]
struct Commit {
    sha: String,
    #[serde(default)]
    commit: CommitDetails,
}

#[derive(Debug, Default, Deserialize)]
struct CommitDetails {
    #[serde(default)]
    message: String,
    #[serde(default)]
    author: Option<CommitAuthor>,
}

#[derive(Debug, Deserialize)]
struct CommitAuthor {
    #[serde(default)]
    email: String,
}

impl ForgejoRepo {
    /// Reads the forms of URL that [`Address::parse`] does.
    pub(super) fn from_remote_url(remote: &str) -> Result<Self> {
        Self::read(remote, crate::forgejo::env_server().as_ref())
    }

    /// `known` is the server the environment names. An ssh remote does not say
    /// where the web server of its host is, and that may.
    fn read(remote: &str, known: Option<&url::Url>) -> Result<Self> {
        let address = Address::parse(remote).filter(|address| {
            let names = address.path.split('/').collect_vec();
            names.len() == 2 && names.iter().all(|n| !matches!(*n, "" | "." | ".."))
        });
        let Some(mut address) = address else {
            // The URL can carry a token, which must not reach a log.
            let shown = mise_util::redactions::redact_url_userinfo_in_arg(remote);
            bail!("cannot read a Forgejo repository from the {REMOTE} remote URL {shown}");
        };
        address.learn_server(known);
        Ok(Self { address })
    }

    fn server(&self) -> Result<url::Url> {
        Ok(url::Url::parse(&self.address.server)?)
    }

    fn token(&self) -> Option<String> {
        let server = self.server().ok()?;
        let (token, _) = crate::forgejo::resolve_token_to_write(&server)?;
        Some(token)
    }

    /// The API's address of `path` in this repository, or of the repository
    /// itself.
    fn url(&self, path: &str) -> Result<url::Url> {
        let slash = if path.is_empty() { "" } else { "/" };
        self.api(&format!("repos/{}{slash}{path}", self.address.path))
    }

    fn api(&self, path: &str) -> Result<url::Url> {
        let base = &self.address.server;
        Ok(url::Url::parse(&format!("{base}{API_PATH}/{path}"))?)
    }

    fn api_client(&self) -> Result<Api<'static>> {
        let token = self.token();
        let token =
            token.ok_or_else(|| err!("there is no Forgejo token for {}", self.address.server))?;
        Ok(Api {
            service: "Forgejo",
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

    /// Page `page` of the list at `path`. The one after the last is empty.
    async fn list_page<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        page: usize,
    ) -> Result<Vec<T>> {
        let mut url = self.url(path)?;
        url.query_pairs_mut()
            .extend_pairs(query)
            .append_pair("limit", &PAGE.to_string())
            .append_pair("page", &page.to_string());
        // An empty list can be null.
        let items: Option<Vec<T>> = self.request(Method::GET, url, None).await?;
        Ok(items.unwrap_or_default())
    }

    async fn all<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<Vec<T>> {
        let mut found = vec![];
        for page in 1.. {
            let items = self.list_page(path, query, page).await?;
            if items.is_empty() {
                break;
            }
            found.extend(items);
        }
        Ok(found)
    }

    async fn api_pull(&self, number: u64) -> Result<ApiPull> {
        self.request(Method::GET, self.url(&format!("pulls/{number}"))?, None)
            .await
    }

    /// Whether `pull` comes from a branch of this repository.
    fn is_own(&self, pull: &ApiPull) -> bool {
        let repo = pull.head.repo.as_ref();
        repo.is_some_and(|repo| repo.full_name.eq_ignore_ascii_case(&self.address.path))
    }

    /// The open pull requests from `branch` of this repository. The API has no
    /// filter for it.
    async fn open_from(&self, branch: &str) -> Result<Vec<ApiPull>> {
        let mut open: Vec<ApiPull> = self.all("pulls", &[("state", "open")]).await?;
        open.retain(|pull| pull.head.name == branch && self.is_own(pull));
        Ok(open)
    }

    /// `pull` with whether auto-merge is on, which the API says only among
    /// what happened to it.
    async fn complete(&self, pull: ApiPull) -> Result<PullRequest> {
        #[derive(Deserialize)]
        struct Event {
            #[serde(rename = "type", default)]
            kind: String,
        }
        let mut scheduled = false;
        // It can only have been turned on where the server had to wait, and
        // only an open one still merges.
        if pull.state == "open" {
            let path = format!("issues/{}/timeline", pull.number);
            for event in self.all::<Event>(&path, &[]).await? {
                match event.kind.as_str() {
                    "pull_scheduled_merge" => scheduled = true,
                    "pull_cancel_scheduled_merge" => scheduled = false,
                    _ => {}
                }
            }
        }
        Ok(PullRequest {
            number: pull.number,
            user: pull.user.map(Into::into),
            html_url: pull.html_url,
            body: pull.body,
            id: None,
            merges_automatically: scheduled,
        })
    }

    async fn this_user(&self) -> Result<ApiUser> {
        self.request(Method::GET, self.api("user")?, None)
            .await
            .wrap_err("reading whose token this is, which needs the scope read:user")
    }

    /// Whether `user` owns the repository or is a collaborator of it.
    async fn is_let_in(&self, user: Option<&User>) -> Result<bool> {
        let Some(user) = user else {
            return Ok(false);
        };
        let owner = self.address.path.split('/').next().unwrap_or_default();
        if user.login.eq_ignore_ascii_case(owner) || user.id == Some(self.this_user().await?.id) {
            return Ok(true);
        }
        let login = urlencoding::encode(&user.login).into_owned();
        let url = self.url(&format!("collaborators/{login}"))?;
        let (status, text) = self.send(Method::GET, url.clone(), None).await?;
        match status {
            StatusCode::NO_CONTENT => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            _ => bail!("Forgejo answered {status} to GET {url}: {text}"),
        }
    }

    /// The first of squash, merge commit and rebase that the repository
    /// allows, as on GitHub.
    async fn merge_method(&self) -> Result<&'static str> {
        #[derive(Deserialize)]
        struct Repo {
            #[serde(default)]
            allow_squash_merge: bool,
            #[serde(default)]
            allow_merge_commits: bool,
            #[serde(default)]
            allow_rebase: bool,
        }
        let repo: Repo = self.request(Method::GET, self.url("")?, None).await?;
        [
            (repo.allow_squash_merge, "squash"),
            (repo.allow_merge_commits, "merge"),
            (repo.allow_rebase, "rebase"),
        ]
        .into_iter()
        .find(|(allowed, _)| *allowed)
        .map(|(_, method)| method)
        .ok_or_else(|| err!("the repository allows no merge method mise uses"))
    }

    /// Has the server merge pull request `number` once the checks of `head`
    /// pass. Returns the merge method.
    async fn merge_after_checks(&self, number: u64, head: &str) -> Result<&'static str> {
        #[derive(Deserialize)]
        struct Branch {
            #[serde(default)]
            enable_status_check: bool,
        }
        let base = self.api_pull(number).await?.base.name;
        let name = urlencoding::encode(&base).into_owned();
        let url = self.url(&format!("branches/{name}"))?;
        let branch: Branch = self.request(Method::GET, url, None).await?;
        // Without it the server merges at once, before any check began.
        if !branch.enable_status_check {
            bail!(
                "{base} has no branch protection with status checks, so it could be merged untested (Settings, Branches, Enable status check)"
            );
        }
        let method = self.merge_method().await?;
        // One turned on for an earlier commit can still be there, and the
        // server takes no second.
        self.cancel_auto_merge(number).await?;
        let mut refused = String::new();
        for wait in [0, 1, 2, 4, 8, 16] {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            if self.api_pull(number).await?.head.sha != head {
                refused = format!("the server does not have it at {head}");
                continue;
            }
            let wanted = json!({
                "Do": method,
                "merge_when_checks_succeed": true,
                "head_commit_id": head,
            });
            let url = self.url(&format!("pulls/{number}/merge"))?;
            let (status, text) = self.send(Method::POST, url, Some(wanted)).await?;
            match status {
                _ if status.is_success() => {
                    // Forgejo does not compare `head_commit_id` when it has to
                    // wait, so a push since the look above would merge too.
                    let now = self.api_pull(number).await?;
                    if !now.merged && now.head.sha != head {
                        self.cancel_auto_merge(number).await?;
                        bail!("its branch changed meanwhile");
                    }
                    return Ok(method);
                }
                // It is still looking whether it can be merged.
                StatusCode::METHOD_NOT_ALLOWED | StatusCode::CONFLICT => {
                    refused = format!("the server answered {status}: {text}");
                }
                _ => bail!("the server answered {status}: {text}"),
            }
        }
        bail!(refused)
    }

    /// Returns whether auto-merge was on.
    async fn cancel_auto_merge(&self, number: u64) -> Result<bool> {
        let url = self.url(&format!("pulls/{number}/merge"))?;
        let (status, text) = self.send(Method::DELETE, url, None).await?;
        match status {
            StatusCode::NOT_FOUND => Ok(false),
            _ if status.is_success() => Ok(true),
            _ => bail!("the server answered {status}: {text}"),
        }
    }

    /// How many commits `head` has that `base` lacks.
    async fn ahead(&self, base: &str, head: &str) -> Result<u64> {
        #[derive(Deserialize)]
        struct Comparison {
            total_commits: u64,
        }
        let (base, head) = (urlencoding::encode(base), urlencoding::encode(head));
        let url = self.url(&format!("compare/{base}...{head}"))?;
        let comparison: Comparison = self.request(Method::GET, url, None).await?;
        Ok(comparison.total_commits)
    }
}

#[async_trait(?Send)]
impl Forge for ForgejoRepo {
    fn host(&self) -> &str {
        &self.address.host
    }

    fn path(&self) -> String {
        self.address.path.clone()
    }

    fn page(&self) -> String {
        format!("{}/{}", self.address.server, self.address.path)
    }

    fn harmless(&self, text: &str) -> String {
        match text.starts_with(super::notes::MARKER) {
            true => without_references(text),
            false => text.to_string(),
        }
    }

    fn rebase_setup(&self) -> &'static str {
        "needs a [workflow that runs `--pr-rebase`](https://mise.jdx.dev/dev-tools/upgrade-prs.html#forgejo-workflow)"
    }

    fn token_vars(&self) -> &'static [&'static str] {
        TOKEN_VARS
    }

    /// The token's user, whose commits the server then shows as theirs.
    async fn ci_identity(&self) -> Result<Identity> {
        if !crate::forgejo::in_actions() {
            return Ok(vec![]);
        }
        let user = self.this_user().await?;
        let email = match user.email.is_empty() {
            true => format!("{}@noreply.{}", user.login, self.address.host),
            false => user.email,
        };
        let name = match user.full_name.is_empty() {
            true => user.login,
            false => user.full_name,
        };
        Ok(missing_identity(&name, &email))
    }

    fn is_at(&self, remote: &str) -> bool {
        Self::from_remote_url(remote)
            .is_ok_and(|other| self.address.same_repository(&other.address))
    }

    fn check_token(&self, what: &str) -> Result<()> {
        check_job_token()?;
        check_env_server()?;
        if self.token().is_some() {
            return Ok(());
        }
        let server = self.server()?;
        if crate::forgejo::is_in_the_clear(&server) {
            bail!(
                "{0} has no https, so anyone on the way could read a token that {what} sends there; use an https remote, or set FORGEJO_SERVER_URL={0} to do it anyway, see {DOCS}",
                self.address.server
            );
        }
        let set = self.token_vars().iter().take(3);
        let set = set
            .copied()
            .find(|name| std::env::var(name).is_ok_and(|value| !value.trim().is_empty()));
        match set {
            Some(name) if !crate::forgejo::env_tokens_are_for(&server) => bail!(
                "{what} needs a Forgejo token for {0}, and nothing says that {name} is for that server; set FORGEJO_SERVER_URL={0} if it is, see {DOCS}",
                self.address.server
            ),
            _ if server.port().is_some() => bail!(
                "{what} needs a Forgejo or Gitea token for {}, stored for its host and port; see {DOCS}",
                self.address.server
            ),
            _ => bail!(
                "{what} needs a Forgejo or Gitea token for {}; see {DOCS}",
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

    /// The number of the Actions run this is, if it is one of this
    /// repository's. Its page goes by the number, not the id.
    fn ci_run(&self) -> Option<u64> {
        let var = |name| std::env::var(name).ok();
        let server = crate::forgejo::actions_server()?;
        let ours = var("GITHUB_REPOSITORY")?.eq_ignore_ascii_case(&self.address.path)
            && server.host_str() == Some(self.address.host.as_str());
        var("GITHUB_RUN_NUMBER")?.parse().ok().filter(|_| ours)
    }

    fn ci_runs_page(&self) -> String {
        format!("{}/actions/runs", self.page())
    }

    async fn enable_auto_merge(&self, pull: &PullRequest, head: &str) {
        let label = self.label(pull.number);
        match self.merge_after_checks(pull.number, head).await {
            Ok(method) => info!("{label} merges ({method}) once its required checks pass"),
            Err(err) => warn!("could not turn on auto-merge for {label}: {err:#}"),
        }
    }

    fn keeps_auto_merge(&self) -> bool {
        true
    }

    async fn disable_auto_merge(&self, pull: &PullRequest) -> Result<()> {
        if !pull.merges_automatically {
            return Ok(());
        }
        let label = self.label(pull.number);
        let was_on = self
            .cancel_auto_merge(pull.number)
            .await
            .wrap_err_with(|| format!("turning off auto-merge for {label}"))?;
        if was_on {
            info!("turned off auto-merge for {label}");
        }
        Ok(())
    }

    async fn pull(&self, number: u64) -> Result<PullRequest> {
        let pull = self.api_pull(number).await?;
        self.complete(pull).await
    }

    async fn pull_branches(&self, number: u64) -> Result<PullBranches> {
        let pull = self.api_pull(number).await?;
        Ok(PullBranches {
            open: pull.state == "open",
            same_repository: self.is_own(&pull),
            body: pull.body.unwrap_or_default(),
            user: pull.user.map(Into::into),
            branch: pull.head.name,
            base: pull.base.name,
        })
    }

    async fn open_new_pull(
        &self,
        Target { branch, base }: &Target,
        title: &str,
        body: &str,
    ) -> Result<PullRequest> {
        let pull = json!({ "title": title, "body": body, "head": branch, "base": base });
        let pull: ApiPull = self
            .request(Method::POST, self.url("pulls")?, Some(pull))
            .await?;
        self.complete(pull).await
    }

    async fn edit_pull(&self, number: u64, edit: PullEdit<'_>) -> Result<PullRequest> {
        let url = self.url(&format!("pulls/{number}"))?;
        let mut change = json!({});
        if let Some(title) = edit.title {
            change["title"] = title.into();
        }
        if let Some(body) = edit.body {
            change["body"] = body.into();
        }
        if let Some(open) = edit.open {
            change["state"] = if open { "open" } else { "closed" }.into();
        }
        let pull: ApiPull = self.request(Method::PATCH, url, Some(change)).await?;
        self.complete(pull).await
    }

    async fn add_label(&self, number: u64, label: &str) {
        #[derive(Deserialize)]
        struct Label {
            id: u64,
            name: String,
        }
        let added = async {
            // The server takes only labels it has.
            let labels: Vec<Label> = self.all("labels", &[]).await?;
            let id = match labels.into_iter().find(|known| known.name == label) {
                Some(known) => known.id,
                None => {
                    let new = json!({ "name": label, "color": "#d73a4a" });
                    let url = self.url("labels")?;
                    let new: Label = self.request(Method::POST, url, Some(new)).await?;
                    new.id
                }
            };
            let url = self.url(&format!("issues/{number}/labels"))?;
            let body = json!({ "labels": [id] });
            self.request::<Value>(Method::POST, url, Some(body)).await
        };
        if let Err(err) = added.await {
            warn!("could not label {} {label}: {err:#}", self.label(number));
        }
    }

    async fn open_pull(&self, branch: &str, base: &str) -> Result<Option<PullRequest>> {
        let open = self.open_from(branch).await?;
        match open.into_iter().find(|pull| pull.base.name == base) {
            Some(pull) => Ok(Some(self.complete(pull).await?)),
            None => Ok(None),
        }
    }

    async fn other_base(&self, branch: &str, base: &str) -> Result<Option<String>> {
        let open = self.open_from(branch).await?;
        let mut bases = open.into_iter().map(|pull| pull.base.name);
        Ok(bases.find(|other| other != base))
    }

    async fn open_mise_pulls(&self, base: &str) -> Result<Vec<(u64, String)>> {
        let open: Vec<ApiPull> = self.all("pulls", &[("state", "open")]).await?;
        Ok(open
            .into_iter()
            .filter(|pull| pull.base.name == base && self.is_own(pull))
            .filter(|pull| pull.body.as_deref().is_some_and(is_mise_body))
            .map(|pull| (pull.number, pull.head.name))
            .collect())
    }

    async fn closed_pulls(
        &self,
        branch: &str,
        base: &str,
        page: usize,
    ) -> Result<(Vec<PullRequest>, bool)> {
        // The newest first, which is how the server lists them unasked.
        let closed: Vec<ApiPull> = self
            .list_page("pulls", &[("state", "closed")], page)
            .await?;
        let more = !closed.is_empty();
        let mut found = vec![];
        for pull in closed {
            if pull.state == "closed"
                && !pull.merged
                && pull.head.name == branch
                && pull.base.name == base
                && self.is_own(&pull)
            {
                found.push(self.complete(pull).await?);
            }
        }
        Ok((found, more))
    }

    async fn pull_commits(&self, number: u64) -> Result<Option<Vec<PullCommit>>> {
        let path = format!("pulls/{number}/commits");
        // mise's commit and its fixups are fewer than a page.
        let commits: Vec<Commit> = self.list_page(&path, &[], 1).await?;
        let more: Vec<Commit> = self.list_page(&path, &[], 2).await?;
        Ok(more.is_empty().then(|| {
            commits
                .into_iter()
                .map(|commit| PullCommit {
                    sha: commit.sha,
                    message: commit.commit.message,
                    author: commit.commit.author.map(|a| a.email).unwrap_or_default(),
                    // Forgejo gives the commit's own id as its tree's, so ask
                    // git.
                    tree: None,
                    parents: 0,
                })
                .collect()
        }))
    }

    async fn commit_count(&self, number: u64, head: &str) -> Result<u64> {
        let pull = self.api_pull(number).await?;
        // Of the commit it is to merge, as the branch can move meanwhile.
        self.ahead(&pull.base.name, head).await
    }

    /// Where the branch is: the pull request itself follows a push after a
    /// while.
    async fn head(&self, number: u64) -> Result<String> {
        #[derive(Deserialize)]
        struct Branch {
            commit: BranchCommit,
        }
        #[derive(Deserialize)]
        struct BranchCommit {
            id: String,
        }
        let name = self.api_pull(number).await?.head.name;
        let name = urlencoding::encode(&name).into_owned();
        let url = self.url(&format!("branches/{name}"))?;
        let branch: Branch = self.request(Method::GET, url, None).await?;
        Ok(branch.commit.id)
    }

    /// The API has one answer for a pull request with conflicts and one the
    /// server is still looking at, so it has to give that one for a while.
    async fn has_conflicts(&self, number: u64) -> Result<bool> {
        // The API says the same of a conflict and of a check that is not done.
        // Taking a slow one for a conflict only redoes mise's own update, as
        // any run does; no commit of someone else is ever replaced for it.
        for wait in [1, 2, 4, 0] {
            if self.api_pull(number).await?.mergeable {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_secs(wait)).await;
        }
        Ok(true)
    }

    /// Whichever token may push may push these too, which is what this is
    /// asked for.
    async fn changes_workflows(&self, _number: u64) -> Result<bool> {
        Ok(false)
    }

    async fn contains(&self, base: &str, commit: &str) -> Result<bool> {
        Ok(self.ahead(base, commit).await? == 0)
    }

    async fn comments(&self, number: u64) -> Result<Vec<Comment>> {
        // All of them at once: this list has no pages.
        let url = self.url(&format!("issues/{number}/comments"))?;
        let comments: Option<Vec<ApiComment>> = self.request(Method::GET, url, None).await?;
        let comments = comments.unwrap_or_default();
        Ok(comments.into_iter().map(Into::into).collect())
    }

    async fn read_comment(&self, _number: u64, id: u64) -> Result<Comment> {
        let url = self.url(&format!("issues/comments/{id}"))?;
        let comment: ApiComment = self.request(Method::GET, url, None).await?;
        Ok(comment.into())
    }

    async fn edit_comment(&self, _number: u64, id: u64, body: &str) -> Result<()> {
        let url = self.url(&format!("issues/comments/{id}"))?;
        let body = json!({ "body": self.harmless(body) });
        let _: Value = self.request(Method::PATCH, url, Some(body)).await?;
        Ok(())
    }

    async fn comment(&self, number: u64, body: &str) -> Result<()> {
        let url = self.url(&format!("issues/{number}/comments"))?;
        let body = json!({ "body": self.harmless(body) });
        let _: Value = self.request(Method::POST, url, Some(body)).await?;
        Ok(())
    }

    async fn is_trusted(&self, comment: &Comment) -> Result<bool> {
        self.is_let_in(comment.user.as_ref()).await
    }

    async fn comments_as(&self, user: Option<&User>) -> Result<bool> {
        let own = self.this_user().await?;
        Ok(user.is_some_and(|user| user.id == Some(own.id)))
    }

    async fn dashboard(&self, marker: &str) -> Result<Option<(u64, String)>> {
        #[derive(Deserialize)]
        struct Issue {
            number: u64,
            #[serde(flatten)]
            text: ApiComment,
        }
        // The newest first, which is how the server lists them unasked.
        let query = [("state", "open"), ("type", "issues")];
        for page in 1.. {
            let issues: Vec<Issue> = self.list_page("issues", &query, page).await?;
            if issues.is_empty() {
                break;
            }
            for issue in issues {
                let text = Comment::from(issue.text);
                let body = text.body.clone().unwrap_or_default();
                if body.starts_with(marker) && self.is_let_in(text.user.as_ref()).await? {
                    return Ok(Some((issue.number, body)));
                }
            }
        }
        Ok(None)
    }

    async fn open_issue(&self, title: &str, body: &str) -> Result<()> {
        let issue = json!({ "title": title, "body": body });
        let _: Value = self
            .request(Method::POST, self.url("issues")?, Some(issue))
            .await?;
        Ok(())
    }

    async fn edit_issue(&self, number: u64, body: &str) -> Result<()> {
        let url = self.url(&format!("issues/{number}"))?;
        let body = json!({ "body": body });
        let _: Value = self.request(Method::PATCH, url, Some(body)).await?;
        Ok(())
    }
}

/// Whether `token` looks like one GitHub gave out, all of which have a prefix.
fn is_github_token(token: &str) -> bool {
    ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"]
        .iter()
        .any(|prefix| token.starts_with(prefix))
}

/// `html`, the text of the release notes comment, where `!1` no longer links a
/// pull request of this repository. mise has already seen to what GitHub reads
/// as a reference, which these servers do too.
fn without_references(html: &str) -> String {
    static PARTS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<!--.*?-->|<code>.*?</code>|<[^>]*>|![0-9]").unwrap());
    let parts = PARTS.replace_all(html, |found: &regex::Captures| {
        match found[0].strip_prefix('!') {
            Some(number) => format!("!&#8203;{number}"),
            None => found[0].to_string(),
        }
    });
    parts.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(remote: &str) -> ForgejoRepo {
        ForgejoRepo::read(remote, None).unwrap()
    }

    #[test]
    fn reads_forgejo_remote_urls() {
        for (remote, server) in [
            ("https://codeberg.org/o/r.git", "https://codeberg.org"),
            ("git@codeberg.org:o/r.git", "https://codeberg.org"),
            (
                "https://u:secret@git.example.com:3000/o/r",
                "https://git.example.com:3000",
            ),
            (
                "ssh://git@git.example.com:2222/o/r",
                "https://git.example.com",
            ),
        ] {
            let address = repo(remote).address;
            assert_eq!((address.server.as_str(), &*address.path), (server, "o/r"));
        }
        for remote in [
            "https://codeberg.org/o",
            "https://codeberg.org/o/r/x",
            "https://codeberg.org/o/..",
        ] {
            assert!(ForgejoRepo::read(remote, None).is_err(), "{remote}");
        }
        let known = url::Url::parse("http://git.example.com:3000").unwrap();
        let read = |remote| ForgejoRepo::read(remote, Some(&known)).unwrap();
        // Only an ssh remote leaves the web server's port open.
        let ssh = read("git@git.example.com:o/r").address.server;
        assert_eq!(ssh, "http://git.example.com:3000");
        let web = read("https://git.example.com/o/r").address.server;
        assert_eq!(web, "https://git.example.com");
    }

    #[test]
    fn an_error_about_a_remote_hides_its_token() {
        let err = ForgejoRepo::read("https://u:secret@codeberg.org/o", None).unwrap_err();
        assert!(!format!("{err:#}").contains("secret"), "{err:#}");
    }

    #[test]
    fn github_tokens_are_told_from_others() {
        assert!(is_github_token("ghp_abc"));
        assert!(is_github_token("github_pat_abc"));
        assert!(!is_github_token("0123456789abcdef0123456789abcdef01234567"));
    }

    #[test]
    fn release_notes_reference_nothing_here() {
        assert_eq!(
            without_references("<a href=\"x!1\">see !12</a> <code>!3</code> wow! 4"),
            "<a href=\"x!1\">see !&#8203;12</a> <code>!3</code> wow! 4"
        );
    }
}
