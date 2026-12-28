use crate::redactions::strip_url_credentials_in_arg;
use crate::tokens;
use crate::yaml::{self, Value};
use eyre::Result;
use heck::ToKebabCase;
use mise_settings::Settings;
use reqwest::IntoUrl;
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::LazyLock as Lazy;
use tokio::sync::{RwLock, RwLockReadGuard};
use xx::regex;

use crate::cache::{CacheManager, CacheManagerBuilder};
use crate::{dirs, env};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitlabRelease {
    pub tag_name: String,
    pub description: Option<String>,
    /// When GitLab stored the release. A release list an older mise cached
    /// has none.
    #[serde(default)]
    pub created_at: Option<String>,
    pub released_at: Option<String>,
    pub assets: GitlabAssets,
}

impl GitlabRelease {
    /// The time this release became public. GitLab's `released_at` is a date
    /// the publisher may set to anything, older than the release itself for
    /// a "historical release"; `created_at` is when GitLab stored it. The
    /// later of the two is used, so a backdated release is still as new as
    /// it is and an upcoming one (a future `released_at`) stays hidden until
    /// its date.
    pub fn published_at(&self) -> Option<&str> {
        let timestamp = |s: &str| s.parse::<jiff::Timestamp>().ok();
        match (self.created_at.as_deref(), self.released_at.as_deref()) {
            (Some(created), Some(released)) if timestamp(created) > timestamp(released) => {
                Some(created)
            }
            (created, released) => released.or(created),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitlabTag {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitlabAssets {
    // pub count: i64,
    pub sources: Vec<GitlabAssetSource>,
    pub links: Vec<GitlabAssetLink>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitlabAssetSource {
    pub format: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitlabAssetLink {
    pub id: i64,
    pub name: String,
    pub url: String,
    pub direct_asset_url: String,
    pub link_type: String,
}

type CacheGroup<T> = HashMap<String, CacheManager<T>>;

static RELEASES_CACHE: Lazy<RwLock<CacheGroup<Vec<GitlabRelease>>>> = Lazy::new(Default::default);

static RELEASE_CACHE: Lazy<RwLock<CacheGroup<GitlabRelease>>> = Lazy::new(Default::default);

static TAGS_CACHE: Lazy<RwLock<CacheGroup<Vec<String>>>> = Lazy::new(Default::default);

static PROJECT_CACHE: Lazy<RwLock<CacheGroup<ProjectIdentity>>> = Lazy::new(Default::default);

/// What GitLab says a project path stands for now: the project's immutable
/// IDs and its current path. A moved project's old path answers with the new
/// path and the same `id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectIdentity {
    /// The project's numeric ID, which no rename or transfer changes.
    pub id: String,
    /// `group/subgroup/project` as the project is called now.
    pub path_with_namespace: String,
    /// The numeric ID of the project's namespace.
    pub namespace_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitlabProjectIds {
    id: u64,
    path_with_namespace: String,
    namespace: Option<GitlabNamespace>,
}

#[derive(Debug, Deserialize)]
struct GitlabNamespace {
    id: u64,
}

/// The identity gitlab.com gives a project path now, following a move's
/// redirect. Cached like a release listing.
pub async fn project_identity(path: &str) -> Result<ProjectIdentity> {
    let key = format!(
        "{}-project-{}",
        path.to_kebab_case(),
        crate::hash::hash_to_str(&path)
    );
    PROJECT_CACHE
        .write()
        .await
        .entry(key.clone())
        .or_insert_with(|| {
            CacheManagerBuilder::new(cache_dir().join(format!("{key}.msgpack.z")))
                .with_fresh_duration(crate::network::fetch_remote_versions_cache(&Settings::get()))
                .build()
        });
    let caches = PROJECT_CACHE.read().await;
    let cache = caches.get(&key).unwrap();
    Ok(cache
        .get_or_try_init_async(async || {
            let url = format!("{API_URL}/projects/{}", urlencoding::encode(path));
            let headers = get_headers(&url, API_URL)?;
            let project: GitlabProjectIds = crate::http::HTTP_FETCH
                .json_with_headers(url, &headers)
                .await?;
            Ok(ProjectIdentity {
                id: project.id.to_string(),
                path_with_namespace: project.path_with_namespace,
                namespace_id: project.namespace.map(|n| n.id.to_string()),
            })
        })
        .await?
        .clone())
}

pub static API_URL: &str = "https://gitlab.com/api/v4";

/// Key of a persisted release, release-list or tag-list entry. Kebab-casing
/// alone is lossy (`group/a-b` and `group-a/b` come out the same), so the exact
/// parts are hashed in too, or one project's cached data would answer for
/// another's.
fn cache_key(parts: &[&str]) -> String {
    format!(
        "{}-{}",
        parts.join("-").to_kebab_case(),
        crate::hash::hash_to_str(&parts)
    )
}

pub static API_PATH: &str = "/api/v4";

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

async fn get_releases_cache(key: &str) -> RwLockReadGuard<'_, CacheGroup<Vec<GitlabRelease>>> {
    RELEASES_CACHE
        .write()
        .await
        .entry(key.to_string())
        .or_insert_with(|| {
            CacheManagerBuilder::new(cache_dir().join(format!("{key}-releases.msgpack.z")))
                .with_fresh_duration(crate::network::fetch_remote_versions_cache(&Settings::get()))
                .build()
        });
    RELEASES_CACHE.read().await
}

async fn get_release_cache(key: &str) -> RwLockReadGuard<'_, CacheGroup<GitlabRelease>> {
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

#[allow(dead_code)]
pub async fn list_releases(repo: &str) -> Result<Vec<GitlabRelease>> {
    let key = cache_key(&[repo]);
    let cache = get_releases_cache(&key).await;
    let cache = cache.get(&key).unwrap();
    Ok(cache
        .get_or_try_init_async(async || {
            list_releases_(API_URL, repo, *env::MISE_LIST_ALL_VERSIONS).await
        })
        .await?
        .to_vec())
}

pub async fn list_releases_from_url(api_url: &str, repo: &str) -> Result<Vec<GitlabRelease>> {
    let key_api_url = strip_url_credentials_in_arg(api_url);
    let key = cache_key(&[&key_api_url, repo]);
    let cache = get_releases_cache(&key).await;
    let cache = cache.get(&key).unwrap();
    Ok(cache
        .get_or_try_init_async(async || {
            list_releases_(api_url, repo, *env::MISE_LIST_ALL_VERSIONS).await
        })
        .await?
        .to_vec())
}

/// `list_all` is `MISE_LIST_ALL_VERSIONS`, taken as an argument rather than read here so
/// tests can exercise the pagination loop: the env var is a process-wide `Lazy` that other
/// modules' tests have already forced by the time this one runs.
async fn list_releases_(api_url: &str, repo: &str, list_all: bool) -> Result<Vec<GitlabRelease>> {
    let mut url = format!(
        "{}/projects/{}/releases?per_page=100",
        api_url,
        urlencoding::encode(repo)
    );

    let headers = get_headers(&url, api_url)?;
    let (mut releases, mut headers) = crate::http::HTTP_FETCH
        .json_headers_with_headers::<Vec<GitlabRelease>, _>(&url, &headers)
        .await?;

    if list_all {
        while let Some(next) = next_page(&headers) {
            url = crate::http::resolve_pagination_url(&url, &next)?;
            // Re-derive auth for every page. `headers` holds the *response* headers of the
            // previous page at this point (that is how `next_page` reads `Link`), and
            // `json_headers_with_headers` bypasses the automatic host auth, so reusing it
            // would send page 2 onward unauthenticated. Same defect github had (#6318).
            headers = get_headers(&url, api_url)?;
            let (more, h) = crate::http::HTTP_FETCH
                .json_headers_with_headers::<Vec<GitlabRelease>, _>(&url, &headers)
                .await?;
            releases.extend(more);
            headers = h;
        }
    }

    Ok(releases)
}

#[allow(dead_code)]
pub async fn list_tags(repo: &str) -> Result<Vec<String>> {
    let key = cache_key(&[repo]);
    let cache = get_tags_cache(&key).await;
    let cache = cache.get(&key).unwrap();
    Ok(cache
        .get_or_try_init_async(async || {
            list_tags_(API_URL, repo, *env::MISE_LIST_ALL_VERSIONS).await
        })
        .await?
        .to_vec())
}

pub async fn list_tags_from_url(api_url: &str, repo: &str) -> Result<Vec<String>> {
    let key_api_url = strip_url_credentials_in_arg(api_url);
    let key = cache_key(&[&key_api_url, repo]);
    let cache = get_tags_cache(&key).await;
    let cache = cache.get(&key).unwrap();
    Ok(cache
        .get_or_try_init_async(async || {
            list_tags_(api_url, repo, *env::MISE_LIST_ALL_VERSIONS).await
        })
        .await?
        .to_vec())
}

/// See [`list_releases_`] for why `list_all` is a parameter.
async fn list_tags_(api_url: &str, repo: &str, list_all: bool) -> Result<Vec<String>> {
    let mut url = format!(
        "{}/projects/{}/repository/tags?per_page=100",
        api_url,
        urlencoding::encode(repo)
    );
    let headers = get_headers(&url, api_url)?;
    let (mut tags, mut headers) = crate::http::HTTP_FETCH
        .json_headers_with_headers::<Vec<GitlabTag>, _>(&url, &headers)
        .await?;

    if list_all {
        while let Some(next) = next_page(&headers) {
            url = crate::http::resolve_pagination_url(&url, &next)?;
            // Re-derive auth for every page — see the comment in `list_releases_`.
            headers = get_headers(&url, api_url)?;
            let (more, h) = crate::http::HTTP_FETCH
                .json_headers_with_headers::<Vec<GitlabTag>, _>(&url, &headers)
                .await?;
            tags.extend(more);
            headers = h;
        }
    }

    Ok(tags.into_iter().map(|t| t.name).collect())
}

#[allow(dead_code)]
pub async fn get_release(repo: &str, tag: &str) -> Result<GitlabRelease> {
    let key = cache_key(&[repo, tag]);
    let cache = get_release_cache(&key).await;
    let cache = cache.get(&key).unwrap();
    Ok(cache
        .get_or_try_init_async(async || get_release_(API_URL, repo, tag).await)
        .await?
        .clone())
    .and_then(|release| ensure_release_tag(release, repo, tag))
}

pub async fn get_release_for_url(api_url: &str, repo: &str, tag: &str) -> Result<GitlabRelease> {
    let key_api_url = strip_url_credentials_in_arg(api_url);
    let key = cache_key(&[&key_api_url, repo, tag]);
    let cache = get_release_cache(&key).await;
    let cache = cache.get(&key).unwrap();
    Ok(cache
        .get_or_try_init_async(async || get_release_(api_url, repo, tag).await)
        .await?
        .clone())
    .and_then(|release| ensure_release_tag(release, repo, tag))
}

/// The version installed and what is verified for it follow the release's
/// tag, so an answer for another tag is refused before anything caches it,
/// and again when it is read from the cache, which a release written before
/// this check may be in.
fn ensure_release_tag(release: GitlabRelease, repo: &str, tag: &str) -> Result<GitlabRelease> {
    if tag != "latest" && release.tag_name != tag {
        eyre::bail!(
            "refusing GitLab release {}: the API was asked for {repo}@{tag}; \
             check the host `url_replacements` sends the GitLab API to",
            release.tag_name
        );
    }
    Ok(release)
}

/// The release `tag` of `repo` as GitLab serves it now, not from the cache,
/// read with `token` as the bearer token when there is one. Only `api_url` gets
/// the token.
pub async fn get_release_now(
    api_url: &str,
    repo: &str,
    tag: &str,
    token: Option<&str>,
) -> Result<GitlabRelease> {
    let mut headers = HeaderMap::new();
    if let Some(token) = token {
        headers.insert(
            reqwest::header::AUTHORIZATION,
            tokens::bearer_header("GitLab", token)?,
        );
    }
    crate::http::HTTP_FETCH
        .json_with_headers(release_url(api_url, repo, tag), &headers)
        .await
}

fn release_url(api_url: &str, repo: &str, tag: &str) -> String {
    format!(
        "{}/projects/{}/releases/{}",
        api_url,
        urlencoding::encode(repo),
        urlencoding::encode(tag)
    )
}

async fn get_release_(api_url: &str, repo: &str, tag: &str) -> Result<GitlabRelease> {
    let url = release_url(api_url, repo, tag);
    let headers = get_headers(&url, api_url)?;
    let release: GitlabRelease = crate::http::HTTP_FETCH
        .json_with_headers(url, &headers)
        .await?;
    ensure_release_tag(release, repo, tag)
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
    dirs::CACHE.join("gitlab")
}

pub fn get_headers<U: IntoUrl>(url: U, api_url: &str) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    // An invalid URL just means no auth headers; the real error surfaces when the
    // request is made. Avoid panicking here. See #3547.
    let Ok(url) = url.into_url() else {
        return Ok(headers);
    };
    let Ok(api_url) = reqwest::Url::parse(api_url) else {
        return Ok(headers);
    };
    if url.origin() != api_url.origin() {
        return Ok(headers);
    }
    let lookup_host = url.host_str().unwrap_or("gitlab.com");

    if let Some((token, _source)) = resolve_token_inner(lookup_host, Some(&url)) {
        headers.insert(
            reqwest::header::AUTHORIZATION,
            tokens::bearer_header("GitLab", &token)?,
        );
    }

    Ok(headers)
}

/// The source from which a GitLab token was resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenSource {
    EnvVar(&'static str),
    TokensFile,
    GlabCli,
    CredentialCommand,
    GitCredential,
}

impl fmt::Display for TokenSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenSource::EnvVar(name) => write!(f, "{name}"),
            TokenSource::TokensFile => write!(f, "gitlab_tokens.toml"),
            TokenSource::GlabCli => write!(f, "glab CLI (config.yml)"),
            TokenSource::CredentialCommand => write!(f, "credential_command"),
            TokenSource::GitCredential => write!(f, "git credential fill"),
        }
    }
}

#[doc(hidden)]
pub mod test_support {
    //! Test-only hook that lets tests seed a token without mutating the environment.
    //! Compiled into every build, but [`super::resolve_token`] only consults it while
    //! [`crate::testing::in_tests`] is true, which never holds in a release binary.
    //! Deliberately checked *before* the env-var branch so a developer's
    //! ambient `GITLAB_TOKEN` / `MISE_GITLAB_ENTERPRISE_TOKEN` cannot change the outcome.
    //! Mirrors the equivalent in [`crate::github`].

    use std::collections::HashMap;
    use std::sync::RwLock;

    /// Overrides the `gitlab_tokens.toml` source in [`super::resolve_token`], keyed by host.
    pub static TOKENS_FILE_OVERRIDE: RwLock<Option<HashMap<String, String>>> = RwLock::new(None);

    pub fn lookup_tokens_file_override(host: &str) -> Option<String> {
        let guard = TOKENS_FILE_OVERRIDE.read().ok()?;
        guard.as_ref()?.get(host).cloned()
    }
}

/// Resolve the GitLab token for the given hostname.
///
/// Priority:
/// 1. `MISE_GITLAB_ENTERPRISE_TOKEN` env var (non-gitlab.com only)
/// 2. `MISE_GITLAB_TOKEN` / `GITLAB_TOKEN` env vars
/// 3. `credential_command` (if set)
/// 4. `gitlab_tokens.toml` (per-host)
/// 5. glab CLI token (from `config.yml`)
/// 6. `git credential fill` (if enabled)
pub fn resolve_token(host: &str) -> Option<(String, TokenSource)> {
    resolve_token_inner(host, None)
}

/// The token to write to the GitLab server at `server` with. As
/// [`resolve_token`], except that the environment variables, which name no
/// host, count only for the server they are known to be for: the one
/// [`env_server`] names, or gitlab.com when it names none. No token goes to a
/// server where [`is_in_the_clear`].
pub fn resolve_token_to_write(server: &url::Url) -> Option<(String, TokenSource)> {
    let host = server.host_str()?;
    if is_in_the_clear(server) {
        return None;
    }
    let key = tokens::server_key(server)?;
    resolve_token_from(host, &[key], Some(server), env_tokens_are_for(server))
}

/// Whether anyone on the way to `server` could read a token: it has plain http,
/// is not on this computer, and `GITLAB_HOST` does not name it as such. That a CI
/// job runs on it is not enough.
pub fn is_in_the_clear(server: &url::Url) -> bool {
    let named = env_host().and_then(|host| server_url(&host));
    sent_in_the_clear(named.as_ref(), server)
}

fn sent_in_the_clear(named: Option<&url::Url>, server: &url::Url) -> bool {
    let local = match server.host() {
        Some(url::Host::Domain(host)) => host == "localhost" || host.ends_with(".localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    server.scheme() != "https"
        && !local
        && named.is_none_or(|named| named.origin() != server.origin())
}

/// Whether the token environment variables are for the GitLab server at `server`.
pub fn env_tokens_are_for(server: &url::Url) -> bool {
    misnamed_env_server().is_none() && tokens_are_for(env_server().as_ref(), server)
}

fn tokens_are_for(named: Option<&url::Url>, server: &url::Url) -> bool {
    match named {
        Some(named) => named.origin() == server.origin(),
        None => server.origin().ascii_serialization() == "https://gitlab.com",
    }
}

/// The GitLab server the environment names: `GITLAB_HOST`, as the glab CLI
/// reads it, or in a GitLab CI job the server that runs it.
pub fn env_server() -> Option<url::Url> {
    env_server_name().and_then(|(_, server)| server_url(&server))
}

/// The variable that should name the server and does not, with its value. No
/// server may be assumed then, not even gitlab.com.
pub fn misnamed_env_server() -> Option<(&'static str, String)> {
    env_server_name().filter(|(_, server)| server_url(server).is_none())
}

/// The variable that names the server, and its value.
fn env_server_name() -> Option<(&'static str, String)> {
    if let Some(host) = env_host() {
        return Some(("GITLAB_HOST", host));
    }
    env_var("GITLAB_CI")?;
    Some(("CI_SERVER_URL", env_var("CI_SERVER_URL")?))
}

fn env_host() -> Option<String> {
    env_var("GITLAB_HOST")
}

fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// `server`, a URL or a host with or without a port, which https is for.
fn server_url(server: &str) -> Option<url::Url> {
    let url = match server.contains("://") {
        true => server.to_string(),
        false => format!("https://{server}"),
    };
    url::Url::parse(&url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
}

/// Whether `server` is known to be a GitLab server: the environment names it, or
/// mise or the glab CLI has a token for it. With `any_port`, another port of its
/// host is enough.
pub fn is_known_server(server: &url::Url, any_port: bool) -> bool {
    let is_it = |name: &String| tokens::names_server(name, server, any_port);
    env_server().is_some_and(|named| tokens::is_same_server(&named, server, any_port))
        || MISE_GITLAB_TOKENS.keys().any(is_it)
        || (Settings::get().gitlab.glab_cli_tokens && GLAB_HOSTS.keys().any(is_it))
}

/// [`resolve_token`] for a request to `url`, when the caller has one.
fn resolve_token_inner(host: &str, url: Option<&url::Url>) -> Option<(String, TokenSource)> {
    // The name with the port is the closer one. It is for no server that would
    // get the token in the clear.
    let mut names = vec![host.to_string()];
    if let Some(key) = url.and_then(tokens::server_key)
        && url.and_then(|url| url.host_str()) == Some(host)
        && key != host
        && !url.is_some_and(is_in_the_clear)
    {
        names.insert(0, key);
    }
    resolve_token_from(host, &names, url, true)
}

/// [`resolve_token_inner`], reading the token environment variables only with
/// `from_env`. Files are searched for each of `names` in turn, and a credential
/// command is asked for the last.
fn resolve_token_from(
    host: &str,
    names: &[String],
    url: Option<&url::Url>,
    from_env: bool,
) -> Option<(String, TokenSource)> {
    // An origin that project config named in safe mode; see `untrusted_hosts`.
    let forge = crate::untrusted_hosts::Forge::GitLab;
    if match url {
        Some(url) => crate::untrusted_hosts::forge_token_denied_at(forge, url),
        None => crate::untrusted_hosts::forge_token_denied(forge, host),
    } {
        return None;
    }
    if crate::testing::in_tests()
        && let Some(token) =
            (names.iter()).find_map(|name| test_support::lookup_tokens_file_override(name))
    {
        return Some((token, TokenSource::TokensFile));
    }

    let settings = Settings::get();
    let is_gitlab_com = host == "gitlab.com";

    // 1. Enterprise token (non-gitlab.com only)
    if from_env
        && !is_gitlab_com
        && let Some(token) = env::scoped_var("MISE_GITLAB_ENTERPRISE_TOKEN")
    {
        return Some((token, TokenSource::EnvVar("MISE_GITLAB_ENTERPRISE_TOKEN")));
    }

    // 2. Standard env vars
    for var_name in &["MISE_GITLAB_TOKEN", "GITLAB_TOKEN"] {
        if from_env && let Some(token) = env::scoped_var(var_name) {
            return Some((token, TokenSource::EnvVar(var_name)));
        }
    }

    // 3. credential_command
    let credential_command = &settings.gitlab.credential_command;
    if !credential_command.is_empty()
        && let Some(name) = names.last()
        && let Some(token) =
            tokens::get_credential_command_token("gitlab", credential_command, name)
    {
        return Some((token, TokenSource::CredentialCommand));
    }

    // 4. gitlab_tokens.toml
    if let Some(token) = names.iter().find_map(|name| MISE_GITLAB_TOKENS.get(name)) {
        return Some((token.clone(), TokenSource::TokensFile));
    }

    // 5. glab CLI config.yml
    if settings.gitlab.glab_cli_tokens
        && let Some(token) = names.iter().find_map(|name| GLAB_HOSTS.get(name))
    {
        return Some((token.clone(), TokenSource::GlabCli));
    }

    // 6. git credential fill
    if settings.gitlab.use_git_credentials
        && let Some(token) = tokens::get_git_credential_token("gitlab", host, url)
    {
        return Some((token, TokenSource::GitCredential));
    }

    None
}

// ── gitlab_tokens.toml ─────────────────────────────────────────────

static MISE_GITLAB_TOKENS: Lazy<HashMap<String, String>> = Lazy::new(|| {
    tokens::read_tokens_toml("gitlab_tokens.toml", "gitlab_tokens.toml").unwrap_or_default()
});

// ── glab CLI config.yml ────────────────────────────────────────────

static GLAB_HOSTS: Lazy<HashMap<String, String>> =
    Lazy::new(|| read_glab_hosts().unwrap_or_default());

/// Resolve the path to glab's config.yml, following glab's own `ConfigDir()`:
/// 1. `$GLAB_CONFIG_DIR/config.yml`
/// 2. `$HOME/.config/glab-cli/config.yml` — glab's *legacy* location, which it still prefers when
///    the file is there. glab's `legacyConfigDir()` is `os.UserHomeDir()` + `.config/glab-cli` on
///    every platform, so it is deliberately derived from `HOME` and **not** from
///    `XDG_CONFIG_HOME`: those differ as soon as the user sets that variable.
/// 3. `xdg.ConfigHome/glab-cli/config.yml`, which on Windows is under `%LOCALAPPDATA%`: glab uses
///    the `adrg/xdg` package, and that maps `XDG_CONFIG_HOME` to `%LOCALAPPDATA%` there, not to
///    `%APPDATA%` the way `gh` does
fn glab_config_path() -> Option<PathBuf> {
    // Empty means unset, as in glab's `if glabDir != ""`; `var_os` rather than `var` so a
    // non-UTF-8 directory is honoured instead of silently skipped.
    if let Some(dir) = std::env::var_os("GLAB_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir).join("config.yml"));
    }

    let xdg_path = env::XDG_CONFIG_HOME.join("glab-cli/config.yml");
    let candidates: Vec<PathBuf> = [
        dirs::HOME.join(".config/glab-cli/config.yml"),
        xdg_path.clone(),
    ]
    .into_iter()
    .chain(glab_native_config_paths())
    .collect();
    // Nothing found: name the location glab itself would settle on, which is the last candidate
    // (its platform-native XDG config dir).
    let fallback = candidates.last().cloned().unwrap_or(xdg_path);
    Some(tokens::first_existing_file(candidates, fallback))
}

/// Platform-native locations glab may have written to, probed after the legacy/XDG one.
#[cfg(target_os = "macos")]
fn glab_native_config_paths() -> Vec<PathBuf> {
    vec![dirs::HOME.join("Library/Application Support/glab-cli/config.yml")]
}

#[cfg(windows)]
fn glab_native_config_paths() -> Vec<PathBuf> {
    vec![env::LOCAL_APPDATA.join("glab-cli/config.yml")]
}

#[cfg(all(not(target_os = "macos"), not(windows)))]
fn glab_native_config_paths() -> Vec<PathBuf> {
    Vec::new()
}

fn read_glab_hosts() -> Option<HashMap<String, String>> {
    let path = glab_config_path()?;
    let contents = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) => {
            trace!("glab config.yml not readable at {}: {e}", path.display());
            return None;
        }
    };
    let hosts = glab_usable_tokens(&contents);
    if hosts.is_none() {
        debug!("failed to parse glab config.yml at {}", path.display());
    }
    hosts
}

/// Parse glab's config into host tokens, warning about and dropping expired OAuth2 tokens.
fn glab_usable_tokens(contents: &str) -> Option<HashMap<String, String>> {
    let expired = warn_glab_expired_tokens(contents);
    let mut tokens = tokens::yaml_hosts_to_tokens(contents)?;
    // An expired OAuth2 token only earns a 401, so fall through to an
    // unauthenticated request rather than send it.
    // Only drop the host when the selected token is the expired one; a valid
    // token for the same host from another config section must survive.
    for (host, expired_token) in expired {
        if tokens.get(&host) == Some(&expired_token) {
            tokens.remove(&host);
        }
    }
    Some(tokens)
}

/// Warn if any glab OAuth2 tokens are expired.
///
/// glab stores `oauth2_expiry_date` alongside `oauth2_refresh_token`. Current glab
/// versions write RFC3339; older versions used RFC822. We only check RFC3339 since
/// that is the correct format going forward--old tokens will simply not trigger the
/// warning. mise cannot refresh OAuth2 tokens itself, so we warn the user to run a
/// glab command (e.g. `glab api user`) which will trigger a silent token refresh.
/// Returns the `(host, token)` pairs that expired so the caller can stop using them.
fn warn_glab_expired_tokens(contents: &str) -> Vec<(String, String)> {
    find_expired_glab_tokens(contents)
        .into_iter()
        .map(|(host, expiry_str, token)| {
            warn!(
                "glab OAuth2 token for {host} expired at {expiry_str}, ignoring it. Run a glab command (e.g. `glab api user`) to refresh it."
            );
            (host, token)
        })
        .collect()
}

/// Returns `(host, expiry_str, token)` for every glab host whose OAuth2 token is expired.
fn find_expired_glab_tokens(contents: &str) -> Vec<(String, String, String)> {
    let Ok(doc) = yaml::from_str::<Value>(contents) else {
        return vec![];
    };
    let Some(hosts) = doc.get("hosts").and_then(Value::as_mapping) else {
        return vec![];
    };

    let mut expired = vec![];
    let now = jiff::Timestamp::now();
    for (k, entry) in hosts {
        let Some(host) = k.as_str() else { continue };
        if entry.get("oauth2_refresh_token").is_none() {
            continue;
        }
        let Some(entry_map) = entry.as_mapping() else {
            continue;
        };
        let Some(token) = tokens::token_from_entry(entry_map) else {
            continue;
        };
        let Some(expiry_str) = entry.get("oauth2_expiry_date").and_then(Value::as_str) else {
            continue;
        };
        let Ok(expiry_date) = expiry_str.parse::<jiff::Timestamp>() else {
            continue;
        };
        if expiry_date < now {
            expired.push((host.to_string(), expiry_str.to_string(), token));
        }
    }
    expired
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_tokens_go_only_to_the_server_they_are_for() {
        let url = |url: &str| url::Url::parse(url).unwrap();
        let named = |server: &str| server_url(server).unwrap();
        for (env, server, expected) in [
            (None, "https://gitlab.com", true),
            (None, "http://gitlab.com", false),
            (None, "https://gitlab.com:443", true),
            (None, "https://gitlab.com:8443", false),
            (None, "https://git.example.com", false),
            (Some("git.example.com"), "https://git.example.com", true),
            (Some("git.example.com"), "https://gitlab.com", false),
            // Neither in the clear nor to another port of the host.
            (Some("git.example.com"), "http://git.example.com", false),
            (
                Some("git.example.com"),
                "https://git.example.com:8443",
                false,
            ),
            (
                Some("git.example.com:8443"),
                "https://git.example.com:8443",
                true,
            ),
            (Some("http://127.0.0.1:80"), "http://127.0.0.1", true),
        ] {
            let env = env.map(named);
            assert_eq!(
                tokens_are_for(env.as_ref(), &url(server)),
                expected,
                "{env:?} {server}"
            );
        }
        assert!(server_url("ssh://git.example.com").is_none());
        for (env, server, expected) in [
            (None, "https://git.example.com", false),
            (None, "http://git.example.com", true),
            (Some("git.example.com"), "http://git.example.com", true),
            (
                Some("http://git.example.com"),
                "http://git.example.com",
                false,
            ),
            (None, "http://127.0.0.1:8080", false),
            (None, "http://[::1]", false),
            (None, "http://localhost:3000", false),
        ] {
            let env = env.map(named);
            assert_eq!(
                sent_in_the_clear(env.as_ref(), &url(server)),
                expected,
                "{env:?} {server}"
            );
        }
    }

    #[test]
    fn cache_key_separates_names_kebab_case_collapses() {
        let key = cache_key(&[API_URL, "group/graphql-engine", "v2.40.0"]);
        assert_ne!(
            key,
            cache_key(&[API_URL, "group-graphql/engine", "v2.40.0"])
        );
        assert_ne!(key, cache_key(&[API_URL, "group/graphqlEngine", "v2.40.0"]));
        // the repo/tag boundary moved
        assert_ne!(
            cache_key(&[API_URL, "group/tool", "v1-0"]),
            cache_key(&[API_URL, "group/tool-v1", "0"])
        );
        assert_ne!(
            cache_key(&[API_URL, "group/a-b"]),
            cache_key(&[API_URL, "group-a/b"])
        );
        assert_eq!(
            key,
            cache_key(&[API_URL, "group/graphql-engine", "v2.40.0"])
        );
    }

    #[test]
    fn test_parse_gitlab_tokens() {
        let toml = r#"
[tokens."gitlab.com"]
token = "glpat_abc123"

[tokens."gitlab.mycompany.com"]
token = "glpat_def456"
"#;
        let result = tokens::parse_tokens_toml(toml).unwrap();
        assert_eq!(result.get("gitlab.com").unwrap(), "glpat_abc123");
        assert_eq!(result.get("gitlab.mycompany.com").unwrap(), "glpat_def456");
    }

    #[test]
    fn test_parse_gitlab_tokens_empty() {
        assert!(tokens::parse_tokens_toml("").is_none());
    }

    #[test]
    fn test_parse_gitlab_tokens_empty_tokens() {
        let toml = "[tokens]\n";
        let result = tokens::parse_tokens_toml(toml).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_parse_gitlab_tokens_missing_token_field() {
        let toml = r#"
[tokens."gitlab.com"]
something_else = "value"
"#;
        let result = tokens::parse_tokens_toml(toml).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_find_expired_glab_tokens_expired() {
        let yaml = r#"
hosts:
  gitlab.com:
    oauth_token: gloas-abc123
    oauth2_refresh_token: refresh_token
    oauth2_expiry_date: "2023-03-13T15:47:00Z"
"#;
        let expired = find_expired_glab_tokens(yaml);
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].0, "gitlab.com");
        assert_eq!(expired[0].1, "2023-03-13T15:47:00Z");
        assert_eq!(expired[0].2, "gloas-abc123");
    }

    #[test]
    fn test_glab_usable_tokens_keeps_valid_login_over_expired_host_token() {
        let yaml = r#"
hosts:
  gitlab.com:
    oauth_token: gloas-expired
    oauth2_refresh_token: refresh
    oauth2_expiry_date: "2023-03-13T15:47:00Z"
logins:
  - name: gitlab.com
    token: glpat-valid
"#;
        let tokens = glab_usable_tokens(yaml).unwrap();
        assert_eq!(tokens.get("gitlab.com").unwrap(), "glpat-valid");
    }

    #[test]
    fn test_find_expired_glab_tokens_not_expired() {
        let yaml = r#"
hosts:
  gitlab.com:
    oauth_token: gloas-abc123
    oauth2_refresh_token: refresh_token
    oauth2_expiry_date: "2050-01-01T00:00:00Z"
"#;
        let expired = find_expired_glab_tokens(yaml);
        assert!(expired.is_empty());
    }

    #[test]
    fn test_find_expired_glab_tokens_no_expiry_field() {
        // PATs have no expiry date--should not be flagged
        let yaml = r#"
hosts:
  gitlab.com:
    token: glpat-abc123
"#;
        let expired = find_expired_glab_tokens(yaml);
        assert!(expired.is_empty());
    }

    #[test]
    fn test_find_expired_glab_tokens_multiple_hosts() {
        let yaml = r#"
hosts:
  gitlab.com:
    oauth_token: gloas-abc123
    oauth2_refresh_token: refresh1
    oauth2_expiry_date: "2023-03-13T15:47:00Z"
  gitlab.mycompany.com:
    oauth_token: gloas-def456
    oauth2_refresh_token: refresh2
    oauth2_expiry_date: "2050-01-01T00:00:00Z"
"#;
        let expired = find_expired_glab_tokens(yaml);
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].0, "gitlab.com");
    }

    #[test]
    fn test_find_expired_glab_tokens_old_format_skipped() {
        // Old RFC822 format is not parsed--no false positives
        let yaml = r#"
hosts:
  gitlab.com:
    oauth_token: gloas-abc123
    oauth2_expiry_date: "13 Mar 23 15:47 GMT"
"#;
        let expired = find_expired_glab_tokens(yaml);
        assert!(expired.is_empty());
    }

    #[test]
    fn test_find_expired_glab_tokens_invalid_date() {
        let yaml = r#"
hosts:
  gitlab.com:
    oauth_token: gloas-abc123
    oauth2_expiry_date: "not-a-date"
"#;
        let expired = find_expired_glab_tokens(yaml);
        assert!(expired.is_empty());
    }

    #[test]
    fn test_find_expired_glab_tokens_no_refresh_token_skipped() {
        // No oauth2_refresh_token means reauthentication is needed, not a refresh—don't warn.
        let yaml = r#"
hosts:
  gitlab.com:
    oauth_token: gloas-abc123
    oauth2_expiry_date: "2023-03-13T15:47:00Z"
"#;
        let expired = find_expired_glab_tokens(yaml);
        assert!(expired.is_empty());
    }

    #[test]
    fn test_find_expired_glab_tokens_empty() {
        assert!(find_expired_glab_tokens("").is_empty());
        assert!(find_expired_glab_tokens("hosts: {}").is_empty());
    }

    const TEST_TOKEN: &str = "glpat_paginate_test";

    /// Seeds a token for `host` for the lifetime of the guard.
    struct TokensFileOverrideGuard;

    impl TokensFileOverrideGuard {
        fn set(host: &str) -> Self {
            let mut tokens = HashMap::new();
            tokens.insert(host.to_string(), TEST_TOKEN.to_string());
            *test_support::TOKENS_FILE_OVERRIDE.write().unwrap() = Some(tokens);
            Self
        }
    }

    impl Drop for TokensFileOverrideGuard {
        fn drop(&mut self) {
            *test_support::TOKENS_FILE_OVERRIDE.write().unwrap() = None;
        }
    }

    fn host_of(url: &str) -> String {
        url::Url::parse(url)
            .unwrap()
            .host_str()
            .unwrap()
            .to_string()
    }

    fn tag_json(name: &str) -> serde_json::Value {
        serde_json::json!({ "name": name })
    }

    fn release_json(tag: &str) -> serde_json::Value {
        serde_json::json!({
            "tag_name": tag,
            "description": null,
            "released_at": null,
            "assets": { "sources": [], "links": [] },
        })
    }

    #[test]
    fn published_at_is_the_later_of_created_at_and_released_at() {
        let published_at = |created_at: Option<&str>, released_at: Option<&str>| {
            let mut json = release_json("v1.0.0");
            json["created_at"] = created_at.into();
            json["released_at"] = released_at.into();
            let release: GitlabRelease = serde_json::from_value(json).unwrap();
            release.published_at().map(str::to_string)
        };
        let created = "2026-01-02T00:00:00.000Z";

        // A historical release: the publisher backdated `released_at`.
        assert_eq!(
            published_at(Some(created), Some("2020-01-01T00:00:00.000Z")).as_deref(),
            Some(created)
        );
        // An upcoming release.
        assert_eq!(
            published_at(Some(created), Some("2026-02-01T00:00:00.000Z")).as_deref(),
            Some("2026-02-01T00:00:00.000Z")
        );
        // Instants are compared, not strings: this is 2026-01-01T23:30Z.
        assert_eq!(
            published_at(Some(created), Some("2026-01-02T01:30:00.000+02:00")).as_deref(),
            Some(created)
        );
        assert_eq!(
            published_at(Some(created), Some("garbage")).as_deref(),
            Some(created)
        );
        assert_eq!(published_at(Some(created), None).as_deref(), Some(created));
        assert_eq!(published_at(None, Some(created)).as_deref(), Some(created));
        assert_eq!(published_at(None, None), None);
    }

    #[test]
    fn a_release_cached_without_created_at_still_reads() {
        let release: GitlabRelease = serde_json::from_value(release_json("v1.0.0")).unwrap();
        assert_eq!(release.created_at, None);
        assert_eq!(release.published_at(), None);
    }

    #[test]
    fn get_headers_takes_a_token_stored_for_the_port() {
        let sent = |api_url: &str, stored| {
            let _token = TokensFileOverrideGuard::set(stored);
            let headers = get_headers(api_url, api_url).unwrap();
            // Not one the environment has.
            let auth = headers.get(reqwest::header::AUTHORIZATION);
            auth.is_some_and(|auth| *auth == *format!("Bearer {TEST_TOKEN}"))
        };
        let https = "https://git.example.com:8443/api";
        assert!(sent(https, "git.example.com:8443"));
        assert!(sent(https, "git.example.com"));
        assert!(!sent(https, "git.example.com:9443"));
        assert!(!sent(
            "http://git.example.com:8443/api",
            "git.example.com:8443"
        ));
        assert!(sent("http://127.0.0.1:8080/api", "127.0.0.1:8080"));
    }

    #[test]
    fn test_get_headers_only_authenticates_api_origin() {
        let api_url = "https://gitlab.example.com/api/v4";
        let _token = TokensFileOverrideGuard::set("gitlab.example.com");

        let headers = get_headers(
            "https://gitlab.example.com/releases/download/tool.tar.gz",
            api_url,
        )
        .unwrap();
        assert_eq!(
            headers.get(reqwest::header::AUTHORIZATION).unwrap(),
            format!("Bearer {TEST_TOKEN}").as_str()
        );

        let headers = get_headers("https://downloads.example.com/tool.tar.gz", api_url).unwrap();
        assert!(!headers.contains_key(reqwest::header::AUTHORIZATION));

        let headers = get_headers("http://gitlab.example.com/api/v4/page2", api_url).unwrap();
        assert!(!headers.contains_key(reqwest::header::AUTHORIZATION));
    }

    // Regression: every paginated request must carry the Authorization header. Before the
    // fix, page 2 was sent page 1's *response* headers, so it went out unauthenticated and
    // hit the anonymous rate limit on private/rate-limited projects. github had the same
    // defect until #6318; gitlab never got that fix.
    #[tokio::test]
    async fn test_list_releases_sends_auth_on_every_page() {
        let mut server = mockito::Server::new_async().await;
        let base = server.url();
        let _token = TokensFileOverrideGuard::set(&host_of(&base));
        let auth = format!("Bearer {TEST_TOKEN}");

        // Regex rather than an exact path: the project is percent-encoded into the path
        // (`owner%2Frepo`) and how that is normalized before matching is not this test's
        // subject -- the Authorization header on page 2 is.
        let page1 = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"^/projects/.+/releases$".to_string()),
            )
            .match_query(mockito::Matcher::UrlEncoded(
                "per_page".into(),
                "100".into(),
            ))
            .match_header("authorization", auth.as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_header("link", format!("<{base}/page2>; rel=\"next\"").as_str())
            .with_body(serde_json::json!([release_json("v2.0.0")]).to_string())
            .expect(1)
            .create_async()
            .await;
        let page2 = server
            .mock("GET", "/page2")
            .match_header("authorization", auth.as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(serde_json::json!([release_json("v1.0.0")]).to_string())
            .expect(1)
            .create_async()
            .await;

        let releases = list_releases_(&base, "owner/repo", true).await.unwrap();
        page1.assert_async().await;
        page2.assert_async().await;
        assert_eq!(
            releases
                .iter()
                .map(|r| r.tag_name.as_str())
                .collect::<Vec<_>>(),
            ["v2.0.0", "v1.0.0"]
        );
    }

    // Monorepo-style tags contain a slash (`admin-cli/v1.2.3`); GitLab only resolves them when
    // the tag is percent-encoded in the path.
    #[tokio::test]
    async fn test_get_release_encodes_slash_in_tag() {
        let mut server = mockito::Server::new_async().await;
        let base = server.url();
        let _token = TokensFileOverrideGuard::set(&host_of(&base));

        let mock = server
            .mock(
                "GET",
                mockito::Matcher::Regex(
                    r"^/projects/.+/releases/admin-cli%2Fv1\.2\.3$".to_string(),
                ),
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(release_json("admin-cli/v1.2.3").to_string())
            .expect(1)
            .create_async()
            .await;

        let release = get_release_(&base, "owner/repo", "admin-cli/v1.2.3")
            .await
            .unwrap();
        mock.assert_async().await;
        assert_eq!(release.tag_name, "admin-cli/v1.2.3");
    }

    // The version and what is verified for it follow the release's tag, so an answer for
    // another tag is refused.
    #[tokio::test]
    async fn test_get_release_refuses_a_release_for_another_tag() {
        let mut server = mockito::Server::new_async().await;
        let base = server.url();
        let _token = TokensFileOverrideGuard::set(&host_of(&base));

        let mock = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"^/projects/.+/releases/v3\.27\.1$".to_string()),
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(release_json("v3.0.0").to_string())
            .expect(1)
            .create_async()
            .await;

        let err = get_release_(&base, "owner/repo", "v3.27.1")
            .await
            .unwrap_err();
        mock.assert_async().await;
        assert!(
            err.to_string().contains("refusing GitLab release v3.0.0"),
            "{err}"
        );
    }

    // A release kept in the cache under another tag, as one written before the tag was
    // checked can be, is refused like a fresh answer.
    #[tokio::test]
    async fn test_cached_release_for_another_tag_is_refused() {
        let server = mockito::Server::new_async().await;
        let base = server.url();
        let repo = "owner/cached-tag-mismatch";
        let key = cache_key(&[&strip_url_credentials_in_arg(&base), repo, "v3.27.1"]);
        {
            let cache_group = get_release_cache(&key).await;
            let cache = cache_group.get(&key).unwrap();
            cache
                .write(&serde_json::from_value(release_json("v3.0.0")).unwrap())
                .unwrap();
        }
        let err = get_release_for_url(&base, repo, "v3.27.1")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("refusing GitLab release v3.0.0"),
            "{err}"
        );
    }

    // Same regression for the tags loop -- see `test_list_releases_sends_auth_on_every_page`.
    #[tokio::test]
    async fn test_list_tags_sends_auth_on_every_page() {
        let mut server = mockito::Server::new_async().await;
        let base = server.url();
        let _token = TokensFileOverrideGuard::set(&host_of(&base));
        let auth = format!("Bearer {TEST_TOKEN}");

        let page1 = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"^/projects/.+/repository/tags$".to_string()),
            )
            .match_query(mockito::Matcher::UrlEncoded(
                "per_page".into(),
                "100".into(),
            ))
            .match_header("authorization", auth.as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_header("link", format!("<{base}/page2>; rel=\"next\"").as_str())
            .with_body(serde_json::json!([tag_json("v2.0.0")]).to_string())
            .expect(1)
            .create_async()
            .await;
        let page2 = server
            .mock("GET", "/page2")
            .match_header("authorization", auth.as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(serde_json::json!([tag_json("v1.0.0")]).to_string())
            .expect(1)
            .create_async()
            .await;

        let tags = list_tags_(&base, "owner/repo", true).await.unwrap();
        page1.assert_async().await;
        page2.assert_async().await;
        assert_eq!(tags, ["v2.0.0", "v1.0.0"]);
    }
}
