//! A repository on GitHub, or on a GitHub Enterprise Server.

use std::fmt::Write as _;
use std::process::Command;

use async_trait::async_trait;
use eyre::{Result, WrapErr, bail, eyre};
use itertools::Itertools;
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use super::forge::{
    Address, Comment, Forge, Identity, PullBranches, PullCommit, PullEdit, PullRequest, User,
    identity, is_mise_body,
};
use super::{REMOTE, Target, notes};

/// A GitHub repository, as named by a git remote URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GithubRepo {
    pub host: String,
    pub owner: String,
    pub name: String,
    pub api_url: String,
    /// Whether the remote is an http(s) one, whose port is the web server's.
    web: bool,
    /// Whether nothing says that the server is a GitHub one.
    assumed: bool,
}

/// A comment as GitHub's API has it.
#[derive(Debug, Deserialize)]
struct ApiComment {
    id: u64,
    body: Option<String>,
    user: Option<User>,
    #[serde(default)]
    author_association: String,
    updated_at: Option<String>,
}

impl From<ApiComment> for Comment {
    fn from(comment: ApiComment) -> Self {
        Self {
            id: comment.id,
            body: comment.body,
            user: comment.user,
            association: comment.author_association,
            updated_at: comment.updated_at,
        }
    }
}

/// What to add to an error about `host`, which counts as GitHub unless mise is
/// told otherwise.
fn other_server(host: &str) -> &'static str {
    match host == "github.com" || host.ends_with(".ghe.com") {
        true => "",
        false => ". If it is not a GitHub server, set upgrade.pr_forge",
    }
}

/// What to say when a token goes to `host`, which nothing says is GitHub.
fn assumed_message(host: &str) -> String {
    format!(
        "Set upgrade.pr_forge = \"github\" if {host} is a GitHub Enterprise Server, or to \"gitlab\" or \"forgejo\". Nothing says what kind of server it is, so mise takes it for a GitHub one and sends it a GitHub token."
    )
}

/// Whether someone the repository let in wrote `comment`.
fn is_trusted(comment: &Comment) -> bool {
    matches!(
        comment.association.as_str(),
        "OWNER" | "MEMBER" | "COLLABORATOR"
    ) || comment.user.as_ref().is_some_and(|user| user.kind == "Bot")
}

/// A pull request as GitHub's API has it.
#[derive(Debug, Deserialize)]
struct ApiPull {
    number: u64,
    user: Option<User>,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    merged_at: Option<String>,
    /// The id GitHub's GraphQL API names the pull request by.
    #[serde(default)]
    node_id: Option<String>,
    /// Set while auto-merge is on.
    #[serde(default)]
    auto_merge: Option<serde_json::Value>,
}

impl From<ApiPull> for PullRequest {
    fn from(pull: ApiPull) -> Self {
        Self {
            number: pull.number,
            user: pull.user,
            html_url: pull.html_url,
            body: pull.body,
            id: pull.node_id,
            merges_automatically: pull.auto_merge.is_some_and(|a| !a.is_null()),
        }
    }
}

/// A commit as GitHub lists it for a pull request.
#[derive(Debug, Deserialize)]
struct ApiCommit {
    sha: String,
    #[serde(default)]
    commit: ApiCommitDetails,
    #[serde(default)]
    parents: Vec<serde::de::IgnoredAny>,
}

#[derive(Debug, Default, Deserialize)]
struct ApiCommitDetails {
    #[serde(default)]
    message: String,
    #[serde(default)]
    author: Option<ApiCommitAuthor>,
    #[serde(default)]
    tree: Option<ApiCommitTree>,
}

#[derive(Debug, Deserialize)]
struct ApiCommitAuthor {
    #[serde(default)]
    email: String,
}

#[derive(Debug, Deserialize)]
struct ApiCommitTree {
    sha: String,
}

impl From<ApiCommit> for PullCommit {
    fn from(commit: ApiCommit) -> Self {
        let details = commit.commit;
        Self {
            sha: commit.sha,
            message: details.message,
            author: details.author.map(|a| a.email).unwrap_or_default(),
            tree: Some(details.tree.map(|t| t.sha).unwrap_or_default()),
            parents: commit.parents.len(),
        }
    }
}

/// The releases among GraphQL's `nodes` that are published.
fn published(nodes: impl IntoIterator<Item = serde_json::Value>) -> Vec<notes::Release> {
    nodes
        .into_iter()
        .filter_map(|release| serde_json::from_value::<notes::Release>(release).ok())
        .filter(|release| !release.is_draft && release.published_at.is_some())
        .unique_by(|release| release.tag_name.clone())
        .collect()
}

impl GithubRepo {
    /// Reads `https://host/owner/repo.git`, `ssh://git@host/owner/repo.git` and
    /// `git@host:owner/repo.git`. github.com uses api.github.com, a `*.ghe.com`
    /// host its `api.` subdomain, and any other host is taken for a GitHub
    /// Enterprise Server, whose API is under `/api/v3`.
    pub(super) fn from_remote_url(remote: &str) -> Result<Self> {
        // The URL can carry a token, which must not reach a log.
        let shown = mise_util::redactions::redact_url_userinfo_in_arg(remote);
        let invalid = |hint| {
            eyre!("cannot read a GitHub repository from the {REMOTE} remote URL {shown}{hint}")
        };
        let address = Address::parse(remote).ok_or_else(|| invalid(""))?;
        let host = address.host;
        let invalid = || invalid(other_server(&host));
        let (owner, name) = address.path.split_once('/').ok_or_else(invalid)?;
        if owner.is_empty() || name.is_empty() || name.contains('/') {
            return Err(invalid());
        }
        let api_url = if host == "github.com" {
            crate::github::API_URL.to_string()
        } else if host.ends_with(".ghe.com") {
            format!("https://api.{host}")
        } else {
            format!("{}{}", address.server, crate::github::API_PATH)
        };
        Ok(Self {
            web: address.web,
            host,
            owner: owner.to_string(),
            name: name.to_string(),
            api_url,
            assumed: false,
        })
    }

    /// [`Self::from_remote_url`], for a server that is taken for a GitHub one
    /// only because nothing says what it is.
    pub(super) fn assumed_from_remote_url(remote: &str) -> Result<Self> {
        Ok(Self {
            assumed: true,
            ..Self::from_remote_url(remote)?
        })
    }

    /// Whether both name one repository. Two http(s) remotes also have to be
    /// on the same server, whose port their API URLs keep; an ssh remote's
    /// port says nothing about the web server's.
    fn same_repository(&self, other: &Self) -> bool {
        self.host == other.host
            && self.owner.eq_ignore_ascii_case(&other.owner)
            && self.name.eq_ignore_ascii_case(&other.name)
            && (!(self.web && other.web) || self.api_url == other.api_url)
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
        let auth = url.clone();
        self.request_as(method, url, &auth, body).await
    }

    /// [`Self::request`], with the token chosen for `auth`, a REST URL of
    /// the same server. An Enterprise Server gets a token only for its
    /// `/api/v3` URLs, and its GraphQL endpoint is `/api/graphql`.
    async fn request_as<T: DeserializeOwned>(
        &self,
        method: Method,
        url: url::Url,
        auth: &url::Url,
        body: Option<serde_json::Value>,
    ) -> Result<T> {
        let client = crate::http::HTTP.reqwest()?;
        let headers = crate::github::get_headers(auth.clone(), &self.api_url)?;
        if self.assumed && headers.contains_key(reqwest::header::AUTHORIZATION) {
            let message = assumed_message(&self.host);
            debug!("{message}");
            // Not before mise versions that know upgrade.pr_forge are common:
            // older ones refuse a config file that sets it.
            deprecated_at!(
                "2027.6.0",
                "2028.6.0",
                "upgrade-pr-assumed-github",
                "{message}"
            );
        }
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
            let other = match status {
                StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND => other_server(&self.host),
                _ => "",
            };
            bail!("GitHub answered {status} to {method} {url}: {text}{other}");
        }
        Ok(response.json::<T>().await?)
    }

    /// The GraphQL endpoint: `https://api.github.com/graphql`, and
    /// `/api/graphql` next to a GitHub Enterprise Server's `/api/v3`.
    fn graphql_url(&self) -> Result<url::Url> {
        let base = self.api_url.trim_end_matches('/');
        let url = match base.strip_suffix("/v3") {
            Some(api) => format!("{api}/graphql"),
            None => format!("{base}/graphql"),
        };
        Ok(url::Url::parse(&url)?)
    }

    /// Runs a GraphQL `query` and returns its `data`. GitHub reports a
    /// failed query in `errors` with a successful status.
    async fn graphql(
        &self,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let url = self.graphql_url()?;
        // The REST base URL, which is on the same server as the GraphQL one.
        let auth = url::Url::parse(&format!("{}/", self.api_url.trim_end_matches('/')))?;
        if auth.origin() != url.origin() {
            bail!("GitHub's GraphQL URL {url} is not on the server of {auth}");
        }
        let mut response: serde_json::Value = self
            .request_as(
                Method::POST,
                url,
                &auth,
                Some(json!({ "query": query, "variables": variables })),
            )
            .await?;
        if let Some(errors) = response["errors"].as_array().filter(|e| !e.is_empty()) {
            let messages = errors
                .iter()
                .map(|e| e["message"].as_str().unwrap_or("unknown error"))
                .collect::<Vec<_>>()
                .join("; ");
            bail!("GitHub answered: {messages}");
        }
        Ok(response["data"].take())
    }

    /// Merges pull request `number` at `head` when GitHub calls it `CLEAN`:
    /// mergeable, with everything branch protection requires done. Returns
    /// whether it merged.
    async fn merge_if_clean(
        &self,
        number: u64,
        id: &str,
        method: &str,
        head: &str,
    ) -> Result<bool> {
        let data = self
            .graphql(
                "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { pullRequest(number: $number) { mergeStateStatus } } }",
                json!({ "owner": self.owner, "name": self.name, "number": number }),
            )
            .await?;
        if data["repository"]["pullRequest"]["mergeStateStatus"] != "CLEAN" {
            return Ok(false);
        }
        // GitHub refuses it when the branch has moved past `head`.
        self.graphql(
            "mutation($id: ID!, $method: PullRequestMergeMethod!, $head: GitObjectID!) { mergePullRequest(input: { pullRequestId: $id, mergeMethod: $method, expectedHeadOid: $head }) { clientMutationId } }",
            json!({ "id": id, "method": method, "head": head }),
        )
        .await?;
        Ok(true)
    }

    /// The first of squash, merge commit and rebase that the repository
    /// allows, as GitHub's GraphQL name and a readable one, if the repository
    /// allows auto-merge.
    async fn merge_method(&self) -> Result<(&'static str, &'static str)> {
        let data = self
            .graphql(
                "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { autoMergeAllowed squashMergeAllowed mergeCommitAllowed rebaseMergeAllowed } }",
                json!({ "owner": self.owner, "name": self.name }),
            )
            .await?;
        let settings = &data["repository"];
        if settings["autoMergeAllowed"] != true {
            bail!("the repository does not allow auto-merge (Settings, General, Allow auto-merge)");
        }
        let (method, name) = [
            ("squashMergeAllowed", "SQUASH", "squash"),
            ("mergeCommitAllowed", "MERGE", "merge commit"),
            ("rebaseMergeAllowed", "REBASE", "rebase"),
        ]
        .into_iter()
        .find(|(setting, _, _)| settings[*setting] == true)
        .map(|(_, method, name)| (method, name))
        .ok_or_else(|| eyre!("the repository allows no merge method"))?;
        Ok((method, name))
    }

    /// The latest 100 published releases of this repository, and whether there
    /// may be more.
    pub(super) async fn releases(&self) -> Result<(Vec<notes::Release>, bool)> {
        const LATEST: usize = 100;
        let fields = format!(
            "releases(first: {LATEST}, orderBy: {{ field: CREATED_AT, direction: DESC }}) {{ nodes {{ ...notes }} }}"
        );
        let mut found = self.query_releases("", &fields, json!({})).await?;
        let nodes = match found["releases"]["nodes"].take() {
            serde_json::Value::Array(nodes) => nodes,
            _ => vec![],
        };
        let more = nodes.len() == LATEST;
        Ok((published(nodes), more))
    }

    /// The published releases of this repository with one of `tags`.
    pub(super) async fn tagged_releases(&self, tags: &[String]) -> Result<Vec<notes::Release>> {
        let mut variables = json!({});
        let (mut parameters, mut fields) = (String::new(), String::new());
        for (i, tag) in tags.iter().enumerate() {
            variables[format!("t{i}")] = tag.as_str().into();
            let _ = write!(parameters, ", $t{i}: String!");
            let _ = write!(fields, "t{i}: release(tagName: $t{i}) {{ ...notes }} ");
        }
        let mut found = self.query_releases(&parameters, &fields, variables).await?;
        let nodes = (0..tags.len()).map(|i| found[format!("t{i}")].take());
        Ok(published(nodes))
    }

    /// Asks for `fields` of this repository, in one GraphQL request: that has a
    /// rate limit apart from REST's, which updating needs. Null for a
    /// repository that is not public: whoever can read the pull request may not
    /// be allowed to read its releases.
    async fn query_releases(
        &self,
        parameters: &str,
        fields: &str,
        mut variables: serde_json::Value,
    ) -> Result<serde_json::Value> {
        variables["owner"] = self.owner.as_str().into();
        variables["name"] = self.name.as_str().into();
        let query = format!(
            "query($owner: String!, $name: String!{parameters}) {{ repository(owner: $owner, name: $name) {{ visibility {fields} }} }} fragment notes on Release {{ tagName isDraft isPrerelease publishedAt url description }}"
        );
        let mut data = self.graphql(&query, variables).await?;
        let repository = data["repository"].take();
        if repository["visibility"] != "PUBLIC" {
            debug!(
                "{}/{} is not public, so its release notes are left out",
                self.owner, self.name
            );
            return Ok(serde_json::Value::Null);
        }
        Ok(repository)
    }
}

#[async_trait(?Send)]
impl Forge for GithubRepo {
    fn host(&self) -> &str {
        &self.host
    }

    fn path(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    fn page(&self) -> String {
        // An Enterprise Server has both on one origin; github.com does not.
        let server = match self.api_url.strip_suffix("/api/v3") {
            Some(server) => server.to_string(),
            None => format!("https://{}", self.host),
        };
        format!("{server}/{}/{}", self.owner, self.name)
    }

    fn github(&self) -> Option<&GithubRepo> {
        Some(self)
    }

    fn rebase_setup(&self) -> &'static str {
        "needs the workflow `mise generate github-action --upgrade-pr` writes"
    }

    /// GitHub Actions checks out with no identity; commit as its bot.
    async fn ci_identity(&self) -> Result<Identity> {
        if std::env::var_os("GITHUB_ACTIONS").is_none() {
            return Ok(vec![]);
        }
        Ok(identity(
            "github-actions[bot]",
            "41898282+github-actions[bot]@users.noreply.github.com",
        ))
    }

    fn is_at(&self, remote: &str) -> bool {
        Self::from_remote_url(remote).is_ok_and(|other| other.same_repository(self))
    }

    fn check_token(&self, what: &str) -> Result<()> {
        if crate::github::resolve_token_for_api_url(&self.api_url).is_none() {
            let other = other_server(&self.host);
            bail!(
                "{what} needs a GitHub token for {}; set GITHUB_TOKEN or see https://mise.jdx.dev/dev-tools/github-tokens.html{other}",
                self.host
            );
        }
        Ok(())
    }

    fn authenticate(&self, cmd: &mut Command, reset: bool) {
        // GitHub Enterprise Server still uses its own Git authentication.
        if self.host == "github.com" {
            if reset {
                cmd.args(["-c", "credential.helper="]);
            }
            cmd.arg("-c")
                .arg(crate::git::github_credential_config("github.com"));
        }
    }

    /// The id of the GitHub Actions run this is, if it is one of this
    /// repository's.
    fn ci_run(&self) -> Option<u64> {
        let of = std::env::var("GITHUB_REPOSITORY").ok()?;
        if !of.eq_ignore_ascii_case(&self.path()) {
            return None;
        }
        std::env::var("GITHUB_RUN_ID").ok()?.parse().ok()
    }

    fn ci_runs_page(&self) -> String {
        format!("{}/actions/runs", self.page())
    }

    /// GitHub refuses auto-merge for a pull request that can already merge,
    /// such as one in a repository whose branch protection requires no
    /// checks. mise merges that one itself, as auto-merge would have.
    async fn enable_auto_merge(&self, pull: &PullRequest, head: &str) {
        if pull.merges_automatically {
            debug!("pull request #{} already merges automatically", pull.number);
            return;
        }
        let Some(id) = pull.id.as_deref() else {
            warn!(
                "could not turn on auto-merge for pull request #{}: GitHub named no node id for it",
                pull.number
            );
            return;
        };
        let method = match self.merge_method().await {
            Ok(method) => method,
            Err(err) => {
                warn!(
                    "could not turn on auto-merge for pull request #{}: {err:#}",
                    pull.number
                );
                return;
            }
        };
        let enabled = self
            .graphql(
                "mutation($id: ID!, $method: PullRequestMergeMethod!, $head: GitObjectID!) { enablePullRequestAutoMerge(input: { pullRequestId: $id, mergeMethod: $method, expectedHeadOid: $head }) { clientMutationId } }",
                json!({ "id": id, "method": method.0, "head": head }),
            )
            .await;
        let Err(err) = enabled else {
            info!(
                "pull request #{} merges ({}) once its required checks pass",
                pull.number, method.1
            );
            return;
        };
        match self.merge_if_clean(pull.number, id, method.0, head).await {
            Ok(true) => info!(
                "merged pull request #{} ({}): nothing branch protection requires was left",
                pull.number, method.1
            ),
            Ok(false) => warn!(
                "could not turn on auto-merge for pull request #{}: {err:#}",
                pull.number
            ),
            Err(merge_err) => warn!(
                "could not merge pull request #{}: {merge_err:#} (auto-merge: {err:#})",
                pull.number
            ),
        }
    }

    async fn disable_auto_merge(&self, pull: &PullRequest) -> Result<()> {
        if !pull.merges_automatically {
            return Ok(());
        }
        let id = pull
            .id
            .as_deref()
            .ok_or_else(|| eyre!("GitHub named no node id for pull request #{}", pull.number))?;
        self.graphql(
            "mutation($id: ID!) { disablePullRequestAutoMerge(input: { pullRequestId: $id }) { clientMutationId } }",
            json!({ "id": id }),
        )
        .await
        .wrap_err_with(|| format!("turning off auto-merge for pull request #{}", pull.number))?;
        info!("turned off auto-merge for pull request #{}", pull.number);
        Ok(())
    }

    async fn pull(&self, number: u64) -> Result<PullRequest> {
        let url = self.url(&format!("pulls/{number}"))?;
        let pull: ApiPull = self.request(Method::GET, url, None).await?;
        Ok(pull.into())
    }

    async fn pull_branches(&self, number: u64) -> Result<PullBranches> {
        #[derive(Deserialize)]
        struct Ref {
            #[serde(rename = "ref")]
            name: String,
            repo: Option<RefRepo>,
        }
        #[derive(Deserialize)]
        struct RefRepo {
            full_name: String,
        }
        #[derive(Deserialize)]
        struct Pull {
            state: String,
            body: Option<String>,
            user: Option<User>,
            head: Ref,
            base: Ref,
        }
        let url = self.url(&format!("pulls/{number}"))?;
        let pull: Pull = self.request(Method::GET, url, None).await?;
        let from = pull.head.repo;
        Ok(PullBranches {
            open: pull.state == "open",
            same_repository: from.is_some_and(|r| r.full_name.eq_ignore_ascii_case(&self.path())),
            body: pull.body.unwrap_or_default(),
            user: pull.user,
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
        let pull: ApiPull = self
            .request(
                Method::POST,
                self.url("pulls")?,
                Some(json!({ "title": title, "body": body, "head": branch, "base": base })),
            )
            .await?;
        Ok(pull.into())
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
        Ok(pull.into())
    }

    async fn add_label(&self, number: u64, label: &str) {
        let added = async {
            let url = self.url(&format!("issues/{number}/labels"))?;
            let body = json!({ "labels": [label] });
            self.request::<serde_json::Value>(Method::POST, url, Some(body))
                .await
        };
        if let Err(err) = added.await {
            warn!("could not label pull request #{number} {label}: {err:#}");
        }
    }

    async fn open_pull(&self, branch: &str, base: &str) -> Result<Option<PullRequest>> {
        let mut url = self.url("pulls")?;
        url.query_pairs_mut()
            .append_pair("state", "open")
            .append_pair("head", &format!("{}:{branch}", self.owner))
            .append_pair("base", base);
        let open: Vec<ApiPull> = self.request(Method::GET, url, None).await?;
        Ok(open.into_iter().next().map(Into::into))
    }

    async fn other_base(&self, branch: &str, base: &str) -> Result<Option<String>> {
        let mut url = self.url("pulls")?;
        url.query_pairs_mut()
            .append_pair("state", "open")
            .append_pair("head", &format!("{}:{branch}", self.owner));
        let open: Vec<serde_json::Value> = self.request(Method::GET, url, None).await?;
        Ok(open
            .iter()
            .filter_map(|pull| pull["base"]["ref"].as_str())
            .find(|other| *other != base)
            .map(str::to_string))
    }

    async fn open_mise_pulls(&self, base: &str) -> Result<Vec<(u64, String)>> {
        #[derive(Deserialize)]
        struct Pull {
            number: u64,
            body: Option<String>,
            head: PullHead,
        }
        #[derive(Deserialize)]
        struct PullHead {
            #[serde(rename = "ref")]
            branch: String,
            /// None once a fork is deleted.
            repo: Option<HeadRepo>,
        }
        #[derive(Deserialize)]
        struct HeadRepo {
            full_name: String,
        }
        let ours = self.path();
        let mut found = vec![];
        for page in 1.. {
            let mut url = self.url("pulls")?;
            url.query_pairs_mut()
                .append_pair("state", "open")
                .append_pair("base", base)
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let pulls: Vec<Pull> = self.request(Method::GET, url, None).await?;
            let last = pulls.len() < 100;
            found.extend(
                pulls
                    .into_iter()
                    .filter(|pull| {
                        let repo = pull.head.repo.as_ref();
                        repo.is_some_and(|repo| repo.full_name.eq_ignore_ascii_case(&ours))
                            && pull.body.as_deref().is_some_and(is_mise_body)
                    })
                    .map(|pull| (pull.number, pull.head.branch)),
            );
            if last {
                break;
            }
        }
        Ok(found)
    }

    async fn closed_pulls(
        &self,
        branch: &str,
        base: &str,
        page: usize,
    ) -> Result<(Vec<PullRequest>, bool)> {
        let mut url = self.url("pulls")?;
        url.query_pairs_mut()
            .append_pair("state", "closed")
            .append_pair("head", &format!("{}:{branch}", self.owner))
            .append_pair("base", base)
            .append_pair("sort", "created")
            .append_pair("direction", "desc")
            .append_pair("per_page", "100")
            .append_pair("page", &page.to_string());
        let mut closed: Vec<ApiPull> = self.request(Method::GET, url, None).await?;
        let more = closed.len() >= 100;
        closed.retain(|pull| pull.state == "closed" && pull.merged_at.is_none());
        Ok((closed.into_iter().map(Into::into).collect(), more))
    }

    async fn pull_commits(&self, number: u64) -> Result<Option<Vec<PullCommit>>> {
        let mut url = self.url(&format!("pulls/{number}/commits"))?;
        url.query_pairs_mut().append_pair("per_page", "100");
        let commits: Vec<ApiCommit> = self.request(Method::GET, url, None).await?;
        Ok((commits.len() < 100).then(|| commits.into_iter().map(Into::into).collect()))
    }

    async fn commit_count(&self, number: u64, _head: &str) -> Result<u64> {
        #[derive(Deserialize)]
        struct Commits {
            commits: u64,
        }
        let url = self.url(&format!("pulls/{number}"))?;
        let pull: Commits = self.request(Method::GET, url, None).await?;
        Ok(pull.commits)
    }

    async fn head(&self, number: u64) -> Result<String> {
        let url = self.url(&format!("pulls/{number}"))?;
        let pull: serde_json::Value = self.request(Method::GET, url, None).await?;
        let sha = pull["head"]["sha"].as_str();
        Ok(sha
            .ok_or_else(|| eyre!("GitHub did not say what commit it is at"))?
            .to_string())
    }

    /// GitHub works that out in the background after a push to either branch
    /// and says null until then.
    async fn has_conflicts(&self, number: u64) -> Result<bool> {
        #[derive(Deserialize)]
        struct Pull {
            mergeable: Option<bool>,
        }
        for wait in [1, 2, 4, 8, 16, 0] {
            let url = self.url(&format!("pulls/{number}"))?;
            let pull: Pull = self.request(Method::GET, url, None).await?;
            if let Some(mergeable) = pull.mergeable {
                return Ok(!mergeable);
            }
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        }
        warn!("GitHub has not worked out whether pull request #{number} has merge conflicts");
        Ok(false)
    }

    async fn changes_workflows(&self, number: u64) -> Result<bool> {
        #[derive(Deserialize)]
        struct File {
            filename: String,
        }
        for page in 1.. {
            let mut url = self.url(&format!("pulls/{number}/files"))?;
            url.query_pairs_mut()
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let files: Vec<File> = self.request(Method::GET, url, None).await?;
            if files
                .iter()
                .any(|file| file.filename.starts_with(".github/workflows/"))
            {
                return Ok(true);
            }
            if files.len() < 100 {
                break;
            }
        }
        Ok(false)
    }

    async fn contains(&self, base: &str, commit: &str) -> Result<bool> {
        #[derive(Deserialize)]
        struct Comparison {
            status: String,
        }
        let url = self.url(&format!("compare/{commit}...{base}"))?;
        let comparison: Comparison = self.request(Method::GET, url, None).await?;
        Ok(matches!(comparison.status.as_str(), "ahead" | "identical"))
    }

    async fn comments(&self, number: u64) -> Result<Vec<Comment>> {
        let mut found = vec![];
        for page in 1.. {
            let mut url = self.url(&format!("issues/{number}/comments"))?;
            url.query_pairs_mut()
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let comments: Vec<ApiComment> = self.request(Method::GET, url, None).await?;
            let last = comments.len() < 100;
            found.extend(comments.into_iter().map(Comment::from));
            if last {
                break;
            }
        }
        Ok(found)
    }

    async fn read_comment(&self, _number: u64, id: u64) -> Result<Comment> {
        let url = self.url(&format!("issues/comments/{id}"))?;
        let comment: ApiComment = self.request(Method::GET, url, None).await?;
        Ok(comment.into())
    }

    async fn edit_comment(&self, _number: u64, id: u64, body: &str) -> Result<()> {
        let url = self.url(&format!("issues/comments/{id}"))?;
        let _: serde_json::Value = self
            .request(Method::PATCH, url, Some(json!({ "body": body })))
            .await?;
        Ok(())
    }

    async fn comment(&self, number: u64, body: &str) -> Result<()> {
        let url = self.url(&format!("issues/{number}/comments"))?;
        let _: serde_json::Value = self
            .request(Method::POST, url, Some(json!({ "body": body })))
            .await?;
        Ok(())
    }

    async fn is_trusted(&self, comment: &Comment) -> Result<bool> {
        Ok(is_trusted(comment))
    }

    /// A token of GitHub Actions or of an App cannot ask REST who it is, but
    /// GraphQL answers any.
    async fn comments_as(&self, user: Option<&User>) -> Result<bool> {
        let data = self
            .graphql("query { viewer { login } }", json!({}))
            .await?;
        let login = data["viewer"]["login"]
            .as_str()
            .ok_or_else(|| eyre!("GitHub did not say whose token this is"))?;
        let name = |login: &str| login.trim_end_matches("[bot]").to_ascii_lowercase();
        Ok(user.is_some_and(|user| name(&user.login) == name(login)))
    }

    async fn dashboard(&self, marker: &str) -> Result<Option<(u64, String)>> {
        #[derive(Deserialize)]
        struct Issue {
            number: u64,
            /// Set for a pull request, which GitHub lists as an issue too.
            pull_request: Option<serde_json::Value>,
            #[serde(flatten)]
            text: ApiComment,
        }
        for page in 1.. {
            let mut url = self.url("issues")?;
            url.query_pairs_mut()
                .append_pair("state", "open")
                .append_pair("sort", "created")
                .append_pair("direction", "desc")
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let issues: Vec<Issue> = self.request(Method::GET, url, None).await?;
            let last = issues.len() < 100;
            let found = issues.into_iter().find_map(|issue| {
                let text = Comment::from(issue.text);
                let body = text.body.as_deref().unwrap_or_default();
                let ours =
                    issue.pull_request.is_none() && body.starts_with(marker) && is_trusted(&text);
                ours.then(|| (issue.number, body.to_string()))
            });
            if found.is_some() {
                return Ok(found);
            }
            if last {
                break;
            }
        }
        Ok(None)
    }

    async fn open_issue(&self, title: &str, body: &str) -> Result<()> {
        let url = self.url("issues")?;
        let _: serde_json::Value = self
            .request(
                Method::POST,
                url,
                Some(json!({ "title": title, "body": body })),
            )
            .await?;
        Ok(())
    }

    async fn edit_issue(&self, number: u64, body: &str) -> Result<()> {
        let url = self.url(&format!("issues/{number}"))?;
        let _: serde_json::Value = self
            .request(Method::PATCH, url, Some(json!({ "body": body })))
            .await?;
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
        assert_eq!(
            repo("https://git.example.com:8443/team/app.git").api_url,
            "https://git.example.com:8443/api/v3"
        );
        assert_eq!(
            repo("ssh://git@git.example.com:2222/team/app.git").api_url,
            "https://git.example.com/api/v3"
        );
        assert_eq!(
            repo("ssh://git@ssh.github.com:443/jdx/mise.git").host,
            "github.com"
        );
    }

    #[test]
    fn only_an_assumed_server_is_marked() {
        let remote = "https://git.example.com/team/app.git";
        assert!(!repo(remote).assumed);
        let assumed = GithubRepo::assumed_from_remote_url(remote).unwrap();
        assert!(assumed.assumed);
        // It is the same repository all the same, as for the push URLs.
        assert!(assumed.same_repository(&repo(remote)));
        assert!(
            assumed_message(&assumed.host)
                .contains("upgrade.pr_forge = \"github\" if git.example.com")
        );
    }

    #[test]
    fn same_repository_compares_web_ports() {
        let https = repo("https://git.example.com:8443/team/app.git");
        assert!(https.same_repository(&repo("https://git.example.com:8443/team/App")));
        assert!(!https.same_repository(&repo("https://git.example.com:9443/team/app.git")));
        assert!(https.same_repository(&repo("git@git.example.com:team/app.git")));
        assert!(!https.same_repository(&repo("https://git.example.com:8443/team/other.git")));
        let default = repo("https://git.example.com/team/app.git");
        assert!(default.same_repository(&repo("https://git.example.com:443/team/app.git")));
        assert_eq!(
            repo("https://git.example.com:443/team/app.git").api_url,
            "https://git.example.com/api/v3"
        );
    }

    #[test]
    fn invalid_remote_errors_hide_credentials() {
        let err = GithubRepo::from_remote_url("https://user:secret@github.com/jdx")
            .unwrap_err()
            .to_string();
        assert!(!err.contains("secret"), "{err}");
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
}
