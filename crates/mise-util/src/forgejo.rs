use crate::cache::{CacheManager, CacheManagerBuilder};
use crate::redactions::strip_url_credentials_in_arg;
use crate::tokens;
use crate::{dirs, env};
use heck::ToKebabCase;
use jdx_err::Result;
use mise_settings::Settings;
use reqwest::IntoUrl;
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::LazyLock as Lazy;
use tokio::sync::RwLock;
use tokio::sync::RwLockReadGuard;
use xx::regex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgejoRelease {
    pub id: u64,
    pub tag_name: String,
    pub draft: bool,
    pub prerelease: bool,
    pub created_at: String,
    pub assets: Vec<ForgejoAsset>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgejoAsset {
    pub id: u64,
    pub name: String,
    // pub size: u64,
    pub uuid: String,
    pub browser_download_url: String,
}

type CacheGroup<T> = HashMap<String, CacheManager<T>>;

static RELEASES_CACHE: Lazy<RwLock<CacheGroup<Vec<ForgejoRelease>>>> = Lazy::new(Default::default);

static RELEASE_CACHE: Lazy<RwLock<CacheGroup<ForgejoRelease>>> = Lazy::new(Default::default);

async fn get_releases_cache(key: &str) -> RwLockReadGuard<'_, CacheGroup<Vec<ForgejoRelease>>> {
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

async fn get_release_cache<'a>(key: &str) -> RwLockReadGuard<'a, CacheGroup<ForgejoRelease>> {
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

/// Lists releases, including releases flagged `prerelease: true`. Drafts are
/// always filtered out. The cache stores this non-draft superset so callers can
/// apply the current `prerelease` option at read time without invalidating
/// cached release metadata.
///
/// `require_assets` mirrors the argument of the same name in
/// `github::list_releases_including_prereleases_from_url`, for the same reason
/// and with the same effect on the cache key.
pub async fn list_releases_including_prereleases_from_url(
    api_url: &str,
    repo: &str,
    require_assets: bool,
) -> Result<Vec<ForgejoRelease>> {
    let key = releases_cache_key(api_url, repo, require_assets);
    let cache = get_releases_cache(&key).await;
    let cache = cache.get(&key).unwrap();
    Ok(cache
        .get_or_try_init_async(async || list_releases_(api_url, repo, require_assets).await)
        .await?
        .to_vec())
}

/// See the constant of the same name in [`crate::github`]: bound the prerelease
/// fallback pagination so a repo full of nightly prereleases still surfaces a stable
/// release without unbounded API calls. (#10343)
const MAX_RELEASE_FALLBACK_PAGES: usize = 3;

/// Forgejo counterpart of `github::releases_cache_key`, and unambiguous for the
/// same reason: `require_assets` as a `-with-assets` suffix would let
/// `("owner/foo", true)` and `("owner/foo-with-assets", false)` share a
/// persisted cache entry.
fn releases_cache_key(api_url: &str, repo: &str, require_assets: bool) -> String {
    format!(
        "{}-{}",
        format!("{}-{repo}", strip_url_credentials_in_arg(api_url)).to_kebab_case(),
        crate::hash::hash_to_str(&(api_url, repo, require_assets))
    )
}

/// Forgejo counterpart of `github::has_stopping_stable_release`.
fn has_stopping_stable_release(releases: &[ForgejoRelease], require_assets: bool) -> bool {
    releases
        .iter()
        .any(|r| !r.prerelease && !r.draft && (!require_assets || !r.assets.is_empty()))
}

async fn list_releases_(
    api_url: &str,
    repo: &str,
    require_assets: bool,
) -> Result<Vec<ForgejoRelease>> {
    let url = format!("{api_url}/repos/{repo}/releases?limit=100");
    let headers = get_headers(&url, api_url)?;
    let (mut releases, mut headers) = crate::http::HTTP_FETCH
        .json_headers_with_headers::<Vec<ForgejoRelease>, _>(url, &headers)
        .await?;

    // Fetch additional pages when MISE_LIST_ALL_VERSIONS is set, or (bounded) while
    // every release seen so far is a prerelease/draft, mirroring src/github.rs. (#10343)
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
        headers = get_headers(&next, api_url)?;
        let (more, h) = crate::http::HTTP_FETCH
            .json_headers_with_headers::<Vec<ForgejoRelease>, _>(next, &headers)
            .await?;
        releases.extend(more);
        headers = h;
        pages_fetched += 1;
    }
    releases.retain(is_published_release);

    Ok(releases)
}

fn is_published_release(release: &ForgejoRelease) -> bool {
    !release.draft
}

/// Key of one release's persisted cache entry. Kebab-casing alone is lossy, so
/// the exact tuple is hashed in too: `owner/a-b` and `owner-a/b` (or a moved
/// repo/tag boundary) would otherwise answer for each other.
fn release_cache_key(api_url: &str, repo: &str, tag: &str) -> String {
    let api_url = strip_url_credentials_in_arg(api_url);
    let api_url = api_url.as_ref();
    format!(
        "{}-{}",
        format!("{api_url}-{repo}-{tag}").to_kebab_case(),
        crate::hash::hash_to_str(&(api_url, repo, tag))
    )
}

pub async fn get_release_for_url(api_url: &str, repo: &str, tag: &str) -> Result<ForgejoRelease> {
    let key = release_cache_key(api_url, repo, tag);
    let cache = get_release_cache(&key).await;
    let cache = cache.get(&key).unwrap();
    Ok(cache
        .get_or_try_init_async(async || get_release_(api_url, repo, tag).await)
        .await?
        .clone())
    .and_then(|release| ensure_release_tag(release, repo, tag))
}

fn release_url(api_url: &str, repo: &str, tag: &str) -> String {
    if tag == "latest" {
        format!("{api_url}/repos/{repo}/releases/latest")
    } else {
        // As one path segment, like the GitHub and GitLab lookups: the tag comes from the
        // requested version, and a `/`, `#` or `%2e%2e` in it would otherwise reach another
        // repository's release.
        format!(
            "{api_url}/repos/{repo}/releases/tags/{}",
            urlencoding::encode(tag)
        )
    }
}

/// The version installed and what is verified for it follow the release's
/// tag, so an answer for another tag is refused before anything caches it,
/// and again when it is read from the cache, which a release written before
/// this check may be in.
fn ensure_release_tag(release: ForgejoRelease, repo: &str, tag: &str) -> Result<ForgejoRelease> {
    if tag != "latest" && release.tag_name != tag {
        jdx_err::bail!(
            "refusing Forgejo release {}: the API was asked for {repo}@{tag}; \
             check the host `url_replacements` sends the Forgejo API to",
            release.tag_name
        );
    }
    Ok(release)
}

async fn get_release_(api_url: &str, repo: &str, tag: &str) -> Result<ForgejoRelease> {
    let url = release_url(api_url, repo, tag);
    let headers = get_headers(&url, api_url)?;
    let release: ForgejoRelease = crate::http::HTTP_FETCH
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
    dirs::CACHE.join("forgejo")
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

    if let Some((token, source)) =
        resolve_token_inner(url.host_str().unwrap_or("codeberg.org"), Some(&url))
    {
        headers.insert(
            reqwest::header::AUTHORIZATION,
            tokens::bearer_header("Forgejo", &token)?,
        );
        if let Some(server) = deprecated_destination(&source, &url) {
            tokens::warn_sent_in_the_clear(
                "forgejo-token-over-http",
                "Forgejo",
                &source,
                "FORGEJO_SERVER_URL",
                &server,
            );
        }
    }

    Ok(headers)
}

/// The server that gets a token from `source` with a request to `url` only until
/// that is removed: one where [`is_in_the_clear`]. Git's credential helpers are
/// asked for the scheme too, so what they answer is meant for plain http.
fn deprecated_destination(source: &TokenSource, url: &url::Url) -> Option<url::Url> {
    if *source == TokenSource::GitCredential {
        return None;
    }
    tokens::token_destination(url).filter(is_in_the_clear)
}

/// The source from which a Forgejo token was resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenSource {
    EnvVar(&'static str),
    TokensFile,
    FjCli,
    CredentialCommand,
    GitCredential,
}

impl fmt::Display for TokenSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenSource::EnvVar(name) => write!(f, "{name}"),
            TokenSource::TokensFile => write!(f, "forgejo_tokens.toml"),
            TokenSource::FjCli => write!(f, "fj CLI (keys.json)"),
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
    //! ambient `FORGEJO_TOKEN` / `MISE_FORGEJO_ENTERPRISE_TOKEN` cannot change the outcome.
    //! Mirrors the equivalent in [`crate::github`].

    use std::collections::HashMap;
    use std::sync::RwLock;

    /// Overrides the `forgejo_tokens.toml` source in [`super::resolve_token`], keyed by host.
    pub static TOKENS_FILE_OVERRIDE: RwLock<Option<HashMap<String, String>>> = RwLock::new(None);

    pub fn lookup_tokens_file_override(host: &str) -> Option<String> {
        let guard = TOKENS_FILE_OVERRIDE.read().ok()?;
        guard.as_ref()?.get(host).cloned()
    }
}

/// Resolve the Forgejo token for the given hostname.
///
/// Priority:
/// 1. `MISE_FORGEJO_ENTERPRISE_TOKEN` env var (non-codeberg.org only)
/// 2. `MISE_FORGEJO_TOKEN` / `FORGEJO_TOKEN` env vars
/// 3. `credential_command` (if set)
/// 4. `forgejo_tokens.toml` (per-host)
/// 5. fj CLI token (from `keys.json`)
/// 6. `git credential fill` (if enabled)
pub fn resolve_token(host: &str) -> Option<(String, TokenSource)> {
    resolve_token_inner(host, None)
}

/// The token to write to the Forgejo or Gitea server at `server` with. As
/// [`resolve_token`], except that the environment variables, which name no
/// host, count only for the server they are known to be for: the one
/// [`env_server`] names, or codeberg.org when it names none. No token goes to
/// a server where [`is_in_the_clear`].
pub fn resolve_token_to_write(server: &url::Url) -> Option<(String, TokenSource)> {
    let host = server.host_str()?;
    if is_in_the_clear(server) {
        return None;
    }
    let key = tokens::server_key(server)?;
    resolve_token_from(host, &[key], Some(server), env_tokens_are_for(server))
}

/// Whether anyone on the way to `server` could read a token: it has plain http,
/// is not on this computer, and the environment does not name it as such.
pub fn is_in_the_clear(server: &url::Url) -> bool {
    tokens::sent_in_the_clear(env_server().as_ref(), server)
}

/// Whether the token environment variables are for the server at `server`.
pub fn env_tokens_are_for(server: &url::Url) -> bool {
    misnamed_env_server().is_none()
        && tokens::env_tokens_are_for(env_server().as_ref(), "codeberg.org", server)
}

/// Whether this is a job of Forgejo or Gitea Actions.
pub fn in_actions() -> bool {
    ["FORGEJO_ACTIONS", "GITEA_ACTIONS"]
        .iter()
        .any(|name| std::env::var(name).is_ok_and(|value| value == "true"))
}

/// The server that runs this job of Forgejo or Gitea Actions.
pub fn actions_server() -> Option<url::Url> {
    if !in_actions() {
        return None;
    }
    // Forgejo has other names for these variables too, but Gitea and older
    // runners do not.
    tokens::server_url(&std::env::var("GITHUB_SERVER_URL").ok()?)
}

/// The Forgejo or Gitea server the environment names: `FORGEJO_SERVER_URL`,
/// which newer Forgejo runners set too, or the one that runs this job.
pub fn env_server() -> Option<url::Url> {
    env_server_name().and_then(|(_, server)| tokens::server_url(&server))
}

/// The variable that should name the server and does not, with its value. No
/// server may be assumed then, not even codeberg.org.
pub fn misnamed_env_server() -> Option<(&'static str, String)> {
    env_server_name().filter(|(_, server)| tokens::server_url(server).is_none())
}

/// The variable that names the server, and its value.
fn env_server_name() -> Option<(&'static str, String)> {
    let var = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    if let Some(server) = var("FORGEJO_SERVER_URL") {
        return Some(("FORGEJO_SERVER_URL", server));
    }
    if !in_actions() {
        return None;
    }
    Some(("GITHUB_SERVER_URL", var("GITHUB_SERVER_URL")?))
}

/// Whether `server` is known to be a Forgejo or Gitea server: the environment
/// names it, or mise or the fj CLI has a token for it. With `any_port`, another
/// port of its host is enough.
pub fn is_known_server(server: &url::Url, any_port: bool) -> bool {
    let is_it = |name: &String| tokens::names_server(name, server, any_port);
    env_server().is_some_and(|named| tokens::is_same_server(&named, server, any_port))
        || MISE_FORGEJO_TOKENS.keys().any(is_it)
        || (Settings::get().forgejo.fj_cli_tokens && FJ_HOSTS.keys().any(is_it))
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
    let forge = crate::untrusted_hosts::Forge::Forgejo;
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
    let is_codeberg = host == "codeberg.org";

    // 1. Enterprise token (non-codeberg.org only)
    if from_env
        && !is_codeberg
        && let Some(token) = env::scoped_var("MISE_FORGEJO_ENTERPRISE_TOKEN")
    {
        return Some((token, TokenSource::EnvVar("MISE_FORGEJO_ENTERPRISE_TOKEN")));
    }

    // 2. Standard env vars
    for var_name in &["MISE_FORGEJO_TOKEN", "FORGEJO_TOKEN"] {
        if from_env && let Some(tok) = env::scoped_var(var_name) {
            return Some((tok, TokenSource::EnvVar(var_name)));
        }
    }

    // 3. credential_command
    let credential_command = &settings.forgejo.credential_command;
    if !credential_command.is_empty()
        && let Some(name) = names.last()
        && let Some(token) =
            tokens::get_credential_command_token("forgejo", credential_command, name)
    {
        return Some((token, TokenSource::CredentialCommand));
    }

    // 4. forgejo_tokens.toml
    if let Some(token) = names.iter().find_map(|name| MISE_FORGEJO_TOKENS.get(name)) {
        return Some((token.clone(), TokenSource::TokensFile));
    }

    // 5. fj CLI keys.json
    if settings.forgejo.fj_cli_tokens
        && let Some(token) = names.iter().find_map(|name| FJ_HOSTS.get(name))
    {
        return Some((token.clone(), TokenSource::FjCli));
    }

    // 6. git credential fill
    if settings.forgejo.use_git_credentials
        && let Some(token) = tokens::get_git_credential_token("forgejo", host, url)
    {
        return Some((token, TokenSource::GitCredential));
    }

    None
}

// ── forgejo_tokens.toml ────────────────────────────────────────────

static MISE_FORGEJO_TOKENS: Lazy<HashMap<String, String>> = Lazy::new(|| {
    tokens::read_tokens_toml("forgejo_tokens.toml", "forgejo_tokens.toml").unwrap_or_default()
});

// ── fj CLI keys.json ──────────────────────────────────────────────

static FJ_HOSTS: Lazy<HashMap<String, String>> = Lazy::new(|| read_fj_hosts().unwrap_or_default());

fn fj_keys_path() -> Option<PathBuf> {
    // Linux/XDG: $XDG_DATA_HOME/forgejo-cli/keys.json
    let xdg_path = env::XDG_DATA_HOME.join("forgejo-cli/keys.json");
    let candidates = [xdg_path.clone()]
        .into_iter()
        .chain(fj_native_keys_paths())
        .collect();
    Some(tokens::first_existing_file(candidates, xdg_path))
}

#[cfg(target_os = "macos")]
fn fj_native_keys_paths() -> Vec<PathBuf> {
    fj_macos_keys_paths(&dirs::HOME).into()
}

#[cfg(not(target_os = "macos"))]
fn fj_native_keys_paths() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(any(target_os = "macos", test))]
fn fj_macos_keys_paths(home: &std::path::Path) -> [PathBuf; 2] {
    [
        home.join("Library/Application Support/forgejo-cli.forgejo-cli/keys.json"),
        home.join("Library/Application Support/Cyborus.forgejo-cli/keys.json"),
    ]
}

fn read_fj_hosts() -> Option<HashMap<String, String>> {
    let path = fj_keys_path()?;
    let contents = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) => {
            trace!("fj keys.json not readable at {}: {e}", path.display());
            return None;
        }
    };
    match parse_fj_keys(&contents) {
        Some(tokens) => Some(tokens),
        None => {
            debug!("failed to parse fj keys.json at {}", path.display());
            None
        }
    }
}

/// Parse `fj` CLI `keys.json` into a host→token map.
///
/// The file schema is:
/// ```json
/// {
///   "hosts": {
///     "codeberg.org": { "type": "Application", "name": "user", "token": "abc" },
///     "codeberg.org": { "type": "OAuth", "name": "user", "token": "abc", ... }
///   }
/// }
/// ```
fn parse_fj_keys(contents: &str) -> Option<HashMap<String, String>> {
    #[derive(serde::Deserialize)]
    struct FjKeys {
        hosts: Option<HashMap<String, FjLogin>>,
    }
    #[derive(serde::Deserialize)]
    struct FjLogin {
        token: Option<String>,
    }
    let keys: FjKeys = serde_json::from_str(contents).ok()?;
    let hosts = keys.hosts?;
    let map: HashMap<String, String> = hosts
        .into_iter()
        .filter_map(|(host, login)| login.token.map(|t| (host, t)))
        .collect();
    if map.is_empty() { None } else { Some(map) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_url_keeps_the_tag_in_one_segment() {
        let api = "https://codeberg.org/api/v1";
        assert_eq!(
            release_url(api, "acme/tool", "v1.2.3"),
            "https://codeberg.org/api/v1/repos/acme/tool/releases/tags/v1.2.3"
        );
        assert_eq!(
            release_url(api, "acme/tool", "latest"),
            "https://codeberg.org/api/v1/repos/acme/tool/releases/latest"
        );
        let url = release_url(
            api,
            "acme/tool",
            "1/%2e%2e/%2e%2e/%2e%2e/%2e%2e/%2e%2e/attacker/evil/releases/tags/v1.0.0",
        );
        let parsed = url::Url::parse(&url).unwrap();
        assert!(
            parsed
                .path()
                .starts_with("/api/v1/repos/acme/tool/releases/tags/"),
            "{parsed}"
        );
        assert_eq!(parsed.path_segments().unwrap().count(), 8, "{parsed}");
    }

    fn release(tag_name: &str, draft: bool, prerelease: bool) -> ForgejoRelease {
        ForgejoRelease {
            id: 1,
            tag_name: tag_name.to_string(),
            draft,
            prerelease,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            assets: vec![],
        }
    }

    #[test]
    fn release_cache_key_separates_names_kebab_case_collapses() {
        let api = "https://codeberg.org/api/v1";
        let key = release_cache_key(api, "hasura/graphql-engine", "v2.40.0");
        assert_ne!(
            key,
            release_cache_key(api, "hasura-graphql/engine", "v2.40.0")
        );
        assert_ne!(
            key,
            release_cache_key(api, "hasura/graphqlEngine", "v2.40.0")
        );
        // the repo/tag boundary moved
        assert_ne!(
            release_cache_key(api, "owner/tool", "v1-0"),
            release_cache_key(api, "owner/tool-v1", "0")
        );
        assert_eq!(
            key,
            release_cache_key(api, "hasura/graphql-engine", "v2.40.0")
        );
    }

    #[test]
    fn releases_cache_key_separates_the_suffix_collision() {
        let api = "https://codeberg.org/api/v1";

        // The pair a `-with-assets` suffix would collapse onto one persisted
        // entry, serving one repository the other's releases.
        assert_ne!(
            releases_cache_key(api, "owner/foo", true),
            releases_cache_key(api, "owner/foo-with-assets", false)
        );
        assert_ne!(
            releases_cache_key(api, "owner/foo", true),
            releases_cache_key(api, "owner/foo", false)
        );
        assert_eq!(
            releases_cache_key(api, "owner/foo", true),
            releases_cache_key(api, "owner/foo", true)
        );
    }

    #[test]
    fn test_is_published_release_keeps_prereleases() {
        assert!(is_published_release(&release("1.0.0", false, false)));
        assert!(is_published_release(&release("1.1.0-rc1", false, true)));
        assert!(!is_published_release(&release("1.2.0", true, false)));
        assert!(!is_published_release(&release("1.2.0-rc1", true, true)));
    }

    #[test]
    fn test_parse_forgejo_tokens() {
        let toml = r#"
[tokens."codeberg.org"]
token = "abc123"

[tokens."forgejo.mycompany.com"]
token = "def456"
"#;
        let result = tokens::parse_tokens_toml(toml).unwrap();
        assert_eq!(result.get("codeberg.org").unwrap(), "abc123");
        assert_eq!(result.get("forgejo.mycompany.com").unwrap(), "def456");
    }

    #[test]
    fn test_parse_forgejo_tokens_empty() {
        assert!(tokens::parse_tokens_toml("").is_none());
    }

    #[test]
    fn test_parse_forgejo_tokens_empty_tokens() {
        let toml = "[tokens]\n";
        let result = tokens::parse_tokens_toml(toml).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_parse_forgejo_tokens_missing_token_field() {
        let toml = r#"
[tokens."codeberg.org"]
something_else = "value"
"#;
        let result = tokens::parse_tokens_toml(toml).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_fj_macos_keys_paths_prefers_current_path() {
        let paths = fj_macos_keys_paths(std::path::Path::new("/Users/test"));
        assert_eq!(
            paths,
            [
                PathBuf::from(
                    "/Users/test/Library/Application Support/forgejo-cli.forgejo-cli/keys.json"
                ),
                PathBuf::from(
                    "/Users/test/Library/Application Support/Cyborus.forgejo-cli/keys.json"
                ),
            ]
        );
    }

    const TEST_TOKEN: &str = "forgejo_paginate_test";

    /// Seeds a token for `host` for the lifetime of the guard.
    struct TokensFileOverrideGuard;

    impl TokensFileOverrideGuard {
        fn set(host: &str) -> Self {
            let mut tokens = std::collections::HashMap::new();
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
    fn a_token_in_the_clear_is_deprecated() {
        let deprecated = |source, url: &str| {
            let url = url::Url::parse(url).unwrap();
            deprecated_destination(&source, &url).map(|to| to.to_string())
        };
        let http = "http://git.example.com:3000/api";
        for source in [
            TokenSource::EnvVar("FORGEJO_TOKEN"),
            TokenSource::TokensFile,
            TokenSource::CredentialCommand,
        ] {
            assert_eq!(deprecated(source, http).as_deref(), Some(http));
        }
        // It was asked for this very origin.
        assert_eq!(deprecated(TokenSource::GitCredential, http), None);
        for url in [
            "https://git.example.com/api",
            "http://localhost:3000/api",
            "http://127.0.0.1:3000/api",
            "http://[::1]:3000/api",
        ] {
            assert_eq!(deprecated(TokenSource::TokensFile, url), None, "{url}");
        }
    }

    #[test]
    fn get_headers_still_sends_a_token_in_the_clear() {
        let _token = TokensFileOverrideGuard::set("git.example.com");
        let url = "http://git.example.com:3000/api";
        let headers = get_headers(url, url).unwrap();
        assert_eq!(
            headers.get(reqwest::header::AUTHORIZATION).unwrap(),
            format!("Bearer {TEST_TOKEN}").as_str()
        );
    }

    #[test]
    fn test_get_headers_only_authenticates_api_origin() {
        let api_url = "https://forgejo.example.com/api/v1";
        let _token = TokensFileOverrideGuard::set("forgejo.example.com");

        let headers = get_headers(
            "https://forgejo.example.com/releases/download/tool.tar.gz",
            api_url,
        )
        .unwrap();
        assert_eq!(
            headers.get(reqwest::header::AUTHORIZATION).unwrap(),
            format!("Bearer {TEST_TOKEN}").as_str()
        );

        let headers = get_headers("https://downloads.example.com/tool.tar.gz", api_url).unwrap();
        assert!(!headers.contains_key(reqwest::header::AUTHORIZATION));

        let headers = get_headers("http://forgejo.example.com/api/v1/page2", api_url).unwrap();
        assert!(!headers.contains_key(reqwest::header::AUTHORIZATION));
    }

    // #10343: a first page made up entirely of prereleases must not yield "no
    // versions found" -- the fallback (bounded) follows the Link header to a later
    // page that has a stable release. Forgejo paginates with limit=100.
    #[tokio::test]
    async fn test_list_releases_paginates_past_all_prerelease_first_page() {
        let mut server = mockito::Server::new_async().await;
        let base = server.url();
        let repo = "owner/all-prerelease-first-page";

        let page1 = vec![
            release("v2.0.0-alpha.2", false, true),
            release("v2.0.0-alpha.1", false, true),
        ];
        let page2 = vec![release("v1.0.0", false, false)];

        let page1_mock = server
            .mock("GET", format!("/repos/{repo}/releases").as_str())
            .match_query(mockito::Matcher::UrlEncoded("limit".into(), "100".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_header("link", format!("<{base}/page2>; rel=\"next\"").as_str())
            .with_body(serde_json::to_string(&page1).unwrap())
            .expect(1)
            .create_async()
            .await;
        let page2_mock = server
            .mock("GET", "/page2")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(serde_json::to_string(&page2).unwrap())
            .expect(1)
            .create_async()
            .await;

        let releases = list_releases_(&base, repo, false).await.unwrap();
        page1_mock.assert_async().await;
        page2_mock.assert_async().await;
        assert!(
            releases
                .iter()
                .any(|r| r.tag_name == "v1.0.0" && !r.prerelease)
        );
    }
    // #10343: once a stable release is seen the fallback stops (no extra requests).
    #[tokio::test]
    async fn test_list_releases_stops_when_first_page_has_stable() {
        let mut server = mockito::Server::new_async().await;
        let base = server.url();
        let repo = "owner/stable-on-first-page";

        let page1 = vec![
            release("v1.1.0-alpha.1", false, true),
            release("v1.0.0", false, false),
        ];

        let page1_mock = server
            .mock("GET", format!("/repos/{repo}/releases").as_str())
            .match_query(mockito::Matcher::UrlEncoded("limit".into(), "100".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_header("link", format!("<{base}/page2>; rel=\"next\"").as_str())
            .with_body(serde_json::to_string(&page1).unwrap())
            .expect(1)
            .create_async()
            .await;
        // A stable release is already present, so page 2 must NOT be fetched.
        let page2_mock = server
            .mock("GET", "/page2")
            .with_status(200)
            .with_body("[]")
            .expect(0)
            .create_async()
            .await;

        let releases = list_releases_(&base, repo, false).await.unwrap();
        page1_mock.assert_async().await;
        page2_mock.assert_async().await;
        assert!(releases.iter().any(|r| r.tag_name == "v1.0.0"));
    }
    // The version and what is verified for it follow the release's tag, so an answer for
    // another tag is refused.
    #[tokio::test]
    async fn test_get_release_refuses_a_release_for_another_tag() {
        let mut server = mockito::Server::new_async().await;
        let base = server.url();
        let repo = "owner/tag-mismatch";
        let mock = server
            .mock(
                "GET",
                format!("/repos/{repo}/releases/tags/v3.27.1").as_str(),
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(serde_json::to_string(&release("v3.0.0", false, false)).unwrap())
            .expect(1)
            .create_async()
            .await;

        let err = get_release_(&base, repo, "v3.27.1").await.unwrap_err();
        mock.assert_async().await;
        assert!(
            err.to_string().contains("refusing Forgejo release v3.0.0"),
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
        let key = release_cache_key(&base, repo, "v3.27.1");
        {
            let cache_group = get_release_cache(&key).await;
            let cache = cache_group.get(&key).unwrap();
            cache.write(&release("v3.0.0", false, false)).unwrap();
        }
        let err = get_release_for_url(&base, repo, "v3.27.1")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("refusing Forgejo release v3.0.0"),
            "{err}"
        );
    }
    // #10343: the prerelease fallback is bounded to MAX_RELEASE_FALLBACK_PAGES pages.
    #[tokio::test]
    async fn test_list_releases_fallback_pagination_is_bounded() {
        let mut server = mockito::Server::new_async().await;
        let base = server.url();
        let repo = "owner/all-prerelease-many-pages";

        let body = || serde_json::to_string(&vec![release("v9.0.0-alpha", false, true)]).unwrap();

        // Three all-prerelease pages, each linking to the next.
        let p1 = server
            .mock("GET", format!("/repos/{repo}/releases").as_str())
            .match_query(mockito::Matcher::UrlEncoded("limit".into(), "100".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_header("link", format!("<{base}/p2>; rel=\"next\"").as_str())
            .with_body(body())
            .expect(1)
            .create_async()
            .await;
        let p2 = server
            .mock("GET", "/p2")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_header("link", format!("<{base}/p3>; rel=\"next\"").as_str())
            .with_body(body())
            .expect(1)
            .create_async()
            .await;
        let p3 = server
            .mock("GET", "/p3")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_header("link", format!("<{base}/p4>; rel=\"next\"").as_str())
            .with_body(body())
            .expect(1)
            .create_async()
            .await;
        // The 4th page must never be requested (capped at MAX_RELEASE_FALLBACK_PAGES).
        let p4 = server
            .mock("GET", "/p4")
            .with_status(200)
            .with_body("[]")
            .expect(0)
            .create_async()
            .await;

        let releases = list_releases_(&base, repo, false).await.unwrap();
        p1.assert_async().await;
        p2.assert_async().await;
        p3.assert_async().await;
        p4.assert_async().await;
        assert_eq!(releases.len(), 3);
    }
    // Regression: every paginated request must carry the Authorization header. This loop is
    // already correct; the test exists because nothing pinned it -- gitlab had the same loop
    // without the auth re-derivation and nobody noticed for a year.
    #[tokio::test]
    async fn test_list_releases_sends_auth_on_every_page() {
        let mut server = mockito::Server::new_async().await;
        let base = server.url();
        let repo = "owner/auth-on-every-page";
        let host = url::Url::parse(&base)
            .unwrap()
            .host_str()
            .unwrap()
            .to_string();
        let _token = TokensFileOverrideGuard::set(&host);
        let auth = format!("Bearer {TEST_TOKEN}");

        let page1 = server
            .mock("GET", format!("/repos/{repo}/releases").as_str())
            .match_query(mockito::Matcher::UrlEncoded("limit".into(), "100".into()))
            .match_header("authorization", auth.as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_header("link", format!("<{base}/page2>; rel=\"next\"").as_str())
            .with_body(
                serde_json::to_string(&vec![release("v2.0.0-alpha.1", false, true)]).unwrap(),
            )
            .expect(1)
            .create_async()
            .await;
        let page2 = server
            .mock("GET", "/page2")
            .match_header("authorization", auth.as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(serde_json::to_string(&vec![release("v1.0.0", false, false)]).unwrap())
            .expect(1)
            .create_async()
            .await;

        let releases = list_releases_(&base, repo, false).await.unwrap();
        page1.assert_async().await;
        page2.assert_async().await;
        assert_eq!(releases.len(), 2);
    }
}
