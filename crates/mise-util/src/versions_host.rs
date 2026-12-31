//! The mise-versions host: GitHub release and attestation mirrors.

use crate::github::GithubRelease;
use crate::http;
use crate::http::HTTP_FETCH;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use jdx_err::bail;
use mise_settings::Settings;
use mise_sigstore::Attestation;
use reqwest::header::{HeaderMap, HeaderValue, USER_AGENT};
use std::{
    collections::HashSet,
    sync::{
        LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};

/// Headers for every request to mise-versions, and to the other jdx.dev hosts
/// whose request logs count users (mise-java, mise.jdx.dev's release index). In
/// CI they add `x-mise-ci: true` and a trailing ` ci` token on the User-Agent,
/// which the logs record so CI traffic can be left out of usage counts.
pub static VERSIONS_HOST_HEADERS: LazyLock<HeaderMap> =
    LazyLock::new(|| versions_host_headers(*crate::env::IS_CI, crate::user_agent::get()));

fn versions_host_headers(ci: bool, user_agent: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if ci {
        headers.insert("x-mise-ci", HeaderValue::from_static("true"));
        if let Ok(user_agent) = HeaderValue::from_str(&format!("{user_agent} ci")) {
            headers.insert(USER_AGENT, user_agent);
        }
    }
    headers
}

/// The most release-list pages mise-versions serves.
pub const GITHUB_RELEASES_MAX_PAGES: usize = 10;

/// One page of a repository's releases from mise-versions.
#[derive(serde::Deserialize)]
pub struct GithubReleasesPage {
    /// GitHub's order, drafts removed.
    pub releases: Vec<GithubRelease>,
    /// The page to request next, or `None` when there is none to request
    /// here. Counted before drafts were removed, so a short page is not
    /// necessarily the last.
    pub next_page: Option<u32>,
    /// More releases exist than mise-versions serves; the rest are GitHub's.
    #[serde(default)]
    pub truncated: bool,
}

/// A public repository's whole release or tag list from mise-versions, in
/// GitHub's REST order (format 1 of jdx/mise-versions'
/// `docs/github-versions.md`). Entries carry no assets.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct GithubVersionsList {
    /// `releases` or `tags`.
    pub source: String,
    /// When mise-versions last read page 1 of the list from GitHub.
    pub fetched_at: Option<String>,
    #[serde(default)]
    pub releases: Vec<GithubListedRelease>,
    #[serde(default)]
    pub tags: Vec<GithubListedTag>,
    /// The list is a newest-first prefix; older entries exist.
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct GithubListedRelease {
    pub tag: String,
    /// `published_at`, or `created_at` without one.
    pub date: Option<String>,
    pub prerelease: bool,
    pub asset_count: u32,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct GithubListedTag {
    pub tag: String,
    /// The tagged commit's committer date.
    pub date: Option<String>,
}

/// Which whole list to read with [`github_versions_list`].
#[derive(Debug, Clone, Copy)]
pub enum GithubList<'a> {
    Releases,
    Tags,
    /// The releases carrying an asset with exactly this name.
    ReleasesWithAsset(&'a str),
}

/// One page (100 tags) of a repository's tags from mise-versions.
#[derive(serde::Deserialize)]
pub struct GithubTagsPage {
    /// GitHub's order: by name, highest version first.
    pub tags: Vec<GithubMirroredTag>,
    pub next_page: Option<u32>,
    /// More tags exist than mise-versions serves.
    #[serde(default)]
    pub truncated: bool,
}

#[derive(serde::Deserialize)]
pub struct GithubMirroredTag {
    pub name: String,
    /// The tagged commit's committer date, sent only when asked for.
    #[serde(default)]
    pub date: Option<String>,
}

/// One entry of a repository directory, as GitHub's contents API lists it.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct GithubContentsEntry {
    pub name: String,
    /// `file`, `dir`, `symlink` or `submodule`.
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(serde::Deserialize)]
struct AttestationsResponse {
    attestations: Vec<Attestation>,
}

#[derive(Clone, Copy)]
pub struct VersionsHostLogContext<'a> {
    endpoint: &'static str,
    tool: Option<&'a str>,
    repo: Option<&'a str>,
    tag: Option<&'a str>,
    digest: Option<&'a str>,
    page: Option<u32>,
}

impl<'a> VersionsHostLogContext<'a> {
    pub fn version_list(tool: &'a str) -> Self {
        Self {
            endpoint: "version_list",
            tool: Some(tool),
            repo: None,
            tag: None,
            digest: None,
            page: None,
        }
    }

    /// The archive list of the artifact whose sha256 is `digest`.
    pub fn archive_list(digest: &'a str) -> Self {
        Self {
            endpoint: "archive_list",
            tool: None,
            repo: None,
            tag: None,
            digest: Some(digest),
            page: None,
        }
    }

    fn github_release(repo: &'a str, tag: &'a str) -> Self {
        Self {
            endpoint: "github_release",
            tool: None,
            repo: Some(repo),
            tag: Some(tag),
            digest: None,
            page: None,
        }
    }

    fn github_releases(repo: &'a str, page: u32) -> Self {
        Self {
            endpoint: "github_releases",
            tool: None,
            repo: Some(repo),
            tag: None,
            digest: None,
            page: Some(page),
        }
    }

    fn github_tags(repo: &'a str, page: u32) -> Self {
        Self {
            endpoint: "github_tags",
            tool: None,
            repo: Some(repo),
            tag: None,
            digest: None,
            page: Some(page),
        }
    }

    fn github_repo(endpoint: &'static str, repo: &'a str) -> Self {
        Self {
            endpoint,
            tool: None,
            repo: Some(repo),
            tag: None,
            digest: None,
            page: None,
        }
    }

    fn github_attestations(repo: &'a str, digest: &'a str) -> Self {
        Self {
            endpoint: "github_attestations",
            tool: None,
            repo: Some(repo),
            tag: None,
            digest: Some(digest),
            page: None,
        }
    }

    fn fields(&self) -> String {
        let mut fields = format!("endpoint={}", self.endpoint);
        if let Some(tool) = self.tool {
            fields.push_str(&format!(" tool={}", log_value(tool)));
        }
        if let Some(repo) = self.repo {
            fields.push_str(&format!(" repo={}", log_value(repo)));
        }
        if let Some(tag) = self.tag {
            fields.push_str(&format!(" tag={}", log_value(tag)));
        }
        if let Some(digest) = self.digest {
            fields.push_str(&format!(" digest={}", log_value(digest)));
        }
        if let Some(page) = self.page {
            fields.push_str(&format!(" page={page}"));
        }
        fields
    }
}

pub fn log_value(value: &str) -> String {
    if value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b':' | b'@'))
    {
        value.to_string()
    } else {
        format!("{:?}", value)
    }
}

pub fn log_versions_host_trace(ctx: VersionsHostLogContext<'_>, outcome: &str, extra: &str) {
    if extra.is_empty() {
        trace!("mise-versions {} outcome={outcome}", ctx.fields());
    } else {
        trace!("mise-versions {} outcome={outcome} {extra}", ctx.fields());
    }
}

pub fn log_versions_host_warn(ctx: VersionsHostLogContext<'_>, outcome: &str, extra: &str) {
    if extra.is_empty() {
        warn!("mise-versions {} outcome={outcome}", ctx.fields());
    } else {
        warn!("mise-versions {} outcome={outcome} {extra}", ctx.fields());
    }
}

/// Fetch cached public GitHub release metadata from the versions host.
///
/// This endpoint is intentionally shaped like GitHub's release object so the
/// normal backend asset-selection code remains authoritative on the client.
///
/// `Ok(None)` when the mirror does not apply to `repo`, or answered 404 (a
/// private or missing repository, or no such tag). A failed request or an
/// answer that does not check out is an error: the caller must not take it
/// as "not found". A release without assets is returned as it is; GitHub
/// returns those too (kubernetes and terraform publish binaries elsewhere).
pub async fn github_release(repo: &str, tag: &str) -> jdx_err::Result<Option<GithubRelease>> {
    if !enabled_for_github_repo(repo) || github_release_is_url_replaced(repo, tag) {
        return Ok(None);
    }

    let Some((owner, repo_name)) = split_github_repo(repo) else {
        return Ok(None);
    };
    let url = format!(
        "https://mise-versions.jdx.dev/api/github/repos/{}/{}/releases/{}",
        encode_path_segment(owner),
        encode_path_segment(repo_name),
        encode_path_segment(tag)
    );

    let ctx = VersionsHostLogContext::github_release(repo, tag);
    let Some(mut release) = fetch_json_unless_not_found::<GithubRelease>(&url, ctx).await? else {
        return Ok(None);
    };
    if !valid_github_release_tag(&release, tag) {
        log_versions_host_trace(
            ctx,
            "tag_mismatch",
            &format!("returned_tag={}", log_value(&release.tag_name)),
        );
        bail!(
            "mise-versions answered for {repo}@{tag} with release {}",
            release.tag_name
        );
    }
    if let Err(asset) = pin_github_release_assets(&mut release, owner, repo_name) {
        log_versions_host_trace(
            ctx,
            "invalid_asset_url",
            &format!("asset={}", log_value(&asset)),
        );
        bail!("mise-versions listed asset {asset} of {repo}@{tag} at an unexpected URL");
    }
    log_versions_host_trace(ctx, "success", "");
    Ok(Some(release))
}

/// Fetch one page (100 releases) of a public repository's release list from
/// the versions host, shaped like GitHub's so the caller's filtering stays
/// authoritative. `Ok(None)` and errors as in [`github_release`].
pub async fn github_releases(repo: &str, page: u32) -> jdx_err::Result<Option<GithubReleasesPage>> {
    if !enabled_for_github_repo(repo) {
        return Ok(None);
    }

    let Some((owner, repo_name)) = split_github_repo(repo) else {
        return Ok(None);
    };
    let url = github_releases_url(owner, repo_name, page);
    let ctx = VersionsHostLogContext::github_releases(repo, page);
    let Some(mut list) = fetch_json_unless_not_found::<GithubReleasesPage>(&url, ctx).await? else {
        return Ok(None);
    };
    if list.next_page.is_some_and(|next| next != page + 1) {
        log_versions_host_trace(ctx, "invalid_next_page", "");
        bail!("mise-versions pointed page {page} of {repo}'s releases at an unexpected next page");
    }
    if let Err(tag) = pin_listed_releases(&mut list, owner, repo_name) {
        log_versions_host_trace(ctx, "invalid_release", &format!("tag={}", log_value(&tag)));
        bail!("mise-versions listed release {tag} of {repo} with an unexpected asset URL");
    }
    log_versions_host_trace(ctx, "success", &format!("releases={}", list.releases.len()));
    Ok(Some(list))
}

/// Fetch a public repository's whole release or tag list from the versions
/// host. These are static files baked at deploy time, so most requests never
/// reach its Worker. `Ok(None)` and errors as in [`github_release`]; also
/// `Ok(None)` for a name the list paths can't spell.
pub async fn github_versions_list(
    repo: &str,
    list: GithubList<'_>,
) -> jdx_err::Result<Option<GithubVersionsList>> {
    if !enabled_for_github_repo(repo) {
        return Ok(None);
    }
    let Some(url) = github_versions_list_url(repo, list) else {
        return Ok(None);
    };
    let ctx = VersionsHostLogContext::github_repo("github_versions_list", repo);
    let Some(found) = fetch_json_unless_not_found::<GithubVersionsList>(&url, ctx).await? else {
        return Ok(None);
    };
    let expected = match list {
        GithubList::Tags => "tags",
        GithubList::Releases | GithubList::ReleasesWithAsset(_) => "releases",
    };
    if found.source != expected {
        bail!(
            "mise-versions answered {url} with a list of {}",
            found.source
        );
    }
    log_versions_host_trace(
        ctx,
        "success",
        &format!(
            "entries={} truncated={}",
            found.releases.len() + found.tags.len(),
            found.truncated
        ),
    );
    Ok(Some(found))
}

/// `/data/github/{owner}/{repo}/…`, lowercase as the files are baked, or
/// `None` for a name or asset those paths don't allow.
fn github_versions_list_url(repo: &str, list: GithubList<'_>) -> Option<String> {
    let (owner, name) = split_github_repo(repo)?;
    let part = |s: &str| {
        let s = s.to_ascii_lowercase();
        let valid = !s.is_empty()
            && s != "."
            && s != ".."
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
        valid.then_some(s)
    };
    let (owner, name) = (part(owner)?, part(name)?);
    let file = match list {
        GithubList::Releases => "releases.json".to_string(),
        GithubList::Tags => "tags.json".to_string(),
        GithubList::ReleasesWithAsset(asset) => {
            let valid = (1..=255).contains(&asset.len())
                && asset.chars().all(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '@' | '~' | '-')
                });
            if !valid {
                return None;
            }
            format!("assets/{asset}/releases.json")
        }
    };
    Some(format!(
        "https://mise-versions.jdx.dev/data/github/{owner}/{name}/{file}"
    ))
}

/// Fetch one page of a public repository's tags from the versions host, with
/// each tagged commit's date when `dates` is set. `Ok(None)` and errors as in
/// [`github_release`].
pub async fn github_tags(
    repo: &str,
    page: u32,
    dates: bool,
) -> jdx_err::Result<Option<GithubTagsPage>> {
    if !enabled_for_github_repo(repo) {
        return Ok(None);
    }
    let Some((owner, repo_name)) = split_github_repo(repo) else {
        return Ok(None);
    };
    let url = github_tags_url(owner, repo_name, page, dates);
    let ctx = VersionsHostLogContext::github_tags(repo, page);
    let Some(list) = fetch_json_unless_not_found::<GithubTagsPage>(&url, ctx).await? else {
        return Ok(None);
    };
    if list.next_page.is_some_and(|next| next != page + 1) {
        log_versions_host_trace(ctx, "invalid_next_page", "");
        bail!("mise-versions pointed page {page} of {repo}'s tags at an unexpected next page");
    }
    log_versions_host_trace(ctx, "success", &format!("tags={}", list.tags.len()));
    Ok(Some(list))
}

fn github_tags_url(owner: &str, repo: &str, page: u32, dates: bool) -> String {
    format!(
        "https://mise-versions.jdx.dev/api/github/repos/{}/{}/tags?page={page}{}",
        encode_path_segment(owner),
        encode_path_segment(repo),
        if dates { "&dates=1" } else { "" }
    )
}

/// List the directory `path` of a public repository at `commit`, a full
/// commit SHA, from the versions host. `Ok(None)` and errors as in
/// [`github_release`]; a `path` naming a file is a 404.
pub async fn github_contents(
    repo: &str,
    commit: &str,
    path: &str,
) -> jdx_err::Result<Option<Vec<GithubContentsEntry>>> {
    if !enabled_for_github_repo(repo) {
        return Ok(None);
    }
    let Some((owner, repo_name)) = split_github_repo(repo) else {
        return Ok(None);
    };
    let url = github_contents_url(owner, repo_name, commit, path);
    let ctx = VersionsHostLogContext::github_repo("github_contents", repo);
    let entries = fetch_json_unless_not_found(&url, ctx).await?;
    if let Some(entries) = &entries {
        let entries: &Vec<GithubContentsEntry> = entries;
        log_versions_host_trace(ctx, "success", &format!("entries={}", entries.len()));
    }
    Ok(entries)
}

fn github_contents_url(owner: &str, repo: &str, commit: &str, path: &str) -> String {
    let path = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(encode_path_segment)
        .collect::<Vec<_>>()
        .join("/");
    format!(
        "https://mise-versions.jdx.dev/api/github/repos/{}/{}/contents/{path}?ref={}",
        encode_path_segment(owner),
        encode_path_segment(repo),
        encode_path_segment(commit),
    )
}

/// One file of an agent skill from mise-versions.
#[derive(Debug, PartialEq, Eq)]
pub struct GithubSkillFile {
    /// Relative to the skill's directory, with `/` between its parts. The host
    /// chose it, so it is not known to stay inside that directory.
    pub path: String,
    pub content: Vec<u8>,
}

#[derive(serde::Deserialize)]
struct SkillResponse {
    files: Vec<EncodedSkillFile>,
}

#[derive(serde::Deserialize)]
struct EncodedSkillFile {
    path: String,
    content: String,
}

/// Largest answer [`github_skill`] takes, since it is held in memory before its
/// files can be checked. mise-versions serves skills of up to 2 MiB, which is
/// under 3 MiB as base64.
const MAX_SKILL_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Every file of the agent skill in the directory `path` (empty for the root)
/// of a public repository at `commit`, a full SHA-1, in one request. `Ok(None)`
/// is a 404: mise-versions serves only what is a skill, within limits on its
/// size, so it says nothing about whether the directory exists. Errors as in
/// [`github_release`].
///
/// Agents follow what a skill says, so the files are not to be used before they
/// match a digest that did not come from this host.
pub async fn github_skill(
    repo: &str,
    commit: &str,
    path: &str,
) -> jdx_err::Result<Option<Vec<GithubSkillFile>>> {
    if !enabled_for_github_repo(repo) {
        return Ok(None);
    }
    let Some((owner, repo_name)) = split_github_repo(repo) else {
        return Ok(None);
    };
    let url = github_skill_url(owner, repo_name, commit, path);
    let ctx = VersionsHostLogContext::github_repo("github_skill", repo);
    let Some(response) =
        fetch_json_within::<SkillResponse>(&url, ctx, MAX_SKILL_BODY_BYTES).await?
    else {
        return Ok(None);
    };
    let files = response
        .files
        .into_iter()
        .map(|file| {
            let content = BASE64_STANDARD
                .decode(&file.content)
                .map_err(|err| jdx_err::err!("invalid response from {url}: {err}"))?;
            Ok(GithubSkillFile {
                path: file.path,
                content,
            })
        })
        .collect::<jdx_err::Result<Vec<_>>>()?;
    log_versions_host_trace(ctx, "success", &format!("files={}", files.len()));
    Ok(Some(files))
}

fn github_skill_url(owner: &str, repo: &str, commit: &str, path: &str) -> String {
    let mut url = format!(
        "https://mise-versions.jdx.dev/api/github/repos/{}/{}/skill/{}",
        encode_path_segment(owner),
        encode_path_segment(repo),
        encode_path_segment(&commit.to_ascii_lowercase()),
    );
    for segment in path.split('/').filter(|segment| !segment.is_empty()) {
        url.push('/');
        url.push_str(&encode_path_segment(segment));
    }
    url
}

/// What mise-versions says about a packslip project's signed release list.
#[derive(Debug, PartialEq, Eq)]
pub enum PackslipList {
    /// The repository's default branch has no list at that path.
    Absent,
    /// The list's exact text, which the caller verifies as it would the file
    /// from GitHub.
    Present(String),
}

#[derive(serde::Deserialize)]
struct PackslipListResponse {
    present: bool,
    text: Option<String>,
}

/// A packslip project's signed release list, from mise-versions rather than
/// raw.githubusercontent.com, which rate-limits by IP address and so fails
/// on shared CI runners even though nearly every repository has no list at
/// all. `sub` is the project's path inside its repository, if it has one.
/// `Ok(None)` is a 404, a private or unknown repository the mirror does not
/// serve, or a mirror turned off: the caller reads the file from GitHub with
/// the user's credentials. Errors as in [`github_release`].
pub async fn github_packslip_list(
    repo: &str,
    sub: Option<&str>,
) -> jdx_err::Result<Option<PackslipList>> {
    if !enabled_for_github_repo(repo) {
        return Ok(None);
    }
    let Some((owner, repo_name)) = split_github_repo(repo) else {
        return Ok(None);
    };
    let url = github_packslip_list_url(owner, repo_name, sub);
    let ctx = VersionsHostLogContext::github_repo("github_packslip_list", repo);
    let Some(response) = fetch_json_unless_not_found::<PackslipListResponse>(&url, ctx).await?
    else {
        return Ok(None);
    };
    let list = match (response.present, response.text) {
        (false, _) => PackslipList::Absent,
        (true, Some(text)) => PackslipList::Present(text),
        (true, None) => bail!("invalid response from {url}: a list with no text"),
    };
    log_versions_host_trace(
        ctx,
        "success",
        &format!("present={}", matches!(list, PackslipList::Present(_))),
    );
    Ok(Some(list))
}

fn github_packslip_list_url(owner: &str, repo: &str, sub: Option<&str>) -> String {
    let mut url = format!(
        "https://mise-versions.jdx.dev/api/github/repos/{}/{}/packslip-list",
        encode_path_segment(owner),
        encode_path_segment(repo),
    );
    for segment in sub.into_iter().flat_map(|sub| sub.split('/')) {
        url.push('/');
        url.push_str(&encode_path_segment(segment));
    }
    url
}

fn github_releases_url(owner: &str, repo: &str, page: u32) -> String {
    format!(
        "https://mise-versions.jdx.dev/api/github/repos/{}/{}/releases?page={page}",
        encode_path_segment(owner),
        encode_path_segment(repo),
    )
}

/// Check and pin every listed release (see [`pin_github_release_assets`]).
/// Drafts are refused too: the mirror must never publish them. Returns the
/// tag of the first release that fails.
fn pin_listed_releases(
    list: &mut GithubReleasesPage,
    owner: &str,
    repo: &str,
) -> Result<(), String> {
    for release in &mut list.releases {
        if release.draft || pin_github_release_assets(release, owner, repo).is_err() {
            return Err(release.tag_name.clone());
        }
    }
    Ok(())
}

/// Fetch cached GitHub Artifact Attestation payloads by artifact digest.
///
/// The returned bundles are not trusted by virtue of coming from mise-versions;
/// callers still verify them cryptographically against the downloaded artifact.
/// `Ok(None)` and errors as in [`github_release`].
pub async fn github_attestations(
    repo: &str,
    digest: &str,
) -> jdx_err::Result<Option<Vec<Attestation>>> {
    if !enabled_for_github_repo(repo) {
        return Ok(None);
    }

    let Some((owner, repo_name)) = split_github_repo(repo) else {
        return Ok(None);
    };
    let url = format!(
        "https://mise-versions.jdx.dev/api/github/repos/{}/{}/attestations/{}",
        encode_path_segment(owner),
        encode_path_segment(repo_name),
        encode_digest_path_segment(digest)
    );

    let ctx = VersionsHostLogContext::github_attestations(repo, digest);
    let response: Option<AttestationsResponse> = fetch_json_unless_not_found(&url, ctx).await?;
    if let Some(response) = &response {
        log_versions_host_trace(
            ctx,
            "success",
            &format!("attestations={}", response.attestations.len()),
        );
    }
    Ok(response.map(|r| r.attestations))
}

/// Retries of a GitHub metadata request to the versions host: enough to get
/// past a brief error without holding up the fallback to GitHub for the whole
/// `http_retries` budget.
const GITHUB_METADATA_RETRIES: i64 = 1;

/// GET `url` from the versions host for data mise would otherwise ask
/// api.github.com for. `Ok(None)` is a 404 and nothing else; every other
/// failure is an error, so that it is never mistaken for "not found". Only
/// the errors [`retries_on_github`] accepts send the caller to GitHub.
async fn fetch_json_unless_not_found<T>(
    url: &str,
    ctx: VersionsHostLogContext<'_>,
) -> jdx_err::Result<Option<T>>
where
    T: serde::de::DeserializeOwned,
{
    fetch_json_within(url, ctx, http::MAX_BODY_BYTES).await
}

/// [`fetch_json_unless_not_found`] for an answer of at most `max_bytes`.
async fn fetch_json_within<T>(
    url: &str,
    ctx: VersionsHostLogContext<'_>,
    max_bytes: usize,
) -> jdx_err::Result<Option<T>>
where
    T: serde::de::DeserializeOwned,
{
    if crate::network::offline(&Settings::get()) {
        bail!("offline mode is enabled");
    }
    debug!("GET {url}");
    let resp = match HTTP_FETCH
        .get_async_with_bounded_retries(url, &VERSIONS_HOST_HEADERS, GITHUB_METADATA_RETRIES)
        .await
    {
        Ok(resp) => resp,
        Err(err) => {
            let status = transport_error_status(&err);
            log_versions_host_trace(
                ctx,
                "failed",
                &format!(
                    "status={} error={}",
                    status.unwrap_or(0),
                    log_value(&err.to_string())
                ),
            );
            return Err(VersionsHostUnavailable {
                status,
                message: format!("{err:#}"),
                html_body: false,
            }
            .into());
        }
    };
    let status = resp.status();
    debug!("GET {url} {status}");
    if status == reqwest::StatusCode::NOT_FOUND {
        log_versions_host_trace(ctx, "not_found", "status=404");
        return Ok(None);
    }
    if !status.is_success() {
        let body = http::read_bounded_error_body(
            resp,
            crate::network::fetch_remote_versions_timeout(&Settings::get()),
        )
        .await;
        let message = versions_host_error_message(status.as_u16(), &body);
        log_versions_host_trace(
            ctx,
            "failed",
            &format!("status={} error={}", status.as_u16(), log_value(&message)),
        );
        return Err(VersionsHostUnavailable {
            status: Some(status.as_u16()),
            message,
            html_body: is_html(&body),
        }
        .into());
    }
    // The body is read first so that a connection lost while reading it is
    // mise-versions being unavailable, like one lost before the status;
    // only a body that arrived and doesn't parse, or is too large to hold,
    // is a bad answer. A body still arriving when the download budget runs out
    // is a slow host, not a bad answer.
    let body = match http::buffer_body_with_limit(resp, max_bytes).await {
        Ok(resp) => resp.bytes().await?,
        Err(err)
            if err.downcast_ref::<reqwest::Error>().is_some()
                || err.downcast_ref::<http::BodyTimedOut>().is_some() =>
        {
            return Err(VersionsHostUnavailable {
                status: None,
                message: format!("reading {url}: {err:#}"),
                html_body: false,
            }
            .into());
        }
        Err(err) => return Err(err),
    };
    http::parse_json(&body)
        .map(Some)
        .map_err(|err| jdx_err::err!("invalid response from {url}: {err:#}"))
}

/// The HTTP status of a request that failed without a response mise could
/// read, which is only ever one `reqwest` reports. Not [`http::error_code`]:
/// a timeout's message holds the URL, and a URL holding `404` (a tag such as
/// `v1.404.0`) would pass the timeout off as a 404, which isn't retried on
/// GitHub.
fn transport_error_status(err: &jdx_err::Report) -> Option<u16> {
    err.chain()
        .filter_map(|cause| cause.downcast_ref::<reqwest::Error>())
        .find_map(reqwest::Error::status)
        .map(|status| status.as_u16())
}

/// The versions host could not answer: a network failure or an error status
/// other than 404. In jdx/mise-versions' client contract a 403 means the
/// mirror is disabled or restricted, and anything else (429, 5xx, no
/// connection) is temporary: a copy cached earlier may stand in for the
/// answer. A timeout, a lost connection, a 429 or a 5xx also sends a GitHub
/// lookup to api.github.com (see [`retries_on_github`]).
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct VersionsHostUnavailable {
    pub status: Option<u16>,
    pub(crate) message: String,
    /// The response body, before it was cut for `message`, is an HTML page.
    pub(crate) html_body: bool,
}

impl VersionsHostUnavailable {
    /// Whether this failure is temporary, so a stale cached copy may be used.
    pub fn is_temporary(&self) -> bool {
        self.status != Some(403)
    }

    /// Whether this is a 403 from a firewall in front of mise-versions (a
    /// Cloudflare block page) rather than from mise-versions itself. The
    /// mirror's own 403 is a plain-text sentence; a block page is HTML, and
    /// says nothing about whether the mirror serves the request.
    fn is_cdn_block(&self) -> bool {
        self.html_body
    }
}

/// Whether `err` is, or was caused by, a temporary [`VersionsHostUnavailable`],
/// or is a [`GithubRetryFailed`]: mise-versions failed that way and so did
/// api.github.com after it.
pub fn is_temporarily_unavailable(err: &jdx_err::Report) -> bool {
    err.chain().any(|cause| {
        cause.is::<GithubRetryFailed>()
            || cause
                .downcast_ref::<VersionsHostUnavailable>()
                .is_some_and(VersionsHostUnavailable::is_temporary)
    })
}

/// Whether a failed lookup of GitHub metadata on mise-versions is asked of
/// api.github.com instead: mise-versions timed out, lost the connection, or
/// answered 429 or 5xx, or a firewall in front of it refused the request with
/// an HTML 403. Anything else it answered is trusted, including a 404
/// (a missing release, tag or repository), an empty list, and its own 403 (the
/// mirror is disabled or restricted), so normal usage doesn't spend GitHub's
/// rate limit of 60 requests an hour without a token. An answer that doesn't
/// check out (a wrong tag, an asset URL off github.com) is an error too, and
/// not one GitHub is asked to paper over.
pub fn retries_on_github(err: &jdx_err::Report) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<VersionsHostUnavailable>()
            .is_some_and(|e| match e.status {
                None => true,
                Some(403) => e.is_cdn_block(),
                Some(status) => status == 429 || (500..=599).contains(&status),
            })
    })
}

/// Whether `err` is mise-versions' own 403, which says it does not serve the
/// request, rather than a firewall's block page (see [`retries_on_github`]).
pub fn is_mirror_refusal(err: &jdx_err::Report) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<VersionsHostUnavailable>()
            .is_some_and(|e| e.status == Some(403) && !e.is_cdn_block())
    })
}

/// A GitHub lookup failed on mise-versions (see [`retries_on_github`]) and
/// again on api.github.com. Its source is GitHub's failure, so the
/// rate-limit hints that look for an api.github.com 403 still find it.
#[derive(Debug, thiserror::Error)]
#[error(
    "failed to read {what} from mise-versions.jdx.dev ({mirror}), and from api.github.com after it"
)]
pub struct GithubRetryFailed {
    what: String,
    mirror: String,
    /// GitHub's answer was a file. Noted here because boxing the report
    /// leaves its type nothing to be found by.
    not_a_directory: bool,
    /// GitHub could not be reached or was failing, noted here for the same
    /// reason.
    unavailable: bool,
    #[source]
    github: Box<dyn std::error::Error + Send + Sync + 'static>,
}

impl GithubRetryFailed {
    pub fn new(what: &str, mirror: &jdx_err::Report, github: jdx_err::Report) -> Self {
        Self {
            what: what.to_string(),
            mirror: format!("{mirror:#}"),
            not_a_directory: github
                .downcast_ref::<crate::github::NotADirectory>()
                .is_some(),
            unavailable: crate::http::is_unavailable(&github),
            github: github.into(),
        }
    }

    pub(crate) fn not_a_directory(&self) -> bool {
        self.not_a_directory
    }

    pub(crate) fn unavailable(&self) -> bool {
        self.unavailable
    }
}

/// Whether `err` is a real 404, including one api.github.com answered after
/// mise-versions failed: [`GithubRetryFailed`] words itself without the
/// status, so the outer error cannot show it. Unlike
/// [`crate::http::error_code`] this never reads "404" out of a URL or a
/// version in a timeout message.
pub fn is_not_found(err: &jdx_err::Report) -> bool {
    fn names_404(cause: &(dyn std::error::Error + 'static)) -> bool {
        cause
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::status)
            .is_some_and(|status| status == reqwest::StatusCode::NOT_FOUND)
            || cause.is::<crate::github::RememberedNotFound>()
            || {
                // mise-versions' own missing-tag errors (`after_mirror_404`
                // and `ensure_private_repo_lookup` in github.rs) word it so.
                let message = cause.to_string();
                message.starts_with("HTTP status client error (404")
                    || message.contains("(404 from mise-versions.jdx.dev")
            }
    }
    err.chain().any(|cause| {
        names_404(cause)
            || cause
                .downcast_ref::<GithubRetryFailed>()
                .is_some_and(|failed| {
                    let mut source = std::error::Error::source(failed);
                    while let Some(inner) = source {
                        if names_404(inner) {
                            return true;
                        }
                        source = inner.source();
                    }
                    false
                })
    })
}

/// Whether `body` is an HTML page, judged on the whole bounded body so a long
/// leading comment can't hide the marker from the truncated message.
fn is_html(body: &str) -> bool {
    let body = body.to_ascii_lowercase();
    body.contains("<!doctype html") || body.contains("<html")
}

fn versions_host_error_message(status: u16, body: &str) -> String {
    let body = body.trim();
    let status_code = reqwest::StatusCode::from_u16(status);
    let label = match status_code {
        Ok(status) if status.is_client_error() => "HTTP status client error",
        Ok(status) if status.is_server_error() => "HTTP status server error",
        _ => "HTTP status error",
    };
    let status = status_code
        .map(|status| status.to_string())
        .unwrap_or_else(|_| status.to_string());
    if body.is_empty() {
        return format!("{label} ({status})");
    }
    format!(
        "{label} ({status}): {}",
        body.chars().take(200).collect::<String>()
    )
}

/// Whether mise-versions answers for api.github.com's release and
/// attestation endpoints.
///
/// Not gated on `prefer_offline`: those commands (`exec`, `x`, shims,
/// `hook-env`) still install missing tools, and the release metadata they need
/// then comes from GitHub when it doesn't come from here. Prefer-offline
/// already bounds each lookup to one short attempt, and `offline` stops it in
/// [`fetch_optional_json`].
pub fn enabled_for_github_metadata() -> bool {
    let settings = Settings::get();
    settings.use_versions_host && !github_is_url_replaced(None)
}

/// [`enabled_for_github_metadata`] for one repository (`owner/repo`), which
/// also catches `url_replacements` rules that only match its paths.
pub fn enabled_for_github_repo(repo: &str) -> bool {
    enabled_for_github_metadata()
        && !github_is_url_replaced(Some(repo))
        && !github_repo_excluded(repo)
}

/// Whether `versions_host_exclude` names `repo` (`owner/repo`), which then
/// goes to GitHub directly so the host never learns its name.
pub fn github_repo_excluded(repo: &str) -> bool {
    let settings = Settings::get();
    github_repo_matches_any(&settings.versions_host_exclude, repo)
}

/// The first `versions_host_exclude` pattern that is not a valid glob, so a
/// typo is reported instead of quietly sending the repository to the host.
pub fn invalid_exclude_pattern(patterns: &[String]) -> Option<(&str, String)> {
    patterns.iter().find_map(|pattern| {
        globset::Glob::new(pattern.trim())
            .err()
            .map(|err| (pattern.as_str(), err.to_string()))
    })
}

/// [`github_repo_excluded`] for a backend's full name, such as
/// `github:owner/repo[opts]@1.0`. Other backends are never excluded.
pub fn backend_excluded(full: &str) -> bool {
    let Some(rest) = full.strip_prefix("github:") else {
        return false;
    };
    let repo = rest.split(['[', '@']).next().unwrap_or(rest);
    github_repo_excluded(repo)
}

fn github_repo_matches_any(patterns: &[String], repo: &str) -> bool {
    patterns.iter().any(|pattern| {
        globset::GlobBuilder::new(pattern.trim())
            .case_insensitive(true)
            .literal_separator(true)
            .build()
            .is_ok_and(|glob| glob.compile_matcher().is_match(repo))
    })
}

/// Whether `url_replacements` sends GitHub's API, or this repository's
/// release and attestation endpoints, somewhere else (a proxy, a mirror, a
/// test fixture). mise-versions answers for api.github.com itself, so when
/// that is rerouted the replacement is the only source of GitHub metadata.
/// Rules that only reroute downloads (github.com release assets) don't
/// count: mise-versions' download URLs go through them like GitHub's do.
pub fn github_is_url_replaced(repo: Option<&str>) -> bool {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if Settings::get().url_replacements.is_none() {
        return false;
    }
    let mut urls = vec!["https://api.github.com/".to_string()];
    if let Some(repo) = repo {
        urls.extend([
            format!("https://api.github.com/repos/{repo}/releases"),
            // The listing request as mise makes it, for rules written with
            // its query.
            format!("https://api.github.com/repos/{repo}/releases?per_page=100"),
            format!("https://api.github.com/repos/{repo}/releases/latest"),
            format!("https://api.github.com/repos/{repo}/releases/tags/v1.0.0"),
            format!("https://api.github.com/repos/{repo}/attestations/sha256:0"),
        ]);
    }
    let replaced = urls.iter().any(|original| {
        let Ok(original) = url::Url::parse(original) else {
            return false;
        };
        let mut replaced = original.clone();
        http::apply_url_replacements(&mut replaced);
        replaced != original
    });
    if replaced && !LOGGED.swap(true, Ordering::Relaxed) {
        debug!("url_replacements reroutes GitHub; not using mise-versions for GitHub metadata");
    }
    replaced
}

/// Whether `url_replacements` reroutes `url`, the api.github.com request mise
/// would make without this host. A rule can name one endpoint (a repository's
/// tags, say) without touching any URL [`github_is_url_replaced`] tries; the
/// replacement is then the source for that endpoint.
pub fn github_api_url_is_replaced(url: &str) -> bool {
    if Settings::get().url_replacements.is_none() {
        return false;
    }
    let Ok(original) = url::Url::parse(url) else {
        return false;
    };
    let mut replaced = original.clone();
    http::apply_url_replacements(&mut replaced);
    replaced != original
}

/// Whether `url_replacements` reroutes the GitHub API URL for this exact
/// release, which a rule written for one tag can do without touching the
/// URLs [`github_is_url_replaced`] tries.
pub fn github_release_is_url_replaced(repo: &str, tag: &str) -> bool {
    if Settings::get().url_replacements.is_none() {
        return false;
    }
    let path = if tag == "latest" {
        "latest".to_string()
    } else {
        format!("tags/{}", encode_path_segment(tag))
    };
    let Ok(original) = url::Url::parse(&format!(
        "https://api.github.com/repos/{repo}/releases/{path}"
    )) else {
        return false;
    };
    let mut replaced = original.clone();
    http::apply_url_replacements(&mut replaced);
    replaced != original
}

fn split_github_repo(repo: &str) -> Option<(&str, &str)> {
    let (owner, name) = repo.split_once('/')?;
    (!owner.is_empty() && !name.is_empty() && !name.contains('/')).then_some((owner, name))
}

fn encode_path_segment(segment: &str) -> String {
    urlencoding::encode(segment).into_owned()
}

fn encode_digest_path_segment(digest: &str) -> String {
    encode_path_segment(digest).replace("%3A", ":")
}

/// Check a mirrored release's asset URLs and pin them to `owner/repo`.
///
/// mise-versions chose these URLs, so it must not get to choose what they
/// download. Each browser URL has to be a github.com download of this
/// release's tag and of this asset's name, and each API URL a GitHub release
/// asset. When either names a repository other than `owner/repo` (GitHub
/// reports the new name after a rename or transfer), it is rewritten to
/// `owner/repo`: GitHub redirects the old name itself, and the mirror can no
/// longer send a download anywhere but where GitHub sends `owner/repo`.
///
/// Returns the name of the first asset that fails.
fn pin_github_release_assets(
    release: &mut GithubRelease,
    owner: &str,
    repo: &str,
) -> Result<(), String> {
    for asset in &mut release.assets {
        let browser = pinned_browser_download_url(
            &asset.browser_download_url,
            owner,
            repo,
            &release.tag_name,
            &asset.name,
        );
        let api = pinned_asset_api_url(&asset.url, owner, repo);
        let (Some(browser), Some(api)) = (browser, api) else {
            return Err(asset.name.clone());
        };
        if browser != asset.browser_download_url {
            trace!(
                "mise-versions lists {} under another repository; pinning it to {owner}/{repo}",
                asset.browser_download_url
            );
        }
        asset.browser_download_url = browser;
        asset.url = api;
        asset.from_versions_host = true;
        remember_mirrored_asset_api_url(&asset.url);
    }
    Ok(())
}

/// API asset URLs whose asset ID and digest mise-versions chose. Their asset ID
/// is confirmed before use (see `asset_api_url_needs_confirmation`), their
/// digest may not pick a kept download (see `digest_download_pin`), and `mise
/// lock` marks a checksum taken from it. GitHub's own release data, such as for
/// private repos, is taken as given. Filled when mise-versions data is pinned,
/// and again from each `GithubAsset::from_versions_host` when a release comes
/// out of a cache.
static MIRRORED_ASSET_API_URLS: LazyLock<std::sync::Mutex<HashSet<String>>> =
    LazyLock::new(Default::default);

/// API asset URLs read from lockfiles (see `remember_locked_asset_api_url`).
/// Kept apart from `MIRRORED_ASSET_API_URLS`: a lockfile entry does not say
/// where its asset ID came from, and it says nothing about where the digest in
/// a release fetched now came from.
static LOCKED_ASSET_API_URLS: LazyLock<std::sync::Mutex<HashSet<String>>> =
    LazyLock::new(Default::default);

pub fn remember_mirrored_asset_api_url(url: &str) {
    MIRRORED_ASSET_API_URLS
        .lock()
        .unwrap()
        .insert(url.to_string());
}

/// Have a lockfile's `url_api` confirmed before use like a mirrored one. A
/// lockfile records the asset ID as it was resolved, not who chose it, so an
/// ID mise-versions supplied at `mise lock` time would otherwise pass as
/// GitHub's own in every later install from that lockfile. Only GitHub release
/// assets are registered: the other API URLs a lockfile can hold (other
/// forges, GitHub Enterprise, repository contents) name no asset ID GitHub
/// could be asked about.
pub fn remember_locked_asset_api_url(url: &str) {
    // A lockfile is read on every command and holds one of these per tool and
    // platform, nearly all in the form GitHub writes them, so that form is
    // recognized without parsing the URL.
    let is_asset = is_plain_asset_api_url(url)
        || url::Url::parse(url).is_ok_and(|parsed| {
            let segments: Vec<_> = parsed.path_segments().into_iter().flatten().collect();
            parsed.host_str() == Some("api.github.com")
                && matches!(segments[..], ["repos", _, _, "releases", "assets", _])
        });
    if is_asset {
        LOCKED_ASSET_API_URLS
            .lock()
            .unwrap()
            .insert(url.to_string());
    }
}

/// Whether `url` is exactly `https://api.github.com/repos/OWNER/REPO/releases/assets/ID`
/// with nothing a URL parser would have to interpret: every URL this accepts,
/// the parse in `remember_locked_asset_api_url` accepts too.
fn is_plain_asset_api_url(url: &str) -> bool {
    let plain = |segment: &str| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    let Some(rest) = url.strip_prefix("https://api.github.com/repos/") else {
        return false;
    };
    let mut segments = rest.split('/');
    let (Some(owner), Some(repo), Some("releases"), Some("assets"), Some(id), None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return false;
    };
    plain(owner) && plain(repo) && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

pub fn is_mirrored_asset_api_url(url: &str) -> bool {
    MIRRORED_ASSET_API_URLS.lock().unwrap().contains(url)
}

/// Whether the asset ID in `url` must be confirmed before use: mise-versions
/// supplied it, or may have supplied it to the lockfile it was read from.
pub fn asset_api_url_needs_confirmation(url: &str) -> bool {
    is_mirrored_asset_api_url(url) || LOCKED_ASSET_API_URLS.lock().unwrap().contains(url)
}

/// A release asset's `digest`, when it may serve as a download pin, which hands
/// back a kept file with no request. A digest mise-versions supplied may not:
/// it could choose which kept download is installed, so it is only compared
/// with the file after the download. `url_api` is the asset's API URL.
pub fn digest_download_pin(digest: Option<&str>, url_api: Option<&str>) -> Option<String> {
    digest
        .filter(|_| !url_api.is_some_and(is_mirrored_asset_api_url))
        .map(str::to_string)
}

pub(crate) fn valid_github_release_tag(release: &GithubRelease, tag: &str) -> bool {
    tag == "latest" || release.tag_name == tag
}

/// `https://github.com/{o}/{r}/releases/download/{tag}/{asset}` with `{o}/{r}`
/// pinned to `owner/repo`, or `None` when the URL is not a download of
/// `asset` from `tag`.
fn pinned_browser_download_url(
    url: &str,
    owner: &str,
    repo: &str,
    tag: &str,
    asset: &str,
) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() != "https" || parsed.host_str() != Some("github.com") {
        return None;
    }
    let segments: Vec<_> = parsed.path_segments()?.collect();
    let [o, r, "releases", "download", tag_segments @ .., file] = segments.as_slice() else {
        return None;
    };
    if o.is_empty()
        || r.is_empty()
        || !path_segments_match(tag_segments, tag)
        || !path_segment_matches(file, asset)
    {
        return None;
    }
    if github_repo_segment_matches(o, owner) && github_repo_segment_matches(r, repo) {
        // Rebuilt from the checked parts. The parser accepts other spellings
        // (`HTTPS://`, a leading space, userinfo, `API.github.com`) that a
        // prefix test downstream would not recognize as GitHub's own host.
        return Some(format!("https://github.com/{}", segments.join("/")));
    }
    Some(format!(
        "https://github.com/{}/{}/{}",
        encode_path_segment(owner),
        encode_path_segment(repo),
        segments[2..].join("/")
    ))
}

/// `https://api.github.com/repos/{o}/{r}/releases/assets/{id}` with `{o}/{r}`
/// pinned to `owner/repo`, or `None` when the URL is not a release asset.
fn pinned_asset_api_url(url: &str, owner: &str, repo: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() != "https" || parsed.host_str() != Some("api.github.com") {
        return None;
    }
    let segments: Vec<_> = parsed.path_segments()?.collect();
    let ["repos", o, r, "releases", "assets", id] = segments.as_slice() else {
        return None;
    };
    if o.is_empty() || r.is_empty() || id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if github_repo_segment_matches(o, owner) && github_repo_segment_matches(r, repo) {
        // Rebuilt from the checked parts, as above.
        return Some(format!(
            "https://api.github.com/repos/{o}/{r}/releases/assets/{id}"
        ));
    }
    Some(format!(
        "https://api.github.com/repos/{}/{}/releases/assets/{id}",
        encode_path_segment(owner),
        encode_path_segment(repo),
    ))
}

fn github_repo_segment_matches(segment: &str, expected: &str) -> bool {
    segment.eq_ignore_ascii_case(expected)
}

fn path_segment_matches(segment: &str, expected: &str) -> bool {
    segment == expected || urlencoding::decode(segment).is_ok_and(|decoded| decoded == expected)
}

fn path_segments_match(segments: &[&str], expected: &str) -> bool {
    !segments.is_empty() && path_segment_matches(&segments.join("/"), expected)
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_versions_host_exclude_patterns() {
        let patterns = vec!["My-Org/*".to_string(), "other/internal-cli".to_string()];
        assert!(super::github_repo_matches_any(&patterns, "my-org/tool"));
        assert!(super::github_repo_matches_any(
            &patterns,
            "other/internal-cli"
        ));
        assert!(!super::github_repo_matches_any(&patterns, "other/public"));
        assert!(!super::github_repo_matches_any(&patterns, "my-org/a/b"));
        assert!(!super::github_repo_matches_any(&[], "my-org/tool"));
        assert!(super::invalid_exclude_pattern(&["my-org/[abc".to_string()]).is_some());
        assert!(super::invalid_exclude_pattern(&patterns).is_none());
    }

    use super::*;

    #[test]
    fn mirror_refusal_is_a_plain_403() {
        let err = |html_body| {
            jdx_err::Report::new(VersionsHostUnavailable {
                status: Some(403),
                message: String::new(),
                html_body,
            })
        };
        assert!(is_mirror_refusal(&err(false)));
        assert!(!is_mirror_refusal(&err(true)));
    }

    #[test]
    fn test_versions_host_headers_mark_ci() {
        let headers = versions_host_headers(true, "mise/2026.10.10 linux-x64 (2026-10-11) bash");
        assert_eq!(headers["x-mise-ci"], "true");
        assert_eq!(
            headers[USER_AGENT],
            "mise/2026.10.10 linux-x64 (2026-10-11) bash ci"
        );
    }

    #[test]
    fn test_versions_host_headers_outside_ci_are_empty() {
        assert!(versions_host_headers(false, "mise/2026.10.10").is_empty());
    }

    #[test]
    fn test_versions_host_log_context_fields_quotes_spaces() {
        assert_eq!(
            VersionsHostLogContext::version_list("some tool").fields(),
            r#"endpoint=version_list tool="some tool""#
        );
    }

    #[test]
    fn test_split_github_repo() {
        assert_eq!(split_github_repo("cli/cli"), Some(("cli", "cli")));
        assert_eq!(split_github_repo("cli"), None);
        assert_eq!(split_github_repo("cli/cli/extra"), None);
    }

    #[test]
    fn test_encode_path_segment_encodes_digest() {
        assert_eq!(encode_path_segment("sha256:abc/def"), "sha256%3Aabc%2Fdef");
    }

    #[test]
    fn test_encode_digest_path_segment_preserves_algorithm_separator() {
        assert_eq!(
            encode_digest_path_segment("sha256:abc/def"),
            "sha256:abc%2Fdef"
        );
    }

    #[test]
    fn test_github_releases_url_encodes_repo() {
        assert_eq!(
            github_releases_url("jdx", "mise.test", 3),
            "https://mise-versions.jdx.dev/api/github/repos/jdx/mise.test/releases?page=3"
        );
    }

    #[test]
    fn test_github_versions_list_url() {
        assert_eq!(
            github_versions_list_url("BurntSushi/ripgrep", GithubList::Releases).as_deref(),
            Some("https://mise-versions.jdx.dev/data/github/burntsushi/ripgrep/releases.json")
        );
        assert_eq!(
            github_versions_list_url("apache/tomcat", GithubList::Tags).as_deref(),
            Some("https://mise-versions.jdx.dev/data/github/apache/tomcat/tags.json")
        );
        assert_eq!(
            github_versions_list_url(
                "jdx/mise",
                GithubList::ReleasesWithAsset("packslip.sigstore.json")
            )
            .as_deref(),
            Some(
                "https://mise-versions.jdx.dev/data/github/jdx/mise/assets/packslip.sigstore.json/releases.json"
            )
        );
        assert!(github_versions_list_url("o/..", GithubList::Releases).is_none());
        assert!(github_versions_list_url("o/r", GithubList::ReleasesWithAsset("a/b")).is_none());
        assert!(github_versions_list_url("o/r%20", GithubList::Releases).is_none());
    }

    #[test]
    fn test_github_versions_list_deserializes() {
        // The shapes in jdx/mise-versions' docs/github-versions.md.
        let releases: GithubVersionsList = serde_json::from_str(
            r#"{"source":"releases","fetched_at":"2026-10-14T21:20:41Z","releases":[{"tag":"v2.102.0","date":"2026-09-30T02:40:02Z","prerelease":false,"asset_count":22}],"truncated":false}"#,
        )
        .unwrap();
        assert_eq!(releases.releases[0].asset_count, 22);
        assert!(releases.tags.is_empty());
        let tags: GithubVersionsList = serde_json::from_str(
            r#"{"source":"tags","fetched_at":"2026-10-14T21:20:43Z","tags":[{"tag":"11.0.27","sha":"52f3b36","date":null}],"truncated":true}"#,
        )
        .unwrap();
        assert_eq!(tags.tags[0].tag, "11.0.27");
        assert_eq!(tags.tags[0].date, None);
        assert!(tags.truncated);
    }

    #[test]
    fn test_github_tags_url() {
        assert_eq!(
            github_tags_url("apache", "tomcat", 2, false),
            "https://mise-versions.jdx.dev/api/github/repos/apache/tomcat/tags?page=2"
        );
        assert_eq!(
            github_tags_url("apache", "tomcat", 1, true),
            "https://mise-versions.jdx.dev/api/github/repos/apache/tomcat/tags?page=1&dates=1"
        );
    }

    #[test]
    fn test_github_tags_page_deserializes() {
        // The shape mise-versions serves (jdx/mise-versions#369).
        let page: GithubTagsPage = serde_json::from_str(
            r#"{"tags":[{"name":"11.0.27","commit":{"sha":"52f3b36","url":"https://api.github.com/repos/apache/tomcat/commits/52f3b36"},"date":"2026-10-06T18:22:36Z"},{"name":"11.0.26","commit":{"sha":"a1"}}],"next_page":2,"truncated":false}"#,
        )
        .unwrap();
        assert_eq!(page.tags[0].name, "11.0.27");
        assert_eq!(page.tags[0].date.as_deref(), Some("2026-10-06T18:22:36Z"));
        assert_eq!(page.tags[1].date, None);
        assert_eq!(page.next_page, Some(2));
    }

    #[test]
    fn test_github_contents_url_encodes_each_segment() {
        assert_eq!(
            github_contents_url("jdx", "fnox", "cc06c75", "skills/fnox tool/"),
            "https://mise-versions.jdx.dev/api/github/repos/jdx/fnox/contents/skills/fnox%20tool?ref=cc06c75"
        );
    }

    #[test]
    fn test_github_skill_url() {
        let commit = "CC06C75";
        assert_eq!(
            github_skill_url("jdx", "fnox", commit, "skills/fnox tool/"),
            "https://mise-versions.jdx.dev/api/github/repos/jdx/fnox/skill/cc06c75/skills/fnox%20tool"
        );
        assert_eq!(
            github_skill_url("o", "r", commit, ""),
            "https://mise-versions.jdx.dev/api/github/repos/o/r/skill/cc06c75"
        );
    }

    #[test]
    fn test_github_packslip_list_url() {
        assert_eq!(
            github_packslip_list_url("jdx", "hk", None),
            "https://mise-versions.jdx.dev/api/github/repos/jdx/hk/packslip-list"
        );
        assert_eq!(
            github_packslip_list_url("o", "r", Some("tools/my tool")),
            "https://mise-versions.jdx.dev/api/github/repos/o/r/packslip-list/tools/my%20tool"
        );
    }

    #[test]
    fn test_packslip_list_response_deserialize() {
        let absent: PackslipListResponse =
            serde_json::from_str(r#"{"present":false,"fetched_at":"2026-10-26T12:00:00Z"}"#)
                .unwrap();
        assert!(!absent.present && absent.text.is_none());
        let present: PackslipListResponse =
            serde_json::from_str(r#"{"present":true,"text":"{}\n","fetched_at":"x"}"#).unwrap();
        assert!(present.present);
        assert_eq!(present.text.as_deref(), Some("{}\n"));
    }

    #[test]
    fn test_github_contents_deserialize() {
        let entries: Vec<GithubContentsEntry> = serde_json::from_str(
            r#"[{"name":"SKILL.md","path":"skills/fnox/SKILL.md","type":"file","size":12,"sha":"a"},{"name":"refs","path":"skills/fnox/refs","type":"dir","sha":"b"}]"#,
        )
        .unwrap();
        assert_eq!(entries[1].name, "refs");
        assert_eq!(entries[1].kind, "dir");
    }

    /// A versions-host reply whose body never finishes within the download
    /// budget is a host that is temporarily unavailable, so callers fall back
    /// to api.github.com or a cached copy. An oversized reply stays a bad
    /// answer.
    #[tokio::test(flavor = "current_thread")]
    async fn test_slow_body_is_temporarily_unavailable() {
        use confique::Layer;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        /// Holds the settings lock for the test and restores the settings after.
        struct SettingsGuard {
            _lock: std::sync::MutexGuard<'static, ()>,
        }
        impl Drop for SettingsGuard {
            fn drop(&mut self) {
                crate::testing::reset_settings(None);
            }
        }

        let _settings = SettingsGuard {
            _lock: crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK),
        };
        let mut settings = mise_settings::SettingsPartial::empty();
        settings.http_download_timeout = Some("200ms".to_string());
        settings.http_retries = Some(0);
        crate::testing::reset_settings(Some(settings));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\nConnection: close\r\n\r\n",
                )
                .await;
            while socket.write_all(b" ").await.is_ok() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        let url = format!("http://127.0.0.1:{port}/gh/v1/repos/jdx/mise/releases/v1.0.0");
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            fetch_json_unless_not_found::<serde_json::Value>(
                &url,
                VersionsHostLogContext::github_release("jdx/mise", "v1.0.0"),
            ),
        )
        .await
        .expect("the body deadline did not end the read");

        let err = result.unwrap_err();
        assert!(is_temporarily_unavailable(&err), "{err:#}");
        assert!(retries_on_github(&err), "{err:#}");
    }

    /// The mirror's three answers to a packslip list lookup, and the failures
    /// that send a caller on to raw.githubusercontent.com.
    #[tokio::test(flavor = "current_thread")]
    async fn test_github_packslip_list_answers() {
        use confique::Layer;

        struct SettingsGuard {
            _lock: std::sync::MutexGuard<'static, ()>,
        }
        impl Drop for SettingsGuard {
            fn drop(&mut self) {
                crate::testing::reset_settings(None);
            }
        }
        let _settings = SettingsGuard {
            _lock: crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK),
        };
        let mut server = mockito::Server::new_async().await;
        let mut replacements = indexmap::IndexMap::new();
        replacements.insert("https://mise-versions.jdx.dev".to_string(), server.url());
        let mut settings = mise_settings::SettingsPartial::empty();
        settings.url_replacements = Some(replacements);
        settings.http_retries = Some(0);
        crate::testing::reset_settings(Some(settings));

        let route = |path: &str| format!("/api/github/repos/o/{path}");
        server
            .mock("GET", route("none/packslip-list").as_str())
            .with_body(r#"{"present":false,"fetched_at":"2026-10-26T12:00:00Z"}"#)
            .create_async()
            .await;
        server
            .mock("GET", route("listed/packslip-list/tools/x").as_str())
            .with_body(
                r#"{"present":true,"text":"{\"a\":1}\n","fetched_at":"2026-10-26T12:00:00Z"}"#,
            )
            .create_async()
            .await;
        server
            .mock("GET", route("private/packslip-list").as_str())
            .with_status(404)
            .create_async()
            .await;
        server
            .mock("GET", route("limited/packslip-list").as_str())
            .with_status(503)
            .create_async()
            .await;
        server
            .mock("GET", route("empty/packslip-list").as_str())
            .with_body(r#"{"present":true,"fetched_at":"x"}"#)
            .create_async()
            .await;

        assert_eq!(
            github_packslip_list("o/none", None).await.unwrap(),
            Some(PackslipList::Absent)
        );
        assert_eq!(
            github_packslip_list("o/listed", Some("tools/x"))
                .await
                .unwrap(),
            Some(PackslipList::Present("{\"a\":1}\n".to_string()))
        );
        // Not served here: the caller asks GitHub with the user's token.
        assert_eq!(github_packslip_list("o/private", None).await.unwrap(), None);
        // The mirror could not tell, which is not "no list".
        let err = github_packslip_list("o/limited", None).await.unwrap_err();
        assert!(retries_on_github(&err), "{err:#}");
        // A list with no text is a bad answer, not an absent list.
        let err = github_packslip_list("o/empty", None).await.unwrap_err();
        assert!(!retries_on_github(&err), "{err:#}");
    }

    /// A brief server error is retried once on the mirror, and a lasting one
    /// does not use up the whole `http_retries` budget before GitHub is asked.
    /// A 429 goes to GitHub at once.
    #[tokio::test(flavor = "current_thread")]
    async fn test_github_metadata_retries_are_bounded() {
        use confique::Layer;

        struct SettingsGuard {
            _lock: std::sync::MutexGuard<'static, ()>,
        }
        impl Drop for SettingsGuard {
            fn drop(&mut self) {
                crate::testing::reset_settings(None);
            }
        }
        let _settings = SettingsGuard {
            _lock: crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK),
        };
        let mut settings = mise_settings::SettingsPartial::empty();
        settings.http_retries = Some(5);
        crate::testing::reset_settings(Some(settings));

        let mut server = mockito::Server::new_async().await;
        let blip = server
            .mock("GET", "/blip")
            .with_status(502)
            .expect(1)
            .create_async()
            .await;
        let recovered = server
            .mock("GET", "/blip")
            .with_body("{}")
            .expect(1)
            .create_async()
            .await;
        let down = server
            .mock("GET", "/down")
            .with_status(502)
            .with_body("upstream is down")
            .expect(2)
            .create_async()
            .await;
        let limited = server
            .mock("GET", "/limited")
            .with_status(429)
            .expect(1)
            .create_async()
            .await;

        let fetch = async |path: &str| {
            fetch_json_unless_not_found::<serde_json::Value>(
                &format!("{}{path}", server.url()),
                VersionsHostLogContext::github_release("jdx/mise", "v1.0.0"),
            )
            .await
        };
        assert_eq!(fetch("/blip").await.unwrap(), Some(serde_json::json!({})));
        let err = fetch("/down").await.unwrap_err();
        assert!(retries_on_github(&err), "{err:#}");
        // The last response is still the one reported, body and all.
        assert!(err.to_string().contains("upstream is down"), "{err:#}");
        let err = fetch("/limited").await.unwrap_err();
        assert!(retries_on_github(&err), "{err:#}");

        blip.assert_async().await;
        recovered.assert_async().await;
        down.assert_async().await;
        limited.assert_async().await;
    }

    #[test]
    fn test_temporarily_unavailable() {
        let unavailable = |status| -> jdx_err::Report {
            VersionsHostUnavailable {
                status,
                message: "x".to_string(),
                html_body: false,
            }
            .into()
        };
        for status in [Some(429), Some(502), Some(503), None] {
            assert!(is_temporarily_unavailable(
                &unavailable(status).wrap_err("failed to read from mise-versions")
            ));
        }
        // Disabled or restricted: not something an old copy should paper over.
        assert!(!is_temporarily_unavailable(&unavailable(Some(403))));
        assert!(!is_temporarily_unavailable(&jdx_err::err!(
            "invalid response"
        )));
    }

    #[test]
    fn test_cdn_block_403_retries_on_github() {
        let forbidden = |body: &str| -> jdx_err::Report {
            VersionsHostUnavailable {
                status: Some(403),
                message: versions_host_error_message(403, body),
                html_body: is_html(body),
            }
            .into()
        };
        // The mirror's own 403 is final.
        assert!(!retries_on_github(&forbidden(
            "GitHub repo is not in the mise registry\n"
        )));
        // A firewall's block page says nothing about the mirror.
        assert!(retries_on_github(&forbidden(
            "<!DOCTYPE html> <html>Attention Required"
        )));
        // A long leading comment doesn't hide the page from the check.
        let long = format!("<!-- {} --><html>", "x".repeat(500));
        assert!(retries_on_github(&forbidden(&long)));
    }

    #[test]
    fn test_github_releases_page_deserializes() {
        let page: GithubReleasesPage = serde_json::from_str(
            r#"{"releases":[{"tag_name":"v1.0.0","draft":false,"prerelease":false,
                "created_at":"2026-01-01T00:00:00Z","published_at":"2026-01-02T00:00:00Z",
                "assets":[]}],"next_page":null,"truncated":false}"#,
        )
        .unwrap();
        assert_eq!(page.releases.len(), 1);
        assert_eq!(
            page.releases[0].published_at.as_deref(),
            Some("2026-01-02T00:00:00Z")
        );
        assert_eq!(page.next_page, None);
    }

    #[test]
    fn test_pinned_browser_download_url() {
        let pin = |url: &str, tag: &str, asset: &str| {
            pinned_browser_download_url(url, "jdx", "mise-test-fixtures", tag, asset)
        };
        let fixture =
            "https://github.com/jdx/mise-test-fixtures/releases/download/v1.0.0/hello-world.tar.gz";
        assert_eq!(
            pin(fixture, "v1.0.0", "hello-world.tar.gz").as_deref(),
            Some(fixture)
        );
        // Case differences are the same repository; the URL is kept as is.
        let upper =
            "https://github.com/JDX/Mise-Test-Fixtures/releases/download/v1.0.0/hello-world.tar.gz";
        assert_eq!(
            pin(upper, "v1.0.0", "hello-world.tar.gz").as_deref(),
            Some(upper)
        );
        // Tags and asset names are compared decoded.
        let encoded = "https://github.com/jdx/mise-test-fixtures/releases/download/release%2F2026/hello%20world.tar.gz";
        assert_eq!(
            pin(encoded, "release/2026", "hello world.tar.gz").as_deref(),
            Some(encoded)
        );
        assert!(
            pin(
                "https://github.com/jdx/mise-test-fixtures/releases/download/%40biomejs/biome%402.5.2/biome-linux-x64",
                "@biomejs/biome@2.5.2",
                "biome-linux-x64"
            )
            .is_some()
        );

        // Another repository (GitHub reports a renamed repository's new
        // name) is pinned back to the requested one.
        assert_eq!(
            pin(
                "https://github.com/new-owner/new-name/releases/download/v1.0.0/hello-world.tar.gz",
                "v1.0.0",
                "hello-world.tar.gz"
            )
            .as_deref(),
            Some(fixture)
        );

        // Another tag, another file, another host, or not a download at all.
        assert!(
            pin(
                "https://github.com/jdx/mise-test-fixtures/releases/download/v0.9.0/hello-world.tar.gz",
                "v1.0.0",
                "hello-world.tar.gz"
            )
            .is_none()
        );
        assert!(pin(fixture, "v1.0.0", "hello-world-windows.zip").is_none());
        assert!(
            pin(
                "https://evil.example.com/jdx/mise-test-fixtures/releases/download/v1.0.0/hello-world.tar.gz",
                "v1.0.0",
                "hello-world.tar.gz"
            )
            .is_none()
        );
        assert!(
            pin(
                "http://github.com/jdx/mise-test-fixtures/releases/download/v1.0.0/hello-world.tar.gz",
                "v1.0.0",
                "hello-world.tar.gz"
            )
            .is_none()
        );
        assert!(
            pin(
                "https://github.com/jdx/mise-test-fixtures/releases/download",
                "v1.0.0",
                "download"
            )
            .is_none()
        );
        assert!(
            pin(
                "https://github.com/jdx/mise-test-fixtures/archive/v1.0.0/hello-world.tar.gz",
                "v1.0.0",
                "hello-world.tar.gz"
            )
            .is_none()
        );
    }

    #[test]
    fn test_pinned_asset_api_url() {
        let pin = |url: &str| pinned_asset_api_url(url, "jdx", "mise-test-fixtures");
        let fixture = "https://api.github.com/repos/jdx/mise-test-fixtures/releases/assets/1";
        assert_eq!(pin(fixture).as_deref(), Some(fixture));
        assert_eq!(
            pin("https://api.github.com/repos/other/renamed/releases/assets/1").as_deref(),
            Some(fixture)
        );
        assert!(pin("https://github.com/jdx/mise-test-fixtures/releases/assets/1").is_none());
        assert!(
            pin("https://api.github.com/repos/jdx/mise-test-fixtures/releases/assets/1/extra")
                .is_none()
        );
        assert!(
            pin("https://api.github.com/repos/jdx/mise-test-fixtures/releases/assets/x").is_none()
        );
        assert!(pin("https://api.github.com/repos/jdx/mise-test-fixtures/git/blobs/1").is_none());

        // Spellings the parser accepts leave the pin in one canonical form, so
        // nothing downstream takes them for a custom API.
        for odd in [
            "HTTPS://api.github.com/repos/jdx/mise-test-fixtures/releases/assets/1",
            " https://api.github.com/repos/jdx/mise-test-fixtures/releases/assets/1",
            "https://API.github.com/repos/jdx/mise-test-fixtures/releases/assets/1",
            "https://x@api.github.com/repos/jdx/mise-test-fixtures/releases/assets/1",
            "https://api.github.com:443/repos/jdx/mise-test-fixtures/releases/assets/1?a=b#c",
        ] {
            assert_eq!(pin(odd).as_deref(), Some(fixture), "{odd:?}");
        }
    }

    #[test]
    fn test_remember_locked_asset_api_url() {
        let asset = "https://api.github.com/repos/jdx/locked/releases/assets/1";
        assert!(!asset_api_url_needs_confirmation(asset));
        remember_locked_asset_api_url(asset);
        assert!(asset_api_url_needs_confirmation(asset));
        // Being in a lockfile does not say mise-versions supplied it.
        assert!(!is_mirrored_asset_api_url(asset));
        // Nothing GitHub could be asked about as a release asset.
        for other in [
            "https://api.github.com/repos/jdx/locked/contents/releases/assets/1?ref=v1.0.0",
            "https://api.github.com/repos/jdx/locked/tarball/v1.0.0",
            "https://github.example.com/api/v3/repos/jdx/locked/releases/assets/1",
            "https://gitlab.com/api/v4/projects/jdx%2Flocked/releases/assets/1",
        ] {
            remember_locked_asset_api_url(other);
            assert!(!asset_api_url_needs_confirmation(other), "{other}");
            assert!(!is_plain_asset_api_url(other), "{other}");
        }
        assert!(is_plain_asset_api_url(asset));
        // Forms the URL parser has to read: an asset, but not a plain one.
        for odd in [
            "HTTPS://API.GITHUB.COM/repos/jdx/locked/releases/assets/2",
            "https://api.github.com:443/repos/jdx/locked/releases/assets/3",
            "https://api.github.com/repos/jdx/locked/releases/assets/4?x=1",
        ] {
            assert!(!is_plain_asset_api_url(odd), "{odd}");
            remember_locked_asset_api_url(odd);
            assert!(asset_api_url_needs_confirmation(odd), "{odd}");
        }
        // Not plain, and not an asset either.
        for other in [
            "https://api.github.com/repos/jdx/../releases/assets/5",
            "https://api.github.com/repos/jdx/locked/releases/assets/",
            "https://api.github.com/repos/jdx/locked/releases/assets/6/extra",
            "https://api.github.com.example.com/repos/jdx/locked/releases/assets/7",
        ] {
            assert!(!is_plain_asset_api_url(other), "{other}");
        }
    }

    #[test]
    fn test_pinned_browser_download_url_is_canonical() {
        let fixture =
            "https://github.com/jdx/mise-test-fixtures/releases/download/v1.0.0/hello-world.tar.gz";
        for odd in [
            "HTTPS://github.com/jdx/mise-test-fixtures/releases/download/v1.0.0/hello-world.tar.gz",
            " https://github.com/jdx/mise-test-fixtures/releases/download/v1.0.0/hello-world.tar.gz",
            "https://GitHub.com/jdx/mise-test-fixtures/releases/download/v1.0.0/hello-world.tar.gz",
            "https://x@github.com/jdx/mise-test-fixtures/releases/download/v1.0.0/hello-world.tar.gz",
        ] {
            assert_eq!(
                pinned_browser_download_url(
                    odd,
                    "jdx",
                    "mise-test-fixtures",
                    "v1.0.0",
                    "hello-world.tar.gz"
                )
                .as_deref(),
                Some(fixture),
                "{odd:?}"
            );
        }
    }

    #[test]
    fn test_pin_listed_releases() {
        let release = |tag: &str, draft: bool, asset_owner: &str, file: &str| GithubRelease {
            tag_name: tag.into(),
            draft,
            prerelease: false,
            created_at: "2026-01-01T00:00:00Z".into(),
            published_at: None,
            assets: vec![crate::github::GithubAsset {
                from_versions_host: false,
                name: "tool.tar.gz".into(),
                browser_download_url: format!(
                    "https://github.com/{asset_owner}/mise/releases/download/{tag}/{file}"
                ),
                url: format!("https://api.github.com/repos/{asset_owner}/mise/releases/assets/1"),
                digest: None,
                updated_at: None,
            }],
        };
        let page = |releases| GithubReleasesPage {
            releases,
            next_page: None,
            truncated: false,
        };

        let mut ok = page(vec![
            release("v1.0.0", false, "jdx", "tool.tar.gz"),
            GithubRelease {
                assets: vec![],
                ..release("v0.1.0", false, "jdx", "tool.tar.gz")
            },
            release("v0.9.0", false, "renamed-from", "tool.tar.gz"),
        ]);
        assert_eq!(pin_listed_releases(&mut ok, "jdx", "mise"), Ok(()));
        assert_eq!(
            ok.releases[2].assets[0].browser_download_url,
            "https://github.com/jdx/mise/releases/download/v0.9.0/tool.tar.gz"
        );
        assert_eq!(
            ok.releases[2].assets[0].url,
            "https://api.github.com/repos/jdx/mise/releases/assets/1"
        );
        // Pinned API URLs are remembered as mirror-supplied, so their asset ID
        // is confirmed before use; other API URLs are not.
        assert!(is_mirrored_asset_api_url(&ok.releases[2].assets[0].url));
        assert!(!is_mirrored_asset_api_url(
            "https://api.github.com/repos/jdx/private-tool/releases/assets/1"
        ));

        let mut draft = page(vec![release("v1.0.0", true, "jdx", "tool.tar.gz")]);
        assert_eq!(
            pin_listed_releases(&mut draft, "jdx", "mise"),
            Err("v1.0.0".to_string())
        );

        // The listed name must be the file the URL downloads.
        let mut swapped = page(vec![release("v1.0.0", false, "jdx", "other.tar.gz")]);
        assert_eq!(
            pin_listed_releases(&mut swapped, "jdx", "mise"),
            Err("v1.0.0".to_string())
        );
    }

    #[test]
    fn test_valid_github_release_tag() {
        let release = GithubRelease {
            tag_name: "v1.0.0".into(),
            draft: false,
            prerelease: false,
            created_at: "2026-01-01T00:00:00Z".into(),
            published_at: None,
            assets: vec![],
        };

        assert!(valid_github_release_tag(&release, "v1.0.0"));
        assert!(valid_github_release_tag(&release, "latest"));
        assert!(!valid_github_release_tag(&release, "v2.0.0"));
    }

    #[test]
    fn test_versions_host_error_message_includes_body() {
        assert_eq!(
            versions_host_error_message(403, "GitHub repo is not in the mise registry\n"),
            "HTTP status client error (403 Forbidden): GitHub repo is not in the mise registry"
        );
    }

    #[test]
    fn test_versions_host_error_message_caps_body() {
        let body = "x".repeat(250);
        let message = versions_host_error_message(502, &body);
        assert_eq!(
            message.len(),
            "HTTP status server error (502 Bad Gateway): ".len() + 200
        );
    }

    #[test]
    fn test_versions_host_error_message_uses_generic_label_for_other_statuses() {
        assert_eq!(
            versions_host_error_message(302, ""),
            "HTTP status error (302 Found)"
        );
    }

    #[test]
    fn test_attestations_response_requires_attestations_field() {
        assert!(serde_json::from_str::<AttestationsResponse>("{}").is_err());
        assert!(
            serde_json::from_str::<AttestationsResponse>(r#"{"attestations":[]}"#)
                .unwrap()
                .attestations
                .is_empty()
        );
    }

    #[test]
    fn test_transport_error_status_ignores_404_in_the_message() {
        // A timeout's message carries the URL, which may hold "404".
        let err = jdx_err::err!(
            "error sending request for url (https://mise-versions.jdx.dev/api/github/repos/o/r/releases/v1.404.0): operation timed out"
        );
        assert_eq!(transport_error_status(&err), None);
        let unavailable: jdx_err::Report = VersionsHostUnavailable {
            status: transport_error_status(&err),
            message: format!("{err:#}"),
            html_body: false,
        }
        .into();
        assert!(retries_on_github(&unavailable));
    }
}
