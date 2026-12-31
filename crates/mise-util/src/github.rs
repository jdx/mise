use crate::cache::{CacheManager, CacheManagerBuilder};
use crate::redactions::strip_url_credentials_in_arg;
use crate::tokens;
use crate::{dirs, env};
use heck::ToKebabCase;
use jdx_err::{Result, WrapErr, bail};
use mise_settings::Settings;
use reqwest::IntoUrl;
use reqwest::header::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock as Lazy, Mutex};
use tokio::sync::RwLock;
use tokio::sync::RwLockReadGuard;
use xx::regex;

pub mod actions;
mod not_found;
pub mod oauth;
pub mod sigstore;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GithubRelease {
    pub tag_name: String,
    // pub name: Option<String>,
    // pub body: Option<String>,
    pub draft: bool,
    pub prerelease: bool,
    pub created_at: String,
    #[serde(default)]
    pub published_at: Option<String>,
    pub assets: Vec<GithubAsset>,
}

impl GithubRelease {
    /// The time this release became public. GitHub's `created_at` is the date
    /// of the tagged commit, which may be much older than the publication date.
    pub fn released_at(&self) -> &str {
        self.published_at.as_deref().unwrap_or(&self.created_at)
    }
}

/// What listing versions needs from a release, without its assets: what
/// mise-versions' whole release list carries, so one request answers for a
/// repository with any number of releases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseVersion {
    pub tag_name: String,
    /// See [`GithubRelease::released_at`]. `None` when mise-versions'
    /// list has no date for it, so a release-age check can't take an empty
    /// date for a valid one.
    pub released_at: Option<String>,
    pub prerelease: bool,
    pub has_assets: bool,
}

impl From<GithubRelease> for ReleaseVersion {
    fn from(release: GithubRelease) -> Self {
        Self {
            released_at: Some(release.released_at().to_string()),
            has_assets: !release.assets.is_empty(),
            tag_name: release.tag_name,
            prerelease: release.prerelease,
        }
    }
}

impl From<crate::versions_host::GithubListedRelease> for ReleaseVersion {
    fn from(release: crate::versions_host::GithubListedRelease) -> Self {
        Self {
            released_at: release.date.filter(|date| !date.is_empty()),
            has_assets: release.asset_count > 0,
            tag_name: release.tag,
            prerelease: release.prerelease,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GithubTag {
    pub name: String,
    pub commit: Option<GithubTagCommit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GithubTagCommit {
    pub sha: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GithubCommit {
    pub commit: GithubCommitInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GithubCommitInfo {
    pub committer: GithubCommitPerson,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GithubCommitPerson {
    pub date: String,
}

/// Tag with date information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GithubTagWithDate {
    pub name: String,
    pub date: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GithubAsset {
    pub name: String,
    // pub size: u64,
    pub browser_download_url: String,
    pub url: String,
    /// SHA256 digest provided by GitHub API (format: "sha256:hash")
    /// Will be null for releases created before this feature was added
    #[serde(default)]
    pub digest: Option<String>,
    /// When the asset was last uploaded; later than the release's
    /// `published_at` when the maintainer replaced it after publishing.
    #[serde(default)]
    pub updated_at: Option<String>,
    /// mise-versions supplied this asset, so the asset ID in `url` must be
    /// confirmed before use. Set by mise when it pins mirrored data (a value
    /// in the mirror's own JSON is overwritten), and kept in release caches so
    /// a later run still knows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_versions_host: bool,
}

type CacheGroup<T> = HashMap<String, CacheManager<T>>;

static RELEASES_CACHE: Lazy<RwLock<CacheGroup<Vec<GithubRelease>>>> = Lazy::new(Default::default);

static RELEASE_CACHE: Lazy<RwLock<CacheGroup<GithubRelease>>> = Lazy::new(Default::default);

static TAGS_CACHE: Lazy<RwLock<CacheGroup<Vec<String>>>> = Lazy::new(Default::default);

static DATED_TAGS_CACHE: Lazy<RwLock<CacheGroup<Vec<GithubTagWithDate>>>> =
    Lazy::new(Default::default);

static RELEASE_VERSIONS_CACHE: Lazy<RwLock<CacheGroup<Vec<ReleaseVersion>>>> =
    Lazy::new(Default::default);

static COMPLETE_RELEASES_CACHE: Lazy<RwLock<CacheGroup<CompleteReleases>>> =
    Lazy::new(Default::default);

static REPOSITORY_CACHE: Lazy<RwLock<CacheGroup<RepositoryIdentity>>> = Lazy::new(Default::default);

pub(crate) use not_found::RememberedNotFound;

pub static API_URL: &str = "https://api.github.com";

pub static API_PATH: &str = "/api/v3";

/// Without `MISE_LIST_ALL_VERSIONS`, mise normally fetches only the first page of
/// releases to save API quota. The read path filters out prereleases/drafts by
/// default, so a repo whose most recent releases are all prereleases (e.g. nightly
/// builds) would yield zero candidates. `list_releases_` therefore keeps paginating
/// until at least one stable release is seen, bounded to this many pages. (#10343)
const MAX_RELEASE_FALLBACK_PAGES: usize = 3;

async fn get_tags_cache(key: &str) -> RwLockReadGuard<'_, CacheGroup<Vec<String>>> {
    TAGS_CACHE
        .write()
        .await
        .entry(key.to_string())
        .or_insert_with(|| {
            CacheManagerBuilder::new(cache_dir().join(format!("{key}-tags.msgpack.z")))
                .with_fresh_duration(crate::network::fetch_remote_versions_cache(&Settings::get()))
                .build()
        });
    TAGS_CACHE.read().await
}

async fn get_dated_tags_cache(
    key: &str,
) -> RwLockReadGuard<'_, CacheGroup<Vec<GithubTagWithDate>>> {
    DATED_TAGS_CACHE
        .write()
        .await
        .entry(key.to_string())
        .or_insert_with(|| {
            CacheManagerBuilder::new(cache_dir().join(format!("{key}-dated-tags.msgpack.z")))
                .with_fresh_duration(crate::network::fetch_remote_versions_cache(&Settings::get()))
                .build()
        });
    DATED_TAGS_CACHE.read().await
}

async fn get_releases_cache(key: &str) -> RwLockReadGuard<'_, CacheGroup<Vec<GithubRelease>>> {
    RELEASES_CACHE
        .write()
        .await
        .entry(key.to_string())
        .or_insert_with(|| {
            CacheManagerBuilder::new(cache_dir().join(format!("{key}-all-releases.msgpack.z")))
                .with_fresh_duration(crate::network::fetch_remote_versions_cache(&Settings::get()))
                .build()
        });
    RELEASES_CACHE.read().await
}

async fn get_release_cache<'a>(key: &str) -> RwLockReadGuard<'a, CacheGroup<GithubRelease>> {
    RELEASE_CACHE
        .write()
        .await
        .entry(key.to_string())
        .or_insert_with(|| {
            CacheManagerBuilder::new(cache_dir().join(format!("{key}.msgpack.z")))
                .with_fresh_duration(crate::network::fetch_remote_versions_cache(&Settings::get()))
                .build()
        });
    RELEASE_CACHE.read().await
}

pub async fn list_releases(repo: &str) -> Result<Vec<GithubRelease>> {
    Ok(list_releases_including_prereleases(repo)
        .await?
        .into_iter()
        .filter(|r| !r.prerelease)
        .collect())
}

pub async fn list_releases_from_url(api_url: &str, repo: &str) -> Result<Vec<GithubRelease>> {
    // `false`: this variant's callers (ubi, spm, and the github backend's
    // security-feature probe) keep asset-less releases, so their pagination
    // must stop where it always did.
    Ok(
        list_releases_including_prereleases_from_url(api_url, repo, false)
            .await?
            .into_iter()
            .filter(|r| !r.prerelease)
            .collect(),
    )
}

/// Like [`list_releases`] but includes releases flagged `prerelease: true`.
/// Drafts are always filtered out. Callers opting in to pre-releases (e.g. the
/// `github:` backend with `prerelease = true`) use this variant; the cache is
/// shared with [`list_releases`] so there's no extra API cost.
pub async fn list_releases_including_prereleases(repo: &str) -> Result<Vec<GithubRelease>> {
    // The version goes into the hash: appended as text, "owner/foo" would
    // collide with the old key of a repository named "owner/foo-2".
    let key = format!(
        "{}-{}",
        repo.to_kebab_case(),
        crate::hash::hash_to_str(&(repo, RELEASE_LIST_CACHE_VERSION, mirror_source(repo)))
    );
    let cache = get_releases_cache(&key).await;
    let cache = cache.get(&key).unwrap();
    Ok(remember_mirrored_assets(
        cached_or_stale(cache, async || list_releases_(API_URL, repo, false).await).await?,
    ))
}

/// Re-register assets mise-versions supplied, for releases that may have come
/// out of an on-disk cache written by an earlier run.
fn remember_mirrored_assets<R: std::borrow::Borrow<GithubRelease>, T: AsRef<[R]>>(
    releases: T,
) -> T {
    for release in releases.as_ref() {
        for asset in &release.borrow().assets {
            if asset.from_versions_host {
                crate::versions_host::remember_mirrored_asset_api_url(&asset.url);
            }
        }
    }
    releases
}

/// `require_assets` reaches the fetch loop from the caller's own filter: the
/// `github:` backend drops releases with nothing uploaded, so for it a stable
/// release with no assets is not a place to stop paginating. See
/// `has_stopping_stable_release`. It is part of the cache key because the two
/// answers are different lists — the `true` list is a superset, and handing the
/// shorter one to a caller that filters is the bug this argument exists to fix.
pub async fn list_releases_including_prereleases_from_url(
    api_url: &str,
    repo: &str,
    require_assets: bool,
) -> Result<Vec<GithubRelease>> {
    let key = releases_cache_key(api_url, repo, require_assets);
    let cache = get_releases_cache(&key).await;
    let cache = cache.get(&key).unwrap();
    Ok(remember_mirrored_assets(
        cached_or_stale(cache, async || {
            list_releases_(api_url, repo, require_assets).await
        })
        .await?,
    ))
}

/// Cache key for one release listing.
///
/// `require_assets` cannot be a suffix on the readable part. Appending
/// `-with-assets` makes `("owner/foo", true)` and `("owner/foo-with-assets",
/// false)` the same string, and this cache is global and persisted, so one
/// repository would be served the other's releases. The hash of the tuple is
/// what separates them; the kebab-cased prefix is kept only so the file on disk
/// is still recognisable.
fn releases_cache_key(api_url: &str, repo: &str, require_assets: bool) -> String {
    format!(
        "{}-{}",
        format!("{}-{repo}", strip_url_credentials_in_arg(api_url)).to_kebab_case(),
        crate::hash::hash_to_str(&(
            api_url,
            repo,
            require_assets,
            RELEASE_LIST_CACHE_VERSION,
            mirror_source(repo)
        ))
    )
}

/// Bumped when cached release lists can no longer be trusted as written:
/// "2" since assets record `from_versions_host`, so a list cached before that
/// could pass mirrored asset IDs off as GitHub's.
const RELEASE_LIST_CACHE_VERSION: &str = "2";

/// Part of every release cache key: whether mise-versions may answer for
/// `repo`. Turning `use_versions_host` off, or adding a `url_replacements`
/// rule for GitHub, then starts from a fresh cache instead of serving mirror
/// data cached before it.
fn mirror_source(repo: &str) -> bool {
    // Not `prefer_offline`: offline runs should keep reading what was cached.
    Settings::get().use_versions_host
        && !crate::versions_host::github_is_url_replaced(Some(repo))
        && !crate::versions_host::github_repo_excluded(repo)
}

/// Whether the bounded prerelease fallback has found what it went looking for:
/// a stable release the caller will actually keep.
///
/// Without `require_assets` this is the original test — any published,
/// non-prerelease release. With it, a stable release that carries no assets no
/// longer counts, because the `github:` backend removes those from the version
/// list; stopping on one would leave an installable stable release sitting on a
/// page that is never fetched. Callers that keep every release pass `false` and
/// stop exactly where they always have.
fn has_stopping_stable_release(releases: &[GithubRelease], require_assets: bool) -> bool {
    releases
        .iter()
        .any(|r| !r.prerelease && !r.draft && (!require_assets || !r.assets.is_empty()))
}

async fn list_releases_(
    api_url: &str,
    repo: &str,
    require_assets: bool,
) -> Result<Vec<GithubRelease>> {
    if mirrors_github_metadata(api_url, repo) {
        let mirrored = list_releases_from_versions_host(repo, require_assets).await;
        let listed = mirror_or_github(
            &format!("GitHub releases of {repo}"),
            mirrored,
            async || {
                list_releases_from_api(api_url, repo, require_assets)
                    .await
                    .map(Some)
            },
        )
        .await?;
        match listed {
            Some(releases) => return Ok(releases),
            None => ensure_private_repo_lookup(repo, &format!("GitHub repository {repo}"))?,
        }
    }
    list_releases_from_api(api_url, repo, require_assets).await
}

/// [`list_releases_`] from `api_url` itself.
async fn list_releases_from_api(
    api_url: &str,
    repo: &str,
    require_assets: bool,
) -> Result<Vec<GithubRelease>> {
    let (mut url, mut releases, mut headers) = fetch_first_release_page(api_url, repo).await?;

    // Fetch additional pages when MISE_LIST_ALL_VERSIONS is set, or (bounded) while
    // every release seen so far is a prerelease/draft so a stable release is still
    // discovered on a repo dominated by nightlies. (#10343)
    // pages_fetched counts the initial page already fetched above, so the cap
    // applies to the total number of pages rather than to extra requests.
    let mut pages_fetched = 1;
    while let Some(next) = next_page(&headers) {
        if !*env::MISE_LIST_ALL_VERSIONS
            && (has_stopping_stable_release(&releases, require_assets)
                || pages_fetched >= MAX_RELEASE_FALLBACK_PAGES)
        {
            break;
        }
        let more;
        (url, more, headers) = fetch_next_release_page(api_url, &url, &next).await?;
        releases.extend(more);
        pages_fetched += 1;
    }
    releases.retain(|r| !r.draft);

    Ok(releases)
}

/// Page sizes asked of GitHub for a repository's first page of releases,
/// largest first. GitHub answers 504 to the largest when every release carries
/// hundreds of assets (be5invis/Iosevka), but serves a smaller page of the same
/// list.
const RELEASE_PAGE_SIZES: [u32; 3] = [100, 30, 10];

/// The first page of `repo`'s releases from the API, with the URL it came from
/// and its headers. A 5xx on a page size is retried with the next smaller one
/// (see [`RELEASE_PAGE_SIZES`]); the `Link` header then keeps that size for
/// the pages after it.
async fn fetch_first_release_page(
    api_url: &str,
    repo: &str,
) -> Result<(String, Vec<GithubRelease>, HeaderMap)> {
    let last = RELEASE_PAGE_SIZES.len() - 1;
    for (i, per_page) in RELEASE_PAGE_SIZES.into_iter().enumerate() {
        let url = format!("{api_url}/repos/{repo}/releases?per_page={per_page}");
        let headers = get_headers(&url, api_url)?;
        match crate::http::HTTP_FETCH
            .json_headers_with_headers::<Vec<GithubRelease>, _>(&url, &headers)
            .await
        {
            Ok((releases, headers)) => return Ok((url, releases, headers)),
            Err(err) if i < last && is_server_error(&err) => {
                debug!(
                    "GitHub failed to list {per_page} releases of {repo} at once, asking for fewer: {err:#}"
                );
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("the smallest page size returns its result")
}

/// Retry a large release page at the same offset. GitHub can serve the
/// first pages but time out on a later one with much larger asset lists.
async fn fetch_next_release_page(
    api_url: &str,
    previous: &str,
    next: &str,
) -> Result<(String, Vec<GithubRelease>, HeaderMap)> {
    let mut url = crate::http::resolve_pagination_url(previous, next)?;
    loop {
        let headers = get_headers(&url, api_url)?;
        match crate::http::HTTP_FETCH
            .json_headers_with_headers::<Vec<GithubRelease>, _>(&url, &headers)
            .await
        {
            Ok((releases, headers)) => return Ok((url, releases, headers)),
            Err(err) if is_server_error(&err) => {
                let Some(smaller) = smaller_release_page(&url) else {
                    return Err(err);
                };
                url = smaller;
            }
            Err(err) => return Err(err),
        }
    }
}

fn smaller_release_page(url: &str) -> Option<String> {
    let mut url = url::Url::parse(url).ok()?;
    let (mut page, mut size) = (None, None);
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "page" if page.is_none() => page = Some(value.parse::<u32>().ok()?),
            "per_page" if size.is_none() => size = Some(value.parse::<u32>().ok()?),
            // Leave opaque cursors and nonstandard pagination alone.
            _ => return None,
        }
    }
    // Use only divisors so no release is skipped or repeated. Follow the
    // returned Link from here on, still counting each successful page.
    let size = size?;
    let smaller = match size {
        100 => 50,
        50 | 30 => 10,
        _ => return None,
    };
    let offset = page?.checked_sub(1)?.checked_mul(size)?;
    url.set_query(Some(&format!(
        "per_page={smaller}&page={}",
        offset / smaller + 1
    )));
    Some(url.into())
}

/// Whether `err` is, or was caused by, an HTTP 5xx answer.
fn is_server_error(err: &jdx_err::Report) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::status)
            .is_some_and(|status| status.is_server_error())
    })
}

/// [`list_releases_`] through mise-versions. `Ok(None)` when mise-versions
/// does not know the repository: private or missing.
async fn list_releases_from_versions_host(
    repo: &str,
    require_assets: bool,
) -> Result<Option<Vec<GithubRelease>>> {
    let releases =
        paginate_mirrored_releases(require_assets, *env::MISE_LIST_ALL_VERSIONS, |page| {
            crate::versions_host::github_releases(repo, page)
        })
        .await?;
    if releases.is_some() {
        trace!("got GitHub releases for {repo} from mise-versions");
    }
    Ok(releases)
}

/// Page through mirrored release lists with the same stopping rules as the
/// direct loop in [`list_releases_from_api`].
///
/// `Ok(None)` only when the first page is a 404. A later page missing means
/// the listing changed or the mirror broke while paging, which is an error:
/// answering with half a list from each source could skip or repeat releases.
/// For the same reason a page that fails sends the whole listing to GitHub.
/// Past the pages mise-versions serves the listing simply ends there; older
/// releases are not fetched from GitHub.
async fn paginate_mirrored_releases<F, Fut>(
    require_assets: bool,
    list_all: bool,
    mut fetch_page: F,
) -> Result<Option<Vec<GithubRelease>>>
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = Result<Option<crate::versions_host::GithubReleasesPage>>>,
{
    let mut releases = Vec::new();
    let mut page = 1;
    let mut pages_fetched = 0;
    loop {
        let Some(list) = fetch_page(page).await? else {
            if page == 1 {
                return Ok(None);
            }
            bail!("mise-versions has no page {page} of a GitHub release list it listed before");
        };
        releases.extend(list.releases);
        pages_fetched += 1;
        if !list_all
            && (has_stopping_stable_release(&releases, require_assets)
                || pages_fetched >= MAX_RELEASE_FALLBACK_PAGES)
        {
            break;
        }
        let Some(next) = list.next_page else {
            if list.truncated {
                debug!(
                    "mise-versions serves the newest {pages_fetched} pages of this release list; older releases are not listed"
                );
            }
            break;
        };
        // The page count bounds the loop even if a page number repeats.
        if pages_fetched >= crate::versions_host::GITHUB_RELEASES_MAX_PAGES {
            debug!("stopping after the {pages_fetched} release pages mise-versions serves");
            break;
        }
        page = next;
    }
    Ok(Some(releases))
}

/// [`mirrors_github_metadata`] for `repo`'s tag list, which `url_replacements`
/// may reroute on its own.
fn mirrors_github_tags(api_url: &str, repo: &str) -> bool {
    mirrors_github_metadata(api_url, repo)
        && !crate::versions_host::github_api_url_is_replaced(&format!(
            "{}/repos/{repo}/tags?per_page=100",
            api_url.trim_end_matches('/')
        ))
}

/// Whether mise-versions is the source of `repo`'s tags, as [`mirror_source`]
/// is for releases: from configuration alone, not whether this command may go
/// online, so prefer-offline and offline runs still find what was cached.
fn tags_mirror_source(api_url: &str, repo: &str) -> bool {
    is_public_github_api_base(api_url)
        && mirror_source(repo)
        && !crate::versions_host::github_api_url_is_replaced(&format!(
            "{}/repos/{repo}/tags?per_page=100",
            api_url.trim_end_matches('/')
        ))
}

/// Part of every tag cache key: which source answers for `repo`'s tags, so
/// turning `use_versions_host` off or adding a `url_replacements` rule starts
/// from a fresh cache, as release lists do (see [`mirror_source`]).
fn tags_cache_key(api_url: &str, repo: &str) -> String {
    format!(
        "{}-{}",
        format!("{}-{repo}", strip_url_credentials_in_arg(api_url)).to_kebab_case(),
        crate::hash::hash_to_str(&(api_url, repo, tags_mirror_source(api_url, repo)))
    )
}

fn api_tags_cache_key(repo: &str, list_all: bool) -> String {
    let key = tags_cache_key(API_URL, repo);
    if list_all { format!("{key}-all") } else { key }
}

/// `repo`'s whole release or tag list from mise-versions, one request for
/// any number of entries. `None` sends the caller to the paged mirror
/// endpoints, not straight to GitHub: they decide what a 404 means (a private
/// repository) and whether a failure is asked of api.github.com. A truncated
/// list (a newest-first prefix) goes to the paged endpoints too.
async fn whole_list(
    repo: &str,
    list: crate::versions_host::GithubList<'_>,
) -> Option<crate::versions_host::GithubVersionsList> {
    match crate::versions_host::github_versions_list(repo, list).await {
        // A truncated list is still being crawled, or longer than the
        // mise-versions crawl allows. It isn't used, so it is never cached as
        // a whole list: the paged endpoints answer, as before.
        Ok(Some(found)) if found.truncated => {
            debug!("mise-versions' {list:?} list for {repo} is truncated; paging instead");
            None
        }
        // An empty list is no answer either: a repository mise asks about
        // nearly always has releases or tags, and a baked list that lost them
        // (a bad read of GitHub) would otherwise hide every version. The paged
        // endpoints are asked, and answer a repository that really has none.
        Ok(Some(found)) if found.releases.is_empty() && found.tags.is_empty() => {
            debug!("mise-versions' {list:?} list for {repo} is empty; paging instead");
            None
        }
        Ok(Some(found)) => Some(found),
        Ok(None) => None,
        Err(err) => {
            debug!("mise-versions' whole {list:?} list for {repo} failed, paging instead: {err:#}");
            None
        }
    }
}

/// Whether every release in `list` has a date. An undated one would pass any
/// release-age cutoff, so such a list is paged instead, where each release
/// carries its dates.
fn all_releases_dated(list: &crate::versions_host::GithubVersionsList) -> bool {
    list.releases
        .iter()
        .all(|r| r.date.as_deref().is_some_and(|d| !d.is_empty()))
}

/// `repo`'s releases as listing versions needs them, newest first in
/// GitHub's order. From mise-versions' whole list when it applies, otherwise
/// (and for a repository it doesn't list) from the paged release listing,
/// with `require_assets` as for [`list_releases_including_prereleases_from_url`].
/// Cached like a release listing.
pub async fn list_release_versions(
    api_url: &str,
    repo: &str,
    require_assets: bool,
) -> Result<Vec<ReleaseVersion>> {
    let key = format!(
        "{}-versions-{}",
        format!("{}-{repo}", strip_url_credentials_in_arg(api_url)).to_kebab_case(),
        crate::hash::hash_to_str(&(
            api_url,
            repo,
            require_assets,
            RELEASE_LIST_CACHE_VERSION,
            is_public_github_api_base(api_url) && mirror_source(repo)
        ))
    );
    RELEASE_VERSIONS_CACHE
        .write()
        .await
        .entry(key.clone())
        .or_insert_with(|| {
            CacheManagerBuilder::new(cache_dir().join(format!("{key}.msgpack.z")))
                .with_fresh_duration(crate::network::fetch_remote_versions_cache(&Settings::get()))
                .build()
        });
    let caches = RELEASE_VERSIONS_CACHE.read().await;
    let cache = caches.get(&key).unwrap();
    cached_or_stale(cache, async || {
        if mirrors_github_metadata(api_url, repo)
            && let Some(list) = whole_list(repo, crate::versions_host::GithubList::Releases)
                .await
                .filter(all_releases_dated)
        {
            return Ok(list.releases.into_iter().map(Into::into).collect());
        }
        Ok(
            list_releases_including_prereleases_from_url(api_url, repo, require_assets)
                .await?
                .into_iter()
                .map(Into::into)
                .collect(),
        )
    })
    .await
}

/// A repository's releases as far as [`list_complete_release_versions`] lists
/// them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompleteReleases {
    /// Newest first, in GitHub's order, without drafts.
    pub releases: Vec<ReleaseVersion>,
    /// The listing stopped at its page budget, leaving older releases out.
    pub cut_short: bool,
}

/// [`list_release_versions`] for a lookup that may name any release, older ones
/// included: mise-versions' whole list when it applies, and otherwise every
/// release within the release mirror's page budget, rather than stopping at the
/// first page that holds a stable one. Cached the same way.
pub async fn list_complete_release_versions(api_url: &str, repo: &str) -> Result<CompleteReleases> {
    let key = format!(
        "{}-releases-complete-{}",
        repo.to_kebab_case(),
        crate::hash::hash_to_str(&(
            api_url,
            repo,
            RELEASE_LIST_CACHE_VERSION,
            mirror_source(repo)
        ))
    );
    COMPLETE_RELEASES_CACHE
        .write()
        .await
        .entry(key.clone())
        .or_insert_with(|| {
            CacheManagerBuilder::new(cache_dir().join(format!("{key}.msgpack.z")))
                .with_fresh_duration(crate::network::fetch_remote_versions_cache(&Settings::get()))
                .build()
        });
    let caches = COMPLETE_RELEASES_CACHE.read().await;
    let cache = caches.get(&key).unwrap();
    cached_or_stale(cache, async || {
        if mirrors_github_metadata(api_url, repo)
            && let Some(list) = whole_list(repo, crate::versions_host::GithubList::Releases)
                .await
                .filter(all_releases_dated)
        {
            return Ok(CompleteReleases {
                releases: list.releases.into_iter().map(Into::into).collect(),
                cut_short: false,
            });
        }
        let (releases, cut_short) = list_releases_page_budget(api_url, repo).await?;
        Ok(CompleteReleases {
            releases: releases
                .into_iter()
                .filter(|r| !r.draft)
                .map(Into::into)
                .collect(),
            cut_short,
        })
    })
    .await
}

/// Every release `repo` has within the release mirror's page budget, from the
/// paged mirror first and GitHub only when the mirror cannot answer, and
/// whether the budget left some out. Unlike [`list_releases_`] it does not stop
/// at the first stable release, which in a monorepo may belong to an unrelated
/// component.
async fn list_releases_page_budget(
    api_url: &str,
    repo: &str,
) -> Result<(Vec<GithubRelease>, bool)> {
    if mirrors_github_metadata(api_url, repo) {
        // whether the last page read says there are more
        let more = AtomicBool::new(false);
        let mirrored = paginate_mirrored_releases(false, true, |page| {
            let more = &more;
            async move {
                let list = crate::versions_host::github_releases(repo, page).await?;
                if let Some(list) = &list {
                    more.store(
                        list.next_page.is_some() || list.truncated,
                        Ordering::Relaxed,
                    );
                }
                Ok(list)
            }
        })
        .await
        .map(|listed| listed.map(|releases| (releases, more.load(Ordering::Relaxed))));
        let listed = mirror_or_github(
            &format!("GitHub releases of {repo}"),
            mirrored,
            async || list_release_pages_from_api(api_url, repo).await.map(Some),
        )
        .await?;
        match listed {
            Some(releases) => return Ok(releases),
            None => ensure_private_repo_lookup(repo, &format!("GitHub repository {repo}"))?,
        }
    }
    list_release_pages_from_api(api_url, repo).await
}

/// [`list_releases_page_budget`] from the GitHub API itself. GitHub's
/// anonymous API rejects results beyond the first 1000 even when it supplies a
/// next-page link, so the page count is always bounded, as the mirror's is.
async fn list_release_pages_from_api(
    api_url: &str,
    repo: &str,
) -> Result<(Vec<GithubRelease>, bool)> {
    let (mut url, mut releases, mut headers) = fetch_first_release_page(api_url, repo).await?;
    let mut pages_fetched = 1;
    while let Some(next) = next_page(&headers) {
        if pages_fetched >= crate::versions_host::GITHUB_RELEASES_MAX_PAGES {
            return Ok((releases, true));
        }
        let more;
        (url, more, headers) = fetch_next_release_page(api_url, &url, &next).await?;
        releases.extend(more);
        pages_fetched += 1;
    }
    Ok((releases, false))
}

/// [`list_release_versions`] limited to the releases carrying an asset named
/// `asset`, which mise-versions filters for itself. The API fallback normally
/// reads up to ten pages: unrelated stable releases must not stop discovery,
/// nor may a recent match hide older candidates for release-age filtering.
pub async fn list_release_versions_with_asset(
    repo: &str,
    asset: &str,
) -> Result<Vec<ReleaseVersion>> {
    release_versions_with_asset(repo, asset, false).await
}

/// [`list_release_versions_with_asset`] fetched afresh, replacing the cached
/// copy, for a caller whose release is missing from the listing it has.
pub async fn refresh_release_versions_with_asset(
    repo: &str,
    asset: &str,
) -> Result<Vec<ReleaseVersion>> {
    release_versions_with_asset(repo, asset, true).await
}

async fn release_versions_with_asset(
    repo: &str,
    asset: &str,
    refresh: bool,
) -> Result<Vec<ReleaseVersion>> {
    // Cached like the unfiltered list, so a copy saved earlier can stand in
    // while mise-versions is temporarily unavailable.
    let key = format!(
        "{}-versions-with-asset-paged-{}",
        repo.to_kebab_case(),
        crate::hash::hash_to_str(&(repo, asset, RELEASE_LIST_CACHE_VERSION, mirror_source(repo)))
    );
    RELEASE_VERSIONS_CACHE
        .write()
        .await
        .entry(key.clone())
        .or_insert_with(|| {
            CacheManagerBuilder::new(cache_dir().join(format!("{key}.msgpack.z")))
                .with_fresh_duration(crate::network::fetch_remote_versions_cache(&Settings::get()))
                .build()
        });
    if refresh {
        // Fetch before taking the lock: paging and retries are slow, and the
        // cache map is shared by every repository.
        let fetched = fetch_release_versions_with_asset(repo, asset).await;
        let mut caches = RELEASE_VERSIONS_CACHE.write().await;
        let cache = caches.get_mut(&key).unwrap();
        return match fetched {
            Ok(versions) => cache.refresh_async(|| async { Ok(versions) }).await,
            Err(err) => stale_on_temporary_failure(cache, err),
        };
    }
    let caches = RELEASE_VERSIONS_CACHE.read().await;
    let cache = caches.get(&key).unwrap();
    cached_or_stale(cache, async || {
        fetch_release_versions_with_asset(repo, asset).await
    })
    .await
}

async fn fetch_release_versions_with_asset(repo: &str, asset: &str) -> Result<Vec<ReleaseVersion>> {
    if mirrors_github_metadata(API_URL, repo)
        && let Some(list) = whole_list(
            repo,
            crate::versions_host::GithubList::ReleasesWithAsset(asset),
        )
        .await
        .filter(all_releases_dated)
    {
        return Ok(list.releases.into_iter().map(Into::into).collect());
    }

    // Same page budget as the release mirror, rather than the generic
    // listing's bounded search for any stable release. Kept separate from
    // that listing and its cache, which may hold only the first page of a
    // busy monorepo.
    let (releases, _) = list_releases_page_budget(API_URL, repo).await?;
    Ok(releases
        .into_iter()
        .filter(|r| !r.draft && r.assets.iter().any(|a| a.name == asset))
        .map(Into::into)
        .collect())
}

/// The newest stable release in mise-versions' whole list of `repo`'s
/// releases, when that list was read from GitHub within
/// [`LISTED_LATEST_MAX_AGE`]. It stands in for GitHub's "latest" mark
/// when that can't be read, as for a release without assets, which
/// mise-versions doesn't serve; GitHub's mark is the newest stable release
/// unless a maintainer moved it.
pub async fn newest_listed_stable_release(repo: &str) -> Option<ReleaseVersion> {
    let list = whole_list(repo, crate::versions_host::GithubList::Releases).await?;
    let newest = newest_stable_if_fresh(list, jiff::Timestamp::now(), LISTED_LATEST_MAX_AGE);
    if newest.is_none() {
        debug!("mise-versions' release list for {repo} is too old or has no stable release");
    }
    newest
}

/// How old a whole release list may be for [`newest_listed_stable_release`]:
/// mise-versions reads a quiet repository's first page about every 6 hours,
/// plus up to a deploy (jdx/mise-versions' `docs/github-versions.md`), so a
/// tighter limit would turn most lists away.
const LISTED_LATEST_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(7 * 60 * 60);

/// The first stable release in `list` (GitHub's order, newest first), if the
/// list was read from GitHub no more than `max_age` before `now`. A list
/// without a readable `fetched_at` is not trusted for this.
fn newest_stable_if_fresh(
    list: crate::versions_host::GithubVersionsList,
    now: jiff::Timestamp,
    max_age: std::time::Duration,
) -> Option<ReleaseVersion> {
    let fetched_at: jiff::Timestamp = list.fetched_at.as_deref()?.parse().ok()?;
    let age = now.duration_since(fetched_at);
    if std::time::Duration::try_from(age).is_ok_and(|age| age > max_age) {
        return None;
    }
    list.releases
        .into_iter()
        .find(|r| !r.prerelease)
        .map(Into::into)
}

/// A repository's tags from mise-versions: the first page, or with `list_all`
/// every page it serves. `Ok(None)` when mise-versions doesn't list the
/// repository.
async fn list_mirrored_tags(
    repo: &str,
    list_all: bool,
    dates: bool,
) -> Result<Option<Vec<crate::versions_host::GithubMirroredTag>>> {
    paginate_mirrored_tags(list_all, |page| {
        crate::versions_host::github_tags(repo, page, dates)
    })
    .await
}

/// Page through mirrored tag lists, as [`paginate_mirrored_releases`] does
/// for releases: a 404 on the first page is `Ok(None)`, one later on is an
/// error, and the listing ends at the pages mise-versions serves.
async fn paginate_mirrored_tags<F, Fut>(
    list_all: bool,
    mut fetch_page: F,
) -> Result<Option<Vec<crate::versions_host::GithubMirroredTag>>>
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = Result<Option<crate::versions_host::GithubTagsPage>>>,
{
    let mut tags = Vec::new();
    let mut page = 1;
    for pages_fetched in 1.. {
        let Some(list) = fetch_page(page).await? else {
            if page == 1 {
                return Ok(None);
            }
            bail!("mise-versions has no page {page} of a GitHub tag list it listed before");
        };
        tags.extend(list.tags);
        let Some(next) = list.next_page.filter(|_| list_all) else {
            if list_all && list.truncated {
                debug!(
                    "mise-versions serves the first {pages_fetched} pages of tags; the rest are not listed"
                );
            }
            break;
        };
        if pages_fetched >= crate::versions_host::GITHUB_RELEASES_MAX_PAGES {
            break;
        }
        page = next;
    }
    Ok(Some(tags))
}

/// `cache`'s value, fetched with `fetch` when it is missing or stale. When
/// the fetch fails because mise-versions is temporarily unavailable (429,
/// 5xx, no connection), including when the api.github.com lookup
/// [`mirror_or_github`] makes after it fails too, a copy cached earlier
/// stands in however old it is, rather than an error.
async fn cached_or_stale<T, F, Fut>(cache: &CacheManager<T>, fetch: F) -> Result<T>
where
    T: Clone + serde::Serialize + serde::de::DeserializeOwned,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    // Boxed: the fetch is a deep chain of futures (paging, HTTP), and keeping
    // it inline pushes callers' futures past rustc's layout depth limit.
    match cache.get_or_try_init_async(|| Box::pin(fetch())).await {
        Ok(val) => Ok(val.clone()),
        Err(err) => stale_on_temporary_failure(cache, err),
    }
}

/// The copy `cache` holds, whatever its age, in place of `err` when that is
/// mise-versions being temporarily unavailable; otherwise `err`.
fn stale_on_temporary_failure<T>(cache: &CacheManager<T>, err: jdx_err::Report) -> Result<T>
where
    T: Clone + serde::Serialize + serde::de::DeserializeOwned,
{
    if !crate::versions_host::is_temporarily_unavailable(&err) {
        return Err(err);
    }
    match cache.get_cached() {
        Ok(stale) => {
            warn!("{err:#}\nusing the copy mise cached earlier");
            Ok(stale)
        }
        Err(_) => Err(err),
    }
}

/// Whether mise-versions answers for `api_url`'s GitHub metadata about `repo`
/// before GitHub. When it does, GitHub itself is asked only when mise-versions
/// errored (see [`mirror_or_github`]), or for a repository mise-versions does
/// not know, and then only with a token (see [`ensure_private_repo_lookup`]):
/// unauthenticated callers get 60 GitHub API requests an hour, so normal usage
/// must not spend them. The direct API stays the source with
/// `use_versions_host = false`, with `url_replacements` that reroute GitHub,
/// and for GitHub Enterprise or any other custom `api_url`.
fn mirrors_github_metadata(api_url: &str, repo: &str) -> bool {
    is_public_github_api_base(api_url) && crate::versions_host::enabled_for_github_repo(repo)
}

/// What mise-versions made of a lookup of GitHub metadata.
pub(crate) enum MirrorAnswer<T> {
    /// Its answer, which is trusted: a 404 (`None` from `versions_host`) or
    /// an empty list is never asked of GitHub again.
    Answered(T),
    /// It timed out, lost the connection, or answered 429 or 5xx, so
    /// api.github.com is asked instead (see
    /// [`crate::versions_host::retries_on_github`]).
    Unavailable(jdx_err::Report),
}

impl<T> MirrorAnswer<T> {
    /// Sort a mise-versions result. `Err` is a failure GitHub isn't asked
    /// to make up for: a 403, or an answer that doesn't check out.
    pub(crate) fn from_result(result: Result<T>) -> Result<Self> {
        match result {
            Ok(answer) => Ok(Self::Answered(answer)),
            Err(err) if crate::versions_host::retries_on_github(&err) => Ok(Self::Unavailable(err)),
            Err(err) => Err(err),
        }
    }
}

/// The one place mise decides between mise-versions and api.github.com for
/// GitHub metadata: `mirrored`, mise-versions' answer to the lookup `what`,
/// when it has one (see [`MirrorAnswer`]); otherwise `github()`, the same
/// lookup on api.github.com with the user's token if one is set. When GitHub
/// fails too, the error names both failures.
pub(crate) async fn mirror_or_github<T, F, Fut>(
    what: &str,
    mirrored: Result<T>,
    github: F,
) -> Result<T>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    match MirrorAnswer::from_result(mirrored) {
        Ok(MirrorAnswer::Answered(answer)) => Ok(answer),
        Ok(MirrorAnswer::Unavailable(mirror_err)) => {
            debug!(
                "mise-versions failed to answer for {what}, asking api.github.com: {mirror_err:#}"
            );
            // Boxed: the GitHub lookup pages through HTTP requests, and
            // keeping it inline pushes callers' futures past rustc's layout
            // depth limit.
            Box::pin(github()).await.map_err(|github_err| {
                crate::versions_host::GithubRetryFailed::new(what, &mirror_err, github_err).into()
            })
        }
        Err(err) => Err(err.wrap_err(versions_host_failure(what))),
    }
}

/// How a 404 for something in a public repository reads, which no token would
/// change.
const MIRROR_404: &str = "(404 from mise-versions.jdx.dev)";
/// The same when mise-versions could not say that the repository is public.
const MIRROR_404_UNSURE: &str =
    "(404 from mise-versions.jdx.dev, whose list of the repository's releases could not be read)";

/// After mise-versions answered 404 for `what` in `repo` (a release tag, a
/// directory): only a repository mise-versions doesn't list at all may be
/// private. A public repository's missing tag or path is a plain 404, which
/// must not reach GitHub: callers try `v1.2.3` and then `1.2.3`, and a
/// missing skill directory would cost an API request every install.
async fn after_mirror_404(repo: &str, what: &str) -> Result<()> {
    match crate::versions_host::github_releases(repo, 1).await {
        Ok(None) => ensure_private_repo_lookup(repo, what),
        // A listing that failed can't say the repository is private; the 404
        // stands, so callers still try their next spelling of the tag.
        Err(_) => bail!("{what} not found {MIRROR_404_UNSURE}"),
        Ok(Some(_)) => bail!("{what} not found {MIRROR_404}"),
    }
}

/// After mise-versions answered 404: GitHub may still hold `what` in a private
/// repository, which mise-versions never serves. Asking needs the user's
/// token, so without one the 404 is the answer.
fn ensure_private_repo_lookup(repo: &str, what: &str) -> Result<()> {
    if has_github_api_credentials() {
        debug!("mise-versions does not know {repo}; asking GitHub, which may hold it privately");
        return Ok(());
    }
    bail!(
        "{what} not found (404 from mise-versions.jdx.dev, which mise asks before \
         api.github.com). If the repository is private, set GITHUB_TOKEN; to ask GitHub \
         directly, set use_versions_host = false."
    )
}

/// Whether requests to api.github.com would carry the user's credentials: a
/// token, or a `~/.netrc` entry for the host, which the HTTP client applies
/// when no token does.
pub(crate) fn has_github_api_credentials() -> bool {
    resolve_token("api.github.com").is_some()
        || url::Url::parse(API_URL).is_ok_and(|url| {
            crate::http::netrc_headers(&url).contains_key(reqwest::header::AUTHORIZATION)
        })
}

/// The context of a mise-versions failure that isn't retried on GitHub (see
/// [`MirrorAnswer`]).
pub(crate) fn versions_host_failure(what: &str) -> String {
    format!(
        "failed to read {what} from mise-versions.jdx.dev. Try again later, or set \
         use_versions_host = false to ask api.github.com directly."
    )
}

/// Whether any of `attested` (repositories that attestations vouch for, as
/// `owner/repo`) is `owner/repo`, directly or through a rename or transfer.
pub async fn attested_by_repository(owner: &str, repo: &str, attested: &[String]) -> bool {
    let requested = format!("{owner}/{repo}");
    if attested.iter().any(|a| a.eq_ignore_ascii_case(&requested)) {
        return true;
    }
    // A rename or transfer: attestations name the repository as it was when
    // they were made. Ask GitHub where both names lead now. It keeps
    // redirecting an old name until someone else takes it, so matching here
    // is GitHub's word that they are the same repository.
    let Ok(canonical) = canonical_repo(&requested).await else {
        return false;
    };
    let mut others: Vec<String> = attested.iter().map(|a| a.to_ascii_lowercase()).collect();
    others.sort();
    others.dedup();
    // An attestation set is a handful of entries; don't let a long one turn
    // into a stream of requests.
    for other in others.iter().take(5) {
        if canonical_repo(other)
            .await
            .is_ok_and(|c| c.eq_ignore_ascii_case(&canonical))
        {
            return true;
        }
    }
    false
}

pub async fn list_tags(repo: &str, list_all: bool) -> Result<Vec<String>> {
    let list_all = list_all || *env::MISE_LIST_ALL_VERSIONS;
    let key = api_tags_cache_key(repo, list_all);
    let cache = get_tags_cache(&key).await;
    let cache = cache.get(&key).unwrap();
    cached_or_stale(cache, || list_tags_(API_URL, repo, list_all)).await
}

pub async fn list_tags_from_url(api_url: &str, repo: &str) -> Result<Vec<String>> {
    let key = tags_cache_key(api_url, repo);
    let cache = get_tags_cache(&key).await;
    let cache = cache.get(&key).unwrap();
    cached_or_stale(cache, async || {
        list_tags_(api_url, repo, *env::MISE_LIST_ALL_VERSIONS).await
    })
    .await
}

/// `list_all` is `MISE_LIST_ALL_VERSIONS`, taken as an argument rather than read here so
/// tests can exercise the pagination loop: the env var is a process-wide `Lazy` that other
/// modules' tests have already forced by the time this one runs.
async fn list_tags_(api_url: &str, repo: &str, list_all: bool) -> Result<Vec<String>> {
    if mirrors_github_tags(api_url, repo) {
        if let Some(list) = whole_list(repo, crate::versions_host::GithubList::Tags).await {
            return Ok(list.tags.into_iter().map(|t| t.tag).collect());
        }
        let mirrored = list_mirrored_tags(repo, list_all, false)
            .await
            .map(|tags| tags.map(|tags| tags.into_iter().map(|t| t.name).collect()));
        let listed = mirror_or_github(&format!("tags of {repo}"), mirrored, async || {
            list_tags_from_api(api_url, repo, list_all).await.map(Some)
        })
        .await?;
        match listed {
            Some(tags) => return Ok(tags),
            None => ensure_private_repo_lookup(repo, &format!("GitHub repository {repo}"))?,
        }
    }
    list_tags_from_api(api_url, repo, list_all).await
}

/// [`list_tags_`] from `api_url` itself.
async fn list_tags_from_api(api_url: &str, repo: &str, list_all: bool) -> Result<Vec<String>> {
    let mut url = format!("{api_url}/repos/{repo}/tags?per_page=100");
    let headers = get_headers(&url, api_url)?;
    let (mut tags, mut headers) = crate::http::HTTP_FETCH
        .json_headers_with_headers::<Vec<GithubTag>, _>(&url, &headers)
        .await?;

    if list_all {
        while let Some(next) = next_page(&headers) {
            url = crate::http::resolve_pagination_url(&url, &next)?;
            headers = get_headers(&url, api_url)?;
            let (more, h) = crate::http::HTTP_FETCH
                .json_headers_with_headers::<Vec<GithubTag>, _>(&url, &headers)
                .await?;
            tags.extend(more);
            headers = h;
        }
    }

    Ok(tags.into_iter().map(|t| t.name).collect())
}

/// List `repo`'s tags with the commit dates mise-versions already knows, at the
/// request cost of [`list_tags`].
///
/// Unlike [`list_tags_with_dates`] this never asks GitHub for a commit per tag,
/// which for a repository with thousands of tags is thousands of requests. A tag
/// mise-versions has no date for, and every tag when mise-versions is not the
/// source, comes back with `date: None`; date those one at a time with
/// [`tag_commit_date`], for the few versions a release-age cutoff decides on.
pub async fn list_tags_with_known_dates(
    repo: &str,
    list_all: bool,
) -> Result<Vec<GithubTagWithDate>> {
    let list_all = list_all || *env::MISE_LIST_ALL_VERSIONS;
    let key = api_tags_cache_key(repo, list_all);
    let cache = get_dated_tags_cache(&key).await;
    let cache = cache.get(&key).unwrap();
    cached_or_stale(cache, || {
        list_tags_with_known_dates_(API_URL, repo, list_all)
    })
    .await
}

/// `list_all` is a parameter for the reason given on [`list_tags_`].
async fn list_tags_with_known_dates_(
    api_url: &str,
    repo: &str,
    list_all: bool,
) -> Result<Vec<GithubTagWithDate>> {
    if mirrors_github_tags(api_url, repo) {
        if let Some(list) = whole_list(repo, crate::versions_host::GithubList::Tags).await {
            return Ok(list
                .tags
                .into_iter()
                .map(|t| GithubTagWithDate {
                    name: t.tag,
                    date: t.date.filter(|d| !d.is_empty()),
                })
                .collect());
        }
        // `dates=1` costs no more requests than the undated page.
        let mirrored = list_mirrored_tags(repo, list_all, true).await.map(|tags| {
            tags.map(|tags| {
                tags.into_iter()
                    .map(|t| GithubTagWithDate {
                        name: t.name,
                        date: t.date.filter(|d| !d.is_empty()),
                    })
                    .collect()
            })
        });
        let listed = mirror_or_github(&format!("tags of {repo}"), mirrored, async || {
            list_tags_from_api(api_url, repo, list_all)
                .await
                .map(|tags| Some(undated_tags(tags)))
        })
        .await?;
        match listed {
            Some(tags) => return Ok(tags),
            None => ensure_private_repo_lookup(repo, &format!("GitHub repository {repo}"))?,
        }
    }
    list_tags_from_api(api_url, repo, list_all)
        .await
        .map(undated_tags)
}

fn undated_tags(tags: Vec<String>) -> Vec<GithubTagWithDate> {
    tags.into_iter()
        .map(|name| GithubTagWithDate { name, date: None })
        .collect()
}

/// A ref goes in the path as GitHub resolves it: each segment is encoded, the
/// `/` between them is not.
fn commit_url(api_url: &str, repo: &str, git_ref: &str) -> String {
    let git_ref = git_ref
        .split('/')
        .map(|segment| urlencoding::encode(segment).into_owned())
        .collect::<Vec<_>>()
        .join("/");
    format!("{api_url}/repos/{repo}/commits/{git_ref}")
}

/// Whether `git_ref` is a full commit SHA, which names one commit for good.
pub fn is_full_commit_sha(git_ref: &str) -> bool {
    matches!(git_ref.len(), 40 | 64) && git_ref.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The commit `git_ref`, a branch, tag, SHA or `HEAD` for the default branch,
/// names in `repo` now. A full SHA is answered without a request.
pub async fn resolve_commit(repo: &str, git_ref: &str) -> Result<String> {
    resolve_commit_from(API_URL, repo, git_ref).await
}

pub async fn resolve_commit_from(api_url: &str, repo: &str, git_ref: &str) -> Result<String> {
    if is_full_commit_sha(git_ref) {
        return Ok(git_ref.to_ascii_lowercase());
    }
    let url = commit_url(api_url, repo, git_ref);
    let mut headers = get_headers(&url, api_url)?;
    headers.insert(
        reqwest::header::ACCEPT,
        HeaderValue::from_static("application/vnd.github.sha"),
    );
    let body = crate::http::HTTP_FETCH
        .get_bytes_with_headers(&url, headers)
        .await
        .wrap_err_with(|| format!("failed to resolve {git_ref} of {repo}"))?;
    let sha = String::from_utf8_lossy(body.as_ref()).trim().to_string();
    if !is_full_commit_sha(&sha) {
        bail!("unexpected response resolving {git_ref} of {repo}");
    }
    Ok(sha.to_ascii_lowercase())
}

/// How many pages of a branch's history [`resolve_commit_before`] reads.
const HISTORY_PAGES: usize = 10;
const HISTORY_PAGE: usize = 100;

#[derive(Debug, Deserialize)]
struct ListedCommit {
    sha: String,
    commit: GithubCommitInfo,
    #[serde(default)]
    parents: Vec<CommitParent>,
}

#[derive(Debug, Deserialize)]
struct CommitParent {
    sha: String,
}

#[derive(Debug, Deserialize)]
struct MatchingRef {
    #[serde(rename = "ref")]
    name: String,
}

impl ListedCommit {
    fn is_at_or_before(&self, cutoff: jiff::Timestamp) -> Result<bool> {
        let date: jiff::Timestamp = self
            .commit
            .committer
            .date
            .parse()
            .wrap_err_with(|| format!("commit {} has an unreadable date", self.sha))?;
        Ok(date <= cutoff)
    }
}

/// Whether `ancestor` is a parent of `commit`, a parent of one of those, and so
/// on, as far as the commits read tell.
fn descends(commits: &HashMap<String, ListedCommit>, commit: &str, ancestor: &str) -> bool {
    let mut seen = HashSet::new();
    let mut pending = vec![commit];
    while let Some(sha) = pending.pop() {
        let Some(commit) = commits.get(sha) else {
            continue;
        };
        for parent in &commit.parents {
            if parent.sha == ancestor {
                return true;
            }
            if seen.insert(parent.sha.as_str()) {
                pending.push(&parent.sha);
            }
        }
    }
    false
}

/// [`resolve_commit`] under a release-age cutoff. A tag or a SHA names its
/// commit, which is answered however new it is. A branch, `HEAD` for the default
/// one, or any other ref is followed back along its first parents to the newest
/// commit made by `cutoff`. While the ref still holds `keep`, the commit already
/// in use, a cutoff only moves anyone from it to a commit that descends from it,
/// and leaves them on it where no commit is old enough.
/// That is as far as [`HISTORY_PAGES`] of history tell: a `keep` not among them
/// holds nothing back, since holding on to it would pin an active ref's skill
/// for good once it fell that far behind, or was rewritten away.
pub async fn resolve_commit_before(
    repo: &str,
    git_ref: &str,
    cutoff: jiff::Timestamp,
    keep: Option<&str>,
) -> Result<String> {
    resolve_commit_before_from(API_URL, repo, git_ref, cutoff, keep).await
}

pub async fn resolve_commit_before_from(
    api_url: &str,
    repo: &str,
    git_ref: &str,
    cutoff: jiff::Timestamp,
    keep: Option<&str>,
) -> Result<String> {
    if is_full_commit_sha(git_ref) {
        return Ok(git_ref.to_ascii_lowercase());
    }
    let wanted = |commit: &ListedCommit| -> Result<bool> {
        let kept = keep.is_some_and(|keep| keep.eq_ignore_ascii_case(&commit.sha));
        Ok(kept || commit.is_at_or_before(cutoff)?)
    };
    let mut history = list_history(api_url, repo, git_ref, 1).await?;
    let Some(tip) = history.first() else {
        bail!("{git_ref} of {repo} has no commits");
    };
    let tip = tip.sha.clone();
    if wanted(&history[0])? {
        return Ok(tip.to_ascii_lowercase());
    }
    if let Some(fixed) = fixed_commit(api_url, repo, git_ref, &tip).await? {
        return Ok(fixed.to_ascii_lowercase());
    }
    let keep = keep.map(str::to_ascii_lowercase);
    let mut current = tip.clone();
    let mut page = 1;
    let mut more = history.len() == HISTORY_PAGE;
    let mut commits: HashMap<String, ListedCommit> = HashMap::new();
    loop {
        commits.extend(history.drain(..).map(|c| (c.sha.clone(), c)));
        let mut found = false;
        // the walk reached the first commit, so no older page continues it
        let mut rooted = false;
        while let Some(commit) = commits.get(&current) {
            if wanted(commit)? {
                found = true;
                break;
            }
            match commit.parents.first() {
                Some(parent) => current = parent.sha.clone(),
                None => {
                    rooted = true;
                    break;
                }
            }
        }
        let readable = more && page < HISTORY_PAGES;
        if found {
            // `keep` may have come in through a merge, off the first parents. It
            // is only left for a commit that holds it, which dates, set by
            // whoever commits, cannot tell.
            let Some(keep) = keep
                .as_deref()
                .filter(|keep| current != *keep && !descends(&commits, &current, keep))
            else {
                return Ok(current.to_ascii_lowercase());
            };
            // until the history read runs out, an older page may still show
            // that it does, or that the ref holds `keep` at all
            if !readable {
                let held = commits.contains_key(keep);
                return Ok(if held { keep } else { &current }.to_ascii_lowercase());
            }
        } else if rooted || !readable {
            // Nothing on the first parents is old enough. A ref that holds
            // `keep` off them stays on it, and an older page may yet show that
            // it does.
            match keep.as_deref() {
                Some(keep) if commits.contains_key(keep) => return Ok(keep.to_string()),
                Some(_) if readable => {}
                _ if rooted => bail!(
                    "{git_ref} of {repo} has no commit older than the minimum_release_age cutoff {cutoff}"
                ),
                _ => bail!(
                    "found no commit of {git_ref} of {repo} older than the minimum_release_age cutoff {cutoff} in its recent history"
                ),
            }
        }
        page += 1;
        // from the tip already seen, so that a ref moving meanwhile does not
        // shift the pages
        history = list_history(api_url, repo, &tip, page).await?;
        more = history.len() == HISTORY_PAGE;
    }
}

async fn list_history(
    api_url: &str,
    repo: &str,
    git_ref: &str,
    page: usize,
) -> Result<Vec<ListedCommit>> {
    let mut url = format!("{api_url}/repos/{repo}/commits?per_page={HISTORY_PAGE}&page={page}");
    if git_ref != "HEAD" {
        url.push_str(&format!("&sha={}", urlencoding::encode(git_ref)));
    }
    let headers = get_headers(&url, api_url)?;
    crate::http::HTTP_FETCH
        .json_with_headers(&url, &headers)
        .await
        .wrap_err_with(|| format!("failed to list the commits of {git_ref} of {repo}"))
}

/// The commit `git_ref`, whose history starts at `tip`, names for good if it is
/// a tag or an abbreviated SHA. What is neither, a branch that has just been
/// deleted included, is not taken to be.
async fn fixed_commit(
    api_url: &str,
    repo: &str,
    git_ref: &str,
    tip: &str,
) -> Result<Option<String>> {
    if git_ref == "HEAD" || git_ref.starts_with("refs/heads/") {
        return Ok(None);
    }
    if git_ref.starts_with("refs/tags/") {
        return Ok(Some(tip.to_string()));
    }
    if has_ref(api_url, repo, "heads", git_ref).await? {
        return Ok(None);
    }
    if has_ref(api_url, repo, "tags", git_ref).await? {
        // asked of the tag itself: `tip` may be that of a branch of the same
        // name which the tag has replaced since the history was read
        let tag = format!("refs/tags/{git_ref}");
        return resolve_commit_from(api_url, repo, &tag).await.map(Some);
    }
    let abbreviates = tip
        .to_ascii_lowercase()
        .starts_with(&git_ref.to_ascii_lowercase());
    Ok(abbreviates.then(|| tip.to_string()))
}

/// Whether `repo` has the ref `refs/<namespace>/<name>`.
async fn has_ref(api_url: &str, repo: &str, namespace: &str, name: &str) -> Result<bool> {
    let encoded = name
        .split('/')
        .map(|segment| urlencoding::encode(segment).into_owned())
        .collect::<Vec<_>>()
        .join("/");
    // every ref that starts with the name, so a missing one is an empty list
    let url = format!("{api_url}/repos/{repo}/git/matching-refs/{namespace}/{encoded}");
    let headers = get_headers(&url, api_url)?;
    let refs: Vec<MatchingRef> = crate::http::HTTP_FETCH
        .json_with_headers(&url, &headers)
        .await
        .wrap_err_with(|| format!("failed to look up {name} in the {namespace} of {repo}"))?;
    let full = format!("refs/{namespace}/{name}");
    Ok(refs.iter().any(|r| r.name == full))
}

/// The committer date of the commit `tag` points at: one request, for a single
/// tag whose date a release-age cutoff needs.
pub async fn tag_commit_date(repo: &str, tag: &str) -> Result<Option<String>> {
    let url = commit_url(API_URL, repo, tag);
    let headers = get_headers(&url, API_URL)?;
    let commit = crate::http::HTTP_FETCH
        .json_with_headers::<GithubCommit, _>(&url, &headers)
        .await?;
    Ok(Some(commit.commit.committer.date))
}

/// List tags with their commit dates. This is slower than `list_tags` as it requires
/// fetching commit info for each tag. Use only when MISE_LIST_ALL_VERSIONS is set.
pub async fn list_tags_with_dates(repo: &str) -> Result<Vec<GithubTagWithDate>> {
    list_tags_with_dates_(API_URL, repo).await
}

async fn list_tags_with_dates_(api_url: &str, repo: &str) -> Result<Vec<GithubTagWithDate>> {
    if mirrors_github_tags(api_url, repo) {
        // Only a list with every date: an undated tag would skip the release
        // age check. The paged endpoint with `dates=1` looks dates up.
        if let Some(list) = whole_list(repo, crate::versions_host::GithubList::Tags)
            .await
            .filter(|list| {
                list.tags
                    .iter()
                    .all(|t| t.date.as_deref().is_some_and(|d| !d.is_empty()))
            })
        {
            return Ok(list
                .tags
                .into_iter()
                .map(|t| GithubTagWithDate {
                    name: t.tag,
                    date: t.date,
                })
                .collect());
        }
        let mirrored = list_mirrored_tags(repo, true, true).await.map(|tags| {
            tags.map(|tags| {
                tags.into_iter()
                    .map(|t| GithubTagWithDate {
                        name: t.name,
                        date: t.date,
                    })
                    .collect()
            })
        });
        let listed = mirror_or_github(&format!("tags of {repo}"), mirrored, async || {
            list_tags_with_dates_from_api(api_url, repo).await.map(Some)
        })
        .await?;
        match listed {
            Some(tags) => return Ok(tags),
            None => ensure_private_repo_lookup(repo, &format!("GitHub repository {repo}"))?,
        }
    }
    list_tags_with_dates_from_api(api_url, repo).await
}

/// [`list_tags_with_dates_`] from `api_url` itself.
async fn list_tags_with_dates_from_api(
    api_url: &str,
    repo: &str,
) -> Result<Vec<GithubTagWithDate>> {
    let mut url = format!("{api_url}/repos/{repo}/tags?per_page=100");
    let headers = get_headers(&url, api_url)?;
    let (mut tags, mut response_headers) = crate::http::HTTP_FETCH
        .json_headers_with_headers::<Vec<GithubTag>, _>(&url, &headers)
        .await?;

    // Fetch all pages when MISE_LIST_ALL_VERSIONS is set
    while let Some(next) = next_page(&response_headers) {
        url = crate::http::resolve_pagination_url(&url, &next)?;
        response_headers = get_headers(&url, api_url)?;
        let (more, h) = crate::http::HTTP_FETCH
            .json_headers_with_headers::<Vec<GithubTag>, _>(&url, &response_headers)
            .await?;
        tags.extend(more);
        response_headers = h;
    }

    // Fetch commit dates in parallel using the parallel utility
    // `commit.url` comes from the response, so it gets a token only at the
    // origin of `api_url`.
    let tags = tags
        .into_iter()
        .map(|tag| (tag, api_url.to_string()))
        .collect();
    let results = crate::parallel::parallel(tags, |(tag, api_url)| async move {
        let date = if let Some(commit) = tag.commit {
            let headers = get_headers(&commit.url, &api_url)?;
            match crate::http::HTTP_FETCH
                .json_with_headers::<GithubCommit, _>(&commit.url, &headers)
                .await
            {
                Ok(commit_info) => Some(commit_info.commit.committer.date),
                Err(e) => {
                    warn!("Failed to fetch commit date for tag {}: {}", tag.name, e);
                    None
                }
            }
        } else {
            None
        };
        Ok((tag.name, date))
    })
    .await?;

    Ok(results
        .into_iter()
        .map(|(name, date)| GithubTagWithDate { name, date })
        .collect())
}

pub async fn get_release(repo: &str, tag: &str) -> Result<GithubRelease> {
    get_release_with_versions_host(repo, tag, true).await
}

/// What GitHub says a repository name stands for now: the repository's
/// immutable IDs and its current name. A renamed or transferred repository's
/// old name answers with the new name and the same `id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryIdentity {
    /// The repository's numeric ID, which no rename or transfer changes.
    pub id: String,
    /// `owner/repo` as the repository is called now.
    pub full_name: String,
    /// The numeric ID of the repository's owner.
    pub owner_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GithubRepositoryIds {
    id: u64,
    full_name: String,
    owner: Option<GithubRepositoryOwner>,
}

#[derive(Debug, Deserialize)]
struct GithubRepositoryOwner {
    id: u64,
}

/// The identity GitHub gives `owner/repo` now, following a rename's
/// redirect. Cached like a release listing.
pub async fn repository_identity(repo: &str) -> Result<RepositoryIdentity> {
    let key = format!(
        "{}-repository-{}",
        repo.to_kebab_case(),
        crate::hash::hash_to_str(&repo)
    );
    REPOSITORY_CACHE
        .write()
        .await
        .entry(key.clone())
        .or_insert_with(|| {
            CacheManagerBuilder::new(cache_dir().join(format!("{key}.msgpack.z")))
                .with_fresh_duration(crate::network::fetch_remote_versions_cache(&Settings::get()))
                .build()
        });
    let caches = REPOSITORY_CACHE.read().await;
    let cache = caches.get(&key).unwrap();
    Ok(cache
        .get_or_try_init_async(async || {
            let repository = fetch_repository(repo).await?;
            Ok(RepositoryIdentity {
                id: repository.id.to_string(),
                full_name: repository.full_name,
                owner_id: repository.owner.map(|o| o.id.to_string()),
            })
        })
        .await?
        .clone())
}

/// Resolve a repository name through GitHub so callers can follow repository
/// transfers without weakening identity checks to the former owner/name.
///
/// Callers accept signatures made under the name returned here, so it has to
/// be GitHub's word: a host that `url_replacements` puts in GitHub's place
/// may also have picked the attestations, and could name whoever made them.
pub async fn canonical_repo(repo: &str) -> Result<String> {
    let url = format!("{API_URL}/repos/{repo}");
    let original = url::Url::parse(&url)?;
    let mut replaced = original.clone();
    crate::http::apply_url_replacements(&mut replaced);
    jdx_err::ensure!(
        replaced == original,
        "url_replacements reroutes {API_URL}; only GitHub can confirm a repository rename or transfer"
    );
    Ok(fetch_repository(repo).await?.full_name)
}

/// `GET /repos/{repo}`, which follows a rename's redirect.
///
/// Always asked of GitHub, never mise-versions: both callers decide trust
/// with the answer. Attestations made under another repository's name and
/// a packslip claiming a renamed project are accepted only when GitHub says
/// the names are one repository, and a mirror that could answer that could
/// vouch for any repository. Only renamed or transferred repositories reach
/// this, so it costs little of the API's rate limit.
async fn fetch_repository(repo: &str) -> Result<GithubRepositoryIds> {
    let url = format!("{API_URL}/repos/{repo}");
    let headers = get_headers(&url, API_URL)?;
    crate::http::HTTP_FETCH
        .json_with_headers(url, &headers)
        .await
}

/// A directory of a GitHub repository at a commit.
pub struct RepoDir {
    pub entries: Vec<crate::versions_host::GithubContentsEntry>,
    /// Listed by api.github.com, because mise-versions doesn't know the
    /// repository or failed to answer: it may be a private one, whose files
    /// must be fetched with the user's credentials from the contents API too,
    /// since raw.githubusercontent.com answers 404 for them.
    pub private: bool,
}

/// Whether mise-versions serves the files of `commit`. It takes full SHA-1
/// commits only and answers 400 for one of a SHA-256 repository, which is never
/// retried on GitHub.
fn mirrors_commit(commit: &str) -> bool {
    commit.len() == 40 && is_full_commit_sha(commit)
}

/// The files of the skill in the directory `path` (empty for the root) of
/// `repo` at `commit`, from mise-versions. `None` where it is not the source for
/// this repository's files or serves no such skill, which is then read with
/// [`list_repo_dir`]. The files are not to be used unchecked: see
/// [`crate::versions_host::github_skill`].
pub async fn mirrored_skill(
    api_url: &str,
    repo: &str,
    commit: &str,
    path: &str,
) -> Result<Option<Vec<crate::versions_host::GithubSkillFile>>> {
    if !mirrors_commit(commit) || !mirrors_github_metadata(api_url, repo) {
        return Ok(None);
    }
    // A `url_replacements` rule for the listing or the files makes that the
    // source.
    let dir = url_path(path);
    let skill_md = match path {
        "" => "SKILL.md".to_string(),
        _ => format!("{dir}/SKILL.md"),
    };
    if [
        format!("{api_url}/repos/{repo}/contents/{dir}?ref={commit}"),
        format!("https://raw.githubusercontent.com/{repo}/{commit}/{skill_md}"),
    ]
    .iter()
    .any(|url| crate::versions_host::github_api_url_is_replaced(url))
    {
        return Ok(None);
    }
    crate::versions_host::github_skill(repo, commit, path).await
}

/// List `path` in `repo` at `commit`, a full commit SHA; an empty `path` is
/// the repository's root. From mise-versions
/// whenever it applies; the files themselves are on raw.githubusercontent.com.
/// A SHA-256 commit is listed by GitHub (see [`mirrors_commit`]).
pub async fn list_repo_dir(api_url: &str, repo: &str, commit: &str, path: &str) -> Result<RepoDir> {
    let url = format!(
        "{api_url}/repos/{repo}/contents/{}?ref={commit}",
        url_path(path)
    );
    // A `url_replacements` rule for this listing makes it the source, with
    // the files fetched as for a private repository.
    let mirrored = mirrors_github_metadata(api_url, repo)
        && !crate::versions_host::github_api_url_is_replaced(&url);
    let source = ListingSource::of(commit, mirrored);
    if source == ListingSource::TypedApi {
        return typed_repo_dir_from_api(&url, api_url, repo, commit, path).await;
    }
    if source == ListingSource::Mirror {
        let what = match path {
            "" => format!("the root of {repo} at {commit}"),
            _ => format!("{path} in {repo} at {commit}"),
        };
        let mirrored = crate::versions_host::github_contents(repo, commit, path)
            .await
            .map(|entries| {
                entries.map(|entries| RepoDir {
                    entries,
                    private: false,
                })
            });
        // Retried on GitHub, the repository may be private: an outage can't
        // tell. Its files then come through the contents API too, with the
        // credentials the listing used, as for a repository mise-versions
        // doesn't know.
        // mise-versions refuses to list `.github` (its own 403), though the
        // directory is part of the tree a lock digests, so GitHub lists it.
        let mirrored = match mirrored {
            Err(err) if is_github_dir(path) && crate::versions_host::is_mirror_refusal(&err) => {
                return typed_repo_dir_from_api(&url, api_url, repo, commit, path).await;
            }
            other => other,
        };
        let listed = mirror_or_github(&what, mirrored, async || {
            repo_dir_from_api(&url, api_url, repo, path).await.map(Some)
        })
        .await?;
        match listed {
            Some(dir) => return Ok(dir),
            None => after_mirror_404(repo, &what).await?,
        }
    }
    repo_dir_from_api(&url, api_url, repo, path).await
}

/// Where [`list_repo_dir`] asks first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListingSource {
    /// mise-versions.
    Mirror,
    /// GitHub in its place, see [`typed_repo_dir_from_api`].
    TypedApi,
    /// GitHub, or what stands in for it, as mise-versions is not used.
    Api,
}

impl ListingSource {
    /// `mirrored` is whether mise-versions is asked about the repository.
    fn of(commit: &str, mirrored: bool) -> Self {
        match (mirrored, mirrors_commit(commit)) {
            (true, true) => Self::Mirror,
            (true, false) => Self::TypedApi,
            (false, _) => Self::Api,
        }
    }
}

/// Whether `path` is the `.github` directory of a repository or inside it.
fn is_github_dir(path: &str) -> bool {
    path == ".github" || path.starts_with(".github/")
}

/// What was listed as a directory is a file.
#[derive(Debug, thiserror::Error)]
#[error("{path} is not a directory of {repo}")]
pub struct NotADirectory {
    path: String,
    repo: String,
}

/// Whether `err` is [`NotADirectory`], including from api.github.com after
/// mise-versions failed.
pub fn is_not_a_directory(err: &jdx_err::Report) -> bool {
    err.downcast_ref::<NotADirectory>().is_some()
        || err
            .downcast_ref::<crate::versions_host::GithubRetryFailed>()
            .is_some_and(|failed| failed.not_a_directory())
}

/// [`repo_dir_from_api`] for a listing mise-versions refuses, with the entry
/// types it would have given.
async fn typed_repo_dir_from_api(
    url: &str,
    api_url: &str,
    repo: &str,
    commit: &str,
    path: &str,
) -> Result<RepoDir> {
    let mut dir = repo_dir_from_api(url, api_url, repo, path).await?;
    // Without credentials the repository can only be public (a private one
    // would not have listed), so its files come from raw.githubusercontent.com
    // as those of a mirrored listing do. With credentials it may be private,
    // which only the contents API can read.
    dir.private = has_github_api_credentials();
    retype_special_entries(api_url, repo, commit, path, &mut dir).await?;
    Ok(dir)
}

/// [`list_repo_dir`] from the contents API `url`. The files are fetched
/// through that API too ([`RepoDir::private`]).
async fn repo_dir_from_api(url: &str, api_url: &str, repo: &str, path: &str) -> Result<RepoDir> {
    // `get_headers` asks for the raw media type on contents URLs, which is
    // right for a file body and wrong for a directory listing.
    let mut headers = get_headers(url, api_url)?;
    headers.insert(
        reqwest::header::ACCEPT,
        HeaderValue::from_static("application/vnd.github+json"),
    );
    let listing: serde_json::Value = crate::http::HTTP_FETCH
        .json_with_headers(url, &headers)
        .await?;
    let Some(entries) = listing.as_array() else {
        return Err(NotADirectory {
            path: path.to_string(),
            repo: repo.to_string(),
        }
        .into());
    };
    Ok(RepoDir {
        entries: entries
            .iter()
            .map(|entry| serde_json::from_value(entry.clone()))
            .collect::<std::result::Result<_, _>>()
            .wrap_err_with(|| format!("unexpected listing of {path} in {repo}"))?,
        private: true,
    })
}

/// One directory of the git trees API: each entry's name, mode and sha.
type TreeEntries = std::sync::Arc<Vec<(String, String, String)>>;

/// The trees read so far, by repository, commit and directory, so the
/// directories of a `.github` that are listed one after another share their
/// parents rather than each reading them again.
static TREES: std::sync::LazyLock<TreeCache> = std::sync::LazyLock::new(Default::default);

/// Repository, commit and directory of a tree.
type TreeKey = (String, String, String);

type TreeCache = std::sync::Mutex<std::collections::HashMap<TreeKey, TreeEntries>>;

/// The tree of the directory `dir` (named `sha`) of `repo` at `commit`.
async fn read_tree(
    api_url: &str,
    repo: &str,
    commit: &str,
    dir: &str,
    sha: &str,
) -> Result<TreeEntries> {
    #[derive(Deserialize)]
    struct Tree {
        tree: Vec<TreeEntry>,
        #[serde(default)]
        truncated: bool,
    }
    #[derive(Deserialize)]
    struct TreeEntry {
        path: String,
        mode: String,
        sha: String,
    }
    // only a full commit SHA names one tree for good; a branch or tag moves
    let cacheable =
        matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit());
    let key = (repo.to_string(), commit.to_string(), dir.to_string());
    if cacheable && let Some(tree) = TREES.lock().unwrap().get(&key) {
        return Ok(tree.clone());
    }
    let url = format!(
        "{api_url}/repos/{repo}/git/trees/{}",
        urlencoding::encode(sha)
    );
    let headers = get_headers(&url, api_url)?;
    let tree: Tree = crate::http::HTTP_FETCH
        .json_with_headers(url, &headers)
        .await?;
    jdx_err::ensure!(
        !tree.truncated,
        "/{dir} in {repo} has more entries than GitHub lists at once"
    );
    let tree: TreeEntries = std::sync::Arc::new(
        tree.tree
            .into_iter()
            .map(|e| (e.path, e.mode, e.sha))
            .collect(),
    );
    if cacheable {
        TREES.lock().unwrap().insert(key, tree.clone());
    }
    Ok(tree)
}

/// The contents API lists a symlink or a submodule as a `file`, where
/// mise-versions says what it is and the fetch leaves both out. So that a
/// listing from GitHub yields the tree one from mise-versions does, the git
/// trees API, which has each entry's mode, names the ones in `dir`. The
/// trees are read one directory at a time down to `path`, so a repository too
/// large to list whole still answers.
async fn retype_special_entries(
    api_url: &str,
    repo: &str,
    commit: &str,
    path: &str,
    dir: &mut RepoDir,
) -> Result<()> {
    let mut sha = commit.to_string();
    let mut walked = String::new();
    let segments = path.split('/').filter(|segment| !segment.is_empty());
    for step in segments.map(Some).chain(std::iter::once(None)) {
        let tree = read_tree(api_url, repo, commit, &walked, &sha).await?;
        let Some(segment) = step else {
            retype_by_mode(
                path,
                tree.iter().map(|(name, mode, _)| {
                    (format!("{}{name}", walked_prefix(&walked)), mode.as_str())
                }),
                dir,
            );
            return Ok(());
        };
        let Some((_, _, next)) = tree.iter().find(|(name, ..)| name == segment) else {
            bail!("{segment} not found in {repo} at {commit}");
        };
        sha = next.clone();
        walked = format!("{}{segment}", walked_prefix(&walked));
    }
    Ok(())
}

/// `walked` followed by `/`, or nothing for the repository's root.
fn walked_prefix(walked: &str) -> String {
    if walked.is_empty() {
        String::new()
    } else {
        format!("{walked}/")
    }
}

/// Mark the entries of `dir` (the directory `path`) that `modes`, the mode of
/// each path in the repository, says are symlinks (`120000`) or submodules
/// (`160000`).
fn retype_by_mode<'a>(
    path: &str,
    modes: impl Iterator<Item = (String, &'a str)>,
    dir: &mut RepoDir,
) {
    let special: std::collections::HashMap<String, &str> = modes
        .filter_map(|(p, mode)| match mode {
            "120000" => Some((p, "symlink")),
            "160000" => Some((p, "submodule")),
            _ => None,
        })
        .collect();
    for entry in &mut dir.entries {
        let full = match path {
            "" => entry.name.clone(),
            _ => format!("{path}/{}", entry.name),
        };
        if let Some(kind) = special.get(full.as_str()) {
            entry.kind = (*kind).to_string();
        }
    }
}

/// The path of every file in `repo` at `commit`, from one request to the git
/// trees API. Always asked of GitHub, as mise-versions lists one directory at
/// a time. A repository too large for GitHub to list whole is an error, so
/// that a partial answer is never taken for the repository.
pub async fn list_repo_files(api_url: &str, repo: &str, commit: &str) -> Result<Vec<String>> {
    #[derive(Deserialize)]
    struct Tree {
        tree: Vec<TreeEntry>,
        #[serde(default)]
        truncated: bool,
    }
    #[derive(Deserialize)]
    struct TreeEntry {
        path: String,
        r#type: String,
        mode: String,
    }
    let url = format!(
        "{api_url}/repos/{repo}/git/trees/{}?recursive=1",
        urlencoding::encode(commit)
    );
    let headers = get_headers(&url, api_url)?;
    let tree: Tree = crate::http::HTTP_FETCH
        .json_with_headers(url, &headers)
        .await?;
    jdx_err::ensure!(
        !tree.truncated,
        "{repo} has more files than GitHub lists at once"
    );
    Ok(tree
        .tree
        .into_iter()
        // a symlink is a blob too, and is not the file it names
        .filter(|entry| entry.r#type == "blob" && entry.mode != "120000")
        .map(|entry| entry.path)
        .collect())
}

/// `path` with each segment percent-encoded and the separators kept.
fn url_path(path: &str) -> String {
    path.split('/')
        .map(|segment| urlencoding::encode(segment).into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

pub async fn get_release_with_versions_host(
    repo: &str,
    tag: &str,
    use_versions_host: bool,
) -> Result<GithubRelease> {
    get_release_for_url_with_versions_host(API_URL, repo, tag, use_versions_host).await
}

/// A release that is found is cached on disk. One that is not is remembered
/// for the rest of this command (see [`not_found`]): callers guess a tag's
/// spelling again for every platform they lock.
pub async fn get_release_for_url_with_versions_host(
    api_url: &str,
    repo: &str,
    tag: &str,
    use_versions_host: bool,
) -> Result<GithubRelease> {
    let key = release_cache_key(api_url, repo, tag, use_versions_host);
    let cache = get_release_cache(&key).await;
    let cache = cache.get(&key).unwrap();
    let release = cache
        .get_or_try_init_async_if(
            // One caller at a time gets here, so those that waited for a
            // lookup which found nothing see what it remembered.
            async || {
                if let Some(not_found) = not_found::remembered_release(api_url, &key) {
                    return Err(not_found.into());
                }
                Box::pin(get_release_with_options(
                    api_url,
                    repo,
                    tag,
                    use_versions_host,
                ))
                .await
                .inspect_err(|err| not_found::remember_release(api_url, &key, err))
            },
            should_cache_release,
        )
        .await
        .or_else(|err| stale_on_temporary_failure(cache, err))?;
    ensure_release_tag(&release, repo, tag)?;
    remember_mirrored_assets([&release]);
    Ok(release)
}

fn release_cache_key(api_url: &str, repo: &str, tag: &str, use_versions_host: bool) -> String {
    // "hosted-2": entries from before assets recorded `from_versions_host`
    // would pass mirrored asset IDs off as GitHub's, so they aren't reused.
    let source = if use_versions_host
        && mirror_source(repo)
        && !crate::versions_host::github_release_is_url_replaced(repo, tag)
    {
        "hosted-2"
    } else {
        "direct"
    };
    let api_url = strip_url_credentials_in_arg(api_url);
    let api_url = api_url.as_ref();
    // Kebab-casing alone is lossy (`hasura/graphql-engine` and
    // `hasura-graphql/engine` come out the same), so the exact tuple is hashed in
    // too, or one repository's cached release would answer for another's.
    format!(
        "{}-{}-{source}",
        format!("{api_url}-{repo}-{tag}").to_kebab_case(),
        crate::hash::hash_to_str(&(api_url, repo, tag))
    )
}

#[doc(hidden)]
pub fn release_cache_key_for_test(repo: &str, tag: &str) -> String {
    release_cache_key(API_URL, repo, tag, true)
}

fn should_cache_release(release: &GithubRelease) -> bool {
    !release.assets.is_empty()
}

/// Find the latest build revision for a version in a GitHub repo.
///
/// Build revisions use the pattern `{version}-{N}` where N is an incrementing integer.
/// For example, given version "3.3.11", this will prefer tag "3.3.11-2" over "3.3.11-1"
/// over "3.3.11". Returns the release with the highest build revision and whether
/// a numeric build revision tag was found.
///
/// This is used by precompiled binary repos (e.g., jdx/ruby) where binaries may be
/// rebuilt with different checksums while keeping the same upstream version.
///
/// The release listing may hold only the first page of a busy repository, so a
/// version whose build revisions are all older than that page is looked up in
/// the whole release list (see [`find_unlisted_build_revision`]) before falling
/// back to the exact version tag.
#[cfg_attr(windows, allow(dead_code))]
pub async fn get_release_with_build_revision_status(
    repo: &str,
    version: &str,
    use_versions_host: bool,
) -> Result<(GithubRelease, bool)> {
    let releases = list_releases(repo).await?;
    pick_release_with_build_revision_status(releases, repo, version, use_versions_host, false).await
}

/// Like [`get_release_with_build_revision_status`] but also considers releases
/// flagged `prerelease: true`, for repos that publish previews that way.
#[cfg_attr(windows, allow(dead_code))]
pub async fn get_release_including_prereleases_with_build_revision_status(
    repo: &str,
    version: &str,
    use_versions_host: bool,
) -> Result<(GithubRelease, bool)> {
    let releases = list_releases_including_prereleases(repo).await?;
    pick_release_with_build_revision_status(releases, repo, version, use_versions_host, true).await
}

#[cfg_attr(windows, allow(dead_code))]
async fn pick_release_with_build_revision_status(
    releases: Vec<GithubRelease>,
    repo: &str,
    version: &str,
    use_versions_host: bool,
    include_prereleases: bool,
) -> Result<(GithubRelease, bool)> {
    if let Some(release) = pick_best_numeric_build_revision(releases.clone(), version) {
        return Ok((release, true));
    }
    if let Some(release) =
        find_unlisted_build_revision(repo, version, use_versions_host, include_prereleases).await
    {
        return Ok((release, true));
    }
    match pick_best_build_revision(releases, version) {
        Some(release) => Ok((release, false)),
        None => Ok((
            get_release_with_versions_host(repo, version, use_versions_host).await?,
            false,
        )),
    }
}

/// The highest `{version}-N` build revision of `repo` when the release listing
/// has none: that listing stops after the first page, and a version whose
/// build revisions are all older than it would otherwise fall back to the bare
/// version tag (jdx/ruby's `3.3.0-6` is its 103rd release). mise-versions'
/// whole release list answers in one request; without it, up to the release
/// mirror's page budget is read. A failure is logged and reported as `None`,
/// leaving the caller where it was before this search.
#[cfg_attr(windows, allow(dead_code))]
async fn find_unlisted_build_revision(
    repo: &str,
    version: &str,
    use_versions_host: bool,
    include_prereleases: bool,
) -> Option<GithubRelease> {
    if use_versions_host
        && mirrors_github_metadata(API_URL, repo)
        && let Some(list) = whole_list(repo, crate::versions_host::GithubList::Releases).await
    {
        let tags = list
            .releases
            .iter()
            .filter(|r| include_prereleases || !r.prerelease)
            .map(|r| r.tag.as_str());
        let tag = best_numeric_build_revision_tag(tags, version)?;
        debug!("found build revision {tag} of {version} in the whole release list of {repo}");
        return get_release_with_versions_host(repo, tag, use_versions_host)
            .await
            .inspect_err(|err| debug!("failed to fetch release {tag} of {repo}: {err:#}"))
            .ok();
    }
    let (releases, _) = list_releases_page_budget(API_URL, repo)
        .await
        .inspect_err(|err| debug!("failed to list the releases of {repo}: {err:#}"))
        .ok()?;
    let releases = releases
        .into_iter()
        .filter(|r| !r.draft && (include_prereleases || !r.prerelease))
        .collect();
    pick_best_numeric_build_revision(releases, version)
}

/// The `N` of a `{version}-N` build revision tag.
#[cfg_attr(windows, allow(dead_code))]
fn numeric_build_revision(tag: &str, version: &str) -> Option<u32> {
    tag.strip_prefix(version)?.strip_prefix('-')?.parse().ok()
}

/// The tag with the highest numeric build revision of `version` among `tags`.
#[cfg_attr(windows, allow(dead_code))]
fn best_numeric_build_revision_tag<'a>(
    tags: impl Iterator<Item = &'a str>,
    version: &str,
) -> Option<&'a str> {
    tags.filter_map(|tag| Some((numeric_build_revision(tag, version)?, tag)))
        .max_by_key(|(revision, _)| *revision)
        .map(|(_, tag)| tag)
}

/// Select the highest numeric build revision for a given version.
///
/// Given releases with tags like "3.3.11", "3.3.11-1", "3.3.11-2", picks the
/// highest numeric `-N` suffix and ignores the base version.
#[cfg_attr(windows, allow(dead_code))]
fn pick_best_numeric_build_revision(
    releases: Vec<GithubRelease>,
    version: &str,
) -> Option<GithubRelease> {
    releases
        .into_iter()
        .filter_map(|r| Some((numeric_build_revision(&r.tag_name, version)?, r)))
        .max_by_key(|(revision, _)| *revision)
        .map(|(_, release)| release)
}

/// Select the release with the highest build revision for a given version.
///
/// Given releases with tags like "3.3.11", "3.3.11-1", "3.3.11-2", picks the one
/// with the highest numeric `-N` suffix. The base version (no suffix) is treated as
/// revision 0.
#[cfg_attr(windows, allow(dead_code))]
fn pick_best_build_revision(releases: Vec<GithubRelease>, version: &str) -> Option<GithubRelease> {
    let prefix = format!("{version}-");
    releases
        .into_iter()
        .filter(|r| {
            r.tag_name == version
                || r.tag_name
                    .strip_prefix(&prefix)
                    .is_some_and(|suffix| suffix.parse::<u32>().is_ok())
        })
        .max_by_key(|r| {
            r.tag_name
                .strip_prefix(&prefix)
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0)
        })
}

async fn get_release_with_options(
    api_url: &str,
    repo: &str,
    tag: &str,
    use_versions_host: bool,
) -> Result<GithubRelease> {
    if use_versions_host
        && mirrors_github_metadata(api_url, repo)
        && !crate::versions_host::github_release_is_url_replaced(repo, tag)
    {
        let what = format!("GitHub release {repo}@{tag}");
        let mirrored = crate::versions_host::github_release(repo, tag).await;
        if let Ok(Some(_)) = &mirrored {
            trace!("got {what} from mise-versions");
        }
        let release = mirror_or_github(&what, mirrored, async || {
            get_release_from_api(api_url, repo, tag).await.map(Some)
        })
        .await?;
        match release {
            Some(release) => return Ok(release),
            None => after_mirror_404(repo, &what).await?,
        }
    }

    get_release_from_api(api_url, repo, tag).await
}

async fn get_release_from_api(api_url: &str, repo: &str, tag: &str) -> Result<GithubRelease> {
    let url = if tag == "latest" {
        format!("{api_url}/repos/{repo}/releases/latest")
    } else {
        // As one path segment: a tag may hold `#` or `/`, which would
        // otherwise start a fragment or reach a different path. GitHub accepts
        // the encoded form, and `versions_host` already sends it that way.
        format!(
            "{api_url}/repos/{repo}/releases/tags/{}",
            urlencoding::encode(tag)
        )
    };
    let headers = get_headers(&url, api_url)?;
    let release: GithubRelease = crate::http::HTTP_FETCH
        .json_with_headers(url, &headers)
        .await?;
    ensure_release_tag(&release, repo, tag)?;
    Ok(release)
}

/// The version installed, and what is verified for it (the registry's
/// `attestations_since`, the SLSA source tag), follow the release's tag. The
/// host answering can be a `url_replacements` mirror, so an answer for another
/// tag is refused before anything caches it, as mise-versions' answers are in
/// `versions_host::github_release`, and again when it is read from the cache,
/// which a release written before this check may be in.
fn ensure_release_tag(release: &GithubRelease, repo: &str, tag: &str) -> Result<()> {
    if !crate::versions_host::valid_github_release_tag(release, tag) {
        bail!(
            "refusing GitHub release {}: the API was asked for {repo}@{tag}; \
             check the host `url_replacements` sends api.github.com to",
            release.tag_name
        );
    }
    Ok(())
}

fn is_public_github_api_base(api_url: &str) -> bool {
    api_url.trim_end_matches('/') == API_URL
}

fn next_page(headers: &HeaderMap) -> Option<String> {
    let link = headers
        .get("link")
        .map(|l| l.to_str().unwrap_or_default().to_string())
        .unwrap_or_default();
    regex!(r#"<([^>]+)>; rel="next""#)
        .captures(&link)
        .map(|c| c.get(1).unwrap().as_str().to_string())
}

fn cache_dir() -> PathBuf {
    dirs::CACHE.join("github")
}

/// The source from which a GitHub token was resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenSource {
    EnvVar(&'static str),
    TokensFile,
    GhCli,
    CredentialCommand,
    GithubOauth,
    GitCredential,
}

impl fmt::Display for TokenSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenSource::EnvVar(name) => write!(f, "{name}"),
            TokenSource::TokensFile => write!(f, "github_tokens.toml"),
            TokenSource::GhCli => write!(f, "gh CLI (hosts.yml)"),
            TokenSource::CredentialCommand => write!(f, "credential_command"),
            TokenSource::GithubOauth => write!(f, "GitHub OAuth"),
            TokenSource::GitCredential => write!(f, "git credential fill"),
        }
    }
}

/// Map API hostnames to the hostnames where GitHub tokens are commonly stored.
fn canonical_token_host(host: &str) -> &str {
    match host {
        "api.github.com" => "github.com",
        // Repository file contents, authenticated by the same github.com token.
        "raw.githubusercontent.com" => "github.com",
        h if is_ghe_com_api_host(h) => h.strip_prefix("api.").unwrap_or(h),
        other => other,
    }
}

/// Repository file contents, e.g. `raw.githubusercontent.com/<owner>/<repo>/<ref>/<path>`.
///
/// A private repository's files are a 404 without a token and a 200 with one, so
/// this host needs the same bearer token `api.github.com` gets. It is not an API
/// host, so it gets no `x-github-api-version` header, and it is deliberately
/// distinct from the release-asset hosts below: those URLs are pre-signed, and
/// sending an Authorization header alongside the signature makes the storage
/// backend reject the request. `resolve_token` enforces that separately by
/// refusing to resolve a token for an asset host at all.
pub fn is_github_raw_content_url(url: &url::Url) -> bool {
    // https only. A token must never ride a cleartext request, and nothing
    // legitimately fetches raw content over http: the scheme check costs
    // nothing and closes the downgrade.
    url.scheme() == "https" && url.host_str() == Some("raw.githubusercontent.com")
}

fn is_github_release_asset_host(host: &str) -> bool {
    matches!(
        host,
        "objects.githubusercontent.com"
            | "objects-origin.githubusercontent.com"
            | "release-assets.githubusercontent.com"
    )
}

fn is_ghe_com_api_host(host: &str) -> bool {
    host.starts_with("api.") && host.ends_with(".ghe.com")
}

fn is_ghes_api_path(path: &str) -> bool {
    path == API_PATH
        || path
            .strip_prefix(API_PATH)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn token_lookup_hosts(host: &str) -> Vec<&str> {
    let canonical = canonical_token_host(host);
    if canonical == host {
        vec![host]
    } else {
        vec![canonical, host]
    }
}

/// Returns true for URLs shaped like the GitHub REST API.
///
/// Auth and API-version headers must be scoped to these URLs only. Browser URLs
/// such as github.com release downloads and content/CDN URLs under
/// githubusercontent.com are not REST API URLs and can reject or mishandle those
/// headers.
///
/// A GitHub Enterprise Server is recognised by its `/api/v3` path, which any host
/// can serve, so this alone does not decide whether a token is sent: see
/// [`may_send_token`].
pub fn is_github_api_url(url: &url::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };

    host == "api.github.com"
        || is_ghe_com_api_host(host)
        || (host != "github.com"
            && !host.ends_with(".githubusercontent.com")
            && !host.ends_with(".ghe.com")
            && is_ghes_api_path(url.path()))
}

/// Whether a token may be sent to the GitHub REST API URL `url`.
///
/// GitHub's own API hosts are known by name and get one over https only. An
/// Enterprise Server is known only from configuration, so it has to share the
/// origin of `api_url`, the API base URL the caller was configured with, and
/// be reached over https as well. The
/// environment tokens apply to every host, so nothing further down would keep
/// them from whoever put `/api/v3` in a task file URL, a release link or a
/// `Link: rel="next"` header.
fn may_send_token(url: &url::Url, api_url: &str) -> bool {
    may_send_token_with(url, api_url, &Settings::get().github.enterprise_hosts)
}

fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// [`may_send_token`], where `enterprise_hosts` (`github.enterprise_hosts`, a
/// global-only setting) are Enterprise Servers the user named, whose `/api/v3`
/// URLs get a token over https whatever `api_url` is.
fn may_send_token_with(url: &url::Url, api_url: &str, enterprise_hosts: &[String]) -> bool {
    match url.host_str() {
        Some(host) if host == "api.github.com" || is_ghe_com_api_host(host) => {
            url.scheme() == "https"
        }
        // An Enterprise Server gets one over https too: a plain-http `api_url`
        // would send the token across the network in the clear. Loopback never
        // leaves the machine, such as a local proxy in front of the server.
        Some(host) => {
            (url.scheme() == "https" || is_loopback(url))
                && is_github_api_url(url)
                && (url::Url::parse(api_url).is_ok_and(|api_url| url.origin() == api_url.origin())
                    || enterprise_hosts.iter().any(|listed| {
                        listed
                            .trim()
                            .trim_end_matches('.')
                            .eq_ignore_ascii_case(host)
                    }))
        }
        None => false,
    }
}

/// Whether `server` is known to be a GitHub Enterprise Server: the settings
/// `github.enterprise_hosts` or `github.oauth_api_url` name it, or mise or the
/// gh CLI has a token for it. A token stored for a host alone is for all its
/// ports, as in [`resolve_token`]. With `any_port`, another port of the host is
/// enough for the others too.
pub fn is_known_server(server: &url::Url, any_port: bool) -> bool {
    let settings = Settings::get();
    let github = &settings.github;
    let is_it = |name: &String| token_names_server(name, server, any_port);
    is_named_server(
        server,
        any_port,
        &github.enterprise_hosts,
        &github.oauth_api_url,
    ) || MISE_GITHUB_TOKENS.keys().any(is_it)
        || (github.gh_cli_tokens && GH_HOSTS.keys().any(is_it))
}

/// Whether `name`, a key of a file of GitHub tokens, is `server`. One without a
/// port is for every port of its host.
fn token_names_server(name: &str, server: &url::Url, any_port: bool) -> bool {
    // Read from the text: a parsed URL does not tell a scheme's own port, written
    // out, from none.
    let has_port = name
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.bytes().all(|b| b.is_ascii_digit()));
    tokens::names_server(name, server, any_port || !has_port)
}

/// Whether one of the settings names `server`. A listed Enterprise host is that
/// host on any port, as in [`may_send_token_with`].
fn is_named_server(
    server: &url::Url,
    any_port: bool,
    enterprise_hosts: &[String],
    oauth_api_url: &str,
) -> bool {
    enterprise_hosts.iter().any(|listed| {
        let listed = listed.trim().trim_end_matches('.');
        (server.host_str())
            .is_some_and(|host| listed.eq_ignore_ascii_case(host.trim_end_matches('.')))
    }) || url::Url::parse(oauth_api_url)
        .is_ok_and(|api| tokens::is_same_server(&api, server, any_port))
}

/// Max retries a browser asset request gets before switching to the API endpoint.
pub const BROWSER_ASSET_MAX_RETRIES: i64 = 1;

/// Pick which URL to use for a GitHub download.
///
/// Public repositories serve release assets, archives, and raw content at their browser-facing
/// URLs, so those URLs are used when reachable. Private repositories return 404 — or a 200 HTML
/// login page — there even with a valid token; in that case the file is fetched from its GitHub
/// API endpoint instead. `get_headers`/`host_auth_headers` add the bearer token and the media type
/// required by release assets or repository content. Shared by GitHub-backed installers so they
/// resolve private downloads consistently.
///
/// A source archive is the exception: its API endpoint serves other bytes, so an outage does not
/// lead there. See [`pick_reachable_archive_url`].
pub async fn pick_reachable_asset_url(browser_url: &str, api_url: &str) -> String {
    if let Some(codeload_url) = archive_codeload_url(browser_url) {
        return pick_reachable_archive_url(browser_url, &codeload_url, api_url).await;
    }
    pick_reachable_url(browser_url, api_url, async {
        crate::http::HTTP
            .head_without_netrc(browser_url, BROWSER_ASSET_MAX_RETRIES)
            .await
    })
    .await
}

/// The codeload.github.com URL that the source archive `browser_url`
/// (`https://github.com/{owner}/{repo}/archive/{ref}.tar.gz`) redirects to.
/// `None` for any other URL.
fn archive_codeload_url(browser_url: &str) -> Option<String> {
    let url = url::Url::parse(browser_url).ok()?;
    if url.scheme() != "https" || url.host_str() != Some("github.com") {
        return None;
    }
    let mut parts = url.path().strip_prefix('/')?.splitn(4, '/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    if parts.next()? != "archive" {
        return None;
    }
    let reference = parts.next()?.strip_suffix(".tar.gz")?;
    Some(format!(
        "https://codeload.github.com/{owner}/{repo}/tar.gz/{reference}"
    ))
}

/// The URL a source archive with the checksum `pin` was already downloaded
/// from and kept under, if it was. [`pick_reachable_asset_url`] can have picked
/// any of the three, and picking the same one again takes no request, so it
/// also works offline. `None` for a `browser_url` that is no source archive.
pub async fn kept_archive_url(browser_url: &str, api_url: &str, pin: &str) -> Option<String> {
    let codeload_url = archive_codeload_url(browser_url)?;
    let urls = [browser_url.to_string(), codeload_url, api_url.to_string()];
    let pin = pin.to_string();
    // Hashes the kept file.
    tokio::task::spawn_blocking(move || {
        urls.into_iter()
            .find(|url| crate::http::is_download_kept(url, &pin))
    })
    .await
    .ok()
    .flatten()
}

/// [`pick_reachable_asset_url`] for a source archive.
///
/// The API's tarball holds the same files under another top directory, so it
/// never has the checksum of the archive at `browser_url`. It is used only once
/// GitHub has answered that it does not serve the archive publicly, as for a
/// private repository: a 401, a 404 or a login page. While github.com cannot be
/// reached, `codeload_url` serves the same bytes, and if that fails too
/// `browser_url` is kept: its download has the full `http_retries` budget (none
/// with `prefer_offline`), and its error names the outage.
async fn pick_reachable_archive_url(
    browser_url: &str,
    codeload_url: &str,
    api_url: &str,
) -> String {
    if crate::network::offline(&Settings::get()) {
        return browser_url.to_string();
    }
    for url in [browser_url, codeload_url] {
        match crate::http::HTTP
            .head_without_netrc(url, BROWSER_ASSET_MAX_RETRIES)
            .await
        {
            Ok(resp) if !is_html(&resp) => return url.to_string(),
            Ok(_) => {
                debug!("{url} returned HTML (likely an auth page), using the API tarball");
                return api_url.to_string();
            }
            Err(e)
                if !crate::http::is_unavailable(&e)
                    && matches!(crate::http::error_code(&e), Some(401 | 404)) =>
            {
                debug!("{url} is not public ({e}), using the API tarball");
                return api_url.to_string();
            }
            // An outage, or a refusal such as a proxy's 403, does not say
            // whether the archive is public.
            Err(e) => debug!("could not get {url} ({e})"),
        }
    }
    browser_url.to_string()
}

/// [`pick_reachable_asset_url`] for a file a release links to, which a third
/// party chose: the probe carries `headers(browser_url)`, the forge credentials
/// the request for the file is meant to carry, and none of the credentials the
/// HTTP client adds by host alone, as the request itself does. They are built
/// only for a probe, and a browser URL they cannot be built for, such as an
/// empty or malformed one, falls back to the API URL as a failed probe does.
/// Offline, they are not built at all: finding a token can refresh it over the
/// network, and the probe would be refused anyway.
pub async fn pick_reachable_release_link_url(
    browser_url: &str,
    api_url: &str,
    headers: impl FnOnce(&str) -> Result<HeaderMap>,
) -> String {
    pick_reachable_url(browser_url, api_url, async {
        jdx_err::ensure!(
            !crate::network::offline(&Settings::get()),
            "offline mode is enabled"
        );
        let headers = headers(browser_url)?;
        crate::http::HTTP
            .head_without_netrc_or_host_auth(browser_url, &headers, BROWSER_ASSET_MAX_RETRIES)
            .await
    })
    .await
}

/// Whether a response is a web page, such as a login page, and not a file.
fn is_html(resp: &reqwest::Response) -> bool {
    resp.headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        // HTTP media types are case-insensitive, and the header may carry params
        // (e.g. `text/html; charset=utf-8`), so lowercase before matching.
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/html"))
}

/// Runs `probe`, a HEAD of `browser_url`, unless the two URLs are the same.
async fn pick_reachable_url(
    browser_url: &str,
    api_url: &str,
    probe: impl Future<Output = Result<reqwest::Response>>,
) -> String {
    if browser_url == api_url {
        return browser_url.to_string();
    }
    // The API asset endpoint is the alternative, so one retry is all a flaky
    // browser URL gets. The full `http_retries` budget (minutes at high
    // settings) is for the download itself. When github.com's edge answers 5xx
    // for a URL, it tends to keep doing so while the API endpoint still serves
    // the file.
    match probe.await {
        Ok(resp) => {
            if is_html(&resp) {
                debug!(
                    "browser URL returned HTML (likely an auth page), \
                     using the API asset endpoint"
                );
                checked_api_asset_url(browser_url, api_url).await
            } else {
                browser_url.to_string()
            }
        }
        Err(e) => {
            debug!("HEAD on browser URL failed ({e}), using the API asset endpoint");
            checked_api_asset_url(browser_url, api_url).await
        }
    }
}

/// The record that GitHub confirmed the release asset `api_url` is the file
/// `browser_url` downloads. GitHub does not reuse asset IDs, so the answer
/// stays true.
fn confirmed_asset_path(browser_url: &str, api_url: &str) -> PathBuf {
    cache_dir()
        .join("confirmed-assets")
        .join(crate::hash::hash_to_str(&(api_url, browser_url)))
}

fn remember_confirmed_asset(path: &Path, browser_url: &str, api_url: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        crate::file::create_dir_all(parent)?;
    }
    crate::file::write(path, format!("{api_url}\n{browser_url}\n"))?;
    Ok(())
}

/// `api_url` if the GitHub release asset it names is the file `browser_url`
/// downloads; otherwise `browser_url`, which then fails on its own.
///
/// mise-versions can pair a correct browser URL with any asset ID in the
/// repository, and the ID is only used here, when the browser URL can't be.
/// One metadata request settles it: GitHub reports which tag and file the ID
/// is. Only IDs mise-versions supplied, or may have supplied to a lockfile they
/// were read from, are checked, so GitHub's own release data (private repos,
/// where this fallback is routine) costs nothing extra. GitHub's answer is
/// recorded, so an ID it confirmed is not asked about again, and an offline
/// install still finds the download kept under the API URL.
pub async fn checked_api_asset_url(browser_url: &str, api_url: &str) -> String {
    if !crate::versions_host::asset_api_url_needs_confirmation(api_url) {
        return api_url.to_string();
    }
    let confirmed = confirmed_asset_path(browser_url, api_url);
    if confirmed.is_file() {
        return api_url.to_string();
    }
    let asset = async {
        let mut headers = get_headers(api_url, API_URL)?;
        headers.insert(
            "accept",
            HeaderValue::from_static("application/vnd.github+json"),
        );
        crate::http::HTTP_FETCH
            .json_with_headers::<GithubAsset, _>(api_url, &headers)
            .await
    };
    match asset.await {
        Ok(asset) if same_release_download(browser_url, &asset.browser_download_url) => {
            if let Err(err) = remember_confirmed_asset(&confirmed, browser_url, api_url) {
                debug!("could not record the confirmed GitHub release asset {api_url}: {err:#}");
            }
            api_url.to_string()
        }
        Ok(asset) => {
            warn!(
                "GitHub release asset {api_url} is {}, not {browser_url}; not using it",
                asset.browser_download_url
            );
            browser_url.to_string()
        }
        Err(err) => {
            warn!("could not confirm GitHub release asset {api_url} is {browser_url}: {err:#}");
            browser_url.to_string()
        }
    }
}

/// Whether two github.com release download URLs are the same tag and file.
/// The repository may differ: GitHub reports a renamed repository's new name.
fn same_release_download(a: &str, b: &str) -> bool {
    fn tag_and_file(url: &str) -> Option<String> {
        let url = url::Url::parse(url).ok()?;
        let (_, rest) = url.path().split_once("/releases/download/")?;
        urlencoding::decode(rest).ok().map(|rest| rest.into_owned())
    }
    tag_and_file(a).is_some_and(|a| tag_and_file(b).is_some_and(|b| a == b))
}

/// Split a `github.com/{owner}/{repo}/releases/download/{tag}/{asset}` browser
/// URL into `(owner/repo, tag, asset name)`. `None` for any other URL.
///
/// A tag may contain `/`, and GitHub leaves those literal in the download URL
/// (`.../download/@biomejs/biome@2.5.2/biome-linux-x64`) while percent-encoding
/// the rest. An asset name never contains one, so the last segment is the asset
/// and everything before it is the tag.
pub fn release_asset_from_url(url: &str) -> Option<(String, String, String)> {
    let url = url::Url::parse(url).ok()?;
    if url.host_str()? != "github.com" {
        return None;
    }
    let segments = url.path_segments()?.collect::<Vec<_>>();
    let [owner, repo, "releases", "download", tail @ ..] = segments.as_slice() else {
        return None;
    };
    let (asset, tag) = tail.split_last()?;
    if tag.is_empty() || asset.is_empty() {
        return None;
    }
    let tag = tag
        .iter()
        .map(|segment| urlencoding::decode(segment).map(|s| s.into_owned()))
        .collect::<Result<Vec<_>, _>>()
        .ok()?
        .join("/");
    let asset = urlencoding::decode(asset).ok()?.into_owned();
    Some((format!("{owner}/{repo}"), tag, asset))
}

/// Explain a checksum mismatch on a GitHub release asset whose upstream bytes
/// changed after the expected checksum was recorded.
///
/// Only runs once verification has already failed. It skips mise's release
/// cache, which may still hold the replaced upload's digest, and reads the
/// release from mise-versions, as normal usage does (see
/// [`digests_for_checksum_note`]). `None` when `download_url` is not a
/// github.com release download, the lookup fails or has no digest for the
/// asset, or the digest does not match the downloaded file: the mismatch is
/// then reported without a hint.
pub async fn checksum_mismatch_note(
    download_url: &str,
    file: &Path,
    from_lockfile: bool,
) -> Option<String> {
    let (repo, tag, asset_name) = release_asset_from_url(download_url)?;
    let (release, source) = digests_for_checksum_note(&repo, &tag).await?;
    let actual = match crate::hash::file_hash_sha256(file, None) {
        Ok(actual) => actual,
        Err(err) => {
            debug!(
                "failed to hash {} after checksum mismatch: {err:#}",
                file.display()
            );
            return None;
        }
    };
    replaced_asset_note(&repo, &release, &asset_name, &actual, from_lockfile, source)
}

/// Where the digest in a checksum hint came from, which its wording names:
/// mise-versions' copy can lag GitHub, so it isn't called GitHub's current
/// digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DigestSource {
    VersionsHost,
    GitHub,
}

/// `repo@tag` with its assets' digests, for [`checksum_mismatch_note`]. From
/// mise-versions whenever it applies: no usable answer from it (a private or
/// unknown repository, a release without the digest, a bad answer) leaves the
/// mismatch without a hint, which is only advice. GitHub is asked when
/// mise-versions errored as [`MirrorAnswer`] retries, or doesn't answer for
/// GitHub (`use_versions_host = false`, `url_replacements`).
async fn digests_for_checksum_note(repo: &str, tag: &str) -> Option<(GithubRelease, DigestSource)> {
    if crate::versions_host::enabled_for_github_repo(repo)
        && !crate::versions_host::github_release_is_url_replaced(repo, tag)
    {
        match MirrorAnswer::from_result(crate::versions_host::github_release(repo, tag).await) {
            Ok(MirrorAnswer::Answered(Some(release))) => {
                return Some((release, DigestSource::VersionsHost));
            }
            Ok(MirrorAnswer::Answered(None)) => return None,
            Ok(MirrorAnswer::Unavailable(err)) => debug!(
                "mise-versions could not describe {repo}@{tag} for a checksum hint, asking GitHub: {err:#}"
            ),
            Err(err) => {
                debug!(
                    "mise-versions could not describe {repo}@{tag} for a checksum hint: {err:#}"
                );
                return None;
            }
        }
    }
    match get_release_from_api(API_URL, repo, tag).await {
        Ok(release) => Some((release, DigestSource::GitHub)),
        Err(err) => {
            debug!("failed to check GitHub release {repo}@{tag} after checksum mismatch: {err:#}");
            None
        }
    }
}

/// Append [`checksum_mismatch_note`] to a failed verification when it failed
/// on a checksum mismatch; size, I/O, and malformed-checksum errors pass through.
/// `from_lockfile` says whether mise.lock held the expected checksum, rather
/// than release metadata fetched for this install.
///
/// Install failures are rendered with `{:#}`, which drops color-eyre sections,
/// so the hint goes into the message itself.
pub async fn with_checksum_mismatch_note(
    err: jdx_err::Report,
    download_url: &str,
    file: &Path,
    from_lockfile: bool,
) -> jdx_err::Report {
    if !err
        .chain()
        .any(|cause| cause.is::<crate::hash::ChecksumMismatch>())
    {
        return err;
    }
    match checksum_mismatch_note(download_url, file, from_lockfile).await {
        Some(note) => jdx_err::err!("{err:#}\nhint: {note}"),
        None => err,
    }
}

fn replaced_asset_note(
    repo: &str,
    release: &GithubRelease,
    asset_name: &str,
    actual_sha256: &str,
    from_lockfile: bool,
    source: DigestSource,
) -> Option<String> {
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == asset_name)?;
    let digest = asset.digest.as_deref()?;
    if !digest
        .strip_prefix("sha256:")
        .is_some_and(|hash| hash.eq_ignore_ascii_case(actual_sha256))
    {
        return None;
    }
    let tag = &release.tag_name;
    let timing = match (&asset.updated_at, &release.published_at) {
        (Some(updated_at), Some(published_at)) => {
            format!(" (asset updated {updated_at}, release published {published_at})")
        }
        (Some(updated_at), None) => format!(" (asset updated {updated_at})"),
        _ => String::new(),
    };
    let remedy = if from_lockfile {
        "If you trust the new upload, update the checksum in mise.lock."
    } else {
        "The expected checksum came from cached release metadata, which refreshes within \
         about an hour; `mise cache clear` drops mise's local copy."
    };
    let whose = match source {
        DigestSource::GitHub => "GitHub's current digest",
        DigestSource::VersionsHost => "The digest mise-versions has from GitHub",
    };
    Some(format!(
        "{whose} for {asset_name} in {repo} {tag} matches this download{timing}, \
         so the expected checksum is out of date: the maintainer likely re-uploaded the asset. \
         {remedy}"
    ))
}

/// The API endpoint that serves the release asset a browser-facing URL names.
///
/// A private repository answers `github.com/.../releases/download/...` with 404
/// even for a caller holding a valid token, so the asset has to be fetched from
/// `api.github.com/repos/{repo}/releases/assets/{id}` instead — and only the
/// release metadata knows that id. `None` when the URL is not a GitHub release
/// download, the release cannot be read, or it carries no asset by that name.
///
/// Pass `use_versions_host: false` when the browser URL has already failed: the
/// repository is most likely private, so mise-versions cannot hold the release
/// and asking would only tell a public host the owner, repository, and tag.
pub async fn release_asset_api_url(browser_url: &str, use_versions_host: bool) -> Option<String> {
    let (repo, tag, asset_name) = release_asset_from_url(browser_url)?;
    let release = match get_release_with_versions_host(&repo, &tag, use_versions_host).await {
        Ok(release) => release,
        Err(err) => {
            debug!("failed to resolve GitHub release asset {repo}@{tag}/{asset_name}: {err:#}");
            return None;
        }
    };
    match release.assets.iter().find(|asset| asset.name == asset_name) {
        Some(asset) => Some(asset.url.clone()),
        None => {
            debug!("GitHub release {repo}@{tag} did not include asset {asset_name}");
            None
        }
    }
}

/// What GitHub itself says now about the asset a browser-facing URL names.
#[derive(Debug, PartialEq, Eq)]
pub enum ReleaseAssetLookup {
    /// The API endpoint that serves the asset.
    Found(String),
    /// The release was read, and it carries no asset by that name.
    Absent,
    /// The URL is not a GitHub release download, or the release cannot be read.
    Unknown,
}

/// Ask GitHub, and not mise's cache, whether a release carries an asset.
///
/// [`release_asset_api_url`] may answer from a release cached before the asset
/// was uploaded, or from an expired one while GitHub's API is down, so its
/// `None` does not show that the asset is missing. This does.
pub async fn recheck_release_asset(browser_url: &str) -> ReleaseAssetLookup {
    let Some((repo, tag, asset_name)) = release_asset_from_url(browser_url) else {
        return ReleaseAssetLookup::Unknown;
    };
    match get_release_from_api(API_URL, &repo, &tag).await {
        Ok(release) => release
            .assets
            .into_iter()
            .find(|asset| asset.name == asset_name)
            .map_or(ReleaseAssetLookup::Absent, |asset| {
                ReleaseAssetLookup::Found(asset.url)
            }),
        Err(err) => {
            debug!("failed to read GitHub release {repo}@{tag} for {asset_name}: {err:#}");
            ReleaseAssetLookup::Unknown
        }
    }
}

/// Standard GitHub token env vars, in precedence order (applies to every host).
const GITHUB_TOKEN_ENV_VARS: &[&str] = &["MISE_GITHUB_TOKEN", "GITHUB_API_TOKEN", "GITHUB_TOKEN"];

static TOKEN_SOURCES: Lazy<Mutex<HashMap<String, (String, TokenSource)>>> =
    Lazy::new(Default::default);

/// Remembers the source of the token used to build a request header.
///
/// The 401 error path must not call [`resolve_token`] again: OAuth resolution can
/// synchronously refresh a token, which would block inside the async HTTP send path.
pub fn remember_token_source(host: &str, token: &str, source: TokenSource) {
    TOKEN_SOURCES
        .lock()
        .unwrap()
        .insert(host.to_string(), (token.to_string(), source));
}

/// Returns the recorded source only when `token` is the token sent for `host`.
///
/// Matching both values prevents a netrc or caller-provided Authorization header
/// from being attributed to an unrelated GitHub credential.
pub fn token_source_for_token(host: &str, token: &str) -> Option<TokenSource> {
    TOKEN_SOURCES
        .lock()
        .unwrap()
        .get(host)
        .filter(|(recorded, _)| recorded == token)
        .map(|(_, source)| source.clone())
}

/// Resolve the GitHub token for the given hostname, returning the token and its source.
///
/// Priority:
/// 1. `MISE_GITHUB_ENTERPRISE_TOKEN` env var (non-github.com only)
/// 2. `MISE_GITHUB_TOKEN` / `GITHUB_API_TOKEN` / `GITHUB_TOKEN` env vars (the
///    OAuth token mise exported under one of them counts only for its own host)
/// 3. `credential_command` (if set)
/// 4. native GitHub OAuth device-flow token (if configured)
/// 5. `github_tokens.toml` (per-host)
/// 6. gh CLI token (from `hosts.yml`)
/// 7. `git credential fill` (if enabled)
pub fn resolve_token(host: &str) -> Option<(String, TokenSource)> {
    resolve_token_inner(host, true, None)
}

/// Git already runs its configured helpers; do not recursively invoke them.
pub fn resolve_token_for_git(host: &str) -> Option<(String, TokenSource)> {
    resolve_token_inner(host, false, None)
}

/// `url` is the request the token is for, when the caller has one; safe mode then
/// withholds the token by that request's origin rather than by `host` alone.
fn resolve_token_inner(
    host: &str,
    use_git_credentials: bool,
    url: Option<&url::Url>,
) -> Option<(String, TokenSource)> {
    let settings = Settings::get();

    if is_github_release_asset_host(host) {
        return None;
    }

    // An origin that project config named in safe mode; see `untrusted_hosts`.
    let forge = crate::untrusted_hosts::Forge::GitHub;
    if match url {
        Some(url) => crate::untrusted_hosts::forge_token_denied_at(forge, url),
        None => crate::untrusted_hosts::forge_token_denied(forge, host),
    } {
        return None;
    }

    if crate::testing::in_tests()
        && let Some(token) = test_support::lookup_tokens_file_override(&token_lookup_hosts(host))
    {
        return Some((token, TokenSource::TokensFile));
    }

    // Classify through the canonical host so every github.com-backed service is
    // covered by one rule. raw.githubusercontent.com is the case that matters:
    // treated as an enterprise host it would be handed
    // MISE_GITHUB_ENTERPRISE_TOKEN below, sending a credential for a private
    // GHES instance to a public GitHub service.
    let is_ghcom = canonical_token_host(host) == "github.com";
    let lookup_hosts = token_lookup_hosts(host);

    // 1. Enterprise token (non-github.com only)
    if !is_ghcom && let Some(found) = env_token("MISE_GITHUB_ENTERPRISE_TOKEN", host) {
        return Some(found);
    }

    // 2. Standard env vars (checked individually for correct precedence and source reporting)
    for var_name in GITHUB_TOKEN_ENV_VARS {
        if let Some(found) = env_token(var_name, host) {
            return Some(found);
        }
    }

    // 3. credential_command — call once with the canonical host so
    // `github.com` and `api.github.com` (same instance) share a cache
    // entry, while `github.com` vs a GHE host stay separate. Walking
    // `lookup_hosts` here would spawn the helper twice on a single
    // `resolve_token("api.github.com")` whenever the first call returned
    // `None`, which manifests as extra password-manager prompts.
    let credential_command = &settings.github.credential_command;
    if use_git_credentials
        && !credential_command.is_empty()
        && let Some(canonical) = lookup_hosts.first()
        && let Some(token) =
            tokens::get_credential_command_token("github", credential_command, canonical)
    {
        return Some((token, TokenSource::CredentialCommand));
    }

    // 4. native GitHub OAuth device-flow token. Asked about the canonical host
    // for the same reason as the credential command above: the resolver matches
    // the configured OAuth endpoint, which knows `github.com` and
    // `api.github.com` but not `raw.githubusercontent.com`, so passing the raw
    // host would silently return no token for a user authenticated by device
    // flow rather than by GITHUB_TOKEN.
    if let Some(token) = oauth::resolve_token(canonical_token_host(host)) {
        return Some((token, TokenSource::GithubOauth));
    }

    // 5. github_tokens.toml
    for lookup_host in &lookup_hosts {
        if let Some(token) = MISE_GITHUB_TOKENS.get(*lookup_host) {
            return Some((token.clone(), TokenSource::TokensFile));
        }
    }

    // 6. gh CLI hosts.yml
    if settings.github.gh_cli_tokens {
        for lookup_host in &lookup_hosts {
            if let Some(token) = GH_HOSTS.get(*lookup_host) {
                return Some((token.clone(), TokenSource::GhCli));
            }
        }
    }

    // 7. git credential fill
    if use_git_credentials && settings.github.use_git_credentials {
        for lookup_host in &lookup_hosts {
            if let Some(token) = tokens::get_git_credential_token("github", lookup_host, url) {
                return Some((token, TokenSource::GitCredential));
            }
        }
    }

    None
}

/// The token `var_name` supplies for `host`. A variable the user set applies to
/// every host. One that holds the OAuth token mise exported itself (see
/// [`oauth::EXPORT_MARKER_ENV`]) applies only to the host that token was issued
/// for; for any other host the variable counts as what it was before mise
/// replaced it, so the lookup goes on as it would in a shell without the export.
fn env_token(var_name: &'static str, host: &str) -> Option<(String, TokenSource)> {
    let token = env::scoped_var(var_name)?;
    let Some(api_host) = oauth::exported_token_api_host(var_name, &token) else {
        return Some((token, TokenSource::EnvVar(var_name)));
    };
    if oauth::host_matches_api_host(canonical_token_host(host), &api_host) {
        return Some((token, TokenSource::GithubOauth));
    }
    replaced_env_token(var_name).map(|replaced| (replaced, TokenSource::EnvVar(var_name)))
}

/// The token the user had in `var_name` before mise put its OAuth export
/// there: a personal `GITHUB_TOKEN` in the shell that was activated.
///
/// The value under the export can be an older export instead of a token the
/// user set. `eval "$(mise env)"` leaves a token and its marker in the shell
/// with nothing recording that mise set them, so a later `mise exec`, whose
/// token has been refreshed since, finds the older one as the value it replaced.
/// That one is described by the marker that was replaced with it, not by the
/// marker of the current export, and it is not a token for every host either.
fn replaced_env_token(var_name: &str) -> Option<String> {
    let replaced = pristine_env_var(var_name)?.trim().to_string();
    if replaced.is_empty() {
        return None;
    }
    let is_an_export = oauth::exported_token_api_host(var_name, &replaced).is_some()
        || pristine_env_var(oauth::EXPORT_MARKER_ENV)
            .is_some_and(|marker| oauth::marker_describes(&marker, var_name, &replaced));
    (!is_an_export).then_some(replaced)
}

/// A variable of the environment as it was before mise changed it.
fn pristine_env_var(name: &str) -> Option<String> {
    // The pristine environment is computed once per process, and tests change
    // the variables it is computed from.
    if crate::testing::in_tests() {
        return test_support::PRISTINE_ENV_OVERRIDE
            .read()
            .ok()?
            .get(name)
            .cloned();
    }
    env::PRISTINE_ENV.get(name).cloned()
}

/// Resolve the GitHub token from a full API base URL (e.g., "https://api.github.com").
/// Extracts the hostname and delegates to [`resolve_token`].
pub fn resolve_token_for_api_url(api_url: &str) -> Option<String> {
    let parsed = url::Url::parse(api_url).ok();
    let host = parsed
        .as_ref()
        .and_then(|u| u.host_str())
        .unwrap_or("api.github.com");
    resolve_token_inner(host, true, parsed.as_ref()).map(|(t, _)| t)
}

/// Headers for a GitHub request to `url`. `api_url` is the API base URL the
/// caller is configured with ([`API_URL`] unless a tool option or setting names
/// another), and the only Enterprise origin that gets a token.
pub fn get_headers<U: IntoUrl>(url: U, api_url: &str) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    let url = url
        .into_url()
        .wrap_err("invalid request URL for GitHub auth headers")?;

    if may_send_token(&url, api_url) {
        let host = url.host_str().unwrap_or("github.com");
        if let Some((token, source)) = resolve_token_inner(host, true, Some(&url)) {
            remember_token_source(host, &token, source);
            headers.insert(
                reqwest::header::AUTHORIZATION,
                tokens::bearer_header("GitHub", &token)?,
            );
            headers.insert(
                "x-github-api-version",
                HeaderValue::from_static("2022-11-28"),
            );
        } else {
            TOKEN_SOURCES.lock().unwrap().remove(host);
        }
    }

    // Not an API URL, so the block above skipped it, but a private repository's
    // raw file still needs the token. The lookup is by GitHub's own host, and
    // the request's scheme and port go to the credential helpers.
    if !is_github_api_url(&url)
        && is_github_raw_content_url(&url)
        && let Some((token, source)) =
            resolve_token_inner("raw.githubusercontent.com", true, Some(&url))
    {
        remember_token_source("raw.githubusercontent.com", &token, source);
        headers.insert(
            reqwest::header::AUTHORIZATION,
            tokens::bearer_header("GitHub", &token)?,
        );
    }

    headers.extend(media_type_headers(&url));
    Ok(headers)
}

/// The headers [`get_headers`] sends that carry no credential: the media type a
/// release asset or a file's contents is asked for in.
pub fn media_type_headers(url: &url::Url) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if is_github_api_url(url) && url.path().contains("/releases/assets/") {
        headers.insert(
            "accept",
            HeaderValue::from_static("application/octet-stream"),
        );
    } else if is_github_api_url(url) && url.path().contains("/contents/") {
        // https://docs.github.com/en/rest/repos/contents#custom-media-types-for-repository-contents
        headers.insert(
            "accept",
            HeaderValue::from_static("application/vnd.github.raw"),
        );
    }
    headers
}

// ── github_tokens.toml ──────────────────────────────────────────────

/// Tokens from $MISE_CONFIG_DIR/github_tokens.toml.
/// Maps hostname (e.g. "github.com") to token string.
static MISE_GITHUB_TOKENS: Lazy<HashMap<String, String>> =
    Lazy::new(|| read_mise_github_tokens().unwrap_or_default());

#[cfg(test)]
fn parse_github_tokens(contents: &str) -> Option<HashMap<String, String>> {
    tokens::parse_tokens_toml(contents)
}

fn read_mise_github_tokens() -> Option<HashMap<String, String>> {
    tokens::read_tokens_toml("github_tokens.toml", "github_tokens.toml")
}

// ── gh CLI hosts.yml ────────────────────────────────────────────────

/// Tokens read from the gh CLI hosts config (~/.config/gh/hosts.yml).
/// Maps hostname (e.g. "github.com") to oauth_token.
static GH_HOSTS: Lazy<HashMap<String, String>> = Lazy::new(|| read_gh_hosts().unwrap_or_default());

/// Resolve the path to gh CLI's hosts.yml, following go-gh's own `ConfigDir()`:
/// 1. `$GH_CONFIG_DIR/hosts.yml`
/// 2. `$XDG_CONFIG_HOME/gh/hosts.yml` — only when that variable is actually set, which is gh's
///    condition; `env::XDG_CONFIG_HOME` defaults to `~/.config` and so cannot express it
/// 3. `%APPDATA%\GitHub CLI\hosts.yml` on Windows — gh checks `AppData` explicitly rather than
///    going through XDG, so this is the default location there and mise never looked at it.
///    Like gh, this branch is taken only when the variable is actually set.
/// 4. `~/.config/gh/hosts.yml`, gh's own last branch, used as the fallback
///
/// The macOS candidate is kept for compatibility but does not correspond to a gh branch: gh
/// uses `~/.config/gh` on macOS too.
fn gh_hosts_path() -> Option<PathBuf> {
    // Explicit GH_CONFIG_DIR takes priority. Empty means unset, as in go-gh's
    // `os.Getenv(ghConfigDir) != ""`; `var_os` rather than `var` so a non-UTF-8 directory is
    // honoured instead of silently skipped.
    if let Some(dir) = std::env::var_os("GH_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir).join("hosts.yml"));
    }

    // When XDG_CONFIG_HOME is set it is both gh's next branch and the right thing to name in a
    // trace if nothing is found; otherwise the branch gh would fall to on this platform.
    // `var_path` treats an empty value as unset, matching go-gh's
    // `os.Getenv(xdgConfigHome) != ""`.
    let xdg_path = env::var_path("XDG_CONFIG_HOME").map(|dir| dir.join("gh/hosts.yml"));
    let fallback = xdg_path.clone().unwrap_or_else(gh_default_hosts_path);

    let candidates = xdg_path
        .into_iter()
        .chain(gh_native_hosts_paths())
        .collect();
    Some(tokens::first_existing_file(candidates, fallback))
}

/// `%APPDATA%\GitHub CLI\hosts.yml`, or `None` when `APPDATA` is unset or empty.
///
/// go-gh guards that branch with `os.Getenv(appData) != ""` and otherwise falls through to
/// `~/.config/gh`, so the variable being absent is meaningful — synthesizing `~/AppData/Roaming`
/// here would send mise to a directory gh would never have used.
#[cfg(windows)]
fn gh_appdata_hosts_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(|v| PathBuf::from(v).join("GitHub CLI/hosts.yml"))
}

/// Where gh lands when neither `GH_CONFIG_DIR` nor `XDG_CONFIG_HOME` is set.
#[cfg(windows)]
fn gh_default_hosts_path() -> PathBuf {
    gh_appdata_hosts_path().unwrap_or_else(|| dirs::HOME.join(".config/gh/hosts.yml"))
}

#[cfg(not(windows))]
fn gh_default_hosts_path() -> PathBuf {
    dirs::HOME.join(".config/gh/hosts.yml")
}

/// Platform-native locations gh may have written to, probed after the XDG one.
#[cfg(target_os = "macos")]
fn gh_native_hosts_paths() -> Vec<PathBuf> {
    vec![dirs::HOME.join("Library/Application Support/gh/hosts.yml")]
}

#[cfg(windows)]
fn gh_native_hosts_paths() -> Vec<PathBuf> {
    gh_appdata_hosts_path().into_iter().collect()
}

#[cfg(all(not(target_os = "macos"), not(windows)))]
fn gh_native_hosts_paths() -> Vec<PathBuf> {
    Vec::new()
}

fn read_gh_host_entries() -> Option<HashMap<String, GhHostEntry>> {
    let hosts_path = gh_hosts_path()?;
    let contents = match std::fs::read_to_string(&hosts_path) {
        Ok(c) => c,
        Err(e) => {
            trace!("gh hosts.yml not readable at {}: {e}", hosts_path.display());
            return None;
        }
    };
    match crate::yaml::from_str(&contents) {
        Ok(h) => Some(h),
        Err(e) => {
            debug!(
                "failed to parse gh hosts.yml at {}: {e}",
                hosts_path.display()
            );
            None
        }
    }
}

fn read_gh_hosts() -> Option<HashMap<String, String>> {
    Some(
        read_gh_host_entries()?
            .into_iter()
            .filter_map(|(host, entry)| {
                entry
                    .oauth_token
                    .filter(|token| !token.trim().is_empty())
                    .map(|token| (host, token))
            })
            .collect(),
    )
}

/// Whether gh is logged in to `host` but keeps the token out of `hosts.yml`.
///
/// `gh auth login` stores the token in the system keyring (macOS Keychain, Windows Credential
/// Manager) when one is available, leaving only the user in `hosts.yml`. mise does not run
/// `gh auth token` on its own, so it finds no token. Callers use this to explain an empty
/// result; it never runs gh.
pub fn gh_token_in_keyring(host: &str) -> bool {
    // Hosts `resolve_token` never looks a token up for: a hint could not change the result.
    if !Settings::get().github.gh_cli_tokens
        || is_github_release_asset_host(host)
        || crate::untrusted_hosts::forge_token_denied(crate::untrusted_hosts::Forge::GitHub, host)
    {
        return false;
    }
    let Some(hosts) = read_gh_host_entries() else {
        return false;
    };
    // The same hosts `resolve_token` reads, so an alias like `api.github.com` gets the hint too.
    token_lookup_hosts(host)
        .into_iter()
        .filter_map(|lookup_host| hosts.get(lookup_host))
        .any(GhHostEntry::has_user_without_token)
}

#[derive(Deserialize)]
struct GhHostEntry {
    oauth_token: Option<String>,
    // Any YAML value, so an unexpected type here cannot make the whole file fail to parse and
    // hide the tokens of other hosts.
    user: Option<crate::yaml::Value>,
}

impl GhHostEntry {
    fn has_user_without_token(&self) -> bool {
        let has_user = self
            .user
            .as_ref()
            .and_then(crate::yaml::Value::as_str)
            .is_some_and(|user| !user.trim().is_empty());
        let has_token = self
            .oauth_token
            .as_deref()
            .is_some_and(|token| !token.trim().is_empty());
        has_user && !has_token
    }
}

/// Serializes env-var mutations across every test module that touches GitHub token
/// environment variables. `github::tests` and `github::sigstore::tests` both mutate the same
/// four tokens (`MISE_GITHUB_TOKEN`, `GITHUB_API_TOKEN`, `GITHUB_TOKEN`,
/// `MISE_GITHUB_ENTERPRISE_TOKEN`); sharing a single lock prevents parallel test runs from
/// racing.
#[doc(hidden)]
pub static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[doc(hidden)]
pub mod test_support {
    //! Test-only hooks that let sibling modules seed non-env-var token sources without
    //! spinning up global configuration infrastructure. Compiled into every build, but
    //! `resolve_token` only consults them while [`crate::testing::in_tests`] is true, which
    //! never holds in a release binary.

    use std::collections::{BTreeMap, HashMap};
    use std::sync::RwLock;

    /// Overrides the `github_tokens.toml` source in [`super::resolve_token`].
    /// Keyed by the same lookup hosts `resolve_token` walks — e.g. `"github.com"`.
    /// Hold [`super::TEST_ENV_LOCK`] while mutating; always clear before returning.
    pub static TOKENS_FILE_OVERRIDE: RwLock<Option<HashMap<String, String>>> = RwLock::new(None);

    /// Stands in for the pristine environment in [`super::resolve_token`]: what a
    /// token variable, and the marker beside it, held before mise replaced them
    /// with its OAuth export.
    /// Hold [`super::TEST_ENV_LOCK`] while mutating; always clear before returning.
    pub static PRISTINE_ENV_OVERRIDE: RwLock<BTreeMap<String, String>> =
        RwLock::new(BTreeMap::new());

    pub fn lookup_tokens_file_override(lookup_hosts: &[&str]) -> Option<String> {
        let guard = TOKENS_FILE_OVERRIDE.read().ok()?;
        let map = guard.as_ref()?;
        for host in lookup_hosts {
            if let Some(token) = map.get(*host) {
                return Some(token.clone());
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
