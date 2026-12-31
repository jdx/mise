//! What `mise upgrade --pr` needs from the service that hosts the repository.
//!
//! [`Forge`] has the calls that differ between services. What mise decides with
//! their answers, such as whose rebase box counts or when a comment may be
//! rewritten, is the same for each and is written once, on `dyn Forge`.

use std::process::Command;

use async_trait::async_trait;
use jdx_err::{Result, WrapErr, bail};
use serde::{Deserialize, Serialize};

use crate::config::Settings;

use super::forgejo::{self, ForgejoRepo};
use super::github::GithubRepo;
use super::gitlab::{self, GitlabRepo};
use super::{
    BODY_MARKER, REVIEW_MARKER, Target, closed, has_rebase_box, notes, rebase_box, rebase_ticked,
    untick_rebase,
};

/// The environment variables that say who a commit is by. None leave it to git.
pub(super) type Identity = Vec<(&'static str, String)>;

pub(super) fn identity(name: &str, email: &str) -> Identity {
    vec![
        ("GIT_AUTHOR_NAME", name.to_string()),
        ("GIT_AUTHOR_EMAIL", email.to_string()),
        ("GIT_COMMITTER_NAME", name.to_string()),
        ("GIT_COMMITTER_EMAIL", email.to_string()),
    ]
}

/// [`identity`], without the variables that someone set.
pub(super) fn missing_identity(name: &str, email: &str) -> Identity {
    let mut missing = identity(name, email);
    missing.retain(|(var, _)| std::env::var(var).map_or(true, |value| value.is_empty()));
    missing
}

/// The repository a git remote URL names, on the service that hosts it.
pub(super) fn from_remote_url(remote: &str) -> Result<Box<dyn Forge>> {
    let address = Address::parse(remote);
    Ok(match address.as_ref().map(service).transpose()? {
        Some(Service::Forgejo) => Box::new(ForgejoRepo::from_remote_url(remote)?),
        Some(Service::GitLab) => Box::new(GitlabRepo::from_remote_url(remote)?),
        Some(Service::Unknown) => Box::new(GithubRepo::assumed_from_remote_url(remote)?),
        // It says what is wrong with a URL that names no repository.
        Some(Service::GitHub) | None => Box::new(GithubRepo::from_remote_url(remote)?),
    })
}

/// A kind of service that hosts repositories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Service {
    GitHub,
    GitLab,
    /// Forgejo or Gitea.
    Forgejo,
    /// Nothing says what it is. It is taken for a GitHub Enterprise Server,
    /// which is deprecated.
    Unknown,
}

/// The service at `address`. The public ones are what they are; any other
/// server is what `upgrade.pr_forge` says, or a GitLab, Forgejo, Gitea or GitHub
/// Enterprise server mise knows of.
fn service(address: &Address) -> Result<Service> {
    let host = address.host.as_str();
    if host == "github.com" || host.ends_with(".ghe.com") {
        return Ok(Service::GitHub);
    }
    if host == "gitlab.com" {
        return Ok(Service::GitLab);
    }
    if host == "codeberg.org" {
        return Ok(Service::Forgejo);
    }
    let server = url::Url::parse(&address.server)?;
    // An ssh remote does not say the port of the web server.
    let any_port = !address.web;
    let settings = Settings::get();
    let chosen = settings.upgrade.pr_forge.as_deref();
    if chosen.is_none() {
        // It may have been meant to name this server.
        gitlab::check_env_server()
            .and_then(|()| forgejo::check_env_server())
            .wrap_err_with(|| {
                format!("cannot tell which service {host} is; if you know, set upgrade.pr_forge")
            })?;
    }
    match chosen {
        Some("github") => Ok(Service::GitHub),
        Some("gitlab") => Ok(Service::GitLab),
        Some("forgejo") => Ok(Service::Forgejo),
        Some(other) => {
            bail!("upgrade.pr_forge is `{other}`, not `github`, `gitlab` or `forgejo`")
        }
        None if crate::gitlab::is_known_server(&server, any_port) => Ok(Service::GitLab),
        None if crate::forgejo::is_known_server(&server, any_port) => Ok(Service::Forgejo),
        None if is_known_github(&server, any_port) => Ok(Service::GitHub),
        None => Ok(Service::Unknown),
    }
}

/// Whether `server` is known to be a GitHub Enterprise Server: it runs this
/// GitHub Actions job, or mise's settings or tokens are for it.
fn is_known_github(server: &url::Url, any_port: bool) -> bool {
    let env = |name| std::env::var(name).unwrap_or_default();
    // Forgejo and Gitea set these variables in their jobs too.
    let runs_job = env("GITHUB_ACTIONS") == "true"
        && !crate::forgejo::in_actions()
        && url::Url::parse(&env("GITHUB_SERVER_URL"))
            .is_ok_and(|job| mise_util::tokens::is_same_server(&job, server, any_port));
    runs_job || crate::github::is_known_server(server, any_port)
}

/// Where a git remote URL leads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Address {
    pub host: String,
    /// The repository's path on the host, without a `.git` at its end.
    pub path: String,
    /// The user name in the URL.
    pub user: Option<String>,
    /// Whether the remote is an http(s) one, whose port is the web server's.
    pub web: bool,
    /// The origin of the web server. An ssh remote does not say its port, so
    /// that is https on the usual one.
    pub server: String,
}

impl Address {
    /// Reads `https://host/owner/repo.git`, `ssh://git@host/owner/repo.git` and
    /// `git@host:owner/repo.git`.
    pub(super) fn parse(remote: &str) -> Option<Self> {
        let (scheme, authority, path) = if let Some((scheme, rest)) = remote.split_once("://") {
            let (authority, path) = rest.split_once('/')?;
            (scheme.to_ascii_lowercase(), authority, path)
        } else {
            let (authority, path) = remote.split_once(':')?;
            ("ssh".to_string(), authority, path)
        };
        // Leave out any user name or credentials in front of the host.
        let (user, authority) = match authority.rsplit_once('@') {
            Some((user, authority)) => (user.split(':').next(), authority),
            None => (None, authority),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => (host, Some(port)),
            _ => (authority, None),
        };
        // A scheme's own port is the same server as no port at all.
        let port = port
            .filter(|port| !matches!((scheme.as_str(), *port), ("https", "443") | ("http", "80")));
        let host = match host.to_ascii_lowercase().as_str() {
            // Their SSH endpoints over port 443.
            "ssh.github.com" => "github.com".to_string(),
            "altssh.gitlab.com" => "gitlab.com".to_string(),
            host => host.to_string(),
        };
        let path = path.trim_end_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        if host.is_empty() || path.is_empty() {
            return None;
        }
        let web = matches!(scheme.as_str(), "http" | "https");
        let server = match port.filter(|_| web) {
            Some(port) => format!("{scheme}://{host}:{port}"),
            None if web => format!("{scheme}://{host}"),
            None => format!("https://{host}"),
        };
        Some(Self {
            host,
            path: path.to_string(),
            user: user.map(str::to_string),
            web,
            server,
        })
    }

    /// Takes the web server's address from `known`, a server of the same host,
    /// for an ssh remote, which does not say it.
    pub(super) fn learn_server(&mut self, known: Option<&url::Url>) {
        if let Some(known) = known
            && !self.web
            && known.host_str() == Some(self.host.as_str())
        {
            self.server = known.origin().ascii_serialization();
        }
    }

    /// Whether both lead to one repository. Two http(s) remotes also have to
    /// be on the same server; an ssh remote's port says nothing about the web
    /// server's.
    pub(super) fn same_repository(&self, other: &Self) -> bool {
        self.host == other.host
            && self.path.eq_ignore_ascii_case(&other.path)
            && (!(self.web && other.web) || self.server == other.server)
    }
}

/// A repository on the service that hosts it.
#[async_trait(?Send)]
pub(super) trait Forge: std::fmt::Debug {
    fn host(&self) -> &str;

    /// The repository's path on the host, as `owner/name`.
    fn path(&self) -> String;

    /// The address of this repository in a browser.
    fn page(&self) -> String;

    /// The GitHub repository this is, if it is one.
    fn github(&self) -> Option<&GithubRepo> {
        None
    }

    /// The number of a pull request as the service writes it, and links it.
    fn reference(&self, number: u64) -> String {
        format!("#{number}")
    }

    /// What messages call pull request `number`.
    fn label(&self, number: u64) -> String {
        format!("pull request {}", self.reference(number))
    }

    /// `text` as it is sent, with whatever the service would act on made
    /// harmless. Writing what this returned again leaves it as it is.
    fn harmless(&self, text: &str) -> String {
        text.to_string()
    }

    /// What has to be set up for a ticked rebase box to do something.
    fn rebase_setup(&self) -> &'static str;

    /// The environment variables that can hold the token this run writes with.
    fn token_vars(&self) -> &'static [&'static str] {
        &[]
    }

    /// The name and email address to commit as in a CI job whose checkout has
    /// none.
    async fn ci_identity(&self) -> Result<Identity>;

    /// Whether the git remote URL `remote` names this repository.
    fn is_at(&self, remote: &str) -> bool;

    /// Fails unless there is a token for the API, which `what` needs.
    fn check_token(&self, what: &str) -> Result<()>;

    /// Lets the git command `cmd` sign in to the host with mise's token where
    /// git has no credentials of its own. With `reset`, git's own are not
    /// asked, as something mise ran could have changed them.
    fn authenticate(&self, cmd: &mut Command, reset: bool);

    /// The id of the CI run this is, if it is one of this repository's.
    fn ci_run(&self) -> Option<u64>;

    /// The address that the id of a CI run follows.
    fn ci_runs_page(&self) -> String;

    /// Turns on auto-merge for `pull` at `head`, with the first merge method
    /// the repository allows. Only warns when it cannot: the pull request is
    /// published either way.
    async fn enable_auto_merge(&self, pull: &PullRequest, head: &str);

    /// Turns off auto-merge for `pull`, if it is on.
    async fn disable_auto_merge(&self, pull: &PullRequest) -> Result<()>;

    /// Whether the service leaves auto-merge on when someone else pushes to the
    /// branch, so that mise has to turn it off.
    fn keeps_auto_merge(&self) -> bool {
        false
    }

    async fn pull(&self, number: u64) -> Result<PullRequest>;

    /// The branches of pull request `number`.
    async fn pull_branches(&self, number: u64) -> Result<PullBranches>;

    async fn open_new_pull(&self, target: &Target, title: &str, body: &str) -> Result<PullRequest>;

    async fn edit_pull(&self, number: u64, edit: PullEdit<'_>) -> Result<PullRequest>;

    /// Labels pull request `number`, which creates the label when there is none.
    /// Only warns when it cannot: the token may not be allowed to.
    async fn add_label(&self, number: u64, label: &str);

    /// The open pull request from `branch` to `base`, if there is one.
    async fn open_pull(&self, branch: &str, base: &str) -> Result<Option<PullRequest>>;

    /// A branch other than `base` that an open pull request from `branch`
    /// targets.
    async fn other_base(&self, branch: &str, base: &str) -> Result<Option<String>>;

    /// The number and branch of each open pull request to `base` that mise
    /// opened from a branch of this repository.
    async fn open_mise_pulls(&self, base: &str) -> Result<Vec<(u64, String)>>;

    /// A page of the closed pull requests from `branch` to `base`, the latest
    /// first, without the merged ones, and whether there can be more pages.
    async fn closed_pulls(
        &self,
        branch: &str,
        base: &str,
        page: usize,
    ) -> Result<(Vec<PullRequest>, bool)>;

    /// The commits of pull request `number` that its base lacks. None when
    /// they fill a page, which mise's commit and its fixups cannot.
    async fn pull_commits(&self, number: u64) -> Result<Option<Vec<PullCommit>>>;

    /// How many commits pull request `number` has, at `head` where the service
    /// can count for a commit.
    async fn commit_count(&self, number: u64, head: &str) -> Result<u64>;

    /// The commit pull request `number` is at.
    async fn head(&self, number: u64) -> Result<String>;

    /// Whether pull request `number` has merge conflicts. One the service
    /// doesn't settle counts as having none: the next run looks again.
    async fn has_conflicts(&self, number: u64) -> Result<bool>;

    /// Whether pull request `number` changes a file that defines a workflow.
    async fn changes_workflows(&self, number: u64) -> Result<bool>;

    /// Whether `commit` is `base` or one of its ancestors, as the service sees
    /// them. It can't compare a commit it doesn't have.
    async fn contains(&self, base: &str, commit: &str) -> Result<bool>;

    /// The comments of pull request `number`.
    async fn comments(&self, number: u64) -> Result<Vec<Comment>>;

    /// Comment `id` of pull request `number` as it is now.
    async fn read_comment(&self, number: u64, id: u64) -> Result<Comment>;

    async fn edit_comment(&self, number: u64, id: u64, body: &str) -> Result<()>;

    /// Comments on pull request `number`.
    async fn comment(&self, number: u64, body: &str) -> Result<()>;

    /// Whether someone the repository let in wrote `comment`.
    async fn is_trusted(&self, comment: &Comment) -> Result<bool>;

    /// Whether this run's token comments as `user`.
    async fn comments_as(&self, user: Option<&User>) -> Result<bool>;

    /// The number and text of the open issue that is the dependency dashboard,
    /// which starts with `marker`. The newest if there are several: an old one
    /// that someone reopened does not take over from the one that replaced it.
    /// Anyone can open an issue that looks like it, so only one by someone the
    /// repository let in counts.
    async fn dashboard(&self, marker: &str) -> Result<Option<(u64, String)>>;

    async fn open_issue(&self, title: &str, body: &str) -> Result<()>;

    async fn edit_issue(&self, number: u64, body: &str) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct User {
    pub login: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    /// The user's number, where the service names users by it.
    #[serde(skip)]
    pub id: Option<u64>,
}

/// A run in a group's `dir` gets those whose box it answers as JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(in crate::cli) struct Comment {
    pub id: u64,
    pub body: Option<String>,
    #[serde(skip)]
    pub(super) user: Option<User>,
    /// What the author is to the repository, where the service says so.
    #[serde(skip)]
    pub association: String,
    pub updated_at: Option<String>,
}

/// The comments on a pull request that hold something mise writes, such as a
/// rebase box.
#[derive(Default)]
pub(super) struct MiseComments {
    /// The ones by the pull request's author. Runs that overlapped may each
    /// have commented one.
    pub own: Vec<Comment>,
    /// Whether someone else the repository let in commented one.
    pub other: bool,
}

#[derive(Debug)]
pub(super) struct PullRequest {
    pub number: u64,
    pub user: Option<User>,
    pub html_url: String,
    pub body: Option<String>,
    /// What else than its number the API names it by.
    pub id: Option<String>,
    /// Whether auto-merge is on.
    pub merges_automatically: bool,
}

impl PullRequest {
    /// Whether mise wrote this pull request's description.
    pub(super) fn is_mise(&self) -> bool {
        self.body.as_deref().is_some_and(is_mise_body)
    }

    /// Whether mise turned auto-merge off since it wrote this description, so that
    /// it is someone else who turned it on again.
    pub(super) fn is_left_for_review(&self) -> bool {
        let body = self.body.as_deref();
        body.is_some_and(|body| body.contains(REVIEW_MARKER))
    }
}

/// Whether mise wrote the description `body`.
pub(super) fn is_mise_body(body: &str) -> bool {
    body.contains(BODY_MARKER)
}

/// The description `body` without the note that mise turned auto-merge off.
pub(super) fn without_review_marker(body: &str) -> &str {
    let body = body.trim_end();
    body.strip_suffix(REVIEW_MARKER).unwrap_or(body).trim_end()
}

/// The description `body` with that note.
pub(super) fn with_review_marker(body: &str) -> String {
    format!("{}\n{REVIEW_MARKER}\n", without_review_marker(body))
}

/// A pull request with where it comes from and goes to.
pub(super) struct PullBranches {
    pub open: bool,
    /// Whether it comes from a branch of the repository it is in.
    pub same_repository: bool,
    pub body: String,
    pub user: Option<User>,
    pub branch: String,
    pub base: String,
}

/// What to change of a pull request.
#[derive(Default)]
pub(super) struct PullEdit<'a> {
    pub title: Option<&'a str>,
    pub body: Option<&'a str>,
    /// Whether to open or close it.
    pub open: Option<bool>,
}

/// A commit of a pull request.
#[derive(Debug)]
pub(super) struct PullCommit {
    pub sha: String,
    pub message: String,
    /// The email address of its author.
    pub author: String,
    /// None where the service does not say; [`super::GitRepo::read_commits`]
    /// asks git then.
    pub tree: Option<String>,
    /// Only right with `tree`.
    pub parents: usize,
}

impl dyn Forge + '_ {
    /// The target's open pull request. With `only`, another one than that
    /// counts as none, so that a run for one leaves its successor alone.
    pub(super) async fn open_target_pull(
        &self,
        target: &Target,
        only: Option<u64>,
    ) -> Result<Option<PullRequest>> {
        let open = self.open_pull(&target.branch, &target.base).await?;
        Ok(open.filter(|pull| only.is_none_or(|number| pull.number == number)))
    }

    /// Notes in the description of pull request `number` that mise turned off its
    /// auto-merge.
    pub(super) async fn mark_left_for_review(&self, number: u64) -> Result<()> {
        let pull = self.pull(number).await?;
        if !pull.is_mise() || pull.is_left_for_review() {
            return Ok(());
        }
        let body = pull.body.unwrap_or_default();
        let body = with_review_marker(&body);
        let edit = PullEdit {
            body: Some(&body),
            ..Default::default()
        };
        self.edit_pull(number, edit).await?;
        Ok(())
    }

    /// Unticks the rebase box of pull request `number`, if mise wrote its
    /// description and the box is ticked.
    pub(super) async fn untick_rebase(&self, number: u64, seen: &str) -> Result<()> {
        let pull = self.pull(number).await?;
        if !pull.is_mise() {
            return Ok(());
        }
        let Some(body) = pull.body.as_deref().filter(|body| rebase_ticked(body)) else {
            return Ok(());
        };
        // This run can have added its own note to the description since.
        if without_review_marker(body) != without_review_marker(seen) {
            debug!(
                "the description of {} changed during the run, so its rebase box was left as it is",
                self.label(number)
            );
            return Ok(());
        }
        let edit = PullEdit {
            body: Some(&untick_rebase(body)),
            ..Default::default()
        };
        self.edit_pull(number, edit).await?;
        Ok(())
    }

    /// The comments of pull request `number` that hold a rebase box. Only one
    /// by `author`, who opened the pull request, counts: anyone can comment,
    /// and only they and those with write access can tick theirs.
    pub(super) async fn rebase_comment(
        &self,
        number: u64,
        author: Option<&User>,
    ) -> Result<MiseComments> {
        self.comments_with(number, author, has_rebase_box).await
    }

    /// The comments of pull request `number` whose text `wanted` accepts,
    /// told apart by whether `author` wrote them.
    async fn comments_with(
        &self,
        number: u64,
        author: Option<&User>,
        wanted: impl Fn(&str) -> bool,
    ) -> Result<MiseComments> {
        let mut found = MiseComments::default();
        for comment in self.comments(number).await? {
            if !comment.body.as_deref().is_some_and(&wanted) {
                continue;
            }
            if author.is_some() && comment.user.as_ref() == author {
                found.own.push(comment);
            } else if !found.other {
                found.other = self.is_trusted(&comment).await?;
            }
        }
        Ok(found)
    }

    /// The boxes the author commented on the open pull request mise made for
    /// `branch`.
    pub(super) async fn rebase_boxes(&self, branch: &str, base: &str) -> Result<Vec<Comment>> {
        match self.open_pull(branch, base).await? {
            Some(pull) if pull.is_mise() => {
                let found = self.rebase_comment(pull.number, pull.user.as_ref());
                Ok(found.await?.own)
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Comments the rebase box on mise's pull request `pull` if it has none.
    /// Resets those of `answered` that have not changed since they were read,
    /// once the pull request holds a new commit.
    /// Only warns when it cannot: the pull request is published either way.
    pub(super) async fn offer_rebase(&self, pull: &PullRequest, base: &str, answered: &[Comment]) {
        if !pull.is_mise() {
            return;
        }
        let offer = async {
            let found = self.rebase_comment(pull.number, pull.user.as_ref()).await?;
            let wanted = rebase_box(base, self.rebase_setup());
            if !found.own.is_empty() {
                let stale = answered
                    .iter()
                    .filter(|comment| comment.body.as_deref() != Some(wanted.as_str()));
                // One that cannot be reset must not leave the rest ticked.
                let mut done = Ok(());
                for comment in stale {
                    done = done.and(
                        self.replace_comment(pull.number, comment, &wanted)
                            .await
                            .map(drop),
                    );
                }
                return done;
            }
            // Someone else's box does not count. When this run's token is not
            // the author's either, another comment from each run would not
            // count.
            if found.other && !self.comments_as(pull.user.as_ref()).await? {
                debug!(
                    "{} has a rebase box its author did not comment, and this token is not theirs, so no other was added",
                    self.label(pull.number)
                );
                return Ok(());
            }
            self.comment(pull.number, &wanted).await
        };
        if let Err(err) = offer.await {
            warn!(
                "could not update the rebase box of {}: {err:#}",
                self.label(pull.number)
            );
        }
    }

    /// Writes the comment on `pull` that holds the release notes, or edits it.
    /// `body` makes its text from the one it has. Without notes (`empty`) only
    /// a comment that is there already changes.
    pub(super) async fn put_notes(
        &self,
        pull: &PullRequest,
        body: impl Fn(&str) -> String,
        empty: bool,
    ) -> Result<()> {
        let found = self
            .comments_with(pull.number, pull.user.as_ref(), |body| {
                body.starts_with(notes::MARKER)
            })
            .await?;
        if let Some(comment) = found.own.first() {
            let now = comment.body.as_deref().unwrap_or_default();
            let body = self.harmless(&body(now));
            // GitHub can send a comment back without its last line break.
            return match now.replace("\r\n", "\n").trim_end() == body.trim_end() {
                true => Ok(()),
                false => self.edit_comment(pull.number, comment.id, &body).await,
            };
        }
        // As with the rebase box, a token that is not the author's would add
        // another comment on each run.
        if empty || (found.other && !self.comments_as(pull.user.as_ref()).await?) {
            return Ok(());
        }
        self.comment(pull.number, &body("")).await
    }

    /// Unticks the box in `seen`, unless the comment changed since. Returns
    /// whether it did.
    pub(super) async fn untick_comment(&self, number: u64, seen: &Comment) -> Result<bool> {
        let body = untick_rebase(seen.body.as_deref().unwrap_or_default());
        self.replace_comment(number, seen, &body).await
    }

    /// Writes `body` over the comment `seen`, unless it changed since it was
    /// read, as when someone ticks its box in the meantime. Returns whether it
    /// did.
    async fn replace_comment(&self, number: u64, seen: &Comment, body: &str) -> Result<bool> {
        let comment = self.read_comment(number, seen.id).await?;
        if comment.body != seen.body || comment.updated_at != seen.updated_at {
            debug!("a rebase box changed during the run, so it was left as it is");
            return Ok(false);
        }
        self.edit_comment(number, seen.id, body).await?;
        Ok(true)
    }

    /// Closes pull request `number`, which has nothing left to update. Its
    /// description no longer names its updates, which would read as someone
    /// turning them down. Returns the description before and after, or none
    /// when someone closed it first, which does turn them down, or when it no
    /// longer goes to `base`.
    pub(super) async fn close(&self, number: u64, base: &str) -> Result<Option<(String, String)>> {
        // Read now: another run may have updated it since this one looked. An
        // edit between the two requests is still lost, as the API takes no
        // condition on one.
        let pull = self.pull_branches(number).await?;
        if !pull.open || pull.base != base {
            return Ok(None);
        }
        let before = pull.body;
        let after = closed::without_updates(&before);
        let body = (after != before).then_some(after.as_str());
        self.set_open(number, false, body).await?;
        Ok(Some((before, after)))
    }

    /// Reopens pull request `number`, and gives it back the description it had
    /// before `close`, unless someone changed it since.
    pub(super) async fn reopen(
        &self,
        number: u64,
        (before, after): &(String, String),
    ) -> Result<()> {
        // Opening it again matters more than its description.
        let ours = before != after
            && match self.pull(number).await {
                Ok(pull) => pull.body.as_ref() == Some(after),
                Err(err) => {
                    warn!(
                        "could not read the description of {}, leaving it as it is: {err:#}",
                        self.reference(number)
                    );
                    false
                }
            };
        self.set_open(number, true, ours.then_some(before.as_str()))
            .await
    }

    async fn set_open(&self, number: u64, open: bool, body: Option<&str>) -> Result<()> {
        let edit = PullEdit {
            open: Some(open),
            body,
            ..Default::default()
        };
        self.edit_pull(number, edit).await?;
        Ok(())
    }

    /// Fails when `branch` is already the head of an open pull request
    /// against another base: pushing would change what that one shows.
    pub(super) async fn check_base(&self, branch: &str, base: &str) -> Result<()> {
        if let Some(other) = self.other_base(branch, base).await? {
            bail!(
                "{branch} already has a pull request against {other}; pass --pr-branch to update {base} from another branch"
            );
        }
        Ok(())
    }

    /// Updates the target's open pull request, or opens one. None when `known`,
    /// the one that was open before the push, closed since: it gets no other in
    /// its place. A `rebase`, which redoes that one, fails then.
    pub(super) async fn open_or_update(
        &self,
        target: &Target,
        title: &str,
        body: &str,
        known: Option<u64>,
        rebase: bool,
    ) -> Result<Option<PullRequest>> {
        let Target { branch, base } = target;
        let existing = self.open_pull(branch, base).await?;
        if let Some(number) = known
            && existing.as_ref().map(|pr| pr.number) != Some(number)
        {
            if rebase {
                bail!(
                    "{} closed while it was rebased, so no pull request was opened or updated; {branch} already holds the rebased commit",
                    self.label(number)
                );
            }
            info!(
                "{} was closed while {branch} was pushed, so no other was opened",
                self.label(number)
            );
            return Ok(None);
        }
        if let Some(existing) = existing {
            // A pull request someone else opened keeps its title and
            // description, so mise never marks one as its own.
            if !existing.is_mise() {
                info!(
                    "{} was not opened by mise, so its title and description were left as they are",
                    self.label(existing.number)
                );
                return Ok(Some(existing));
            }
            info!("updating {}", self.label(existing.number));
            let edit = PullEdit {
                title: Some(title),
                body: Some(body),
                ..Default::default()
            };
            return self.edit_pull(existing.number, edit).await.map(Some);
        }
        info!("opening a pull request from {branch} to {base}");
        self.open_new_pull(target, title, body).await.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_services_are_known() {
        for (remote, expected) in [
            ("https://github.com/jdx/mise.git", Service::GitHub),
            ("git@ssh.github.com:jdx/mise.git", Service::GitHub),
            ("https://acme.ghe.com/team/app", Service::GitHub),
            ("https://gitlab.com/team/app", Service::GitLab),
            ("https://codeberg.org/team/app", Service::Forgejo),
        ] {
            let address = Address::parse(remote).unwrap();
            assert_eq!(service(&address).unwrap(), expected, "{remote}");
        }
    }
}
