use crate::env;
use crate::env_diff::EnvMap;
use eyre::{Result, bail, eyre};
use mise_settings::Settings;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

const GRANT_DEVICE_CODE: &str = "urn:ietf:params:oauth:grant-type:device_code";
const DEFAULT_TOKEN_SECS: i64 = 8 * 60 * 60;
const REUSE_BUFFER_SECS: i64 = 300;
const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(2);
const ENCLAVE_NAME: &str = "the Secure Enclave helper";
const STORE_TIMEOUT: Duration = Duration::from_secs(60);
/// Most decoded bytes an OAuth endpoint's JSON reply may hold. Real replies are
/// a few hundred bytes.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

static REFRESH_TOKEN_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Clone)]
pub struct TokenRequest {
    pub host: String,
    /// Whether the device-code authorization flow may be triggered when no
    /// reusable cached or refreshed token is available. When false, an
    /// uncached host bails instead of prompting the user.
    pub allow_device_flow: bool,
    /// Mint a fresh token even when the cached one is still time-valid: try
    /// the refresh-token grant first, then fall back to the device flow (if
    /// allowed). GitHub App user tokens are scoped to the installations that
    /// existed when they were minted, so a cached token silently misses
    /// permissions granted afterwards (e.g. the app was installed on a repo
    /// after authorizing) until it expires hours later.
    pub force_refresh: bool,
    /// Report refresh failures when credentials are needed, rather than merely exported.
    pub warn_on_refresh_failure: bool,
}

impl Default for TokenRequest {
    fn default() -> Self {
        Self {
            host: "github.com".to_string(),
            allow_device_flow: false,
            force_refresh: false,
            warn_on_refresh_failure: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct DeviceCodeResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    #[serde(default = "default_poll_interval")]
    interval: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    expires_in: Option<i64>,
    refresh_token: Option<String>,
    refresh_token_expires_in: Option<i64>,
    error: Option<String>,
    error_description: Option<String>,
}

#[derive(Debug, thiserror::Error)]
#[error(
    "GitHub OAuth refresh was rejected ({code}): {description}. Reauthorization is required; run `mise token github --oauth --refresh`"
)]
struct RefreshRejected {
    code: String,
    description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedToken {
    access_token: String,
    expires_at: jiff::Timestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_expires_at: Option<jiff::Timestamp>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TokenCache {
    #[serde(default)]
    tokens: HashMap<String, CachedToken>,
}

#[doc(hidden)]
pub static TEST_CACHE_PATH: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

pub fn resolve_token(host: &str) -> Option<String> {
    let settings = Settings::get();
    if settings.github.oauth_client_id.trim().is_empty()
        || !host_matches_settings(host, &settings.github.oauth_api_url)
    {
        return None;
    }

    token(TokenRequest {
        host: host.to_string(),
        allow_device_flow: false,
        force_refresh: false,
        ..Default::default()
    })
    .ok()
}

pub fn cached_access_token_for_host(host: &str) -> Option<String> {
    let settings = Settings::get();
    let client_id = settings.github.oauth_client_id.trim();
    if client_id.is_empty() || !host_matches_settings(host, &settings.github.oauth_api_url) {
        return None;
    }
    let canonical_host =
        api_host(&settings.github.oauth_api_url).unwrap_or_else(|| host.to_string());
    let cache_key = cache_key(
        &canonical_host,
        client_id,
        settings.github.oauth_scopes.trim(),
    );
    read_cache()
        .ok()?
        .tokens
        .get(&cache_key)
        .map(|cached| cached.access_token.clone())
}

/// Set next to the token [`inject_token_env`] exports, so a later mise in that
/// environment can tell its own export from a token the user set. The value is
/// one binding per exported token, separated by commas:
/// `<sha256 of the token>:<variable name>:<API host the token was issued for>`.
///
/// The variables mise reads a GitHub token from apply to every host, and the
/// OAuth token belongs to one. Without the marker a mise started from an
/// activated shell, `mise exec` or a task would send the token it exported
/// itself to every other GitHub host it talks to.
///
/// The digest ties a binding to one value: once the variable holds anything
/// else (the user set their own token, a refresh has not reached this shell
/// yet), the binding no longer describes it and changes nothing.
///
/// There is usually one binding. A second one appears when an export mise does
/// not track is already in the environment under another name: `eval "$(mise
/// env)"` leaves a token and its marker in the shell, and after
/// `github.oauth_export_env` changes, the next export must not take the marker
/// away from that token.
pub const EXPORT_MARKER_ENV: &str = "__MISE_GITHUB_OAUTH_EXPORT";

const BINDING_SEPARATOR: &str = ",";

/// The marker for `token` exported under `var_name`, keeping the bindings of
/// `earlier` (the markers already in the environment) for other variables.
fn export_marker(earlier: Option<&str>, var_name: &str, api_host: &str, token: &str) -> String {
    let mut marker: Vec<String> = vec![];
    for (digest, name, api_host) in earlier.into_iter().flat_map(bindings) {
        let binding = format!("{digest}:{name}:{api_host}");
        if !env::env_key_eq(name, var_name) && !marker.contains(&binding) {
            marker.push(binding);
        }
    }
    marker.push(format!("{}:{var_name}:{api_host}", token_digest(token)));
    marker.join(BINDING_SEPARATOR)
}

/// Whether `name` names the marker variable, by the platform's rules: on
/// Windows in any case.
pub fn is_export_marker(name: &str) -> bool {
    env::env_key_eq(name, EXPORT_MARKER_ENV)
}

type SameName = fn(&str, &str) -> bool;

/// The marker `env` holds. The keys of a built environment keep the spelling a
/// config gave them, and on Windows names that differ by case are one
/// variable, so there the marker can be under another spelling, or under two;
/// the bindings of all of them count.
fn marker_in(env: &EnvMap) -> Option<String> {
    marker_in_by(env, env::env_key_eq)
}

fn marker_in_by(env: &EnvMap, same_name: SameName) -> Option<String> {
    let markers: Vec<&str> = env
        .iter()
        .filter(|(name, _)| same_name(name, EXPORT_MARKER_ENV))
        .map(|(_, marker)| marker.as_str())
        .collect();
    (!markers.is_empty()).then(|| markers.join(BINDING_SEPARATOR))
}

/// Stores the marker of `env` under its one name. Another spelling left beside
/// it would be a second assignment to the same variable on Windows, and
/// whichever came last would be the marker.
fn set_marker(env: &mut EnvMap, marker: String) {
    set_marker_by(env, marker, env::env_key_eq);
}

fn set_marker_by(env: &mut EnvMap, marker: String, same_name: SameName) {
    env.retain(|name, _| !same_name(name, EXPORT_MARKER_ENV));
    env.insert(EXPORT_MARKER_ENV.to_string(), marker);
}

/// The bindings an export into `env` has to carry over: those of a marker
/// already in `env`, and those of the environment `env` is built for.
fn inherited_markers(env: &EnvMap) -> Option<String> {
    let own = marker_in(env);
    let markers: Vec<String> = own
        .iter()
        .flat_map(|marker| bindings(marker))
        .map(|(digest, name, api_host)| format!("{digest}:{name}:{api_host}"))
        .chain(inherited_bindings(env))
        .collect();
    (!markers.is_empty()).then(|| markers.join(BINDING_SEPARATOR))
}

/// The bindings of the environment `env` is built for that still hold once
/// `env` is applied to it.
///
/// That environment is mise's own (a shell that evaluates `mise env` or runs
/// `mise hook-env`, the parent of a `mise exec` child) and what it was before
/// an activated shell's mise changed it. The marker mise builds replaces the
/// one there, while the tokens under other names stay set, so their bindings
/// are carried over. A binding is carried only while it is in use:
///
/// - it describes the value its variable holds there. One that was left
///   behind, after its variable was unset or set to something else, is not
///   carried, so a marker does not grow with every export;
/// - `env` does not set that variable to another value, which would replace
///   the token the binding is about.
fn inherited_bindings(env: &EnvMap) -> Vec<String> {
    let process_var: fn(&str) -> Option<String> = |name| env::var(name).ok();
    let environments = [
        (super::pristine_env_var as fn(&str) -> Option<String>),
        process_var,
    ];
    let mut carried: Vec<String> = vec![];
    for var in environments {
        let Some(marker) = var(EXPORT_MARKER_ENV) else {
            continue;
        };
        for (digest, name, api_host) in bindings(&marker) {
            let in_use = var(name).is_some_and(|value| token_digest(&value) == digest);
            let replaced = env
                .iter()
                .any(|(key, value)| env::env_key_eq(key, name) && token_digest(value) != digest);
            let binding = format!("{digest}:{name}:{api_host}");
            if in_use && !replaced && !carried.contains(&binding) {
                carried.push(binding);
            }
        }
    }
    carried
}

fn token_digest(token: &str) -> String {
    crate::hash::hash_sha256_to_str(token.trim())
}

/// The well-formed bindings of `marker`: digest, variable name and API host.
fn bindings(marker: &str) -> impl Iterator<Item = (&str, &str, &str)> {
    marker.split(BINDING_SEPARATOR).filter_map(|binding| {
        let mut parts = binding.splitn(3, ':');
        let (digest, name, api_host) = (parts.next()?, parts.next()?, parts.next()?);
        (!digest.is_empty() && !name.is_empty() && !api_host.is_empty())
            .then_some((digest, name, api_host))
    })
}

/// The API host named by `marker`, when it describes `value` held in `var_name`.
fn marker_api_host<'a>(marker: &'a str, var_name: &str, value: &str) -> Option<&'a str> {
    let value_digest = token_digest(value);
    bindings(marker)
        .find(|(digest, name, _)| env::env_key_eq(name, var_name) && *digest == value_digest)
        .map(|(_, _, api_host)| api_host)
}

/// Whether `marker` describes `value` held in `var_name`, that is, whether the
/// value is an OAuth token mise exported together with that marker.
pub fn marker_describes(marker: &str, var_name: &str, value: &str) -> bool {
    marker_api_host(marker, var_name, value).is_some()
}

/// The API host an environment variable's token is bound to, when `value` is the
/// OAuth token mise itself exported under `var_name` (see [`EXPORT_MARKER_ENV`]).
/// `None` for any other value: that is a token the user set, for every host.
pub fn exported_token_api_host(var_name: &str, value: &str) -> Option<String> {
    let marker = env::var(EXPORT_MARKER_ENV).ok()?;
    marker_api_host(&marker, var_name, value).map(str::to_string)
}

/// The part of `marker` that binds a variable of `kept`: the marker for an
/// environment, or a printed one, that was reduced to those variables. `None`
/// when it binds none of them.
///
/// Whatever keeps an exported token and drops the rest has to keep this with
/// it: a mise that finds the token without its binding takes it for one the
/// user set, for every host.
pub fn marker_for_kept<'a>(
    marker: &str,
    kept: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<String> {
    let kept: Vec<(&str, &str)> = kept.into_iter().collect();
    let mut needed: Vec<String> = vec![];
    for (digest, name, api_host) in bindings(marker) {
        let binding = format!("{digest}:{name}:{api_host}");
        let binds_a_kept_token = kept
            .iter()
            .any(|(kept_name, value)| marker_describes(&binding, kept_name, value));
        if binds_a_kept_token && !needed.contains(&binding) {
            needed.push(binding);
        }
    }
    (!needed.is_empty()).then(|| needed.join(BINDING_SEPARATOR))
}

/// Keeps the marker with the tokens in an environment that was filtered down to
/// `kept` (a sandbox's `deny_env`). `env` is what was filtered. A token `kept`
/// took from mise's own environment is described by the marker there, so the
/// bindings of both markers that describe a kept token are kept.
pub fn keep_export_marker(
    env: &std::collections::BTreeMap<String, String>,
    kept: &mut std::collections::BTreeMap<String, String>,
) {
    let markers = [marker_in(env), env::var(EXPORT_MARKER_ENV).ok()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(BINDING_SEPARATOR);
    let marker = marker_for_kept(
        &markers,
        kept.iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    );
    if let Some(marker) = marker {
        set_marker(kept, marker);
    }
}

/// If OAuth is configured and a cached or refreshable token is available,
/// inject it into the env map under the configured variable name, together
/// with the [`EXPORT_MARKER_ENV`] that keeps it bound to its host. Never
/// triggers the device-code flow, so this is safe to call from shell hook
/// paths like `mise hook-env`, `mise env`, and `mise exec`.
pub fn inject_token_env(env: &mut EnvMap) {
    carry_inherited_bindings(env);
    let settings = Settings::get();
    let var_name = settings.github.oauth_export_env.trim();
    if var_name.is_empty() || settings.github.oauth_client_id.trim().is_empty() {
        return;
    }
    let Some(host) = api_host(&settings.github.oauth_api_url) else {
        return;
    };
    if env.contains_key(var_name) {
        return;
    }
    if let Ok(token) = token(TokenRequest {
        host: host.clone(),
        warn_on_refresh_failure: false,
        ..Default::default()
    }) {
        // This marker replaces the ones the environment already has.
        let earlier = inherited_markers(env);
        insert_export(env, earlier.as_deref(), var_name, &host, &token);
    }
}

/// Completes a marker that `env`, an environment mise built, already holds (a
/// `_.source` script or an env file loaded it) with the bindings of the
/// environment it is built for: see [`inherited_bindings`].
///
/// The bindings of the loaded marker are all kept. It can bind a variable
/// that `env` does not set, and then the token already in that variable keeps
/// its own binding beside the loaded one.
///
/// [`inject_token_env`] does this before it exports. Call it for an environment
/// that does not go through there.
pub fn carry_inherited_bindings(env: &mut EnvMap) {
    if marker_in(env).is_some()
        && let Some(marker) = inherited_markers(env)
    {
        // A binding the loaded marker and the shell both have is kept once.
        let mut merged: Vec<&str> = vec![];
        for binding in marker.split(BINDING_SEPARATOR) {
            if !merged.contains(&binding) {
                merged.push(binding);
            }
        }
        set_marker(env, merged.join(BINDING_SEPARATOR));
    }
}

fn insert_export(
    env: &mut EnvMap,
    earlier_marker: Option<&str>,
    var_name: &str,
    api_host: &str,
    token: &str,
) {
    set_marker(
        env,
        export_marker(earlier_marker, var_name, api_host, token),
    );
    env.insert(var_name.to_string(), token.to_string());
}

pub fn token(req: TokenRequest) -> Result<String> {
    block_on(token_async(req))
}

pub async fn refresh_cached_token_for_host(
    host: &str,
    stale_access_token: &str,
) -> Result<Option<String>> {
    let settings = Settings::get();
    if settings.github.oauth_client_id.trim().is_empty()
        || !host_matches_settings(host, &settings.github.oauth_api_url)
    {
        return Ok(None);
    }

    let client_id = settings.github.oauth_client_id.trim();
    let scopes = settings.github.oauth_scopes.trim();
    let canonical_host =
        api_host(&settings.github.oauth_api_url).unwrap_or_else(|| host.to_string());
    let cache_key = cache_key(&canonical_host, client_id, scopes);
    refresh_cached_token(&cache_key, Some(stale_access_token)).await
}

async fn refresh_cached_token(
    cache_key: &str,
    stale_access_token: Option<&str>,
) -> Result<Option<String>> {
    let _lock = REFRESH_TOKEN_LOCK.lock().await;
    let path = cache_path();
    // GitHub refresh tokens are single-use. Serialize the read-refresh-write
    // transaction across mise processes, then re-read after acquiring the
    // lock so a waiter observes any token minted by the previous holder.
    let (cache_lock, mut cache) = lock_and_read_cache(path).await?;
    let Some(mut cached) = cache.tokens.get(cache_key).cloned() else {
        return Ok(None);
    };
    let invalidate_on_none = if let Some(stale_access_token) = stale_access_token {
        if cached.access_token != stale_access_token {
            return Ok(Some(cached.access_token));
        }
        true
    } else if reusable(&cached) {
        return Ok(Some(cached.access_token));
    } else {
        false
    };

    if cached.refresh_token.is_none() && store().is_some() {
        // The refresh token lives in the external store. Read it only now that
        // a refresh is needed, and if it cannot be read stop here: refreshing
        // without it would look like "no refresh token" and invalidate a token
        // we merely could not unlock.
        cached.refresh_token = tokio::task::spawn_blocking({
            let key = cache_key.to_string();
            move || store_read().map(|mut tokens| tokens.remove(&key))
        })
        .await??;
    }

    let refreshed = match refresh_token(&cached).await {
        Ok(refreshed) => refreshed,
        Err(err) => {
            if invalidate_on_none && err.downcast_ref::<RefreshRejected>().is_some() {
                invalidate_cached_token(cache_key, cached, &mut cache);
                if let Err(cache_err) = write_cache_locked_async(cache_lock, cache).await {
                    warn!("failed to invalidate GitHub OAuth token cache: {cache_err:#}");
                }
            }
            return Err(err);
        }
    };
    let Some(refreshed) = refreshed else {
        if invalidate_on_none {
            invalidate_cached_token(cache_key, cached, &mut cache);
            if let Err(err) = write_cache_locked_async(cache_lock, cache).await {
                warn!("failed to invalidate GitHub OAuth token cache: {err:#}");
            }
        }
        return Ok(None);
    };
    let access_token = refreshed.access_token.clone();
    cache.tokens.insert(cache_key.to_string(), refreshed);
    if let Err(err) = write_cache_locked_async(cache_lock, cache).await {
        warn!("failed to cache refreshed GitHub OAuth token: {err:#}");
    }
    Ok(Some(access_token))
}

async fn token_async(req: TokenRequest) -> Result<String> {
    let settings = Settings::get();
    let client_id = settings.github.oauth_client_id.trim();
    let scopes = settings.github.oauth_scopes.trim();
    if client_id.is_empty() {
        bail!("GitHub OAuth is not configured. Set github.oauth_client_id first.");
    }
    if !host_matches_settings(&req.host, &settings.github.oauth_api_url) {
        bail!(
            "GitHub OAuth is configured for {}, not {}",
            api_host(&settings.github.oauth_api_url).unwrap_or_else(|| "unknown host".to_string()),
            req.host
        );
    }

    let canonical_host =
        api_host(&settings.github.oauth_api_url).unwrap_or_else(|| req.host.clone());
    let cache_key = cache_key(&canonical_host, client_id, scopes);
    let cache = read_cache_async().await?;
    if !req.force_refresh
        && let Some(cached) = cache.tokens.get(&cache_key)
        && reusable(cached)
    {
        return Ok(cached.access_token.clone());
    }
    if let Some(cached) = cache.tokens.get(&cache_key).cloned() {
        // Passing the cached token as "stale" forces the refresh-token grant
        // even though the token is still time-valid.
        let stale_access_token = req.force_refresh.then_some(cached.access_token.as_str());
        match refresh_cached_token(&cache_key, stale_access_token).await {
            Ok(Some(token)) => return Ok(token),
            Ok(None) => {}
            Err(err) => {
                if req.warn_on_refresh_failure {
                    log_refresh_error(&err);
                } else {
                    debug!("failed to refresh GitHub OAuth token for environment export: {err:#}");
                }
            }
        }
        if !req.force_refresh && cached.expires_at > jiff::Timestamp::now() {
            return Ok(cached.access_token);
        }
    }
    if !req.allow_device_flow {
        bail!("GitHub OAuth token is not cached. Run `mise token github --oauth` to authorize.");
    }

    let device = create_device_code().await?;
    print_device_instructions(&device);
    let token = poll_access_token(&device).await?;
    let cached = token_response_to_cache(token)?;
    let access_token = cached.access_token.clone();
    if let Err(err) = cache_token(cache_key, cached).await {
        warn!("failed to cache GitHub OAuth token: {err:#}");
    }
    Ok(access_token)
}

/// Send a request to an OAuth endpoint and parse its JSON reply. A refresh runs
/// from `mise hook-env` with the token cache locked, so the whole exchange is
/// bounded by `http_timeout` (the client's own read timeout restarts whenever a
/// byte arrives) and the decoded body is limited before it is parsed.
async fn send_json<T: serde::de::DeserializeOwned>(req: reqwest::RequestBuilder) -> Result<T> {
    let resp = req
        .timeout(crate::network::http_timeout(&Settings::get()))
        .send()
        .await?
        .error_for_status()?;
    Ok(
        crate::http::buffer_body_with_limit(resp, MAX_RESPONSE_BYTES)
            .await?
            .json()
            .await?,
    )
}

async fn create_device_code() -> Result<DeviceCodeResponse> {
    let settings = Settings::get();
    let url = format!(
        "{}/device/code",
        settings.github.oauth_auth_url.trim_end_matches('/')
    );
    let client_id = settings.github.oauth_client_id.trim();
    let scopes = settings.github.oauth_scopes.trim();
    let mut form = vec![("client_id", client_id)];
    if !scopes.is_empty() {
        form.push(("scope", scopes));
    }
    send_json(
        crate::http::HTTP
            .reqwest()?
            .post(url)
            .header("Accept", "application/json")
            .form(&form),
    )
    .await
}

async fn poll_access_token(device: &DeviceCodeResponse) -> Result<TokenResponse> {
    let settings = Settings::get();
    let deadline =
        jiff::Timestamp::now() + jiff::SignedDuration::from_secs(device.expires_in as i64);
    let mut interval = device.interval.max(1);
    let url = format!(
        "{}/oauth/access_token",
        settings.github.oauth_auth_url.trim_end_matches('/')
    );
    let client_id = settings.github.oauth_client_id.trim();
    let client = crate::http::HTTP.reqwest()?;

    loop {
        if jiff::Timestamp::now() >= deadline {
            bail!("GitHub device authorization expired");
        }
        tokio::time::sleep(Duration::from_secs(interval)).await;

        let request = client
            .post(&url)
            .header("Accept", "application/json")
            .form(&[
                ("client_id", client_id),
                ("device_code", device.device_code.as_str()),
                ("grant_type", GRANT_DEVICE_CODE),
            ]);
        let response = match send_json::<TokenResponse>(request).await {
            Ok(body) => body,
            Err(err) => {
                debug!("transient error polling GitHub OAuth token: {err:#}");
                continue;
            }
        };

        match response.error.as_deref() {
            None => return Ok(response),
            Some("authorization_pending") => continue,
            Some("slow_down") => {
                interval += 5;
                continue;
            }
            Some("expired_token") => bail!("GitHub device authorization expired"),
            Some("access_denied") => bail!("GitHub device authorization was denied"),
            Some(error) => {
                let details = response
                    .error_description
                    .unwrap_or_else(|| error.to_string());
                bail!("{details}");
            }
        }
    }
}

async fn refresh_token(cached: &CachedToken) -> Result<Option<CachedToken>> {
    let Some(refresh_token) = cached.refresh_token.as_deref() else {
        return Ok(None);
    };
    if cached
        .refresh_expires_at
        .is_some_and(|exp| exp <= jiff::Timestamp::now())
    {
        return Ok(None);
    }

    let settings = Settings::get();
    let url = format!(
        "{}/oauth/access_token",
        settings.github.oauth_auth_url.trim_end_matches('/')
    );
    let response: TokenResponse = send_json(
        crate::http::HTTP
            .reqwest()?
            .post(url)
            .header("Accept", "application/json")
            .form(&[
                ("client_id", settings.github.oauth_client_id.trim()),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
            ]),
    )
    .await?;

    if let Some(code) = response.error.as_deref() {
        let description = response
            .error_description
            .clone()
            .unwrap_or_else(|| code.to_string());
        return Err(RefreshRejected {
            code: code.to_string(),
            description,
        }
        .into());
    }
    let mut refreshed = token_response_to_cache(response)?;
    if refreshed.refresh_token.is_none() {
        refreshed.refresh_token = cached.refresh_token.clone();
        refreshed.refresh_expires_at = cached.refresh_expires_at;
    }
    Ok(Some(refreshed))
}

fn token_response_to_cache(response: TokenResponse) -> Result<CachedToken> {
    let access_token = response
        .access_token
        .ok_or_else(|| eyre!("GitHub token response did not include access_token"))?;
    let now = jiff::Timestamp::now();
    Ok(CachedToken {
        access_token,
        expires_at: now
            + jiff::SignedDuration::from_secs(response.expires_in.unwrap_or(DEFAULT_TOKEN_SECS)),
        refresh_token: response.refresh_token,
        refresh_expires_at: response
            .refresh_token_expires_in
            .map(|secs| now + jiff::SignedDuration::from_secs(secs)),
    })
}

fn print_device_instructions(device: &DeviceCodeResponse) {
    eprintln!(
        "Open {} and enter code {} to authorize GitHub access.",
        device.verification_uri, device.user_code
    );
    if should_copy_code() {
        match copy_to_clipboard(&device.user_code) {
            Ok(()) => eprintln!("Copied the code to your clipboard."),
            Err(e) => debug!("could not copy the device code to the clipboard: {e}"),
        }
    }
    if Settings::get().github.oauth_open_browser {
        match browser_url(&device.verification_uri) {
            Some(url) => {
                let _ = open_browser(&url);
            }
            None => debug!("not opening a browser: the verification URI is not an https URL"),
        }
    }
}

/// An explicit `oauth_copy_code` wins; when unset, ask if a person can answer.
fn should_copy_code() -> bool {
    use std::io::IsTerminal;

    if let Some(copy) = Settings::get().github.oauth_copy_code {
        return copy;
    }
    // --yes, MISE_YES and CI mean nobody is there to answer, and copying to the
    // clipboard is a side effect we should not assume consent for.
    if Settings::get().yes
        || crate::env::prompts_disabled()
        || !(console::user_attended_stderr() && std::io::stdin().is_terminal())
    {
        return false;
    }
    demand::Confirm::new("Copy the code to your clipboard?")
        .affirmative("Yes")
        .negative("No")
        .run()
        .unwrap_or(false)
}

/// Pipe `text` to the first clipboard tool that works on this platform.
fn copy_to_clipboard(text: &str) -> std::io::Result<()> {
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(windows) {
        &[("clip.exe", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
            ("clip.exe", &[]),
        ]
    };
    let mut last = std::io::Error::new(std::io::ErrorKind::NotFound, "no clipboard tool found");
    let mut timed_out = false;
    for (cmd, args) in candidates {
        // A hung tool means the display is likely stale for the other display
        // tools too, so skip them. clip.exe (WSL) does not use the display, so
        // it still gets a bounded try; at most two timeouts are spent in total.
        if timed_out && *cmd != "clip.exe" {
            continue;
        }
        match pipe_to(cmd, args, text) {
            Ok(()) => return Ok(()),
            Err(e) => {
                timed_out |= e.kind() == std::io::ErrorKind::TimedOut;
                last = e;
            }
        }
    }
    Err(last)
}

fn pipe_to(cmd: &str, args: &[&str], text: &str) -> std::io::Result<()> {
    let mut child = std::process::Command::new(cmd)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let result = feed_and_wait(&mut child, cmd, text);
    if result.is_err() {
        // Every failure path (write error, try_wait error, timeout) must not
        // leave the tool running or unreaped.
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn feed_and_wait(child: &mut std::process::Child, cmd: &str, text: &str) -> std::io::Result<()> {
    child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("no stdin"))?
        .write_all(text.as_bytes())?;
    // A hung clipboard tool (stale DISPLAY, broken WSLg) must not hold up the
    // device flow until the code expires, so bound the wait.
    let deadline = std::time::Instant::now() + CLIPBOARD_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(std::io::Error::other(format!("{cmd} failed")))
            };
        }
        if std::time::Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{cmd} timed out"),
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The device flow's `verification_uri` as a page the system opener may be
/// given. The value is whatever the OAuth server answered, and the opener also
/// opens local files and other URL schemes and reads a leading `-` as an
/// option, so only an https URL gets through, in its normalized form.
fn browser_url(verification_uri: &str) -> Option<url::Url> {
    url::Url::parse(verification_uri)
        .ok()
        .filter(|url| url.scheme() == "https")
}

fn open_browser(url: &url::Url) -> std::io::Result<()> {
    let url = url.as_str();
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(url).status()?;
    }
    #[cfg(target_os = "windows")]
    {
        // Not `cmd /C start`: cmd runs what follows an `&` in the URL and
        // expands `%VAR%` in it.
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .status()?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open").arg(url).status()?;
    }
    Ok(())
}

fn reusable(token: &CachedToken) -> bool {
    token.expires_at - jiff::SignedDuration::from_secs(REUSE_BUFFER_SECS) > jiff::Timestamp::now()
}

fn cache_key(host: &str, client_id: &str, scopes: &str) -> String {
    let hash = blake3::hash(format!("{host}|{client_id}|{scopes}").as_bytes());
    hash.to_hex()[..16].to_string()
}

fn cache_path() -> PathBuf {
    if crate::testing::in_tests()
        && let Some(path) = TEST_CACHE_PATH.read().unwrap().clone()
    {
        return path;
    }
    env::MISE_STATE_DIR.join("github-oauth-tokens.toml")
}

fn read_cache() -> Result<TokenCache> {
    let path = cache_path();
    match std::fs::read_to_string(&path) {
        Ok(content) => match toml::from_str(&content) {
            Ok(cache) => Ok(cache),
            Err(_) => {
                warn!(
                    "failed to parse GitHub OAuth token cache at {}; ignoring it",
                    path.display()
                );
                Ok(TokenCache::default())
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(TokenCache::default()),
        Err(err) => Err(eyre!(
            "failed to read GitHub OAuth token cache at {}: {err}",
            path.display()
        )),
    }
}

async fn read_cache_async() -> Result<TokenCache> {
    tokio::task::spawn_blocking(read_cache).await?
}

fn write_cache(cache: &TokenCache) -> Result<()> {
    let protected = protect_refresh_tokens(cache);
    let cache = protected.as_ref().unwrap_or(cache);
    let path = cache_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let content = toml::to_string_pretty(cache)?;
    let parent = path
        .parent()
        .ok_or_else(|| eyre!("GitHub OAuth cache path has no parent"))?;
    let mut tmp = tempfile::NamedTempFile::with_prefix_in(".github-oauth-tokens.", parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    tmp.write_all(content.as_bytes())?;
    tmp.as_file_mut().sync_all()?;
    persist_cache_tmp(tmp, &path)?;
    Ok(())
}

/// Where the refresh tokens live when they are kept out of the cache file.
enum Store {
    /// User-supplied `oauth_cache_get` / `oauth_cache_set` commands.
    Commands { get: String, set: String },
    /// A file sealed by the macOS Secure Enclave helper; unsealing needs Touch ID.
    Enclave { helper: PathBuf },
}

type EnclaveHelper = fn() -> Result<PathBuf>;

/// The refresh tokens as last unsealed or sealed by this process, with the sealed
/// bytes they match. A refresh reads the store to refresh and again to merge the
/// rotated token, and each unseal is a Touch ID prompt, so the second read must
/// not unseal again. The copy is used only while the sealed file still holds
/// those exact bytes, so a token rotated by another mise process is never
/// replaced with a stale one.
static ENCLAVE_TOKENS: std::sync::Mutex<Option<(String, HashMap<String, String>)>> =
    std::sync::Mutex::new(None);

static ENCLAVE_HELPER: std::sync::OnceLock<EnclaveHelper> = std::sync::OnceLock::new();

/// Register how to find the Secure Enclave helper. The helper is embedded in the
/// mise binary, so mise supplies it. Without one, `oauth_cache_secure_enclave`
/// warns and the refresh token stays in the cache file.
pub fn set_enclave_helper(f: EnclaveHelper) {
    let _ = ENCLAVE_HELPER.set(f);
}

/// The configured store, if any. Setting only one command is a mistake that
/// would silently leave the refresh token in the file.
fn store() -> Option<Store> {
    let settings = Settings::get();
    let get = settings.github.oauth_cache_get.trim();
    let set = settings.github.oauth_cache_set.trim();
    if settings.github.oauth_cache_secure_enclave {
        if !get.is_empty() || !set.is_empty() {
            warn_once!(
                "github.oauth_cache_secure_enclave overrides github.oauth_cache_get and \
                 github.oauth_cache_set"
            );
        }
        let helper = ENCLAVE_HELPER
            .get()
            .ok_or_else(|| eyre!("the Secure Enclave is only available on macOS"))
            .and_then(|f| f());
        match helper {
            Ok(helper) => return Some(Store::Enclave { helper }),
            Err(err) => {
                warn_once!(
                    "github.oauth_cache_secure_enclave is unavailable ({err:#}); \
                     keeping the GitHub OAuth refresh token in the cache file"
                );
                return None;
            }
        }
    }
    match (get.is_empty(), set.is_empty()) {
        (false, false) => Some(Store::Commands {
            get: get.to_string(),
            set: set.to_string(),
        }),
        (true, true) => None,
        _ => {
            warn_once!(
                "github.oauth_cache_get and github.oauth_cache_set must both be set; \
                 keeping the GitHub OAuth refresh token in the cache file"
            );
            None
        }
    }
}

fn sealed_path() -> PathBuf {
    let mut name = cache_path()
        .file_stem()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(".sealed");
    cache_path().with_file_name(name)
}

fn store_command(cmd: &str) -> Result<std::process::Command> {
    // The store holds every host's refresh tokens in one value, so the command
    // must not see a host to pick an entry by.
    let mut command = crate::tokens::credential_command_process("github", cmd, "")
        .ok_or_else(|| eyre!("the default inline shell is empty"))?;
    command.env_remove("MISE_CREDENTIAL_HOST");
    Ok(command)
}

/// Run a store command to completion and return its raw stdout. The command runs
/// while mise holds the cache lock, so it is stopped and reaped when it fails
/// or takes longer than `STORE_TIMEOUT`.
fn run_store_command(name: &str, cmd: &str, input: Option<&str>) -> Result<Vec<u8>> {
    run_store_process(name, store_command(cmd)?, input)
}

fn run_store_process(
    name: &str,
    mut command: std::process::Command,
    input: Option<&str>,
) -> Result<Vec<u8>> {
    use std::io::Read;
    use std::process::Stdio;

    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| eyre!("failed to run {name}: {err}"))?;
    // The readers are joined only on success. After a kill, a grandchild of the
    // shell can still hold the pipes open, so joining on the failure paths could
    // hang the call the timeout is there to bound. The threads end when the
    // pipes close and own nothing but their buffers.
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let out = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let err = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });
    if let Some(input) = input {
        let mut stdin = child.stdin.take().expect("stdin is piped");
        if let Err(e) = stdin.write_all(input.as_bytes()) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("failed to write to {name}: {e}");
        }
        // Close stdin so a command that reads until EOF can finish.
        drop(stdin);
    }
    let deadline = std::time::Instant::now() + STORE_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{name} did not finish within {}s", STORE_TIMEOUT.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    if !status.success() {
        bail!(
            "{name} failed ({status}): {}",
            String::from_utf8_lossy(&stderr).trim()
        );
    }
    Ok(stdout)
}

/// Read the refresh tokens (cache key to token) from the external store.
fn store_read() -> Result<HashMap<String, String>> {
    let mut sealed_input = None;
    let (stdout, name) = match store() {
        None => return Ok(HashMap::new()),
        Some(Store::Commands { get, .. }) => (
            run_store_command("github.oauth_cache_get", &get, None)?,
            "github.oauth_cache_get",
        ),
        Some(Store::Enclave { helper }) => {
            let sealed = match std::fs::read_to_string(sealed_path()) {
                Ok(sealed) => sealed,
                // A missing file is an error, like a failing `oauth_cache_get`:
                // callers treat it as an empty store only while every refresh
                // token is still in the cache file, so tokens that were moved
                // out are never replaced by a store that lost them.
                Err(err) => bail!("failed to read {}: {err}", sealed_path().display()),
            };
            if let Some((bytes, tokens)) = &*ENCLAVE_TOKENS.lock().unwrap()
                && *bytes == sealed
            {
                return Ok(tokens.clone());
            }
            let mut command = std::process::Command::new(helper);
            command.arg("unseal");
            let out = run_store_process(ENCLAVE_NAME, command, Some(&sealed))?;
            sealed_input = Some(sealed);
            (out, ENCLAVE_NAME)
        }
    };
    let sealed = sealed_input;
    let stdout = String::from_utf8(stdout).map_err(|_| eyre!("{name} did not print UTF-8"))?;
    let tokens: HashMap<String, String> = if stdout.trim().is_empty() {
        HashMap::new()
    } else {
        toml::from_str(&stdout)
            .map_err(|_| eyre!("{name} did not print what the refresh token store was given"))?
    };
    if let Some(sealed) = sealed {
        *ENCLAVE_TOKENS.lock().unwrap() = Some((sealed, tokens.clone()));
    }
    Ok(tokens)
}

/// Hand the refresh tokens to the external store on its stdin.
fn store_write(tokens: &HashMap<String, String>) -> Result<()> {
    let Some(store) = store() else {
        return Ok(());
    };
    let ordered: std::collections::BTreeMap<_, _> = tokens.iter().collect();
    let value = toml::to_string(&ordered)?;
    match store {
        Store::Commands { set, .. } => {
            run_store_command("github.oauth_cache_set", &set, Some(&value))?;
        }
        Store::Enclave { helper } => {
            let mut command = std::process::Command::new(helper);
            command.arg("seal");
            let sealed = run_store_process(ENCLAVE_NAME, command, Some(&value))?;
            write_private_file(&sealed_path(), &sealed)?;
            *ENCLAVE_TOKENS.lock().unwrap() = Some((
                String::from_utf8_lossy(&sealed).into_owned(),
                tokens.clone(),
            ));
        }
    }
    Ok(())
}

/// Write `content` to `path` through a temp file, readable only by the user.
fn write_private_file(path: &Path, content: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| eyre!("{} has no parent", path.display()))?;
    std::fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::with_prefix_in(".github-oauth-sealed.", parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    tmp.write_all(content)?;
    tmp.as_file_mut().sync_all()?;
    persist_cache_tmp(tmp, path)?;
    Ok(())
}

/// When an external store is configured, move the refresh tokens in `cache`
/// into it and return a copy without them for the file. Returns `None` to write
/// `cache` unchanged: no store, nothing to protect, or the store failed.
///
/// A failure keeps the refresh token in the file: GitHub has already rotated
/// it, so dropping it would end the session.
fn protect_refresh_tokens(cache: &TokenCache) -> Option<TokenCache> {
    store()?;
    if cache.tokens.values().all(|t| t.refresh_token.is_none()) {
        return None;
    }
    // A store with nothing in it yet usually makes the read command fail
    // (`pass show` on a missing entry), which is only safe to treat as empty
    // while every refresh token is still in the file. If some were moved out
    // earlier, an unreadable store may hold them, and replacing it would lose
    // them.
    let nothing_stored_yet = cache.tokens.values().all(|t| t.refresh_token.is_some());
    let mut tokens = match store_read() {
        Ok(tokens) => tokens,
        Err(err) if nothing_stored_yet => {
            debug!("treating the GitHub OAuth refresh token store as empty: {err:#}");
            HashMap::new()
        }
        Err(err) => {
            warn!(
                "could not read the GitHub OAuth refresh token store; \
                 keeping the new refresh token in the cache file: {err:#}"
            );
            return None;
        }
    };
    for (key, cached) in &cache.tokens {
        if let Some(refresh) = &cached.refresh_token {
            tokens.insert(key.clone(), refresh.clone());
        }
    }
    let result = store_write(&tokens);
    if let Err(err) = result {
        warn!(
            "could not store the GitHub OAuth refresh token externally; \
             keeping it in the cache file: {err:#}"
        );
        return None;
    }
    let mut stripped = cache.clone();
    for cached in stripped.tokens.values_mut() {
        cached.refresh_token = None;
    }
    Some(stripped)
}

async fn cache_token(cache_key: String, cached: CachedToken) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        let path = cache_path();
        let _cache_lock = lock_cache(&path)?;
        let mut cache = read_cache()?;
        cache.tokens.insert(cache_key, cached);
        write_cache(&cache)
    })
    .await?
}

fn invalidate_cached_token(cache_key: &str, mut cached: CachedToken, cache: &mut TokenCache) {
    cached.expires_at = jiff::Timestamp::now();
    cache.tokens.insert(cache_key.to_string(), cached);
}

async fn lock_and_read_cache(path: PathBuf) -> Result<(fslock::LockFile, TokenCache)> {
    tokio::task::spawn_blocking(move || {
        let cache_lock = lock_cache(&path)?;
        let cache = read_cache()?;
        Ok((cache_lock, cache))
    })
    .await?
}

async fn write_cache_locked_async(cache_lock: fslock::LockFile, cache: TokenCache) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        let _cache_lock = cache_lock;
        write_cache(&cache)
    })
    .await?
}

fn lock_cache(path: &Path) -> Result<fslock::LockFile> {
    crate::lock_file::LockFile::new(path)
        .with_callback(|_| debug!("waiting for GitHub OAuth token cache lock"))
        .lock()
}

pub fn log_refresh_error(err: &eyre::Report) {
    if err.downcast_ref::<RefreshRejected>().is_some() {
        warn_once!("{err}");
    } else {
        debug!("failed to refresh GitHub OAuth token: {err:#}");
    }
}

fn persist_cache_tmp(mut tmp: tempfile::NamedTempFile, target: &Path) -> Result<()> {
    const RETRIES: u32 = 20;

    for attempt in 0..=RETRIES {
        match tmp.persist(target) {
            Ok(_) => return Ok(()),
            Err(err) if should_retry_cache_persist(&err.error) && attempt < RETRIES => {
                tmp = err.file;
                std::thread::sleep(Duration::from_millis(5 * u64::from(attempt + 1)));
            }
            Err(err) => return Err(err.error.into()),
        }
    }

    unreachable!("OAuth cache persist retry loop should always return");
}

#[cfg(windows)]
fn should_retry_cache_persist(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied
}

#[cfg(not(windows))]
fn should_retry_cache_persist(_err: &std::io::Error) -> bool {
    false
}

fn host_matches_settings(host: &str, oauth_api_url: &str) -> bool {
    let Some(api_host) = api_host(oauth_api_url) else {
        return false;
    };
    host_matches_api_host(host, &api_host)
}

/// Whether `host` is the instance whose API is served from `api_host`: that host
/// itself, or the host its `api.` subdomain belongs to.
pub fn host_matches_api_host(host: &str, api_host: &str) -> bool {
    host == api_host || format!("api.{host}") == api_host
}

fn api_host(oauth_api_url: &str) -> Option<String> {
    url::Url::parse(oauth_api_url)
        .ok()?
        .host_str()
        .map(|h| h.to_string())
}

fn default_poll_interval() -> u64 {
    5
}

fn block_on<F>(future: F) -> F::Output
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to build tokio runtime")
                .block_on(future)
        })
        .join()
        .expect("tokio runtime thread panicked")
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to build tokio runtime")
            .block_on(future)
    }
}

#[doc(hidden)]
pub mod test_support {
    use super::*;

    pub fn cache_key(host: &str, client_id: &str, scopes: &str) -> String {
        super::cache_key(host, client_id, scopes)
    }

    pub fn set_cache_path(path: PathBuf) {
        *TEST_CACHE_PATH.write().unwrap() = Some(path);
    }

    pub fn clear_cache_path() {
        *TEST_CACHE_PATH.write().unwrap() = None;
    }

    /// What [`inject_token_env`] adds for `token`, issued for `api_host` and
    /// exported under `var_name`, to an environment that holds `env`: an export
    /// already there under another name keeps its binding.
    pub fn insert_export(env: &mut EnvMap, var_name: &str, api_host: &str, token: &str) {
        let earlier = super::marker_in(env);
        super::insert_export(env, earlier.as_deref(), var_name, api_host, token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Caches written before mise moved to jiff hold chrono's RFC 3339 times,
    /// with or without a fraction; they still read, and read back the same.
    #[test]
    fn reads_cached_token_times_written_by_older_mise() {
        let cache: TokenCache = toml::from_str(
            r#"
[tokens.example]
access_token = "token"
expires_at = "2099-01-01T00:00:00.123456789Z"
refresh_token = "refresh"
refresh_expires_at = "2099-06-01T00:00:00Z"
"#,
        )
        .unwrap();
        let token = &cache.tokens["example"];
        assert_eq!(
            token.expires_at,
            "2099-01-01T00:00:00.123456789Z"
                .parse::<jiff::Timestamp>()
                .unwrap()
        );
        assert_eq!(
            token.refresh_expires_at,
            Some("2099-06-01T00:00:00Z".parse().unwrap())
        );
        let again: TokenCache = toml::from_str(&toml::to_string(&cache).unwrap()).unwrap();
        assert_eq!(again.tokens["example"].expires_at, token.expires_at);
        assert_eq!(
            again.tokens["example"].refresh_expires_at,
            token.refresh_expires_at
        );
    }

    struct OAuthEnvGuard {
        _settings_lock: std::sync::MutexGuard<'static, ()>,
        _lock: std::sync::MutexGuard<'static, ()>,
        vars: Vec<(&'static str, Option<String>)>,
    }

    impl OAuthEnvGuard {
        fn new(auth_url: String, cache_path: PathBuf) -> Self {
            // The settings are reloaded below, so hold still any test that overrides them.
            let settings_lock =
                crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
            let lock = crate::testing::lock_ignoring_poison(&crate::github::TEST_ENV_LOCK);
            let vars = vec![
                (
                    "MISE_GITHUB_OAUTH_CLIENT_ID",
                    std::env::var("MISE_GITHUB_OAUTH_CLIENT_ID").ok(),
                ),
                (
                    "MISE_GITHUB_OAUTH_AUTH_URL",
                    std::env::var("MISE_GITHUB_OAUTH_AUTH_URL").ok(),
                ),
                (
                    "MISE_GITHUB_OAUTH_API_URL",
                    std::env::var("MISE_GITHUB_OAUTH_API_URL").ok(),
                ),
                (
                    "MISE_GITHUB_OAUTH_SCOPES",
                    std::env::var("MISE_GITHUB_OAUTH_SCOPES").ok(),
                ),
                ("MISE_EXPERIMENTAL", std::env::var("MISE_EXPERIMENTAL").ok()),
            ];
            crate::env::set_var("MISE_GITHUB_OAUTH_CLIENT_ID", "Iv1.mock");
            crate::env::set_var("MISE_GITHUB_OAUTH_AUTH_URL", auth_url);
            crate::env::set_var("MISE_GITHUB_OAUTH_API_URL", "https://api.github.com");
            crate::env::remove_var("MISE_GITHUB_OAUTH_SCOPES");
            crate::env::set_var("MISE_EXPERIMENTAL", "1");
            test_support::set_cache_path(cache_path);
            crate::testing::reset_settings(None);
            Self {
                _settings_lock: settings_lock,
                _lock: lock,
                vars,
            }
        }
    }

    impl Drop for OAuthEnvGuard {
        fn drop(&mut self) {
            for (key, value) in &self.vars {
                if let Some(value) = value {
                    crate::env::set_var(key, value);
                } else {
                    crate::env::remove_var(key);
                }
            }
            test_support::clear_cache_path();
            crate::testing::reset_settings(None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn enclave_store_unseals_once_per_refresh_and_survives_a_cancelled_prompt() {
        use std::os::unix::fs::PermissionsExt;

        static HELPER_PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("github-oauth-tokens.toml");
        let _guard = OAuthEnvGuard::new("http://127.0.0.1:1/login".into(), cache_path.clone());
        crate::env::set_var("MISE_GITHUB_OAUTH_CACHE_SECURE_ENCLAVE", "1");
        crate::testing::reset_settings(None);

        // Stands in for the Touch ID helper: "sealing" is base64, each unseal is
        // counted, and an unseal fails while `cancel` exists.
        let helper = dir.path().join("mise-enclave");
        std::fs::write(
            &helper,
            "#!/bin/sh\nd=$(dirname \"$0\")\ncase $1 in\nseal) base64;;\nunseal)\n  echo x >> \"$d/unseals\"\n  [ -e \"$d/cancel\" ] && { echo cancelled >&2; exit 1; }\n  base64 -d;;\nesac\n",
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = HELPER_PATH.set(helper.clone());
        set_enclave_helper(|| Ok(HELPER_PATH.get().unwrap().clone()));
        *ENCLAVE_TOKENS.lock().unwrap() = None;
        let unseals = || {
            std::fs::read_to_string(dir.path().join("unseals"))
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };

        let token = |refresh: &str| CachedToken {
            access_token: "ghu".into(),
            expires_at: jiff::Timestamp::now() + jiff::SignedDuration::from_hours(8),
            refresh_token: Some(refresh.into()),
            refresh_expires_at: None,
        };
        let mut cache = TokenCache::default();
        cache.tokens.insert("a".into(), token("ghr-a"));
        cache.tokens.insert("b".into(), token("ghr-b"));

        // Storing a fresh authorization seals both tokens and keeps them out of the file.
        write_cache(&cache).unwrap();
        assert_eq!(unseals(), 0);
        let content = std::fs::read_to_string(&cache_path).unwrap();
        assert!(!content.contains("ghr-"), "{content}");
        assert!(sealed_path().exists());

        // A refresh in a new process: one unseal to read, none to save the rotated token.
        *ENCLAVE_TOKENS.lock().unwrap() = None;
        let mut tokens = store_read().unwrap();
        assert_eq!(tokens.remove("a").as_deref(), Some("ghr-a"));
        let mut cache = read_cache().unwrap();
        cache.tokens.get_mut("a").unwrap().refresh_token = Some("ghr-a2".into());
        write_cache(&cache).unwrap();
        assert_eq!(unseals(), 1);

        // The other entry's token survives, and the rotated one replaced the old.
        *ENCLAVE_TOKENS.lock().unwrap() = None;
        let tokens = store_read().unwrap();
        assert_eq!(tokens.get("a").map(String::as_str), Some("ghr-a2"));
        assert_eq!(tokens.get("b").map(String::as_str), Some("ghr-b"));

        // Another mise process rotating the sealed file invalidates this process's copy.
        let before = unseals();
        let mut other = HashMap::new();
        other.insert("a".to_string(), "ghr-a-rotated-elsewhere".to_string());
        let mut command = std::process::Command::new(&helper);
        command.arg("seal");
        let sealed =
            run_store_process("fake", command, Some(&toml::to_string(&other).unwrap())).unwrap();
        write_private_file(&sealed_path(), &sealed).unwrap();
        let tokens = store_read().unwrap();
        assert_eq!(
            tokens.get("a").map(String::as_str),
            Some("ghr-a-rotated-elsewhere")
        );
        assert_eq!(unseals(), before + 1);

        // A lost sealed file must not be replaced by a store holding only the new token.
        let backup = dir.path().join("sealed.bak");
        std::fs::rename(sealed_path(), &backup).unwrap();
        *ENCLAVE_TOKENS.lock().unwrap() = None;
        assert!(store_read().is_err());
        let mut cache = read_cache().unwrap();
        cache.tokens.get_mut("a").unwrap().refresh_token = Some("ghr-a4".into());
        write_cache(&cache).unwrap();
        assert!(!sealed_path().exists());
        assert!(
            std::fs::read_to_string(&cache_path)
                .unwrap()
                .contains("ghr-a4")
        );
        std::fs::rename(&backup, sealed_path()).unwrap();

        // A cancelled prompt is an error, never an empty store, so nothing is dropped.
        std::fs::write(dir.path().join("cancel"), "").unwrap();
        *ENCLAVE_TOKENS.lock().unwrap() = None;
        assert!(store_read().is_err());
        let sealed_before = std::fs::read(sealed_path()).unwrap();
        let mut cache = read_cache().unwrap();
        cache.tokens.get_mut("a").unwrap().refresh_token = Some("ghr-a3".into());
        cache.tokens.get_mut("b").unwrap().refresh_token = None;
        write_cache(&cache).unwrap();
        assert_eq!(std::fs::read(sealed_path()).unwrap(), sealed_before);

        crate::env::remove_var("MISE_GITHUB_OAUTH_CACHE_SECURE_ENCLAVE");
        *ENCLAVE_TOKENS.lock().unwrap() = None;
    }

    #[tokio::test]
    async fn refresh_error_preserves_cached_token() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((sock, _)) = listener.accept().await {
                drop(sock);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("github-oauth-tokens.toml");
        let _guard =
            OAuthEnvGuard::new(format!("http://127.0.0.1:{port}/login"), cache_path.clone());

        let expires_at = "2099-01-01T00:00:00Z".parse::<jiff::Timestamp>().unwrap();
        let cache_key = cache_key("api.github.com", "Iv1.mock", "");
        std::fs::write(
            &cache_path,
            format!(
                r#"[tokens.{cache_key}]
access_token = "ghu-stale"
expires_at = "2099-01-01T00:00:00Z"
refresh_token = "ghr-refresh"
refresh_expires_at = "2099-01-01T00:00:00Z"
"#
            ),
        )
        .unwrap();

        let result = refresh_cached_token(&cache_key, Some("ghu-stale")).await;

        assert!(result.is_err());
        let cache = read_cache().unwrap();
        let cached = cache.tokens.get(&cache_key).unwrap();
        assert_eq!(cached.access_token, "ghu-stale");
        assert_eq!(cached.expires_at, expires_at);
    }

    #[tokio::test]
    async fn refresh_rejection_surfaces_sanitized_error() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"error":"bad_refresh_token","error_description":"The refresh token is invalid."}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("github-oauth-tokens.toml");
        let _guard =
            OAuthEnvGuard::new(format!("http://127.0.0.1:{port}/login"), cache_path.clone());

        let cache_key = cache_key("api.github.com", "Iv1.mock", "");
        std::fs::write(
            &cache_path,
            format!(
                r#"[tokens.{cache_key}]
access_token = "ghu-stale"
expires_at = "2020-01-01T00:00:00Z"
refresh_token = "ghr-secret"
refresh_expires_at = "2099-01-01T00:00:00Z"
"#
            ),
        )
        .unwrap();

        let err = refresh_cached_token(&cache_key, Some("ghu-stale"))
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("bad_refresh_token"));
        assert!(message.contains("Reauthorization is required"));
        assert!(!message.contains("ghr-secret"));
        let cache = read_cache().unwrap();
        let cached = cache.tokens.get(&cache_key).unwrap();
        assert!(cached.expires_at <= jiff::Timestamp::now());
    }

    #[tokio::test]
    async fn refresh_reply_is_bounded_in_size() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                // JSON allows leading whitespace, so without a limit this parses.
                // No Content-Length, so the limit has to hold while reading.
                let body = format!(
                    r#"{}{{"access_token":"ghu-new","expires_in":28800}}"#,
                    " ".repeat(MAX_RESPONSE_BYTES)
                );
                let head = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n";
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(body.as_bytes()).await;
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("github-oauth-tokens.toml");
        let _guard =
            OAuthEnvGuard::new(format!("http://127.0.0.1:{port}/login"), cache_path.clone());

        let cache_key = cache_key("api.github.com", "Iv1.mock", "");
        std::fs::write(
            &cache_path,
            format!(
                r#"[tokens.{cache_key}]
access_token = "ghu-stale"
expires_at = "2020-01-01T00:00:00Z"
refresh_token = "ghr-refresh"
refresh_expires_at = "2099-01-01T00:00:00Z"
"#
            ),
        )
        .unwrap();

        let err = refresh_cached_token(&cache_key, None).await.unwrap_err();

        assert!(err.to_string().contains("is larger than"), "{err:#}");
        let cache = read_cache().unwrap();
        assert_eq!(
            cache.tokens.get(&cache_key).unwrap().access_token,
            "ghu-stale"
        );
    }

    #[tokio::test]
    async fn refresh_reply_is_bounded_by_http_timeout() {
        use confique::Layer;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (started_tx, mut started) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let head = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n";
                if sock.write_all(head.as_bytes()).await.is_ok() {
                    let _ = started_tx.send(());
                }
                // A byte every 10ms keeps restarting the client's idle read timeout.
                while sock.write_all(b" ").await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("github-oauth-tokens.toml");
        let _guard =
            OAuthEnvGuard::new(format!("http://127.0.0.1:{port}/login"), cache_path.clone());
        let mut settings = mise_settings::SettingsPartial::empty();
        settings.http_timeout = Some("200ms".to_string());
        crate::testing::reset_settings(Some(settings));

        let cache_key = cache_key("api.github.com", "Iv1.mock", "");
        std::fs::write(
            &cache_path,
            format!(
                r#"[tokens.{cache_key}]
access_token = "ghu-stale"
expires_at = "2020-01-01T00:00:00Z"
refresh_token = "ghr-refresh"
refresh_expires_at = "2099-01-01T00:00:00Z"
"#
            ),
        )
        .unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            refresh_cached_token(&cache_key, None),
        )
        .await
        .expect("http_timeout did not end the refresh");

        // The server was sending the body, and the deadline is what ended it.
        started
            .try_recv()
            .expect("the server started sending the reply");
        let err = result.unwrap_err();
        assert!(
            err.chain().any(|cause| cause
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout)),
            "{err:#}"
        );
        // The cache lock was released, and the cached token is untouched.
        let cache = read_cache().unwrap();
        assert_eq!(
            cache.tokens.get(&cache_key).unwrap().access_token,
            "ghu-stale"
        );
    }

    #[test]
    fn exported_token_carries_a_marker_for_its_host() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("github-oauth-tokens.toml");
        let _guard = OAuthEnvGuard::new("http://127.0.0.1:9/login".to_string(), cache_path.clone());
        let var_name = Settings::get().github.oauth_export_env.trim().to_string();
        let cache_key = cache_key("api.github.com", "Iv1.mock", "");
        std::fs::write(
            &cache_path,
            format!(
                r#"[tokens.{cache_key}]
access_token = "ghu-current"
expires_at = "2099-01-01T00:00:00Z"
"#
            ),
        )
        .unwrap();

        let mut env = EnvMap::new();
        inject_token_env(&mut env);

        assert_eq!(env.get(&var_name).map(String::as_str), Some("ghu-current"));
        let marker = env.get(EXPORT_MARKER_ENV).expect("the marker is exported");
        assert!(!marker.contains("ghu-current"), "{marker}");
        assert_eq!(
            marker_api_host(marker, &var_name, "ghu-current"),
            Some("api.github.com")
        );

        // An export the environment already holds under another name, loaded
        // by a `_.source` script from saved `mise env` output, keeps its binding.
        let other_name = match var_name.as_str() {
            "GITHUB_TOKEN" => "MISE_GITHUB_TOKEN",
            _ => "GITHUB_TOKEN",
        };
        let mut env = EnvMap::new();
        insert_export(
            &mut env,
            None,
            other_name,
            "github.mycompany.com",
            "ghu-loaded",
        );
        inject_token_env(&mut env);
        let marker = env.get(EXPORT_MARKER_ENV).expect("the marker is exported");
        assert_eq!(
            marker_api_host(marker, other_name, "ghu-loaded"),
            Some("github.mycompany.com")
        );
        assert_eq!(
            marker_api_host(marker, &var_name, "ghu-current"),
            Some("api.github.com")
        );

        // A value from mise's `[env]` is the user's own: no token, and no marker.
        let mut env = EnvMap::new();
        env.insert(var_name.clone(), "user-set-token".to_string());
        inject_token_env(&mut env);
        assert_eq!(
            env.get(&var_name).map(String::as_str),
            Some("user-set-token")
        );
        assert!(!env.contains_key(EXPORT_MARKER_ENV));
    }

    #[test]
    fn export_marker_keeps_the_bindings_of_exports_under_other_names() {
        let first = export_marker(None, "GITHUB_TOKEN", "api.github.com", "ghu-first");
        let host = |marker: &str, var_name, value| {
            marker_api_host(marker, var_name, value).map(str::to_string)
        };

        // `oauth_export_env` changed: the token still in GITHUB_TOKEN stays bound.
        let both = export_marker(
            Some(&first),
            "MISE_GITHUB_TOKEN",
            "github.mycompany.com",
            "ghu-second",
        );
        assert_eq!(
            host(&both, "GITHUB_TOKEN", "ghu-first").as_deref(),
            Some("api.github.com")
        );
        assert_eq!(
            host(&both, "MISE_GITHUB_TOKEN", "ghu-second").as_deref(),
            Some("github.mycompany.com")
        );
        assert_eq!(host(&both, "GITHUB_TOKEN", "ghu-second"), None);
        assert_eq!(host(&both, "MISE_GITHUB_TOKEN", "ghu-first"), None);
        assert!(!both.contains("ghu-"), "{both}");

        // A new export under the same name replaces its binding, so the marker
        // does not grow with every refresh.
        let refreshed = export_marker(Some(&both), "GITHUB_TOKEN", "api.github.com", "ghu-third");
        assert_eq!(bindings(&refreshed).count(), 2);
        assert_eq!(host(&refreshed, "GITHUB_TOKEN", "ghu-first"), None);
        assert_eq!(
            host(&refreshed, "GITHUB_TOKEN", "ghu-third").as_deref(),
            Some("api.github.com")
        );
        assert_eq!(
            host(&refreshed, "MISE_GITHUB_TOKEN", "ghu-second").as_deref(),
            Some("github.mycompany.com")
        );

        // Whatever else an earlier marker holds is dropped, and a binding that
        // two markers share is kept once.
        let cleaned = export_marker(Some("junk,,a:b,::"), "GITHUB_TOKEN", "api.github.com", "t");
        assert_eq!(bindings(&cleaned).count(), 1);
        assert!(!cleaned.contains("junk"), "{cleaned}");
        let twice = format!("{first},{first}");
        let merged = export_marker(Some(&twice), "MISE_GITHUB_TOKEN", "api.github.com", "t");
        assert_eq!(bindings(&merged).count(), 2);
    }

    #[test]
    fn export_marker_describes_one_value_of_one_variable() {
        let marker = export_marker(None, "GITHUB_TOKEN", "api.github.com", "ghu-token");
        let host = |var_name, value| marker_api_host(&marker, var_name, value);

        assert_eq!(host("GITHUB_TOKEN", "ghu-token"), Some("api.github.com"));
        // Read back the way mise reads a token variable: trimmed.
        assert_eq!(host("GITHUB_TOKEN", " ghu-token\n"), Some("api.github.com"));
        assert_eq!(host("GITHUB_TOKEN", "ghp-set-by-the-user"), None);
        assert_eq!(host("GITHUB_TOKEN", ""), None);
        assert_eq!(host("MISE_GITHUB_TOKEN", "ghu-token"), None);

        // An IPv6 API host keeps its colons.
        let marker = export_marker(None, "GH_TOKEN", "[::1]", "ghu-token");
        assert_eq!(
            marker_api_host(&marker, "GH_TOKEN", "ghu-token"),
            Some("[::1]")
        );

        let digest = token_digest("ghu-token");
        for marker in [
            String::new(),
            digest.clone(),
            format!("{digest}:GITHUB_TOKEN"),
            format!("{digest}:GITHUB_TOKEN:"),
            ":GITHUB_TOKEN:api.github.com".to_string(),
            "ghu-token:GITHUB_TOKEN:api.github.com".to_string(),
        ] {
            assert_eq!(
                marker_api_host(&marker, "GITHUB_TOKEN", "ghu-token"),
                None,
                "{marker:?}"
            );
        }
    }

    #[test]
    fn host_matches_the_api_host_of_its_own_instance_only() {
        assert!(host_matches_api_host("github.com", "api.github.com"));
        assert!(host_matches_api_host("api.github.com", "api.github.com"));
        assert!(host_matches_api_host(
            "octocorp.ghe.com",
            "api.octocorp.ghe.com"
        ));
        assert!(host_matches_api_host(
            "github.mycompany.com",
            "github.mycompany.com"
        ));
        assert!(!host_matches_api_host(
            "github.mycompany.com",
            "api.github.com"
        ));
        assert!(!host_matches_api_host("github.com", "github.mycompany.com"));
        assert!(!host_matches_api_host("api.github.com", "github.com"));
    }

    #[test]
    fn a_filtered_environment_keeps_the_marker_with_its_token() {
        use std::collections::BTreeMap;

        let _lock = crate::testing::lock_ignoring_poison(&crate::github::TEST_ENV_LOCK);
        let mut process_env = crate::testing::EnvVarGuard::new();
        process_env.remove(EXPORT_MARKER_ENV);
        let marker = export_marker(None, "GITHUB_TOKEN", "api.github.com", "ghu-token");
        let env = BTreeMap::from([
            ("GITHUB_TOKEN".to_string(), "ghu-token".to_string()),
            (EXPORT_MARKER_ENV.to_string(), marker.clone()),
        ]);

        let mut kept = BTreeMap::from([("GITHUB_TOKEN".to_string(), "ghu-token".to_string())]);
        keep_export_marker(&env, &mut kept);
        assert_eq!(kept.get(EXPORT_MARKER_ENV), Some(&marker));

        // The token was not kept, or the variable holds something else.
        for mut kept in [
            BTreeMap::new(),
            BTreeMap::from([("GITHUB_TOKEN".to_string(), "ghp-user".to_string())]),
            BTreeMap::from([("OTHER".to_string(), "ghu-token".to_string())]),
        ] {
            keep_export_marker(&env, &mut kept);
            assert!(!kept.contains_key(EXPORT_MARKER_ENV), "{kept:?}");
        }
    }

    #[test]
    fn a_reduced_marker_binds_the_kept_variables_only() {
        let first = export_marker(None, "GITHUB_TOKEN", "api.github.com", "ghu-first");
        let both = export_marker(
            Some(&first),
            "MISE_GITHUB_TOKEN",
            "github.mycompany.com",
            "ghu-second",
        );

        assert_eq!(
            marker_for_kept(&both, [("GITHUB_TOKEN", "ghu-first"), ("OTHER", "x")]),
            Some(first)
        );
        assert_eq!(
            marker_for_kept(
                &both,
                [
                    ("GITHUB_TOKEN", "ghu-first"),
                    ("MISE_GITHUB_TOKEN", "ghu-second")
                ]
            ),
            Some(both.clone())
        );
        // The variable was kept with another value, or not kept.
        assert_eq!(marker_for_kept(&both, [("GITHUB_TOKEN", "ghp-user")]), None);
        assert_eq!(marker_for_kept(&both, [("OTHER", "ghu-first")]), None);
        assert_eq!(marker_for_kept(&both, []), None);
    }

    /// A marker that a script or env file loaded into the built environment
    /// replaces the shell's when the environment is applied, so it takes the
    /// shell's bindings along, as long as they are still about a token there.
    #[test]
    fn a_loaded_marker_carries_the_bindings_of_the_environment_it_replaces() {
        let _lock = crate::testing::lock_ignoring_poison(&crate::github::TEST_ENV_LOCK);
        let host = |marker: &str, var_name, value| {
            marker_api_host(marker, var_name, value).map(str::to_string)
        };
        // The shell holds two exports, and a binding left behind by a third.
        let mut shell = EnvMap::new();
        for (var_name, api_host, token) in [
            (
                "MISE_GITHUB_TOKEN",
                "github.mycompany.com",
                "ghu-other-name",
            ),
            ("GITHUB_TOKEN", "api.github.com", "ghu-old"),
            ("GITHUB_API_TOKEN", "api.github.com", "ghu-gone"),
        ] {
            let earlier = shell.get(EXPORT_MARKER_ENV).cloned();
            insert_export(&mut shell, earlier.as_deref(), var_name, api_host, token);
        }
        shell.remove("GITHUB_API_TOKEN");
        let mut process_env = crate::testing::EnvVarGuard::new();
        process_env.remove("GITHUB_API_TOKEN");
        for (key, value) in &shell {
            process_env.set(key, value);
        }

        // The loaded pair replaces GITHUB_TOKEN, so the binding of the token
        // that was there goes; MISE_GITHUB_TOKEN stays set and stays bound.
        let mut env = EnvMap::new();
        insert_export(
            &mut env,
            None,
            "GITHUB_TOKEN",
            "api.github.com",
            "ghu-loaded",
        );
        carry_inherited_bindings(&mut env);
        let marker = env[EXPORT_MARKER_ENV].clone();
        assert_eq!(
            host(&marker, "GITHUB_TOKEN", "ghu-loaded").as_deref(),
            Some("api.github.com")
        );
        assert_eq!(
            host(&marker, "MISE_GITHUB_TOKEN", "ghu-other-name").as_deref(),
            Some("github.mycompany.com")
        );
        assert_eq!(host(&marker, "GITHUB_TOKEN", "ghu-old"), None);
        assert_eq!(host(&marker, "GITHUB_API_TOKEN", "ghu-gone"), None);
        assert_eq!(bindings(&marker).count(), 2);

        // Applied twice, it stays the same.
        carry_inherited_bindings(&mut env);
        assert_eq!(env[EXPORT_MARKER_ENV], marker);

        // The marker was loaded without its token: GITHUB_TOKEN keeps the token
        // the shell has, and that token keeps its binding.
        let mut env = EnvMap::new();
        insert_export(
            &mut env,
            None,
            "GITHUB_TOKEN",
            "api.github.com",
            "ghu-loaded",
        );
        env.remove("GITHUB_TOKEN");
        carry_inherited_bindings(&mut env);
        let marker = &env[EXPORT_MARKER_ENV];
        assert_eq!(
            host(marker, "GITHUB_TOKEN", "ghu-old").as_deref(),
            Some("api.github.com")
        );
        assert_eq!(
            host(marker, "GITHUB_TOKEN", "ghu-loaded").as_deref(),
            Some("api.github.com")
        );
        assert_eq!(bindings(marker).count(), 3);

        // The built environment sets the variable to the token the shell has,
        // under a marker that is about another value.
        let mut env = EnvMap::new();
        insert_export(
            &mut env,
            None,
            "GITHUB_TOKEN",
            "api.github.com",
            "ghu-loaded",
        );
        env.insert("GITHUB_TOKEN".to_string(), "ghu-old".to_string());
        carry_inherited_bindings(&mut env);
        assert_eq!(
            host(&env[EXPORT_MARKER_ENV], "GITHUB_TOKEN", "ghu-old").as_deref(),
            Some("api.github.com")
        );

        // With no marker of its own, an environment gets none.
        let mut env = EnvMap::from([("GITHUB_TOKEN".to_string(), "ghp-user".to_string())]);
        carry_inherited_bindings(&mut env);
        assert!(!env.contains_key(EXPORT_MARKER_ENV));
    }

    /// On Windows an env file can give the marker under another spelling of
    /// its name, which is the same variable. Its bindings count, and the
    /// environment ends up with the marker under one name. The Windows rule is
    /// stood in for by an ASCII case-insensitive one, to run everywhere.
    #[test]
    fn a_marker_under_another_spelling_of_its_name_is_the_same_variable() {
        let any_case: SameName = |a, b| a.eq_ignore_ascii_case(b);
        let exact: SameName = |a, b| a == b;
        let loaded = export_marker(None, "GITHUB_TOKEN", "api.github.com", "ghu-loaded");
        let other = export_marker(None, "MISE_GITHUB_TOKEN", "api.github.com", "ghu-other");
        let spelled = EXPORT_MARKER_ENV.to_lowercase();
        let env = EnvMap::from([
            (spelled.clone(), loaded.clone()),
            (EXPORT_MARKER_ENV.to_string(), other.clone()),
            ("GITHUB_TOKEN".to_string(), "ghu-loaded".to_string()),
        ]);

        let marker = marker_in_by(&env, any_case).expect("both spellings are the marker");
        assert!(marker_describes(&marker, "GITHUB_TOKEN", "ghu-loaded"));
        assert!(marker_describes(&marker, "MISE_GITHUB_TOKEN", "ghu-other"));
        let mut stored = env.clone();
        set_marker_by(&mut stored, marker.clone(), any_case);
        assert_eq!(
            stored,
            EnvMap::from([
                (EXPORT_MARKER_ENV.to_string(), marker),
                ("GITHUB_TOKEN".to_string(), "ghu-loaded".to_string()),
            ])
        );

        // Where names are exact, the other spelling is another variable.
        assert_eq!(marker_in_by(&env, exact), Some(other.clone()));
        let mut stored = env.clone();
        set_marker_by(&mut stored, other, exact);
        assert_eq!(stored, env);
        assert!(is_export_marker(EXPORT_MARKER_ENV));
        assert_eq!(is_export_marker(&spelled), cfg!(windows));
    }

    /// Each export replaces the marker of the shell it goes to. The marker
    /// holds the bindings in use there, and does not grow with every refresh
    /// or every change of the export name.
    #[test]
    fn a_marker_does_not_grow_with_repeated_exports() {
        let _lock = crate::testing::lock_ignoring_poison(&crate::github::TEST_ENV_LOCK);
        let names = ["GITHUB_TOKEN", "MISE_GITHUB_TOKEN", "GITHUB_API_TOKEN"];
        let mut process_env = crate::testing::EnvVarGuard::new();
        process_env.remove(EXPORT_MARKER_ENV);
        for name in names {
            process_env.remove(name);
        }
        // What `mise hook-env` does on each run: build, export, then replace
        // what the last run exported, here under a name that changes every
        // time. While it builds, the last export is still set, so its binding
        // is carried for that one run; nothing older is.
        let mut exported: Option<(&str, String)> = None;
        for round in 0..12 {
            let var_name = names[round % names.len()];
            let token = format!("ghu-refresh-{round}");
            let mut env = EnvMap::new();
            let earlier = inherited_markers(&env);
            insert_export(
                &mut env,
                earlier.as_deref(),
                var_name,
                "api.github.com",
                &token,
            );
            let marker = env[EXPORT_MARKER_ENV].clone();

            assert_eq!(
                marker_api_host(&marker, var_name, &token),
                Some("api.github.com")
            );
            let carried: Vec<_> = bindings(&marker)
                .filter(|(_, name, _)| *name != var_name)
                .collect();
            match &exported {
                None => assert!(carried.is_empty(), "round {round}: {marker}"),
                Some((previous, previous_token)) => {
                    assert_eq!(carried.len(), 1, "round {round}: {marker}");
                    assert!(marker_describes(&marker, previous, previous_token));
                }
            }

            if let Some((previous, _)) = &exported {
                process_env.remove(previous);
            }
            for (key, value) in &env {
                process_env.set(key, value);
            }
            exported = Some((var_name, token));
        }
        // Once nothing changes, the next run drops the binding left behind.
        let (var_name, token) = exported.unwrap();
        let mut env = EnvMap::new();
        let earlier = inherited_markers(&env);
        insert_export(
            &mut env,
            earlier.as_deref(),
            var_name,
            "api.github.com",
            &token,
        );
        assert_eq!(bindings(&env[EXPORT_MARKER_ENV]).count(), 1);

        // A shell that keeps every export it was given (`eval "$(mise env)"`
        // unsets nothing) holds one binding per variable, however often the
        // token under each is refreshed.
        for round in 0..12 {
            let var_name = names[round % names.len()];
            let mut env = EnvMap::new();
            let earlier = inherited_markers(&env);
            let token = format!("ghu-kept-{round}");
            insert_export(
                &mut env,
                earlier.as_deref(),
                var_name,
                "api.github.com",
                &token,
            );
            for (key, value) in &env {
                process_env.set(key, value);
            }
            let marker = &env[EXPORT_MARKER_ENV];
            assert!(
                bindings(marker).count() <= names.len(),
                "round {round}: {marker}"
            );
        }
        let marker = std::env::var(EXPORT_MARKER_ENV).unwrap();
        assert_eq!(bindings(&marker).count(), names.len(), "{marker}");
    }

    /// Two exports can pass a filter: the one in the environment mise built, and
    /// one an allowed name pulled in from mise's own environment, which only the
    /// marker there describes. Each keeps its binding.
    #[test]
    fn a_filtered_environment_keeps_the_binding_of_every_kept_token() {
        use std::collections::BTreeMap;

        let _lock = crate::testing::lock_ignoring_poison(&crate::github::TEST_ENV_LOCK);
        let inherited = export_marker(
            None,
            "MISE_GITHUB_TOKEN",
            "github.mycompany.com",
            "ghu-inherited",
        );
        let mut process_env = crate::testing::EnvVarGuard::new();
        process_env.set(EXPORT_MARKER_ENV, &inherited);
        let built = export_marker(None, "GITHUB_TOKEN", "api.github.com", "ghu-built");
        let env = BTreeMap::from([
            ("GITHUB_TOKEN".to_string(), "ghu-built".to_string()),
            (EXPORT_MARKER_ENV.to_string(), built.clone()),
        ]);
        let api_host = |kept: &BTreeMap<String, String>, var_name: &str| {
            let marker = kept.get(EXPORT_MARKER_ENV)?;
            marker_api_host(marker, var_name, kept.get(var_name)?).map(str::to_string)
        };

        let mut kept = BTreeMap::from([
            ("GITHUB_TOKEN".to_string(), "ghu-built".to_string()),
            ("MISE_GITHUB_TOKEN".to_string(), "ghu-inherited".to_string()),
        ]);
        keep_export_marker(&env, &mut kept);
        assert_eq!(
            api_host(&kept, "GITHUB_TOKEN").as_deref(),
            Some("api.github.com")
        );
        assert_eq!(
            api_host(&kept, "MISE_GITHUB_TOKEN").as_deref(),
            Some("github.mycompany.com")
        );

        // Only the inherited one passed: its binding alone is kept.
        let mut kept =
            BTreeMap::from([("MISE_GITHUB_TOKEN".to_string(), "ghu-inherited".to_string())]);
        keep_export_marker(&env, &mut kept);
        assert_eq!(kept.get(EXPORT_MARKER_ENV), Some(&inherited));
    }

    #[test]
    fn browser_url_accepts_only_https_urls() {
        let url = |uri| browser_url(uri).map(String::from);
        assert_eq!(
            url("https://github.com/login/device").as_deref(),
            Some("https://github.com/login/device")
        );
        // Quotes and spaces, which would split a command line, are encoded.
        assert_eq!(
            url("https://github.com/login/device?a=\"b c\"&d").as_deref(),
            Some("https://github.com/login/device?a=%22b%20c%22&d")
        );
        for uri in [
            "http://ghe.example.com/login/device",
            "file:///etc/passwd",
            "/etc/passwd",
            "device.desktop",
            "-a Calculator",
            "--help",
            "ssh://example.com",
            "javascript:alert(1)",
            "C:\\Windows\\System32\\calc.exe",
            "",
        ] {
            assert_eq!(url(uri), None, "{uri:?}");
        }
    }

    #[test]
    fn corrupt_cache_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("github-oauth-tokens.toml");
        let _guard = OAuthEnvGuard::new("http://127.0.0.1:9/login".to_string(), cache_path.clone());
        std::fs::write(&cache_path, "[tokens.invalid").unwrap();

        let cache = read_cache().unwrap();

        assert!(cache.tokens.is_empty());
    }

    #[test]
    fn refresh_rereads_cache_after_filesystem_lock() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("github-oauth-tokens.toml");
        let _guard = OAuthEnvGuard::new("http://127.0.0.1:9/login".to_string(), cache_path.clone());
        let cache_key = cache_key("api.github.com", "Iv1.mock", "");
        std::fs::write(
            &cache_path,
            format!(
                r#"[tokens.{cache_key}]
access_token = "ghu-stale"
expires_at = "2020-01-01T00:00:00Z"
refresh_token = "ghr-stale"
refresh_expires_at = "2099-01-01T00:00:00Z"
"#
            ),
        )
        .unwrap();

        let cache_lock = crate::lock_file::LockFile::new(&cache_path).lock().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let refresh_key = cache_key.clone();
        let refresh = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            block_on(async move { refresh_cached_token(&refresh_key, Some("ghu-stale")).await })
        });
        started_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(50));

        let mut cache = read_cache().unwrap();
        cache.tokens.insert(
            cache_key,
            CachedToken {
                access_token: "ghu-fresh".to_string(),
                expires_at: "2099-01-01T00:00:00Z".parse::<jiff::Timestamp>().unwrap(),
                refresh_token: Some("ghr-fresh".to_string()),
                refresh_expires_at: None,
            },
        );
        write_cache(&cache).unwrap();
        drop(cache_lock);

        let token = refresh.join().unwrap().unwrap();
        assert_eq!(token.as_deref(), Some("ghu-fresh"));
    }

    #[tokio::test]
    async fn force_refresh_mints_new_token_despite_valid_cache() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"access_token":"ghu-new","expires_in":28800,"refresh_token":"ghr-new","refresh_token_expires_in":15897600}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("github-oauth-tokens.toml");
        let _guard =
            OAuthEnvGuard::new(format!("http://127.0.0.1:{port}/login"), cache_path.clone());

        let cache_key = cache_key("api.github.com", "Iv1.mock", "");
        std::fs::write(
            &cache_path,
            format!(
                r#"[tokens.{cache_key}]
access_token = "ghu-current"
expires_at = "2099-01-01T00:00:00Z"
refresh_token = "ghr-refresh"
refresh_expires_at = "2099-01-01T00:00:00Z"
"#
            ),
        )
        .unwrap();

        // Without force_refresh the time-valid cached token is reused.
        let token = token_async(TokenRequest {
            host: "github.com".to_string(),
            allow_device_flow: false,
            force_refresh: false,
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(token, "ghu-current");

        // With force_refresh the refresh-token grant mints a new token even
        // though the cached one has not expired.
        let token = token_async(TokenRequest {
            host: "github.com".to_string(),
            allow_device_flow: false,
            force_refresh: true,
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(token, "ghu-new");

        let cache = read_cache().unwrap();
        let cached = cache.tokens.get(&cache_key).unwrap();
        assert_eq!(cached.access_token, "ghu-new");
        assert_eq!(cached.refresh_token.as_deref(), Some("ghr-new"));
    }
}
