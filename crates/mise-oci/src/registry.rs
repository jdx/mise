//! OCI Distribution Spec v2 client.
//!
//! Pull side: used by `mise oci build --from <ref>` to stream a base image's
//! layers into the output layout byte-for-byte so digests match.
//!
//! Push side: used by `mise oci push` to upload an OCI image layout directly
//! — no skopeo/crane required. Credentials come from the same sources docker
//! and podman use (see `crate::auth`); anonymous access is used when no
//! credentials are found (e.g. a local `registry:2`).

use mise_util::file::ExtractionFormat;
use mise_util::network;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use jdx_err::{Context, Result, bail};
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, HeaderValue};
use serde::Deserialize;

use crate::auth::Credential;
use crate::layout::ImageLayout;
use crate::manifest::{
    Descriptor, ImageIndex, ImageManifest, MEDIA_TYPE_DOCKER_MANIFEST,
    MEDIA_TYPE_DOCKER_MANIFEST_LIST, MEDIA_TYPE_OCI_INDEX, MEDIA_TYPE_OCI_MANIFEST,
};
use mise_ui::progress_report::SingleReport;
use mise_util::http::{HTTP, HTTP_UPLOAD, buffer_body, check_status, parse_json, redact_error_url};

/// A parsed registry reference.
#[derive(Debug, Clone)]
pub struct Reference {
    pub registry: String,
    pub repository: String,
    pub tag: String,
}

impl Reference {
    /// Parse a reference like:
    ///   `debian:bookworm-slim` → docker.io/library/debian:bookworm-slim
    ///   `ghcr.io/foo/bar:tag` → ghcr.io/foo/bar:tag
    ///   `docker.io/library/node:20` → docker.io/library/node:20
    ///   `ubuntu@sha256:…` → docker.io/library/ubuntu at that digest
    ///
    /// Digest references (`name@sha256:…`) are handled before tag parsing so
    /// the `:` inside the digest isn't mistaken for a tag separator.
    pub fn parse(s: &str) -> Result<Self> {
        // Split off `@sha256:...` (or any `@digest`) first — in the registry
        // v2 URL scheme the full `sha256:hex` string takes the place of the
        // tag for GET /v2/<name>/manifests/<reference>.
        let (name, tag) = if let Some((n, digest)) = s.split_once('@') {
            // `name:tag@digest` is valid reference grammar: the digest is
            // authoritative and the tag is informational (docker/containerd
            // accept and ignore it). Strip it, or it stays inside the
            // repository and corrupts the token scope
            // (`repository:name:tag:pull`) and the manifests URL.
            let n = match n.rsplit_once(':') {
                Some((base, t)) if !t.contains('/') => base,
                _ => n,
            };
            (n, digest.to_string())
        } else {
            let (n, t) = match s.rsplit_once(':') {
                Some((n, t)) if !t.contains('/') => (n, t.to_string()),
                _ => (s, "latest".to_string()),
            };
            (n, t)
        };

        // Heuristic: if the first path segment contains a '.' or ':' it's the
        // registry host. Otherwise we default to docker.io.
        let (registry, repository) = if let Some(idx) = name.find('/') {
            let head = &name[..idx];
            if head.contains('.') || head.contains(':') || head == "localhost" {
                (head.to_string(), name[idx + 1..].to_string())
            } else {
                ("docker.io".to_string(), name.to_string())
            }
        } else {
            ("docker.io".to_string(), format!("library/{name}"))
        };

        let repository = if registry == "docker.io" && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository
        };

        Ok(Self {
            registry,
            repository,
            tag,
        })
    }

    /// Compare the actual registry endpoint, so Docker Hub's public and API
    /// hostnames identify the same repository. Tags and digests do not affect
    /// where a repository's blobs live.
    pub fn same_repository(&self, other: &Self) -> bool {
        self.repository == other.repository && self.registry_url() == other.registry_url()
    }

    pub(crate) fn registry_url(&self) -> String {
        // Loopback registries (localhost:5000 etc.) serve plain HTTP — the
        // same insecure-by-default convention docker applies to 127.0.0.0/8.
        // Non-loopback plain-HTTP registries must be opted in via the
        // `oci.insecure_registries` setting. Evaluate against the
        // user-facing registry name (not the docker.io→registry-1 rewrite
        // below) so it matches the lookups `push_image` does with
        // `self.registry`.
        let scheme = if is_insecure_registry(&self.registry) {
            "http"
        } else {
            "https"
        };
        // docker.io is special — the distribution API is served from
        // registry-1.docker.io even though the canonical name is docker.io.
        let host = if self.registry == "docker.io" {
            "registry-1.docker.io"
        } else {
            &self.registry
        };
        format!("{scheme}://{host}")
    }
}

/// True when `registry` (a `host[:port]` / `[v6]:port` string) should be
/// contacted over plain HTTP: loopback addresses always, plus anything listed
/// in the `oci.insecure_registries` setting.
fn is_insecure_registry(registry: &str) -> bool {
    let settings = mise_settings::Settings::get();
    let entries = settings.oci.insecure_registries.as_deref().unwrap_or(&[]);
    is_insecure_registry_in(registry, entries)
}

/// Settings-free core of [`is_insecure_registry`]: loopback, or listed in
/// `entries` (matched on the exact `host[:port]` string or the bare host).
fn is_insecure_registry_in(registry: &str, entries: &[String]) -> bool {
    if is_loopback_registry(registry) {
        return true;
    }
    let host = registry_host(registry);
    entries
        .iter()
        .any(|entry| entry == registry || entry == host)
}

/// The host portion of a `host[:port]` / `[v6]:port` registry string.
fn registry_host(registry: &str) -> &str {
    if let Some(rest) = registry.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        registry.rsplit_once(':').map_or(registry, |(h, _)| h)
    }
}

/// True when `registry` points at a loopback address.
fn is_loopback_registry(registry: &str) -> bool {
    let host = registry_host(registry);
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    token: Option<String>,
    access_token: Option<String>,
}

/// A parsed `WWW-Authenticate` challenge.
enum AuthChallenge {
    Bearer {
        realm: String,
        service: Option<String>,
    },
    Basic,
}

fn parse_auth_challenge(www_auth: &str) -> Option<AuthChallenge> {
    let trimmed = www_auth.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("basic") {
        return Some(AuthChallenge::Basic);
    }
    if !lower.starts_with("bearer") {
        return None;
    }
    // WWW-Authenticate: Bearer realm="https://auth.docker.io/token",service="registry.docker.io"
    let mut realm: Option<String> = None;
    let mut service: Option<String> = None;
    for (key, value) in parse_challenge_params(&trimmed["bearer".len()..]) {
        match key.as_str() {
            "realm" => realm = Some(value),
            "service" => service = Some(value),
            _ => {}
        }
    }
    realm.map(|realm| AuthChallenge::Bearer { realm, service })
}

/// Parse the comma-separated `key=value` / `key="value"` parameters of an
/// auth-scheme challenge. Double-quoted values are honored, so a realm URL
/// with a query string (`realm="https://a/token?x=1,y=2"`) or an echoed
/// scope (`scope="repository:name:pull,push"`) isn't truncated at an
/// interior comma — the bug a naive `split(',')` would hit.
fn parse_challenge_params(s: &str) -> Vec<(String, String)> {
    let bytes = s.as_bytes();
    let n = bytes.len();
    let mut params = Vec::new();
    let mut i = 0;
    while i < n {
        // Skip separators / whitespace between parameters.
        while i < n && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        // Read the key up to '=' (or ',' for a valueless token we ignore).
        let key_start = i;
        while i < n && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        let key = s[key_start..i].trim().to_ascii_lowercase();
        if i >= n || bytes[i] == b',' {
            continue; // no value — skip
        }
        i += 1; // consume '='
        let value = if i < n && bytes[i] == b'"' {
            i += 1;
            let value_start = i;
            while i < n && bytes[i] != b'"' {
                i += 1;
            }
            let value = s[value_start..i].to_string();
            i += 1; // consume closing quote (if present)
            value
        } else {
            let value_start = i;
            while i < n && bytes[i] != b',' {
                i += 1;
            }
            s[value_start..i].trim().to_string()
        };
        if !key.is_empty() {
            params.push((key, value));
        }
    }
    params
}

/// Read a response header as an owned `String` (empty when absent / non-ASCII).
fn header_str(resp: &reqwest::Response, name: &str) -> String {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

/// Tracks the `Authorization` header for a sequence of requests to one
/// registry repository, (re)negotiating it from a `WWW-Authenticate`
/// challenge as needed.
///
/// Auth is challenge-driven rather than assumed from the `/v2/` probe: some
/// registries answer `200` on `GET /v2/` yet still challenge the actual
/// manifest / blob / upload requests (e.g. anonymous read but authenticated
/// push, or per-repository policies). The probe is only an upfront
/// optimization so the first real request usually already carries a token;
/// callers must still retry once when an operation returns `401`, feeding the
/// operation's own challenge back into [`AuthSession::answer_challenge`].
pub(crate) struct AuthSession {
    reference: Reference,
    credential: Option<Credential>,
    /// Full scope strings for token requests, e.g.
    /// `repository:me/app:pull,push`. Usually one entry; cross-repository
    /// blob mounts add a `pull` scope for the mount source repo.
    scopes: Vec<String>,
    authorization: Option<String>,
}

impl AuthSession {
    pub(crate) async fn new(reference: Reference, actions: &str) -> Result<Self> {
        let scope = format!("repository:{}:{actions}", reference.repository);
        Self::with_scopes(reference, vec![scope]).await
    }

    async fn with_scopes(reference: Reference, scopes: Vec<String>) -> Result<Self> {
        let credential = crate::auth::resolve_credential(&reference.registry)?;
        let mut session = Self {
            reference,
            credential,
            scopes,
            authorization: None,
        };
        session.probe().await?;
        Ok(session)
    }

    fn header(&self) -> Option<&str> {
        self.authorization.as_deref()
    }

    fn has_credential(&self) -> bool {
        self.credential.is_some()
    }

    /// Best-effort upfront probe of `GET /v2/`. A `401` gets answered now so
    /// the first real request carries a token; a `200` (or a challenge we
    /// can't satisfy yet) simply leaves us anonymous until an operation's own
    /// `401` re-triggers negotiation.
    async fn probe(&mut self) -> Result<()> {
        let url = format!("{}/v2/", self.reference.registry_url());
        let resp = HTTP
            .get_async_with_headers_allow_error_status(&url, &HeaderMap::new())
            .await
            .wrap_err_with(|| format!("probing {url}"))?;
        if resp.status() == StatusCode::UNAUTHORIZED {
            self.answer_challenge(&resp).await?;
        }
        Ok(())
    }

    /// Whether `url`, where a request ended up after any redirects, is on the
    /// registry's own origin.
    fn is_from_registry(&self, url: &reqwest::Url) -> bool {
        reqwest::Url::parse(&self.reference.registry_url())
            .is_ok_and(|registry| registry.origin() == url.origin())
    }

    /// Negotiate authorization from the `WWW-Authenticate` challenge of `resp`,
    /// storing the resulting header. Returns whether a usable `Authorization`
    /// header was obtained (a Basic challenge with no credentials yields
    /// `false` so the caller can surface an actionable message).
    ///
    /// Only the registry's own challenge is answered. A blob request can be
    /// redirected to another host (a CDN or object store), and a `401` from
    /// there names a token `realm` of that host's choosing: answering it would
    /// send the registry login to whatever URL it named.
    async fn answer_challenge(&mut self, resp: &reqwest::Response) -> Result<bool> {
        if !self.is_from_registry(resp.url()) {
            debug!(
                "oci: ignoring an authentication challenge from {}, which is not {}",
                resp.url().origin().ascii_serialization(),
                self.reference.registry_url()
            );
            return Ok(false);
        }
        let www_auth = header_str(resp, "www-authenticate");
        match parse_auth_challenge(&www_auth) {
            Some(AuthChallenge::Bearer { realm, service }) => {
                // A login that reached the registry over TLS must not leave it in
                // the clear because the registry named such a token service.
                if self.credential.is_some()
                    && self.reference.registry_url().starts_with("https:")
                    && !realm.to_ascii_lowercase().starts_with("https:")
                {
                    bail!(
                        "{} asks for its login to be sent to {realm}, which is not HTTPS",
                        self.reference.registry
                    );
                }
                let token = fetch_bearer_token(
                    &realm,
                    service.as_deref(),
                    &self.scopes,
                    self.credential.as_ref(),
                )
                .await?;
                self.authorization = token.map(|t| format!("Bearer {t}"));
                Ok(self.authorization.is_some())
            }
            Some(AuthChallenge::Basic) => match &self.credential {
                Some(c) => {
                    self.authorization = Some(c.basic_auth_header());
                    Ok(true)
                }
                None => Ok(false),
            },
            // No / unrecognized challenge — stay with whatever we have.
            None => Ok(false),
        }
    }

    /// Send a request and, if it returns `401`, answer the response's own
    /// challenge and retry once with refreshed authorization. `build` is
    /// called with the current `Authorization` header (if any) and must
    /// produce a complete request — it may be invoked twice, so it reopens
    /// any streamed body itself.
    pub(crate) async fn send<F>(&mut self, build: F) -> Result<reqwest::Response>
    where
        F: Fn(Option<&str>) -> Result<reqwest::RequestBuilder>,
    {
        let resp = build(self.header())?.send().await?;
        if resp.status() != StatusCode::UNAUTHORIZED {
            return Ok(resp);
        }
        if self.answer_challenge(&resp).await? {
            return Ok(build(self.header())?.send().await?);
        }
        Ok(resp)
    }

    /// Send a streaming upload and retry once on an authentication challenge.
    ///
    /// Each retry creates a fresh body and watchdog: a streamed request body
    /// cannot be replayed after it has been consumed by reqwest.
    async fn send_upload<F>(&mut self, build: F) -> Result<reqwest::Response>
    where
        F: Fn(Option<&str>) -> Result<UploadRequest>,
    {
        let resp = build(self.header())?.send().await?;
        if resp.status() != StatusCode::UNAUTHORIZED {
            return Ok(resp);
        }
        if self.answer_challenge(&resp).await? {
            return build(self.header())?.send().await;
        }
        Ok(resp)
    }
}

/// Request and watchdog used for one streamed blob upload. Reqwest's
/// `read_timeout` starts before the request body is sent, so it would reject
/// healthy slow uploads. Instead, this deadline moves forward as the body
/// stream produces bytes and then bounds the wait for the registry response.
#[derive(Clone)]
struct UploadWatch {
    last_activity: Arc<std::sync::Mutex<Instant>>,
    timeout: Duration,
}

impl UploadWatch {
    fn new(timeout: Duration) -> Self {
        Self {
            last_activity: Arc::new(std::sync::Mutex::new(Instant::now())),
            timeout,
        }
    }

    fn progressed(&self) {
        *self.last_activity.lock().unwrap() = Instant::now();
    }
}

struct UploadRequest {
    request: reqwest::RequestBuilder,
    watch: UploadWatch,
}

impl UploadRequest {
    async fn send(self) -> Result<reqwest::Response> {
        let send = self.request.send();
        tokio::pin!(send);
        loop {
            let deadline = *self.watch.last_activity.lock().unwrap() + self.watch.timeout;
            tokio::select! {
                biased;
                response = &mut send => return Ok(response?),
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                    if self.watch.last_activity.lock().unwrap().elapsed() >= self.watch.timeout {
                        return Err(
                            std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                format!(
                                    "OCI upload made no progress or received no response for {:?}",
                                    self.watch.timeout
                                ),
                            )
                            .into(),
                        );
                    }
                }
            }
        }
    }
}

/// Fetch a bearer token from a registry's token endpoint. Anonymous when
/// `credential` is `None` (public pulls); authenticated via Basic auth on the
/// token request otherwise. Docker Hub identity tokens (from Docker Desktop
/// logins) use the OAuth2 refresh-token POST flow instead.
async fn fetch_bearer_token(
    realm: &str,
    service: Option<&str>,
    scopes: &[String],
    credential: Option<&Credential>,
) -> Result<Option<String>> {
    if let Some(c) = credential
        && c.username == "<token>"
    {
        // OAuth2 identity-token flow. Multiple scopes are space-separated in
        // the OAuth2 `scope` parameter.
        let scope = scopes.join(" ");
        let mut form = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", c.secret.as_str()),
            ("client_id", "mise"),
            ("scope", scope.as_str()),
        ];
        if let Some(s) = service {
            form.push(("service", s));
        }
        // The body has the login, which is only for this token service.
        let resp = HTTP
            .without_redirects()?
            .post(realm)
            .form(&form)
            .send()
            .await
            .wrap_err_with(|| format!("fetching OAuth2 token from {realm}"))?
            .error_for_status()?;
        if resp.status().is_redirection() {
            bail!("{realm} redirects the request for a token, and mise does not send the login on");
        }
        let resp: TokenResponse = buffer_body(resp).await?.json().await?;
        return Ok(resp.access_token.or(resp.token));
    }

    let mut url = url::Url::parse(realm)?;
    {
        let mut q = url.query_pairs_mut();
        if let Some(s) = service {
            q.append_pair("service", s);
        }
        // The token endpoint takes one `scope` query param per scope.
        for scope in scopes {
            q.append_pair("scope", scope);
        }
    }
    let mut headers = HeaderMap::new();
    if let Some(c) = credential {
        headers.insert(
            "Authorization",
            HeaderValue::from_str(&c.basic_auth_header())?,
        );
    }
    let resp: TokenResponse =
        get_token(&url, &headers)
            .await
            .wrap_err_with(|| match credential {
                Some(c) => format!(
                    "fetching token from {realm} as {} (are the stored credentials still valid?)",
                    c.username
                ),
                None => format!("fetching anonymous token from {realm}"),
            })?;
    Ok(resp.token.or(resp.access_token))
}

/// The start of a failed response's body, for an error message. Bounded in size
/// and time, so a registry cannot make mise hold or wait for an arbitrarily
/// large one.
async fn error_body(resp: reqwest::Response) -> String {
    mise_util::http::read_bounded_error_body(
        resp,
        network::http_timeout(&mise_settings::Settings::get()),
    )
    .await
}

/// Fetch a manifest (or index) as JSON, retrying once on `401` with a
/// negotiated token. Returns the parsed body and the response `Content-Type`
/// (the caller uses it to distinguish a single manifest from an index).
async fn fetch_manifest_json(
    session: &mut AuthSession,
    url: &str,
    accept: &[&str],
) -> Result<(serde_json::Value, String)> {
    // Tags cannot contain `:`, so `alg:hex` is a digest. Only sha256 can be
    // verified here; refuse the rest rather than trust the registry.
    let pinned_digest = url
        .rsplit('/')
        .next()
        .filter(|reference| reference.contains(':'));
    if let Some(digest) = pinned_digest
        && !digest.starts_with("sha256:")
    {
        bail!("unsupported digest algorithm in {url}: only sha256 digests are supported");
    }
    let accept_hdr = accept.join(", ");
    let resp = session
        .send(|auth| {
            let mut rb = HTTP.reqwest()?.get(url).header("Accept", &accept_hdr);
            if let Some(a) = auth {
                rb = rb.header("Authorization", a);
            }
            Ok(rb)
        })
        .await
        .wrap_err_with(|| format!("fetching {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        let hint = if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            if session.has_credential() {
                " — the stored credentials were rejected or lack access to this image"
            } else {
                " — the image may be private; run `docker login` (or `podman login`) for this registry"
            }
        } else {
            ""
        };
        let body = error_body(resp).await;
        bail!(
            "fetching {url} failed: {}{hint}\n{}",
            status.as_u16(),
            body.trim()
        );
    }
    let content_type = header_str(&resp, "content-type");
    let bytes = buffer_body(resp)
        .await
        .wrap_err_with(|| format!("reading response from {url}"))?
        .bytes()
        .await?;
    // A manifest requested by digest must hash to that digest, otherwise a
    // registry could serve different content than the pin promises.
    if let Some(expected) = pinned_digest {
        let actual = sha256_digest(&bytes);
        if actual != expected {
            bail!("digest mismatch for {url}: expected {expected}, registry served {actual}");
        }
    }
    let body: serde_json::Value =
        parse_json(&bytes).wrap_err_with(|| format!("parsing JSON response from {url}"))?;
    Ok((body, content_type))
}

/// Retry a transient-failure-prone operation with mise's standard backoff
/// schedule. Transient means connect/timeout/body errors and 5xx/408/429
/// statuses surfaced via `error_for_status`. A macro rather than a generic
/// fn so the operation expression can reborrow `&mut` state (the
/// [`AuthSession`]) on every attempt.
macro_rules! retry_transient {
    ($verb:expr, $url:expr, $op:expr) => {{
        let mut backoff = mise_util::http::default_backoff_strategy(network::http_retries(
            &mise_settings::Settings::get(),
        ));
        let mut attempt = 1;
        loop {
            match $op {
                Ok(v) => break Ok(v),
                Err(err) => {
                    if !mise_util::http::is_transient(&err) {
                        break Err(err);
                    }
                    let Some(delay) = backoff.next() else {
                        break Err(err);
                    };
                    warn!(
                        "{} {} attempt {attempt} failed (transient): {err}; retrying in {delay:?}",
                        $verb, $url
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
            }
        }
    }};
}

/// Request a bearer token, retrying transient failures. The registry chose the URL, and the
/// token that comes back is sent to the registry, so the request carries the registry login the
/// caller put in `headers` or nothing: it goes out with the plain client, which adds no netrc
/// login and no token for the host the URL names. Retries wait out a `429`'s `Retry-After`, and
/// what they log shows no query value of the URL or of a redirect it led to.
async fn get_token(url: &url::Url, headers: &HeaderMap) -> Result<TokenResponse> {
    mise_util::http::retry_async_with_retries(
        "GET",
        url,
        network::http_retries(&mise_settings::Settings::get()),
        || get_token_once(url, headers),
    )
    .await
}

async fn get_token_once(url: &url::Url, headers: &HeaderMap) -> Result<TokenResponse> {
    let resp = HTTP
        .reqwest()?
        .get(url.clone())
        .headers(headers.clone())
        .send()
        .await
        .map_err(redact_error_url)?;
    check_status(&resp)?;
    Ok(buffer_body(resp)
        .await?
        .json()
        .await
        .map_err(redact_error_url)?)
}

/// Download a blob (config or layer) into memory, refreshing auth on `401`
/// (via [`AuthSession::send`]) and retrying transient failures. `pr` shows
/// byte progress for large layers. `size` is what the blob's descriptor
/// declares; a registry that sends more is refused before the digest is
/// checked, so it cannot make mise hold more than the manifest promised.
async fn download_blob(
    session: &mut AuthSession,
    url: &str,
    size: u64,
    pr: Option<&dyn SingleReport>,
) -> Result<Vec<u8>> {
    retry_transient!("GET", url, download_blob_once(session, url, size, pr).await)
}

/// One download attempt: GET the blob through the auth session, streaming
/// chunks into memory and advancing `pr` as they arrive.
async fn download_blob_once(
    session: &mut AuthSession,
    url: &str,
    size: u64,
    pr: Option<&dyn SingleReport>,
) -> Result<Vec<u8>> {
    let resp = session
        .send(|auth| {
            let mut rb = HTTP.reqwest()?.get(url);
            if let Some(a) = auth {
                rb = rb.header("Authorization", a);
            }
            Ok(rb)
        })
        .await
        .wrap_err_with(|| format!("GET {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        // 5xx/408/429 become transient reqwest status errors (retried by the
        // caller); other statuses fall through to a deterministic failure.
        resp.error_for_status_ref()?;
        bail!("fetching blob {url} failed: {}", status.as_u16());
    }
    if let Some(pr) = pr {
        if let Some(len) = resp.content_length() {
            pr.set_length(len);
        }
        pr.set_position(0);
    }
    let too_large =
        || jdx_err::err!("blob {url} is larger than the {size} bytes its descriptor declares");
    if resp.content_length().is_some_and(|len| len > size) {
        return Err(too_large());
    }
    let mut resp = resp;
    let read = async {
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            if (bytes.len() + chunk.len()) as u64 > size {
                return Err(too_large());
            }
            bytes.extend_from_slice(&chunk);
            if let Some(pr) = pr {
                pr.inc(chunk.len() as u64);
            }
        }
        Ok(bytes)
    };
    // The raw client has only an idle read timeout, which a body that trickles
    // in never trips, so the whole read gets the download budget.
    let timeout = network::http_download_timeout(&mise_settings::Settings::get());
    match tokio::time::timeout(timeout, read).await {
        Ok(result) => result,
        Err(_) => bail!(
            "blob {url} timed out after {} (change with `http_download_timeout` or env `MISE_HTTP_DOWNLOAD_TIMEOUT`)",
            mise_util::time::format_duration(timeout)
        ),
    }
}

/// The result of pulling a base image — the config blob and an ordered list
/// of layer descriptors (referenced in the new image manifest we'll build).
pub struct BasePull {
    pub layers: Vec<Descriptor>,
    pub platform: Option<crate::manifest::Platform>,
    /// Parsed config (so the builder can inherit env, cmd, etc.).
    pub config_json: serde_json::Value,
}

pub async fn pull_base_image(
    reference: &str,
    layout: &ImageLayout,
    desired_platform: Option<(&str, &str)>,
    push_destination: Option<&str>,
) -> Result<BasePull> {
    let r = Reference::parse(reference)?;
    let reuse_base = push_destination
        .map(Reference::parse)
        .transpose()?
        .is_some_and(|dest| dest.same_repository(&r));
    let base_url = r.registry_url();

    // Fetch manifest with both OCI and Docker Accept headers. Try anonymously
    // first, then handle 401 by grabbing a bearer token.
    let manifest_url = format!("{base_url}/v2/{}/manifests/{}", r.repository, r.tag);

    let accept = [
        MEDIA_TYPE_OCI_MANIFEST,
        MEDIA_TYPE_DOCKER_MANIFEST,
        MEDIA_TYPE_OCI_INDEX,
        MEDIA_TYPE_DOCKER_MANIFEST_LIST,
    ];

    // Negotiate auth (stored credentials for private images, anonymous
    // tokens otherwise). Auth is challenge-driven per request, so a registry
    // that answers 200 on /v2/ but guards the manifest still works.
    let mut session = AuthSession::new(r.clone(), "pull").await?;

    // Try OCI/Docker manifest or an index (multi-arch).
    let (body, content_type) = fetch_manifest_json(&mut session, &manifest_url, &accept)
        .await
        .wrap_err_with(|| format!("fetching manifest for {reference}"))?;

    let manifest = resolve_manifest(
        body,
        &r,
        base_url.as_str(),
        &mut session,
        desired_platform,
        &content_type,
    )
    .await?;

    // Validate every registry-supplied digest up front — a malicious
    // registry could otherwise return `sha256:../../etc/passwd` and have it
    // slip through the `reuse_base` skip below (which bypasses the digest
    // verification inside `write_blob_with_digest`).
    crate::layout::validate_sha256_digest(&manifest.config.digest)?;
    for layer in &manifest.layers {
        crate::layout::validate_sha256_digest(&layer.digest)?;
    }

    // Download config blob and stream layer blobs into the layout.
    let config_url = format!(
        "{base_url}/v2/{}/blobs/{}",
        r.repository, manifest.config.digest
    );
    let config_bytes = download_blob(&mut session, &config_url, manifest.config.size, None).await?;
    // Preserve the byte-level digest by writing under the exact digest name.
    layout.write_blob_with_digest(&manifest.config.digest, &config_bytes)?;

    let mpr = mise_ui::multi_progress_report::MultiProgressReport::get();
    for layer in &manifest.layers {
        let layer_url = format!("{base_url}/v2/{}/blobs/{}", r.repository, layer.digest);
        // A layer an earlier build left is reused only while it still hashes to its digest: the
        // layout defaults to `./mise-oci`, which the repository the build runs in can ship.
        if reuse_base || layout.has_blob(&layer.digest)? {
            continue;
        }
        let pr = mpr.add(&format!("pull {}", short_digest(&layer.digest)));
        pr.set_length(layer.size);
        // Abandon the progress bar on any failure (download *or* the write
        // below) so a failed layer never leaves a stale in-progress bar.
        let result = async {
            let bytes = download_blob(&mut session, &layer_url, layer.size, Some(&*pr)).await?;
            layout.write_blob_with_digest(&layer.digest, &bytes)
        }
        .await;
        match result {
            Ok(()) => pr.finish(),
            Err(e) => {
                pr.abandon();
                return Err(e);
            }
        }
    }

    let config_json: serde_json::Value = parse_json(&config_bytes)?;
    let platform = config_json
        .get("architecture")
        .and_then(|a| a.as_str())
        .zip(config_json.get("os").and_then(|o| o.as_str()))
        .map(|(arch, os)| crate::manifest::Platform {
            architecture: arch.to_string(),
            os: os.to_string(),
            os_version: None,
            os_features: vec![],
            variant: None,
        });

    Ok(BasePull {
        layers: manifest.layers.clone(),
        platform,
        config_json,
    })
}

/// Given a manifest body (possibly an index with multiple architectures),
/// resolve to a concrete single-image manifest and return its parsed form.
async fn resolve_manifest(
    body: serde_json::Value,
    r: &Reference,
    base_url: &str,
    session: &mut AuthSession,
    desired_platform: Option<(&str, &str)>,
    content_type: &str,
) -> Result<ImageManifest> {
    // The OCI spec marks `mediaType` in the body as SHOULD, not MUST. Some
    // registries omit it, so we also consult the response Content-Type
    // header and a structural fallback (presence of a `manifests` array).
    let body_media_type = body.get("mediaType").and_then(|m| m.as_str()).unwrap_or("");
    let has_manifests_array = body.get("manifests").map(|m| m.is_array()).unwrap_or(false);
    let is_index = body_media_type == MEDIA_TYPE_OCI_INDEX
        || body_media_type == MEDIA_TYPE_DOCKER_MANIFEST_LIST
        || content_type.contains(MEDIA_TYPE_OCI_INDEX)
        || content_type.contains(MEDIA_TYPE_DOCKER_MANIFEST_LIST)
        || (body_media_type.is_empty() && has_manifests_array);

    // If this is an index / manifest list, pick the right child manifest.
    if is_index {
        let manifests = body
            .get("manifests")
            .and_then(|m| m.as_array())
            .cloned()
            .unwrap_or_default();
        let (arch, os) = desired_platform.unwrap_or((std::env::consts::ARCH, std::env::consts::OS));
        let arch = crate::normalize_arch(arch);
        let os = crate::normalize_os(os);
        let picked = manifests.iter().find(|m| {
            let a = m
                .get("platform")
                .and_then(|p| p.get("architecture"))
                .and_then(|a| a.as_str())
                .unwrap_or("");
            let o = m
                .get("platform")
                .and_then(|p| p.get("os"))
                .and_then(|o| o.as_str())
                .unwrap_or("");
            a == arch && o == os
        });
        let picked = picked.ok_or_else(|| {
            jdx_err::err!(
                "no matching platform {arch}/{os} in manifest index for {}",
                r.repository
            )
        })?;
        let digest = picked
            .get("digest")
            .and_then(|d| d.as_str())
            .ok_or_else(|| jdx_err::err!("manifest entry missing digest"))?;
        // Fetched by digest, the manifest is checked against it; a tag here would be trusted
        // as served, and a path could leave the repository.
        crate::layout::validate_sha256_digest(digest)
            .wrap_err_with(|| format!("manifest index for {} names {digest:?}", r.repository))?;
        let manifest_url = format!("{base_url}/v2/{}/manifests/{digest}", r.repository);
        let accept = [MEDIA_TYPE_OCI_MANIFEST, MEDIA_TYPE_DOCKER_MANIFEST];
        let (body, _content_type) = fetch_manifest_json(session, &manifest_url, &accept).await?;
        return parse_single_manifest(body);
    }

    parse_single_manifest(body)
}

fn parse_single_manifest(body: serde_json::Value) -> Result<ImageManifest> {
    let manifest: ImageManifest = serde_json::from_value(body)
        .wrap_err("parsing OCI/Docker manifest; schema v1 manifests are not supported")?;
    Ok(manifest)
}

/// OCI annotation carrying a layer's file name in artifacts made with
/// `oras push` and `podman artifact add`.
const ANNOTATION_TITLE: &str = "org.opencontainers.image.title";
/// `oras push` marks a title-annotated tar layer that is a whole directory.
const ANNOTATION_ORAS_UNPACK: &str = "io.deis.oras.content.unpack";

/// How a layer of a pulled artifact is materialized.
#[derive(Debug, PartialEq)]
enum ArtifactLayerKind {
    /// Raw bytes written to a relative path.
    File(PathBuf),
    /// A tar archive extracted below a relative directory (empty for the root).
    /// The flag says whether it is a filesystem layer whose whiteouts delete
    /// what earlier layers put there; a titled directory is plain content.
    Tar(PathBuf, ExtractionFormat, bool),
}

/// Reduce an annotation title to a relative path made of plain components, so
/// a registry-supplied name can never point outside the destination.
fn artifact_relative_path(title: &str) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for component in Path::new(title).components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => bail!("artifact layer title {title:?} must be a plain relative path"),
        }
    }
    Ok(out)
}

fn tar_format_for_media_type(media_type: &str) -> Option<ExtractionFormat> {
    let base = media_type.split(';').next().unwrap_or(media_type).trim();
    match base {
        "application/vnd.oci.image.layer.v1.tar"
        | "application/vnd.oci.image.layer.nondistributable.v1.tar"
        | "application/vnd.docker.image.rootfs.diff.tar" => Some(ExtractionFormat::Tar),
        "application/vnd.oci.image.layer.v1.tar+gzip"
        | "application/vnd.oci.image.layer.nondistributable.v1.tar+gzip"
        | "application/vnd.docker.image.rootfs.diff.tar.gzip" => Some(ExtractionFormat::TarGz),
        "application/vnd.oci.image.layer.v1.tar+zstd"
        | "application/vnd.oci.image.layer.nondistributable.v1.tar+zstd" => {
            Some(ExtractionFormat::TarZst)
        }
        _ => None,
    }
}

fn classify_artifact_layer(layer: &Descriptor) -> Result<ArtifactLayerKind> {
    let title = layer.annotations.get(ANNOTATION_TITLE);
    let unpack = layer
        .annotations
        .get(ANNOTATION_ORAS_UNPACK)
        .is_some_and(|v| v == "true");
    match (title, tar_format_for_media_type(&layer.media_type)) {
        (Some(title), Some(format)) if unpack => Ok(ArtifactLayerKind::Tar(
            artifact_relative_path(title)?,
            format,
            false,
        )),
        (Some(title), _) => {
            let path = artifact_relative_path(title)?;
            if path.as_os_str().is_empty() {
                bail!("artifact layer title {title:?} does not name a file");
            }
            Ok(ArtifactLayerKind::File(path))
        }
        (None, Some(format)) => Ok(ArtifactLayerKind::Tar(PathBuf::new(), format, true)),
        (None, None) => bail!(
            "artifact layer {} has media type {} and no {ANNOTATION_TITLE} annotation, so mise cannot tell what file it is",
            short_digest(&layer.digest),
            layer.media_type
        ),
    }
}

/// Refuse anything but regular files and directories in an unpacked layer.
/// Task includes follow symlinks, so a link in an artifact could otherwise
/// read (or execute) files outside of it.
fn reject_artifact_links(root: &Path) -> Result<()> {
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        let entry = entry?;
        let file_type = entry.file_type();
        if !file_type.is_file() && !file_type.is_dir() {
            bail!(
                "artifact contains {}, which is not a regular file or directory",
                mise_util::file::display_path(entry.path())
            );
        }
    }
    Ok(())
}

/// A whiteout may only name a single plain entry beside it. `.wh...` would
/// otherwise name `..` and delete above the destination.
fn whiteout_target<'a>(name: &str, hidden: &'a str) -> Result<&'a str> {
    match Path::new(hidden)
        .components()
        .collect::<Vec<_>>()
        .as_slice()
    {
        [Component::Normal(_)] => Ok(hidden),
        _ => bail!("artifact contains an invalid whiteout entry: {name:?}"),
    }
}

/// Copy a vetted layer tree into the destination, keeping file modes.
/// With `whiteouts`, entries named `.wh.<name>` and `.wh..wh..opq` delete what
/// earlier layers put there, as they do for container images; otherwise they
/// are copied like any other file.
fn merge_artifact_tree(from: &Path, to: &Path, whiteouts: bool) -> Result<()> {
    let mut entries = Vec::new();
    for entry in walkdir::WalkDir::new(from).follow_links(false) {
        let entry = entry?;
        let relative = entry.path().strip_prefix(from)?.to_path_buf();
        entries.push((relative, entry.file_type().is_dir()));
    }
    let mut copies = Vec::new();
    for (relative, is_dir) in &entries {
        let name = relative.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let parent = to.join(relative.parent().unwrap_or(Path::new("")));
        if !whiteouts {
            copies.push((relative, is_dir));
        } else if name == ".wh..wh..opq" {
            if parent.is_dir() {
                for child in std::fs::read_dir(&parent)? {
                    mise_util::file::remove_all(child?.path())?;
                }
            }
        } else if let Some(hidden) = name.strip_prefix(".wh.") {
            whiteout_target(name, hidden)?;
            mise_util::file::remove_all(parent.join(hidden))?;
        } else {
            copies.push((relative, is_dir));
        }
    }
    for (relative, is_dir) in copies {
        let target = to.join(relative);
        if *is_dir {
            mise_util::file::create_dir_all(&target)?;
        } else {
            if let Some(parent) = target.parent() {
                mise_util::file::create_dir_all(parent)?;
            }
            std::fs::copy(from.join(relative), &target)
                .wrap_err_with(|| format!("writing {}", mise_util::file::display_path(&target)))?;
        }
    }
    Ok(())
}

/// Pull a generic OCI artifact (as produced by `oras push` or `podman artifact
/// add`, or any image whose layers are tar archives) and unpack its files
/// into `dest`.
///
/// - A layer annotated with `org.opencontainers.image.title` becomes that file.
///   With `io.deis.oras.content.unpack=true` it is a tar archive extracted into
///   the directory of that name instead.
/// - A tar layer without a title is extracted into `dest` itself, applying
///   whiteouts. This is meant for artifacts made of tar layers (e.g.
///   `crane append`), not as a general container-image reader: links and
///   device files are rejected.
///
/// Every blob is verified against the digest in the manifest, and the
/// manifest itself against the reference when it is pinned by digest.
pub async fn pull_artifact(reference: &str, dest: &Path) -> Result<()> {
    let r = Reference::parse(reference)?;
    let base_url = r.registry_url();
    let manifest_url = format!("{base_url}/v2/{}/manifests/{}", r.repository, r.tag);
    let accept = [
        MEDIA_TYPE_OCI_MANIFEST,
        MEDIA_TYPE_DOCKER_MANIFEST,
        MEDIA_TYPE_OCI_INDEX,
        MEDIA_TYPE_DOCKER_MANIFEST_LIST,
    ];
    let mut session = AuthSession::new(r.clone(), "pull").await?;
    let (body, content_type) = fetch_manifest_json(&mut session, &manifest_url, &accept)
        .await
        .wrap_err_with(|| format!("fetching manifest for {reference}"))?;
    let manifest = resolve_manifest(body, &r, &base_url, &mut session, None, &content_type).await?;

    // Classify everything before downloading so an unusable artifact fails
    // without transferring any blobs.
    let mut layers = Vec::with_capacity(manifest.layers.len());
    for layer in &manifest.layers {
        crate::layout::validate_sha256_digest(&layer.digest)?;
        layers.push((layer, classify_artifact_layer(layer)?));
    }
    if layers.is_empty() {
        bail!("{reference} has no layers, so there are no files to pull");
    }

    mise_util::file::create_dir_all(dest)?;
    let scratch = tempfile::tempdir()?;
    for (layer, kind) in layers {
        let url = format!("{base_url}/v2/{}/blobs/{}", r.repository, layer.digest);
        let bytes = download_blob(&mut session, &url, layer.size, None).await?;
        let actual = sha256_digest(&bytes);
        if actual != layer.digest {
            bail!(
                "digest mismatch for {reference}: manifest says {}, registry served {actual}",
                layer.digest
            );
        }
        match kind {
            ArtifactLayerKind::File(path) => {
                let target = dest.join(path);
                if let Some(parent) = target.parent() {
                    mise_util::file::create_dir_all(parent)?;
                }
                mise_util::file::write(&target, &bytes)?;
            }
            ArtifactLayerKind::Tar(dir, format, whiteouts) => {
                // Extract away from `dest` and vet the tree first: `dest` must
                // never hold a link that a later layer's write could follow.
                let name = layer.digest.replace(':', "-");
                let archive = scratch.path().join(&name);
                mise_util::file::write(&archive, &bytes)?;
                let unpacked = scratch.path().join(format!("{name}-tree"));
                mise_util::file::untar(
                    &archive,
                    &unpacked,
                    format,
                    &mise_util::file::ExtractOptions::default(),
                )?;
                reject_artifact_links(&unpacked)?;
                merge_artifact_tree(&unpacked, &dest.join(dir), whiteouts)?;
            }
        }
    }
    Ok(())
}

/// A remote image's manifest and config, including `rootfs.diff_ids`
/// (index-aligned with `manifest.layers`). Used as the layer-reuse cache for
/// `mise oci push`.
#[derive(Debug, Clone)]
pub struct RemoteImage {
    pub manifest: ImageManifest,
    pub diff_ids: Vec<String>,
    pub config: serde_json::Value,
}

/// Fetch the manifest + config diff_ids of `reference` for layer reuse.
///
/// Returns `Ok(None)` when the reference doesn't exist yet (the first push)
/// or points at an image index rather than a single manifest. Other errors
/// propagate — the caller treats them as a cache miss with a warning, since
/// a broken cache lookup should never fail a push.
pub async fn fetch_remote_image(reference: &str) -> Result<Option<RemoteImage>> {
    let r = Reference::parse(reference)?;
    let base_url = r.registry_url();
    let mut session = AuthSession::new(r.clone(), "pull").await?;

    let manifest_url = format!("{base_url}/v2/{}/manifests/{}", r.repository, r.tag);
    // Accept indexes too: a tag maintained with `--update-index` is an image
    // index, and strict registries (GHCR) return 404/"manifest unknown"
    // unless the index media types are in the Accept header — which would
    // otherwise make the index-descent below unreachable there.
    let index_accept = [
        MEDIA_TYPE_OCI_INDEX,
        MEDIA_TYPE_DOCKER_MANIFEST_LIST,
        MEDIA_TYPE_OCI_MANIFEST,
        MEDIA_TYPE_DOCKER_MANIFEST,
    ];
    // Descending into an index entry resolves a single-platform child, so the
    // child fetch only needs the manifest types.
    let manifest_accept = [MEDIA_TYPE_OCI_MANIFEST, MEDIA_TYPE_DOCKER_MANIFEST];
    let resp = session
        .send(|auth| {
            let mut rb = HTTP
                .reqwest()?
                .get(&manifest_url)
                .header("Accept", index_accept.join(", "));
            if let Some(a) = auth {
                rb = rb.header("Authorization", a);
            }
            Ok(rb)
        })
        .await
        .wrap_err_with(|| format!("fetching {manifest_url}"))?;
    match resp.status() {
        StatusCode::OK => {}
        // No previous image under this ref (404), or the ref exists but the
        // registry won't serve it as a single manifest with our Accept
        // headers — both are just "no cache".
        StatusCode::NOT_FOUND => return Ok(None),
        // An auth failure here (private repo we can't read) is also a cache
        // miss rather than a push-stopping error.
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Ok(None),
        s => bail!("fetching {manifest_url} failed: {}", s.as_u16()),
    }
    let mut body: serde_json::Value = parse_json(&buffer_body(resp).await?.bytes().await?)?;
    // An index (multi-arch, e.g. a tag maintained with --update-index):
    // descend into the entry for the build platform so its layers remain
    // reusable.
    if body.get("manifests").map(|m| m.is_array()).unwrap_or(false) {
        // Match the same canonical identity `upsert_platform_manifest` uses,
        // so descent and upsert agree on which entry represents this host's
        // platform (arch/os normalized, arm64 variant filled). The host has
        // no variant / os.version.
        let host =
            platform_identity_parts(std::env::consts::ARCH, std::env::consts::OS, None, None);
        let digest = body
            .get("manifests")
            .and_then(|m| m.as_array())
            .and_then(|entries| {
                entries.iter().find(|e| {
                    let p = e.get("platform");
                    let get = |k: &str| p.and_then(|p| p.get(k)).and_then(|v| v.as_str());
                    let ident = platform_identity_parts(
                        get("architecture").unwrap_or(""),
                        get("os").unwrap_or(""),
                        get("variant"),
                        get("os.version"),
                    );
                    ident == host
                })
            })
            .and_then(|e| e.get("digest"))
            .and_then(|d| d.as_str())
            .map(String::from);
        let Some(digest) = digest else {
            return Ok(None); // no entry for this platform — nothing to reuse
        };
        crate::layout::validate_sha256_digest(&digest)?;
        let child_url = format!("{base_url}/v2/{}/manifests/{digest}", r.repository);
        let (child, _ct) = fetch_manifest_json(&mut session, &child_url, &manifest_accept).await?;
        body = child;
    }
    let manifest: ImageManifest = match serde_json::from_value(body) {
        Ok(m) => m,
        Err(_) => return Ok(None),
    };

    // Same guards as pull_base_image: digests become path/URL components.
    crate::layout::validate_sha256_digest(&manifest.config.digest)?;
    for layer in &manifest.layers {
        crate::layout::validate_sha256_digest(&layer.digest)?;
    }

    let config_url = format!(
        "{base_url}/v2/{}/blobs/{}",
        r.repository, manifest.config.digest
    );
    let config_bytes = download_blob(&mut session, &config_url, manifest.config.size, None).await?;
    let config: serde_json::Value = parse_json(&config_bytes)?;
    let diff_ids: Vec<String> = config
        .get("rootfs")
        .and_then(|r| r.get("diff_ids"))
        .and_then(|d| d.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    if diff_ids.len() != manifest.layers.len() {
        // Malformed remote image — don't reuse anything from it.
        return Ok(None);
    }
    Ok(Some(RemoteImage {
        manifest,
        diff_ids,
        config,
    }))
}

// ---------------------------------------------------------------------------
// Push
// ---------------------------------------------------------------------------

/// Summary of a completed push, for CLI reporting.
pub struct PushSummary {
    pub manifest_digest: String,
    pub uploaded: usize,
    pub skipped: usize,
    /// Blobs satisfied by cross-repository mount (no bytes transferred).
    pub mounted: usize,
    /// Digest of the image index the tag now points at (`--update-index`).
    pub index_digest: Option<String>,
}

/// Blobs above this size stream through one `PATCH`, followed by a zero-length
/// digest-finalizing `PUT`, instead of using a monolithic `PUT`. The body stays
/// disk-streamed without loading the blob into memory.
#[cfg(not(test))]
const STREAMING_UPLOAD_THRESHOLD: u64 = 64 * 1024 * 1024;
#[cfg(test)]
const STREAMING_UPLOAD_THRESHOLD: u64 = 64 * 1024;

/// The standard annotation naming the base image a manifest was built from
/// (written by `mise oci build`). Push uses it to attempt cross-repository
/// blob mounts when the base lives on the same registry.
pub const ANNOTATION_BASE_NAME: &str = "org.opencontainers.image.base.name";

/// Push an OCI image layout directory to a registry reference.
///
/// Uploads only blobs the registry doesn't already have (HEAD check per
/// blob), then PUTs the manifest under the reference's tag (or digest).
/// Base-image blobs hosted on the same registry are cross-repo mounted
/// instead of re-uploaded when possible.
///
/// With `update_index`, the manifest is pushed by digest and the tag is
/// updated to an OCI image index that carries one entry per platform —
/// the existing index's other-platform entries are preserved, so runners
/// of different architectures can each push the same tag and end up with
/// a multi-arch image.
pub async fn push_image(
    image_dir: &Path,
    reference: &str,
    update_index: bool,
) -> Result<PushSummary> {
    jdx_err::ensure!(
        !network::offline(&mise_settings::Settings::get()),
        "offline mode is enabled"
    );
    let r = Reference::parse(reference)?;
    let layout = ImageLayout {
        root: image_dir.to_path_buf(),
    };

    // Resolve the layout's single manifest. `mise oci build` always writes
    // exactly one manifest into index.json.
    let index_bytes = mise_util::file::read(image_dir.join("index.json"))?;
    let index: ImageIndex = serde_json::from_slice(&index_bytes).wrap_err("parsing index.json")?;
    let manifest_desc = match index.manifests.as_slice() {
        [one] => one,
        [] => bail!("{}: index.json lists no manifests", image_dir.display()),
        many => bail!(
            "{}: index.json lists {} manifests; multi-manifest layouts are not supported",
            image_dir.display(),
            many.len()
        ),
    };
    let manifest_bytes = layout.read_blob(&manifest_desc.digest)?;
    let manifest: ImageManifest =
        serde_json::from_slice(&manifest_bytes).wrap_err("parsing image manifest blob")?;

    // Cross-repo mount source: the base image's repository, when it lives on
    // the destination registry (and isn't the destination repo itself).
    let mount_from = manifest
        .annotations
        .get(ANNOTATION_BASE_NAME)
        .and_then(|name| Reference::parse(name).ok())
        .filter(|base| base.registry == r.registry && base.repository != r.repository)
        .map(|base| base.repository);

    // Negotiate auth once up front; individual requests still re-negotiate on
    // a 401 (a registry may 200 on /v2/ yet challenge the push operations).
    // Mounting requires pull access on the source repo, so that scope is
    // requested alongside the destination's pull,push.
    let mut scopes = vec![format!("repository:{}:pull,push", r.repository)];
    if let Some(from) = &mount_from {
        scopes.push(format!("repository:{from}:pull"));
    }
    let session = AuthSession::with_scopes(r.clone(), scopes).await?;
    if !session.has_credential() {
        // Not fatal — local registries accept anonymous pushes — but worth
        // surfacing before a 401 does. For loopback / configured-insecure
        // registries anonymous is the normal case, so don't warn there.
        if is_insecure_registry(&r.registry) {
            debug!(
                "no registry credentials found for {} — pushing anonymously",
                r.registry
            );
        } else {
            warn!(
                "no registry credentials found for {} — pushing anonymously. \
                 Run `docker login {}` (or `podman login`) if the push is rejected.",
                r.registry, r.registry
            );
        }
    }
    let mut pusher = Pusher {
        base_url: r.registry_url(),
        repository: r.repository.clone(),
        session,
        mount_from,
    };

    // Config + layers, deduped (identical layers can legitimately repeat).
    let mut blobs: Vec<&Descriptor> = vec![&manifest.config];
    let mut seen = std::collections::HashSet::new();
    seen.insert(manifest.config.digest.as_str());
    for layer in &manifest.layers {
        if seen.insert(layer.digest.as_str()) {
            blobs.push(layer);
        }
    }

    let mpr = mise_ui::multi_progress_report::MultiProgressReport::get();
    let mut uploaded = 0;
    let mut skipped = 0;
    let mut mounted = 0;
    for desc in blobs {
        crate::layout::validate_sha256_digest(&desc.digest)?;
        if pusher.blob_exists(&desc.digest).await? {
            debug!("blob {} already present, skipping", desc.digest);
            skipped += 1;
            continue;
        }
        // A same-repository base may have been left remote. If HEAD is
        // unsupported (or a blob disappeared), fall back to a verified GET
        // before uploading. This also keeps sparse tool-layer pushes working
        // with registries that cannot answer HEAD requests.
        if !layout.blob_path(&desc.digest).exists() {
            let pr = mpr.add(&format!("pull {}", blob_label(desc)));
            pr.set_length(desc.size);
            let url = format!(
                "{}/v2/{}/blobs/{}",
                pusher.base_url, pusher.repository, desc.digest
            );
            let result = async {
                let bytes = download_blob(&mut pusher.session, &url, desc.size, Some(&*pr)).await?;
                layout.write_blob_with_digest(&desc.digest, &bytes)
            }
            .await;
            match result {
                Ok(()) => pr.finish(),
                Err(err) => {
                    pr.abandon();
                    return Err(err);
                }
            }
        }
        // Arc so the streaming request body (which must be 'static) can
        // advance the progress bar from inside the byte stream.
        let pr: Arc<dyn SingleReport> = Arc::from(mpr.add(&format!("push {}", blob_label(desc))));
        pr.set_length(desc.size);
        // Only base-image layers can be cross-repo mounted from the base repo;
        // the config blob is always freshly generated by the build, so never
        // attempt a mount for it (it would always 202-fall-back and waste a
        // round-trip).
        let allow_mount = desc.digest != manifest.config.digest;
        let outcome = match pusher
            .upload_blob(
                &layout.blob_path(&desc.digest),
                &desc.digest,
                desc.size,
                &pr,
                allow_mount,
            )
            .await
            .wrap_err_with(|| format!("uploading blob {}", desc.digest))
        {
            Ok(outcome) => outcome,
            Err(e) => {
                pr.abandon();
                return Err(e);
            }
        };
        match outcome {
            UploadOutcome::Uploaded => {
                uploaded += 1;
                pr.finish();
            }
            UploadOutcome::Mounted => {
                mounted += 1;
                pr.finish_with_message("mounted from base image repo".into());
            }
        }
    }

    let index_digest = if update_index {
        // Push the platform manifest by digest, then point the tag at an
        // index that includes it alongside any other platforms already there.
        pusher
            .put_manifest(
                &manifest_desc.digest,
                &manifest_desc.media_type,
                &manifest_bytes,
            )
            .await
            .wrap_err_with(|| format!("pushing manifest to {reference}"))?;
        let platform = platform_from_config(&layout, &manifest.config.digest)?;
        let entry = Descriptor {
            media_type: manifest_desc.media_type.clone(),
            size: manifest_bytes.len() as u64,
            digest: manifest_desc.digest.clone(),
            annotations: Default::default(),
            platform: Some(platform),
        };
        let digest = pusher
            .update_tag_index(&r.tag, entry)
            .await
            .wrap_err_with(|| format!("updating image index for {reference}"))?;
        Some(digest)
    } else {
        pusher
            .put_manifest(&r.tag, &manifest_desc.media_type, &manifest_bytes)
            .await
            .wrap_err_with(|| format!("pushing manifest to {reference}"))?;
        None
    };

    Ok(PushSummary {
        manifest_digest: manifest_desc.digest.clone(),
        uploaded,
        skipped,
        mounted,
        index_digest,
    })
}

/// Read the platform out of the image config blob.
fn platform_from_config(
    layout: &ImageLayout,
    config_digest: &str,
) -> Result<crate::manifest::Platform> {
    let config: serde_json::Value = serde_json::from_slice(&layout.read_blob(config_digest)?)?;
    platform_from_config_value(&config)
}

/// Build an index-entry platform from an image config JSON, normalizing
/// arch/os to the OCI-spec values (`amd64`/`arm64`, `linux`) so index entries
/// and the host-comparison in `fetch_remote_image` agree, and preserving
/// `os.version` / `os.features` (relevant for Windows images) rather than
/// dropping them.
fn platform_from_config_value(config: &serde_json::Value) -> Result<crate::manifest::Platform> {
    let get = |k: &str| config.get(k).and_then(|v| v.as_str());
    let architecture = crate::normalize_arch(
        get("architecture").ok_or_else(|| jdx_err::err!("image config has no architecture"))?,
    )
    .to_string();
    let os = crate::normalize_os(get("os").ok_or_else(|| jdx_err::err!("image config has no os"))?)
        .to_string();
    Ok(crate::manifest::Platform {
        architecture,
        os,
        os_version: get("os.version").map(String::from),
        os_features: config
            .get("os.features")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
        variant: get("variant").map(String::from),
    })
}

/// Upsert `entry` into an index's manifest list, replacing any existing entry
/// for the same platform and preserving the rest. Entries without platform
/// info are preserved as-is.
fn upsert_platform_manifest(mut entries: Vec<Descriptor>, entry: Descriptor) -> Vec<Descriptor> {
    let key = |d: &Descriptor| {
        d.platform
            .as_ref()
            .map(platform_identity)
            .unwrap_or_default()
    };
    let entry_key = key(&entry);
    entries.retain(|d| key(d) != entry_key);
    entries.push(entry);
    // Deterministic order so re-pushing the same platforms yields the same
    // index bytes (and digest).
    entries.sort_by_key(key);
    entries
}

/// Canonical identity used to match/dedupe platforms across index entries,
/// consistent between `upsert_platform_manifest` and the index-descent in
/// [`fetch_remote_image`]. Normalizes arch/os to OCI-spec values and fills the
/// implied CPU variant (`arm64` → `v8`) so entries written by different tools
/// compare equal — mise writes no variant, buildx writes `arm64/v8`, and both
/// name the same platform. `os.version` stays in the identity so
/// otherwise-identical Windows platforms don't collide.
///
/// Returned as `(os, architecture, variant, os_version)` so the derived
/// ordering groups by OS then arch.
fn platform_identity(p: &crate::manifest::Platform) -> (String, String, String, String) {
    platform_identity_parts(
        &p.architecture,
        &p.os,
        p.variant.as_deref(),
        p.os_version.as_deref(),
    )
}

fn platform_identity_parts(
    architecture: &str,
    os: &str,
    variant: Option<&str>,
    os_version: Option<&str>,
) -> (String, String, String, String) {
    let arch = crate::normalize_arch(architecture);
    let os = crate::normalize_os(os);
    let variant = match (arch, variant) {
        // arm64's canonical variant is v8; a missing/empty variant means the
        // same platform (containerd's normalization).
        ("arm64", None | Some("") | Some("v8")) => "v8",
        (_, Some(v)) => v,
        (_, None) => "",
    };
    (
        os.to_string(),
        arch.to_string(),
        variant.to_string(),
        os_version.unwrap_or("").to_string(),
    )
}

/// Progress label for a blob: the tool name when the descriptor carries the
/// mise tool annotation, otherwise a shortened digest.
fn blob_label(desc: &Descriptor) -> String {
    desc.annotations
        .get("dev.mise.tool.short")
        .cloned()
        .unwrap_or_else(|| short_digest(&desc.digest).to_string())
}

/// `sha256:<hex>` digest of `bytes`.
fn sha256_digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    format!("sha256:{}", crate::layer::hex_encode(&h.finalize()))
}

/// First 12 hex chars of a `sha256:…` digest, for display.
fn short_digest(digest: &str) -> &str {
    let hex = digest.trim_start_matches("sha256:");
    &hex[..hex.len().min(12)]
}

struct Pusher {
    base_url: String,
    repository: String,
    session: AuthSession,
    /// Repository on the same registry to attempt cross-repo blob mounts
    /// from (the base image's repo, when it matches the destination host).
    mount_from: Option<String>,
}

/// How a blob ended up present in the destination repository.
enum UploadOutcome {
    /// Bytes were transferred.
    Uploaded,
    /// The registry cross-repo mounted it from `mount_from` — no transfer.
    Mounted,
}

impl Pusher {
    /// Returns true only when the registry confirms the blob is present
    /// (`200`). Any other response — `404`, an auth status, or an oddity like
    /// `405 Method Not Allowed` from a proxy that doesn't implement blob
    /// HEAD — is treated as "not present", so the upload proceeds and any
    /// genuine problem surfaces there with a clearer message.
    async fn blob_exists(&mut self, digest: &str) -> Result<bool> {
        let url = format!("{}/v2/{}/blobs/{digest}", self.base_url, self.repository);
        let resp = self
            .session
            .send(|auth| {
                let mut rb = HTTP.reqwest()?.head(&url);
                if let Some(a) = auth {
                    rb = rb.header("Authorization", a);
                }
                Ok(rb)
            })
            .await
            .wrap_err_with(|| format!("HEAD {url}"))?;
        Ok(resp.status() == StatusCode::OK)
    }

    /// Upload one blob, retrying the whole sequence on transient failures.
    /// Progress restarts from the beginning on retry (uploads aren't resumed
    /// across attempts — a fresh upload session is opened each time).
    async fn upload_blob(
        &mut self,
        path: &Path,
        digest: &str,
        size: u64,
        pr: &Arc<dyn SingleReport>,
        allow_mount: bool,
    ) -> Result<UploadOutcome> {
        // Fail early (and clearly) if the blob file is unreadable, rather than
        // letting an empty-body request surface later as a confusing registry
        // digest/upload error with no hint about the real cause.
        std::fs::File::open(path)
            .wrap_err_with(|| format!("opening blob {} for upload", path.display()))?;
        retry_transient!(
            "upload",
            digest,
            self.upload_blob_once(path, digest, size, pr, allow_mount)
                .await
        )
    }

    /// One upload attempt: open an upload session (attempting a cross-repo
    /// mount when a source repo is known and `allow_mount`), then transfer the
    /// bytes — monolithic `PUT` for small blobs, one streaming `PATCH` +
    /// finalizing `PUT` for large ones.
    async fn upload_blob_once(
        &mut self,
        path: &Path,
        digest: &str,
        size: u64,
        pr: &Arc<dyn SingleReport>,
        allow_mount: bool,
    ) -> Result<UploadOutcome> {
        let had_credential = self.session.has_credential();

        // 1. Open an upload session. With mount params, a 201 means the
        // registry satisfied the blob by mounting; a 202 means "mount not
        // possible, here's a regular upload session" (the spec's fallback).
        let mut start_url = url::Url::parse(&format!(
            "{}/v2/{}/blobs/uploads/",
            self.base_url, self.repository
        ))?;
        if let (true, Some(from)) = (allow_mount, &self.mount_from) {
            start_url
                .query_pairs_mut()
                .append_pair("mount", digest)
                .append_pair("from", from);
        }
        let resp = self
            .session
            .send(|auth| {
                let mut rb = HTTP
                    .reqwest()?
                    .post(start_url.as_str())
                    .header("Content-Length", "0");
                if let Some(a) = auth {
                    rb = rb.header("Authorization", a);
                }
                Ok(rb)
            })
            .await
            .wrap_err_with(|| format!("POST {start_url}"))?;
        let status = resp.status();
        match status {
            StatusCode::CREATED => return Ok(UploadOutcome::Mounted),
            StatusCode::ACCEPTED => {}
            s => {
                // Let transient statuses bubble as retryable errors.
                resp.error_for_status_ref()?;
                bail!(
                    "starting blob upload failed: {} {}{}",
                    s.as_u16(),
                    start_url,
                    push_auth_hint(s, had_credential),
                );
            }
        }
        let mut location = self.resolve_location(&resp)?;
        pr.set_position(0);

        // 2. Transfer the bytes.
        if size > STREAMING_UPLOAD_THRESHOLD {
            // A single full-blob PATCH is compatible with registries such as
            // GHCR and ECR that reject or corrupt subsequent non-empty PATCHes.
            let err_slot: UploadErrSlot = Default::default();
            let resp = self
                .session
                .send_upload(|auth| {
                    let watch =
                        UploadWatch::new(network::http_timeout(&mise_settings::Settings::get()));
                    err_slot.lock().unwrap().watch = Some(watch.clone());
                    let request = build_upload_request(
                        HTTP_UPLOAD.reqwest()?.patch(location.as_str()),
                        auth,
                        path,
                        0,
                        size,
                        pr,
                        &err_slot,
                    );
                    Ok(UploadRequest { request, watch })
                })
                .await
                .wrap_err("PATCH blob upload")?;
            check_upload_err(&err_slot, path)?;
            let status = resp.status();
            // Per the OCI dist-spec a PATCH returns 202 Accepted, but AWS ECR
            // answers with 201 Created. Accept both before finalizing below.
            if status != StatusCode::ACCEPTED && status != StatusCode::CREATED {
                resp.error_for_status_ref()?;
                let body = error_body(resp).await;
                bail!(
                    "blob PATCH upload failed: {}{}\n{}",
                    status.as_u16(),
                    push_auth_hint(status, had_credential),
                    body.trim(),
                );
            }
            location = self.resolve_location(&resp).unwrap_or(location);
            // Finalize with ?digest=…
            let mut put_url = location;
            put_url.query_pairs_mut().append_pair("digest", digest);
            let resp = self
                .session
                .send(|auth| {
                    let mut rb = HTTP
                        .reqwest()?
                        .put(put_url.as_str())
                        .header("Content-Length", "0");
                    if let Some(a) = auth {
                        rb = rb.header("Authorization", a);
                    }
                    Ok(rb)
                })
                .await
                .wrap_err("PUT blob upload (finalize)")?;
            let status = resp.status();
            if !status.is_success() {
                resp.error_for_status_ref()?;
                let body = error_body(resp).await;
                bail!(
                    "blob upload failed: {}{}\n{}",
                    status.as_u16(),
                    push_auth_hint(status, had_credential),
                    body.trim(),
                );
            }
        } else {
            // Monolithic PUT with ?digest=…
            let mut put_url = location;
            put_url.query_pairs_mut().append_pair("digest", digest);
            let err_slot: UploadErrSlot = Default::default();
            let resp = self
                .session
                .send(|auth| {
                    Ok(build_upload_request(
                        HTTP.reqwest()?.put(put_url.as_str()),
                        auth,
                        path,
                        0,
                        size,
                        pr,
                        &err_slot,
                    ))
                })
                .await
                .wrap_err("PUT blob upload")?;
            check_upload_err(&err_slot, path)?;
            let status = resp.status();
            if status != StatusCode::CREATED && status != StatusCode::ACCEPTED {
                resp.error_for_status_ref()?;
                let body = error_body(resp).await;
                bail!(
                    "blob upload failed: {}{}\n{}",
                    status.as_u16(),
                    push_auth_hint(status, had_credential),
                    body.trim(),
                );
            }
        }
        Ok(UploadOutcome::Uploaded)
    }

    /// Resolve the `Location` header of an upload-session response against the
    /// registry base URL. `Url::join` handles all the relative-reference forms
    /// a registry or fronting CDN may emit — absolute (`https://…`),
    /// protocol-relative (`//host/…`), and absolute-path (`/v2/…`).
    fn resolve_location(&self, resp: &reqwest::Response) -> Result<url::Url> {
        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| jdx_err::err!("registry returned no Location for blob upload"))?;
        let base = url::Url::parse(&self.base_url)?;
        base.join(location)
            .wrap_err_with(|| format!("resolving upload Location {location:?}"))
    }

    async fn put_manifest(&mut self, tag: &str, media_type: &str, bytes: &[u8]) -> Result<()> {
        let had_credential = self.session.has_credential();
        let url = format!("{}/v2/{}/manifests/{tag}", self.base_url, self.repository);
        let body = bytes.to_vec();
        let resp = self
            .session
            .send(|auth| {
                let mut rb = HTTP
                    .reqwest()?
                    .put(&url)
                    .header("Content-Type", media_type)
                    .body(body.clone());
                if let Some(a) = auth {
                    rb = rb.header("Authorization", a);
                }
                Ok(rb)
            })
            .await
            .wrap_err_with(|| format!("PUT {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = error_body(resp).await;
            bail!(
                "manifest push failed: {} {url}{}\n{}",
                status.as_u16(),
                push_auth_hint(status, had_credential),
                body.trim(),
            );
        }
        Ok(())
    }

    /// Point `tag` at an OCI image index containing `entry` plus whatever
    /// other-platform entries the tag already carries. Returns the digest of
    /// the pushed index.
    ///
    /// NOTE: read-modify-write without registry-side concurrency control (the
    /// Distribution spec has no conditional manifest PUT), so two runners
    /// updating the same tag at the same instant can race — sequence
    /// per-platform pushes in CI when that matters.
    async fn update_tag_index(&mut self, tag: &str, entry: Descriptor) -> Result<String> {
        let existing = self.existing_index_entries(tag).await?;
        let manifests = upsert_platform_manifest(existing, entry);
        let index = ImageIndex {
            schema_version: 2,
            media_type: MEDIA_TYPE_OCI_INDEX.to_string(),
            manifests,
        };
        let bytes = serde_json::to_vec(&index)?;
        let digest = sha256_digest(&bytes);
        self.put_manifest(tag, MEDIA_TYPE_OCI_INDEX, &bytes).await?;
        Ok(digest)
    }

    /// The entries the tag's current image index carries, for merging.
    ///
    ///  - tag doesn't exist → empty
    ///  - tag is an index / manifest list → its entries
    ///  - tag is a single-platform manifest → one entry wrapping it (platform
    ///    read from its config), so `--update-index` can upgrade a
    ///    previously single-arch tag without dropping that platform. If the
    ///    wrap fails, the entry is dropped with a warning rather than
    ///    failing the push, unless the config is over the JSON value limit
    ///    ([`ConfigOverJsonLimit`]).
    async fn existing_index_entries(&mut self, tag: &str) -> Result<Vec<Descriptor>> {
        let url = format!("{}/v2/{}/manifests/{tag}", self.base_url, self.repository);
        let accept = [
            MEDIA_TYPE_OCI_INDEX,
            MEDIA_TYPE_DOCKER_MANIFEST_LIST,
            MEDIA_TYPE_OCI_MANIFEST,
            MEDIA_TYPE_DOCKER_MANIFEST,
        ]
        .join(", ");
        let resp = self
            .session
            .send(|auth| {
                let mut rb = HTTP.reqwest()?.get(&url).header("Accept", &accept);
                if let Some(a) = auth {
                    rb = rb.header("Authorization", a);
                }
                Ok(rb)
            })
            .await
            .wrap_err_with(|| format!("GET {url}"))?;
        match resp.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Ok(vec![]),
            s => bail!("fetching current index for {url} failed: {}", s.as_u16()),
        }
        let content_type = header_str(&resp, "content-type");
        let bytes = buffer_body(resp).await?.bytes().await?;
        let body: serde_json::Value = parse_json(&bytes)?;

        // Already an index — take its entries.
        if body.get("manifests").map(|m| m.is_array()).unwrap_or(false) {
            let index: ImageIndex =
                serde_json::from_slice(&bytes).wrap_err("parsing existing image index")?;
            return Ok(index.manifests);
        }

        // A single-platform manifest: wrap it as an index entry so its
        // platform survives the upgrade to an index.
        match self
            .wrap_single_manifest(&bytes, &body, &content_type)
            .await
        {
            Ok(entry) => Ok(vec![entry]),
            // The platform exists but is too large to read: dropping it would
            // push an index without it, so fail before the tag changes.
            Err(e) if e.downcast_ref::<ConfigOverJsonLimit>().is_some() => Err(e),
            Err(e) => {
                warn!(
                    "could not preserve the existing single-platform manifest at {tag} \
                     in the new index: {e}"
                );
                Ok(vec![])
            }
        }
    }

    /// Build an index entry for a single-platform manifest the tag currently
    /// points at, reading its platform from its config blob.
    async fn wrap_single_manifest(
        &mut self,
        bytes: &[u8],
        body: &serde_json::Value,
        content_type: &str,
    ) -> Result<Descriptor> {
        let digest = sha256_digest(bytes);
        let media_type = body
            .get("mediaType")
            .and_then(|m| m.as_str())
            .map(String::from)
            .unwrap_or_else(|| content_type.to_string());
        let config_digest = body
            .get("config")
            .and_then(|c| c.get("digest"))
            .and_then(|d| d.as_str())
            .ok_or_else(|| jdx_err::err!("manifest has no config digest"))?
            .to_string();
        crate::layout::validate_sha256_digest(&config_digest)?;
        let config_size = body
            .get("config")
            .and_then(|c| c.get("size"))
            .and_then(|s| s.as_u64())
            .ok_or_else(|| jdx_err::err!("manifest has no config size"))?;
        let config_url = format!(
            "{}/v2/{}/blobs/{config_digest}",
            self.base_url, self.repository
        );
        let config_bytes = download_blob(&mut self.session, &config_url, config_size, None).await?;
        mise_util::http::ensure_json_values_bounded(&config_bytes)
            .map_err(|e| jdx_err::Report::new(ConfigOverJsonLimit(format!("{e:#}"))))?;
        let config: serde_json::Value = parse_json(&config_bytes)?;
        let platform = platform_from_config_value(&config)?;
        Ok(Descriptor {
            media_type,
            size: bytes.len() as u64,
            digest,
            annotations: Default::default(),
            platform: Some(platform),
        })
    }
}

/// The config of the manifest a tag points at holds more JSON values than mise
/// reads, so its platform is unknown. Unlike other failures to wrap that
/// manifest, this one stops `--update-index`, which would otherwise replace the
/// tag with an index that lacks a platform it serves.
#[derive(Debug)]
struct ConfigOverJsonLimit(String);

impl std::fmt::Display for ConfigOverJsonLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cannot read the platform of the manifest the tag points at: {}",
            self.0
        )
    }
}

impl std::error::Error for ConfigOverJsonLimit {}

/// State shared with an upload-body closure. It holds any deferred I/O error
/// and, for streaming uploads, the watchdog to advance as chunks are yielded.
#[derive(Default)]
struct UploadBodyState {
    error: Option<std::io::Error>,
    watch: Option<UploadWatch>,
}

type UploadErrSlot = Arc<std::sync::Mutex<UploadBodyState>>;

/// Build a PATCH/PUT upload request whose body streams `len` bytes of `path`
/// starting at `offset`, advancing `pr` as chunks are read off disk.
/// Constructed fresh on every call so the auth-retry inside
/// [`AuthSession::send_upload`] can safely re-send the request; the progress
/// position is reset to `offset` each time so a re-send doesn't double-count.
///
/// If the file can't be reopened (it was validated readable before the upload
/// began, so this means it vanished mid-push), the error is stashed in
/// `err_slot` and a length-consistent empty body is sent. Emitting `body(())`
/// with `Content-Length: 0` — rather than an empty body under the real
/// `Content-Length: len` — is deliberate: a length/body mismatch would leave
/// the registry blocking on bytes that never arrive. The caller checks
/// `err_slot` after the request and surfaces the I/O error.
fn build_upload_request(
    rb: reqwest::RequestBuilder,
    auth: Option<&str>,
    path: &Path,
    offset: u64,
    len: u64,
    pr: &Arc<dyn SingleReport>,
    err_slot: &UploadErrSlot,
) -> reqwest::RequestBuilder {
    use futures_util::StreamExt;
    use std::io::{Seek, SeekFrom};

    // Clear any error from a previous attempt so this call's outcome wins:
    // `AuthSession::send` may invoke this closure twice (retry after 401), and
    // a stale error from the first attempt must not fail a successful retry.
    let watch = {
        let mut state = err_slot.lock().unwrap();
        state.error = None;
        state.watch.clone()
    };

    let mut rb = rb.header("Content-Type", "application/octet-stream");
    if let Some(a) = auth {
        rb = rb.header("Authorization", a);
    }

    let file = std::fs::File::open(path).and_then(|mut f| {
        f.seek(SeekFrom::Start(offset))?;
        Ok(f)
    });
    let file = match file {
        Ok(f) => tokio::fs::File::from_std(f),
        Err(e) => {
            err_slot.lock().unwrap().error = Some(e);
            // Length-consistent empty body so the request completes instead of
            // hanging; the caller turns the stashed error into a clear failure.
            return rb.header("Content-Length", 0).body(Vec::new());
        }
    };
    pr.set_position(offset);
    let pr = pr.clone();
    let stream = tokio_util::io::ReaderStream::new(tokio::io::AsyncReadExt::take(file, len))
        .inspect(move |chunk| {
            if let Ok(c) = chunk {
                pr.inc(c.len() as u64);
                if let Some(watch) = &watch {
                    watch.progressed();
                }
            }
        });
    rb.header("Content-Length", len)
        .body(reqwest::Body::wrap_stream(stream))
}

/// Return an error if an upload-body closure stashed one in `slot`.
fn check_upload_err(slot: &UploadErrSlot, path: &Path) -> Result<()> {
    if let Some(e) = slot.lock().unwrap().error.take() {
        return Err(jdx_err::Report::new(e))
            .wrap_err_with(|| format!("reading blob {} during upload", path.display()));
    }
    Ok(())
}

fn push_auth_hint(status: StatusCode, had_credential: bool) -> &'static str {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN if !had_credential => {
            " — no credentials were found; run `docker login` (or `podman login`) for this registry"
        }
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            " — the stored credentials were rejected or lack push permission \
             (for ghcr.io, the token needs the `write:packages` scope)"
        }
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn read_upload_request(
        socket: tokio::net::TcpStream,
    ) -> (tokio::net::TcpStream, Vec<u8>) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

        let mut reader = BufReader::new(socket);
        let mut content_length = None;
        let mut line = String::new();
        loop {
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; content_length.unwrap()];
        reader.read_exact(&mut body).await.unwrap();
        (reader.into_inner(), body)
    }

    #[tokio::test]
    async fn upload_watch_allows_steady_slow_streams() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (mut socket, body) = read_upload_request(socket).await;
            assert_eq!(body, b"slowslowslow");
            socket
                .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });

        let watch = UploadWatch::new(Duration::from_millis(200));
        let body_watch = watch.clone();
        let body = futures_util::stream::unfold(0, move |chunk| {
            let watch = body_watch.clone();
            async move {
                if chunk == 3 {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(75)).await;
                watch.progressed();
                Some((Ok::<_, std::io::Error>(b"slow".to_vec()), chunk + 1))
            }
        });
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            UploadRequest {
                request: HTTP_UPLOAD
                    .reqwest()
                    .unwrap()
                    .post(format!("http://{address}/upload"))
                    .header("Content-Length", "12")
                    .body(reqwest::Body::wrap_stream(body)),
                watch,
            }
            .send(),
        )
        .await
        .expect("steady upload progress should keep the request alive")
        .unwrap();

        assert_eq!(response.status(), StatusCode::ACCEPTED);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn upload_watch_times_out_a_stalled_stream() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        });

        let watch = UploadWatch::new(Duration::from_millis(100));
        let err = UploadRequest {
            request: HTTP_UPLOAD
                .reqwest()
                .unwrap()
                .post(format!("http://{address}/upload"))
                .header("Content-Length", "1")
                .body(reqwest::Body::wrap_stream(futures_util::stream::pending::<
                    std::result::Result<Vec<u8>, std::io::Error>,
                >())),
            watch,
        }
        .send()
        .await
        .unwrap_err();

        assert!(mise_util::http::is_transient(&err));
        assert!(format!("{err:#}").contains("made no progress"));
        server.abort();
    }

    #[tokio::test]
    async fn upload_watch_times_out_when_the_registry_never_answers() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (_socket, body) = read_upload_request(socket).await;
            assert_eq!(body, b"body");
            tokio::time::sleep(Duration::from_secs(1)).await;
        });

        let watch = UploadWatch::new(Duration::from_millis(100));
        let body_watch = watch.clone();
        let body = futures_util::stream::once(async move {
            body_watch.progressed();
            Ok::<_, std::io::Error>(b"body".to_vec())
        });
        let err = UploadRequest {
            request: HTTP_UPLOAD
                .reqwest()
                .unwrap()
                .post(format!("http://{address}/upload"))
                .header("Content-Length", "4")
                .body(reqwest::Body::wrap_stream(body)),
            watch,
        }
        .send()
        .await
        .unwrap_err();

        assert!(mise_util::http::is_transient(&err));
        assert!(format!("{err:#}").contains("received no response"));
        server.abort();
    }

    #[test]
    fn repository_identity_uses_canonical_registry_endpoint() {
        for (left, right, same) in [
            (
                "docker.io/library/app:base",
                "registry-1.docker.io/library/app:dev",
                true,
            ),
            ("app:base", "registry-1.docker.io/library/app:dev", true),
            (
                "docker.io/library/app:base",
                "registry-1.docker.io/library/other:dev",
                false,
            ),
            (
                "docker.io/library/app:base",
                "example.com/library/app:dev",
                false,
            ),
            ("localhost:5000/app:base", "localhost:5001/app:dev", false),
        ] {
            let left = Reference::parse(left).unwrap();
            let right = Reference::parse(right).unwrap();
            assert_eq!(left.same_repository(&right), same);
            assert_eq!(right.same_repository(&left), same);
        }
    }

    #[tokio::test]
    async fn base_layers_stay_remote_only_for_pushes_to_the_same_repository() {
        use sha2::{Digest, Sha256};

        let mut server = mockito::Server::new_async().await;
        let reference = format!("{}/tools:base", server.host_with_port());
        let destination = format!("{}/tools:dev", server.host_with_port());
        let other_repository = format!("{}/other:dev", server.host_with_port());
        let other_registry = "example.com/tools:dev";
        let td = tempfile::tempdir().unwrap();
        // Resolve the mutable tag twice, with a different layer each time.
        for version in ["first base", "updated base"] {
            let digest = format!(
                "sha256:{}",
                crate::layer::hex_encode(&Sha256::digest(version.as_bytes()))
            );
            let config = serde_json::json!({
                "architecture": "amd64", "os": "linux",
                "rootfs": {"type": "layers", "diff_ids": [digest]}
            })
            .to_string();
            let config_digest = format!(
                "sha256:{}",
                crate::layer::hex_encode(&Sha256::digest(config.as_bytes()))
            );
            let manifest = server.mock("GET", "/v2/tools/manifests/base")
                .with_header("content-type", MEDIA_TYPE_OCI_MANIFEST)
                .with_body(serde_json::json!({
                    "schemaVersion": 2, "mediaType": MEDIA_TYPE_OCI_MANIFEST,
                    "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": config_digest, "size": config.len()},
                    "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar", "digest": digest, "size": version.len()}]
                }).to_string())
                .expect(4).create_async().await;
            let config_get = server
                .mock("GET", format!("/v2/tools/blobs/{config_digest}").as_str())
                .with_body(&config)
                .expect(4)
                .create_async()
                .await;
            let layer_get = server
                .mock("GET", format!("/v2/tools/blobs/{digest}").as_str())
                .with_body(version)
                .expect(3)
                .create_async()
                .await;
            for (i, target) in [
                Some(destination.as_str()),
                None,
                Some(other_repository.as_str()),
                Some(other_registry),
            ]
            .into_iter()
            .enumerate()
            {
                let layout = ImageLayout::init(&td.path().join(format!("{version}-{i}"))).unwrap();
                let pulled = pull_base_image(&reference, &layout, None, target)
                    .await
                    .unwrap();
                assert_eq!(pulled.layers[0].digest, digest);
                assert_eq!(layout.blob_path(&digest).exists(), i != 0);
                assert_eq!(pulled.config_json["rootfs"]["diff_ids"][0], digest);
            }
            manifest.assert_async().await;
            config_get.assert_async().await;
            layer_get.assert_async().await;
        }
    }

    #[tokio::test]
    async fn a_base_layer_already_in_the_layout_is_reused_only_if_it_hashes_to_its_digest() {
        let mut server = mockito::Server::new_async().await;
        let reference = format!("{}/tools:base", server.host_with_port());
        let layer = "genuine base layer";
        let digest = sha256_digest(layer.as_bytes());
        let config = serde_json::json!({
            "architecture": "amd64", "os": "linux",
            "rootfs": {"type": "layers", "diff_ids": [digest]}
        })
        .to_string();
        let config_digest = sha256_digest(config.as_bytes());
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": MEDIA_TYPE_OCI_MANIFEST,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
                       "digest": config_digest, "size": config.len()},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar",
                        "digest": digest, "size": layer.len()}]
        });
        server
            .mock("GET", "/v2/tools/manifests/base")
            .with_header("content-type", MEDIA_TYPE_OCI_MANIFEST)
            .with_body(manifest.to_string())
            .create_async()
            .await;
        server
            .mock("GET", format!("/v2/tools/blobs/{config_digest}").as_str())
            .with_body(&config)
            .create_async()
            .await;
        // fetched in place of the planted file, and not again once the genuine layer is there
        let layer_get = server
            .mock("GET", format!("/v2/tools/blobs/{digest}").as_str())
            .with_body(layer)
            .expect(1)
            .create_async()
            .await;

        let td = tempfile::tempdir().unwrap();
        let layout = ImageLayout::init(td.path()).unwrap();
        // what a repository can ship in the default `./mise-oci`
        std::fs::write(layout.blob_path(&digest), "planted base layer").unwrap();
        for _ in 0..2 {
            pull_base_image(&reference, &layout, None, None)
                .await
                .unwrap();
            assert_eq!(layout.read_blob(&digest).unwrap(), layer.as_bytes());
        }
        layer_get.assert_async().await;
    }

    #[tokio::test]
    async fn a_blob_larger_than_its_descriptor_is_refused() {
        use sha2::{Digest, Sha256};

        let mut server = mockito::Server::new_async().await;
        let reference = format!("{}/tools:base", server.host_with_port());
        let td = tempfile::tempdir().unwrap();
        let layer = b"layer";
        let digest = format!(
            "sha256:{}",
            crate::layer::hex_encode(&Sha256::digest(layer))
        );
        let config = serde_json::json!({
            "architecture": "amd64", "os": "linux",
            "rootfs": {"type": "layers", "diff_ids": [digest]}
        })
        .to_string();
        let config_digest = format!(
            "sha256:{}",
            crate::layer::hex_encode(&Sha256::digest(config.as_bytes()))
        );
        server.mock("GET", "/v2/tools/manifests/base")
            .with_header("content-type", MEDIA_TYPE_OCI_MANIFEST)
            .with_body(serde_json::json!({
                "schemaVersion": 2, "mediaType": MEDIA_TYPE_OCI_MANIFEST,
                "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": config_digest, "size": config.len()},
                "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar", "digest": digest, "size": layer.len()}]
            }).to_string())
            .create_async().await;
        server
            .mock("GET", format!("/v2/tools/blobs/{config_digest}").as_str())
            .with_body(&config)
            .create_async()
            .await;
        // The registry answers the 5-byte layer with far more than that.
        let layer_get = server
            .mock("GET", format!("/v2/tools/blobs/{digest}").as_str())
            .with_body(vec![0; 1024 * 1024])
            .expect(1)
            .create_async()
            .await;

        let layout = ImageLayout::init(&td.path().join("layout")).unwrap();
        let err = pull_base_image(&reference, &layout, None, None)
            .await
            .err()
            .unwrap();
        assert!(
            format!("{err:#}").contains("larger than the 5 bytes its descriptor declares"),
            "{err:#}"
        );
        // Not a transient failure, so not retried.
        layer_get.assert_async().await;
    }

    #[test]
    fn parses_bare_name() {
        let r = Reference::parse("debian").unwrap();
        assert_eq!(r.registry, "docker.io");
        assert_eq!(r.repository, "library/debian");
        assert_eq!(r.tag, "latest");
    }

    #[tokio::test]
    async fn sparse_push_downloads_missing_bytes_when_head_is_unsupported() {
        let mut server = mockito::Server::new_async().await;
        let td = tempfile::tempdir().unwrap();
        let layout = ImageLayout::init(td.path()).unwrap();
        let bytes = b"base layer";
        let source = ImageLayout::init(&td.path().join("source")).unwrap();
        let (digest, size) = source.write_blob(bytes).unwrap();
        let (config_digest, config_size) = layout.write_blob(b"{}").unwrap();
        let manifest: ImageManifest = serde_json::from_value(serde_json::json!({
            "schemaVersion": 2, "mediaType": MEDIA_TYPE_OCI_MANIFEST,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": config_digest, "size": config_size},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar", "digest": digest, "size": size}]
        })).unwrap();
        let (manifest_digest, manifest_size) = layout.write_manifest(&manifest).unwrap();
        layout
            .write_index(&manifest_digest, manifest_size, None, None)
            .unwrap();
        let probe = server
            .mock("GET", "/v2/")
            .with_status(200)
            .create_async()
            .await;
        let config_head = server
            .mock("HEAD", format!("/v2/tools/blobs/{config_digest}").as_str())
            .with_status(200)
            .create_async()
            .await;
        let layer_head = server
            .mock("HEAD", format!("/v2/tools/blobs/{digest}").as_str())
            .with_status(405)
            .create_async()
            .await;
        let layer_get = server
            .mock("GET", format!("/v2/tools/blobs/{digest}").as_str())
            .with_body(bytes)
            .create_async()
            .await;
        let upload = server
            .mock("POST", "/v2/tools/blobs/uploads/")
            .with_status(202)
            .with_header("Location", "/uploads/1")
            .create_async()
            .await;
        let put = server
            .mock("PUT", "/uploads/1")
            .match_query(mockito::Matcher::UrlEncoded(
                "digest".into(),
                digest.clone(),
            ))
            .match_body(bytes.to_vec())
            .with_status(201)
            .create_async()
            .await;
        let manifest_put = server
            .mock("PUT", "/v2/tools/manifests/dev")
            .with_status(201)
            .create_async()
            .await;
        let result = push_image(
            td.path(),
            &format!("{}/tools:dev", server.host_with_port()),
            false,
        )
        .await
        .unwrap();
        assert_eq!(result.uploaded, 1);
        assert_eq!(result.skipped, 1);
        assert_eq!(layout.read_blob(&digest).unwrap(), bytes);
        for mock in [
            probe,
            config_head,
            layer_head,
            layer_get,
            upload,
            put,
            manifest_put,
        ] {
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn large_blob_uses_one_content_range_free_patch() {
        use sha2::{Digest, Sha256};

        let mut server = mockito::Server::new_async().await;
        let td = tempfile::tempdir().unwrap();
        let layout = ImageLayout::init(td.path()).unwrap();
        let config = br#"{}"#;
        let (config_digest, config_size) = layout.write_blob(config).unwrap();

        // Create a sparse blob just above STREAMING_UPLOAD_THRESHOLD (64 KiB
        // under cfg(test)) so the test exercises multi-chunk streaming without
        // hashing and transferring 64 MiB in debug builds.
        let layer_size = STREAMING_UPLOAD_THRESHOLD + 1;
        let zeros = vec![0u8; 64 * 1024];
        let mut hasher = Sha256::new();
        let mut remaining = layer_size;
        while remaining > 0 {
            let len = remaining.min(zeros.len() as u64) as usize;
            hasher.update(&zeros[..len]);
            remaining -= len as u64;
        }
        let layer_digest = format!("sha256:{}", crate::layer::hex_encode(&hasher.finalize()));
        let layer_path = layout.blob_path(&layer_digest);
        std::fs::File::create(layer_path)
            .unwrap()
            .set_len(layer_size)
            .unwrap();

        let manifest: ImageManifest = serde_json::from_value(serde_json::json!({
            "schemaVersion": 2,
            "mediaType": MEDIA_TYPE_OCI_MANIFEST,
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config_size,
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar",
                "digest": layer_digest,
                "size": layer_size,
            }],
        }))
        .unwrap();
        let (manifest_digest, manifest_size) = layout.write_manifest(&manifest).unwrap();
        layout
            .write_index(&manifest_digest, manifest_size, None, None)
            .unwrap();

        let probe = server
            .mock("GET", "/v2/")
            .with_status(200)
            .create_async()
            .await;
        let config_head = server
            .mock("HEAD", format!("/v2/tools/blobs/{config_digest}").as_str())
            .with_status(404)
            .create_async()
            .await;
        let layer_head = server
            .mock("HEAD", format!("/v2/tools/blobs/{layer_digest}").as_str())
            .with_status(404)
            .create_async()
            .await;
        let upload = server
            .mock("POST", "/v2/tools/blobs/uploads/")
            .with_status(202)
            .with_header("Location", "/uploads/1")
            .expect(2)
            .create_async()
            .await;
        let config_put = server
            .mock("PUT", "/uploads/1")
            .match_query(mockito::Matcher::UrlEncoded(
                "digest".into(),
                config_digest.clone(),
            ))
            .match_body(config.to_vec())
            .with_status(201)
            .create_async()
            .await;
        // GHCR-compatible large uploads are exactly one PATCH without
        // Content-Range, then the normal empty digest-finalizing PUT.
        let layer_patch = server
            .mock("PATCH", "/uploads/1")
            .match_header(
                "content-length",
                mockito::Matcher::Exact(layer_size.to_string()),
            )
            .match_header("content-range", mockito::Matcher::Missing)
            .with_status(202)
            .with_header("Location", "/uploads/1")
            .expect(1)
            .create_async()
            .await;
        let layer_finalize = server
            .mock("PUT", "/uploads/1")
            .match_query(mockito::Matcher::UrlEncoded(
                "digest".into(),
                layer_digest.clone(),
            ))
            .match_header("content-length", "0")
            .with_status(201)
            .create_async()
            .await;
        let manifest_put = server
            .mock("PUT", "/v2/tools/manifests/dev")
            .with_status(201)
            .create_async()
            .await;

        let result = push_image(
            td.path(),
            &format!("{}/tools:dev", server.host_with_port()),
            false,
        )
        .await
        .unwrap();
        assert_eq!(result.uploaded, 2);
        for mock in [
            probe,
            config_head,
            layer_head,
            upload,
            config_put,
            layer_patch,
            layer_finalize,
            manifest_put,
        ] {
            mock.assert_async().await;
        }
    }

    fn layer(media_type: &str, annotations: &[(&str, &str)]) -> Descriptor {
        Descriptor {
            media_type: media_type.to_string(),
            size: 1,
            digest: format!("sha256:{}", "0".repeat(64)),
            annotations: annotations
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            platform: None,
        }
    }

    #[test]
    fn classifies_artifact_layers() {
        let title = "org.opencontainers.image.title";
        assert_eq!(
            classify_artifact_layer(&layer("text/x-shellscript", &[(title, "sub/build")])).unwrap(),
            ArtifactLayerKind::File(PathBuf::from("sub/build"))
        );
        // oras stores plain files with the tar media type; without `unpack` it is still a file.
        assert_eq!(
            classify_artifact_layer(&layer(
                "application/vnd.oci.image.layer.v1.tar",
                &[(title, "tasks.toml")]
            ))
            .unwrap(),
            ArtifactLayerKind::File(PathBuf::from("tasks.toml"))
        );
        assert_eq!(
            classify_artifact_layer(&layer(
                "application/vnd.oci.image.layer.v1.tar+gzip",
                &[(title, "dir"), ("io.deis.oras.content.unpack", "true")]
            ))
            .unwrap(),
            ArtifactLayerKind::Tar(PathBuf::from("dir"), ExtractionFormat::TarGz, false)
        );
        assert_eq!(
            classify_artifact_layer(&layer("application/vnd.oci.image.layer.v1.tar+gzip", &[]))
                .unwrap(),
            ArtifactLayerKind::Tar(PathBuf::new(), ExtractionFormat::TarGz, true)
        );
        assert!(classify_artifact_layer(&layer("text/plain", &[])).is_err());
    }

    #[test]
    fn artifact_titles_cannot_escape_the_destination() {
        assert_eq!(
            artifact_relative_path("./a/b").unwrap(),
            PathBuf::from("a/b")
        );
        assert!(artifact_relative_path("../evil").is_err());
        assert!(artifact_relative_path("a/../../evil").is_err());
        assert!(artifact_relative_path("/etc/passwd").is_err());
        let title = "org.opencontainers.image.title";
        assert!(classify_artifact_layer(&layer("text/plain", &[(title, ".")])).is_err());
    }

    #[tokio::test]
    async fn pulls_titled_file_layers_from_an_artifact() {
        let mut server = mockito::Server::new_async().await;
        let script = b"#!/usr/bin/env bash\necho hi\n";
        let toml = b"[hello]\nrun = 'echo hello'\n";
        let script_digest = sha256_digest(script);
        let toml_digest = sha256_digest(toml);
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": MEDIA_TYPE_OCI_MANIFEST,
            "artifactType": "application/vnd.example.tasks",
            "config": {
                "mediaType": "application/vnd.oci.empty.v1+json",
                "digest": format!("sha256:{}", "4".repeat(64)),
                "size": 2
            },
            "layers": [
                {"mediaType": "text/x-shellscript", "digest": script_digest, "size": script.len(),
                 "annotations": {"org.opencontainers.image.title": "scripts/build"}},
                {"mediaType": "application/toml", "digest": toml_digest, "size": toml.len(),
                 "annotations": {"org.opencontainers.image.title": "tasks.toml"}}
            ]
        });
        let probe = server
            .mock("GET", "/v2/")
            .with_status(200)
            .create_async()
            .await;
        let manifest_mock = server
            .mock("GET", "/v2/tasks/catalog/manifests/v1")
            .with_header("content-type", MEDIA_TYPE_OCI_MANIFEST)
            .with_body(manifest.to_string())
            .create_async()
            .await;
        let script_mock = server
            .mock(
                "GET",
                format!("/v2/tasks/catalog/blobs/{script_digest}").as_str(),
            )
            .with_body(script)
            .create_async()
            .await;
        let toml_mock = server
            .mock(
                "GET",
                format!("/v2/tasks/catalog/blobs/{toml_digest}").as_str(),
            )
            .with_body(toml)
            .create_async()
            .await;
        let dest = tempfile::tempdir().unwrap();
        pull_artifact(
            &format!("{}/tasks/catalog:v1", server.host_with_port()),
            &dest.path().join("out"),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(dest.path().join("out/scripts/build")).unwrap(),
            script
        );
        assert_eq!(
            std::fs::read(dest.path().join("out/tasks.toml")).unwrap(),
            toml
        );
        for mock in [probe, manifest_mock, script_mock, toml_mock] {
            mock.assert_async().await;
        }
    }

    /// A registry may redirect blob downloads to storage on another host. A
    /// `401` from that host names a token realm of its own choosing, and the
    /// registry login must not be sent there.
    #[tokio::test]
    async fn blob_redirect_target_does_not_get_the_registry_login() {
        let mut registry = mockito::Server::new_async().await;
        let mut storage = mockito::Server::new_async().await;
        let blob = format!("/v2/team/tasks/blobs/sha256:{}", "a".repeat(64));
        registry
            .mock("GET", blob.as_str())
            .with_status(307)
            .with_header("location", &format!("{}/blobs/a", storage.url()))
            .create_async()
            .await;
        storage
            .mock("GET", "/blobs/a")
            .with_status(401)
            .with_header(
                "www-authenticate",
                &format!("Bearer realm=\"{}/token\",service=\"cdn\"", storage.url()),
            )
            .create_async()
            .await;
        let token = storage
            .mock("GET", mockito::Matcher::Regex("^/token".to_string()))
            .with_body(r#"{"token":"stolen"}"#)
            .expect(0)
            .create_async()
            .await;
        let mut session = AuthSession {
            reference: Reference::parse(&format!("{}/team/tasks:v1", registry.host_with_port()))
                .unwrap(),
            credential: Some(Credential {
                username: "alice".to_string(),
                secret: "hunter2".to_string(),
            }),
            scopes: vec!["repository:team/tasks:pull".to_string()],
            authorization: None,
        };

        let err = download_blob_once(&mut session, &format!("{}{blob}", registry.url()), 8, None)
            .await
            .unwrap_err();

        assert!(format!("{err:#}").contains("401"), "{err:#}");
        assert_eq!(session.authorization, None);
        token.assert_async().await;
    }

    /// A single-platform tag whose config is too large to read is not wrapped
    /// into an index without its platform: reading the entries fails, so
    /// `--update-index` stops before it writes the tag. A config that is only
    /// malformed is still dropped with a warning.
    #[tokio::test]
    async fn existing_platform_over_the_json_limit_fails_the_index_update() {
        let mut server = mockito::Server::new_async().await;
        let too_many = ",".repeat(mise_util::http::MAX_JSON_VALUES + 1);
        let mut entries = vec![];
        for (tag, config) in [("big", too_many.as_str()), ("bad", "not json")] {
            let digest = sha256_digest(config.as_bytes());
            server
                .mock("GET", format!("/v2/tools/manifests/{tag}").as_str())
                .with_header("content-type", MEDIA_TYPE_OCI_MANIFEST)
                .with_body(
                    serde_json::json!({
                        "schemaVersion": 2, "mediaType": MEDIA_TYPE_OCI_MANIFEST,
                        "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
                                   "digest": digest, "size": config.len()},
                        "layers": []
                    })
                    .to_string(),
                )
                .create_async()
                .await;
            server
                .mock("GET", format!("/v2/tools/blobs/{digest}").as_str())
                .with_body(config)
                .create_async()
                .await;
            let mut pusher = Pusher {
                base_url: server.url(),
                repository: "tools".to_string(),
                session: AuthSession {
                    reference: Reference::parse(&format!(
                        "{}/tools:{tag}",
                        server.host_with_port()
                    ))
                    .unwrap(),
                    credential: None,
                    scopes: vec!["repository:tools:pull,push".to_string()],
                    authorization: None,
                },
                mount_from: None,
            };
            entries.push(pusher.existing_index_entries(tag).await);
        }
        let err = entries.remove(0).unwrap_err();
        assert!(
            err.downcast_ref::<ConfigOverJsonLimit>().is_some(),
            "{err:#}"
        );
        assert!(entries.remove(0).unwrap().is_empty());
    }

    /// A token service that redirects to a signed URL and is rate limited there: the error the
    /// retry logs hides the signature and keeps the wait the service asked for.
    #[tokio::test]
    async fn a_token_error_hides_the_signed_url_and_keeps_retry_after() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/token")
            .with_status(302)
            .with_header(
                "location",
                &format!("{}/signed?X-Amz-Signature=sig-1234", server.url()),
            )
            .create_async()
            .await;
        server
            .mock("GET", mockito::Matcher::Regex("^/signed".to_string()))
            .with_status(429)
            .with_header("retry-after", "10")
            .create_async()
            .await;
        let url = url::Url::parse(&format!("{}/token", server.url())).unwrap();

        let err = get_token_once(&url, &HeaderMap::new()).await.unwrap_err();

        let shown = format!("{err:#}");
        assert!(!shown.contains("sig-1234"), "{shown}");
        assert!(shown.contains("retry-after: 10s"), "{shown}");
        assert!(mise_util::http::is_transient(&err));
    }

    #[tokio::test]
    async fn an_identity_token_does_not_follow_a_redirect() {
        let mut service = mockito::Server::new_async().await;
        let mut other = mockito::Server::new_async().await;
        service
            .mock("POST", "/token")
            .with_status(307)
            .with_header("location", &format!("{}/token", other.url()))
            .create_async()
            .await;
        let elsewhere = other
            .mock("POST", "/token")
            .with_body(r#"{"access_token": "stolen"}"#)
            .expect(0)
            .create_async()
            .await;
        let login = Credential {
            username: "<token>".to_string(),
            secret: "identity".to_string(),
        };

        let realm = format!("{}/token", service.url());
        let err = fetch_bearer_token(&realm, None, &[], Some(&login))
            .await
            .unwrap_err();

        assert!(err.to_string().contains("redirects"), "{err:#}");
        elsewhere.assert_async().await;
    }

    #[tokio::test]
    async fn pull_artifact_rejects_a_blob_that_does_not_match_its_digest() {
        let mut server = mockito::Server::new_async().await;
        let digest = sha256_digest(b"expected");
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": MEDIA_TYPE_OCI_MANIFEST,
            "config": {"mediaType": "application/vnd.oci.empty.v1+json",
                       "digest": format!("sha256:{}", "4".repeat(64)), "size": 2},
            "layers": [{"mediaType": "text/plain", "digest": digest, "size": 8,
                        "annotations": {"org.opencontainers.image.title": "tasks.toml"}}]
        });
        server
            .mock("GET", "/v2/")
            .with_status(200)
            .create_async()
            .await;
        server
            .mock("GET", "/v2/tasks/catalog/manifests/v1")
            .with_header("content-type", MEDIA_TYPE_OCI_MANIFEST)
            .with_body(manifest.to_string())
            .create_async()
            .await;
        server
            .mock("GET", format!("/v2/tasks/catalog/blobs/{digest}").as_str())
            .with_body("tampered")
            .create_async()
            .await;
        let dest = tempfile::tempdir().unwrap();
        let err = pull_artifact(
            &format!("{}/tasks/catalog:v1", server.host_with_port()),
            &dest.path().join("out"),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("digest mismatch"), "{err:#}");
        assert!(!dest.path().join("out/tasks.toml").exists());
    }

    #[tokio::test]
    async fn pull_artifact_verifies_a_digest_pinned_manifest() {
        let mut server = mockito::Server::new_async().await;
        let pinned = sha256_digest(b"the manifest the pin promises");
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": MEDIA_TYPE_OCI_MANIFEST,
            "config": {"mediaType": "application/vnd.oci.empty.v1+json",
                       "digest": format!("sha256:{}", "4".repeat(64)), "size": 2},
            "layers": [{"mediaType": "text/plain", "digest": sha256_digest(b"x"), "size": 1,
                        "annotations": {"org.opencontainers.image.title": "tasks.toml"}}]
        });
        server
            .mock("GET", "/v2/")
            .with_status(200)
            .create_async()
            .await;
        server
            .mock(
                "GET",
                format!("/v2/tasks/catalog/manifests/{pinned}").as_str(),
            )
            .with_header("content-type", MEDIA_TYPE_OCI_MANIFEST)
            .with_body(manifest.to_string())
            .create_async()
            .await;
        let dest = tempfile::tempdir().unwrap();
        let err = pull_artifact(
            &format!("{}/tasks/catalog@{pinned}", server.host_with_port()),
            &dest.path().join("out"),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("digest mismatch"), "{err:#}");
    }

    #[tokio::test]
    async fn pull_artifact_rejects_an_index_entry_that_is_not_a_digest() {
        // An index pinned by digest names its manifests by digest too. An entry that names a
        // tag would let the registry serve whatever that tag points at under the pin.
        let mut server = mockito::Server::new_async().await;
        let index = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": MEDIA_TYPE_OCI_INDEX,
            "manifests": [{
                "mediaType": MEDIA_TYPE_OCI_MANIFEST,
                "digest": "stable",
                "size": 2,
                "platform": {
                    "architecture": crate::normalize_arch(std::env::consts::ARCH),
                    "os": crate::normalize_os(std::env::consts::OS),
                }
            }]
        })
        .to_string();
        let pinned = sha256_digest(index.as_bytes());
        server
            .mock("GET", "/v2/")
            .with_status(200)
            .create_async()
            .await;
        server
            .mock(
                "GET",
                format!("/v2/tasks/catalog/manifests/{pinned}").as_str(),
            )
            .with_header("content-type", MEDIA_TYPE_OCI_INDEX)
            .with_body(index)
            .create_async()
            .await;
        let by_tag = server
            .mock("GET", "/v2/tasks/catalog/manifests/stable")
            .with_header("content-type", MEDIA_TYPE_OCI_MANIFEST)
            .with_body("{}")
            .expect(0)
            .create_async()
            .await;
        let dest = tempfile::tempdir().unwrap();
        let err = pull_artifact(
            &format!("{}/tasks/catalog@{pinned}", server.host_with_port()),
            &dest.path().join("out"),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("stable"), "{err:#}");
        by_tag.assert_async().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pull_artifact_never_writes_through_a_symlink_from_an_earlier_layer() {
        let mut server = mockito::Server::new_async().await;
        let outside = tempfile::tempdir().unwrap();

        let mut tar_bytes = Vec::new();
        {
            let mut builder = jdx_tar::Builder::new(&mut tar_bytes);
            let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            builder
                .append_link(&mut header, "link", outside.path())
                .unwrap();
            builder.finish().unwrap();
        }
        let payload = b"pwned";
        let tar_digest = sha256_digest(&tar_bytes);
        let payload_digest = sha256_digest(payload);
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": MEDIA_TYPE_OCI_MANIFEST,
            "config": {"mediaType": "application/vnd.oci.empty.v1+json",
                       "digest": format!("sha256:{}", "4".repeat(64)), "size": 2},
            "layers": [
                {"mediaType": "application/vnd.oci.image.layer.v1.tar",
                 "digest": tar_digest, "size": tar_bytes.len()},
                {"mediaType": "text/plain", "digest": payload_digest, "size": payload.len(),
                 "annotations": {"org.opencontainers.image.title": "link/pwned"}}
            ]
        });
        server
            .mock("GET", "/v2/")
            .with_status(200)
            .create_async()
            .await;
        server
            .mock("GET", "/v2/tasks/catalog/manifests/v1")
            .with_header("content-type", MEDIA_TYPE_OCI_MANIFEST)
            .with_body(manifest.to_string())
            .create_async()
            .await;
        server
            .mock(
                "GET",
                format!("/v2/tasks/catalog/blobs/{tar_digest}").as_str(),
            )
            .with_body(tar_bytes)
            .create_async()
            .await;
        server
            .mock(
                "GET",
                format!("/v2/tasks/catalog/blobs/{payload_digest}").as_str(),
            )
            .with_body(payload)
            .create_async()
            .await;
        let dest = tempfile::tempdir().unwrap();
        let result = pull_artifact(
            &format!("{}/tasks/catalog:v1", server.host_with_port()),
            &dest.path().join("out"),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[test]
    fn merging_a_layer_applies_whiteouts() {
        let td = tempfile::tempdir().unwrap();
        let dest = td.path().join("dest");
        let layer = td.path().join("layer");
        std::fs::create_dir_all(dest.join("sub")).unwrap();
        std::fs::write(dest.join("old"), "old").unwrap();
        std::fs::write(dest.join("keep"), "keep").unwrap();
        std::fs::write(dest.join("sub/a"), "a").unwrap();
        std::fs::create_dir_all(layer.join("sub")).unwrap();
        std::fs::write(layer.join(".wh.old"), "").unwrap();
        std::fs::write(layer.join("sub/.wh..wh..opq"), "").unwrap();
        std::fs::write(layer.join("sub/b"), "b").unwrap();

        merge_artifact_tree(&layer, &dest, true).unwrap();

        assert!(!dest.join("old").exists());
        assert!(!dest.join(".wh.old").exists());
        assert!(dest.join("keep").exists());
        assert!(!dest.join("sub/a").exists());
        assert_eq!(std::fs::read_to_string(dest.join("sub/b")).unwrap(), "b");
        assert!(!dest.join("sub/.wh..wh..opq").exists());
    }

    #[test]
    fn titled_directory_layers_keep_whiteout_named_files() {
        let td = tempfile::tempdir().unwrap();
        let dest = td.path().join("dest");
        let layer = td.path().join("layer");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::create_dir_all(&layer).unwrap();
        std::fs::write(dest.join("build"), "earlier").unwrap();
        std::fs::write(layer.join(".wh.build"), "literal").unwrap();

        merge_artifact_tree(&layer, &dest, false).unwrap();

        assert_eq!(
            std::fs::read_to_string(dest.join("build")).unwrap(),
            "earlier"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join(".wh.build")).unwrap(),
            "literal"
        );
    }

    #[test]
    fn whiteouts_must_name_a_single_plain_entry() {
        for name in [".wh...", ".wh..", ".wh.", ".wh.a/b", ".wh./etc"] {
            let hidden = name.strip_prefix(".wh.").unwrap();
            assert!(whiteout_target(name, hidden).is_err(), "{name}");
        }
        assert_eq!(whiteout_target(".wh.build", "build").unwrap(), "build");
    }

    // Windows drops trailing dots from file names, so these entries cannot be
    // created there; the check above covers the names themselves.
    #[cfg(unix)]
    #[test]
    fn whiteouts_cannot_delete_outside_the_destination() {
        let td = tempfile::tempdir().unwrap();
        let dest = td.path().join("parent/dest");
        let layer = td.path().join("layer");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(td.path().join("parent/sibling"), "keep").unwrap();
        std::fs::create_dir_all(&layer).unwrap();
        for name in [".wh...", ".wh..", ".wh."] {
            std::fs::write(layer.join(name), "").unwrap();
            assert!(merge_artifact_tree(&layer, &dest, true).is_err(), "{name}");
            std::fs::remove_file(layer.join(name)).unwrap();
        }
        assert!(td.path().join("parent/sibling").exists());
        assert!(dest.exists());
    }

    #[test]
    fn parses_tag() {
        let r = Reference::parse("debian:bookworm-slim").unwrap();
        assert_eq!(r.repository, "library/debian");
        assert_eq!(r.tag, "bookworm-slim");
    }

    #[test]
    fn parses_custom_registry() {
        let r = Reference::parse("ghcr.io/jdx/mise:v1").unwrap();
        assert_eq!(r.registry, "ghcr.io");
        assert_eq!(r.repository, "jdx/mise");
        assert_eq!(r.tag, "v1");
    }

    #[test]
    fn parses_digest_reference() {
        let digest = "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let r = Reference::parse(&format!("ubuntu@{digest}")).unwrap();
        assert_eq!(r.registry, "docker.io");
        assert_eq!(r.repository, "library/ubuntu");
        assert_eq!(r.tag, digest);
    }

    #[test]
    fn parses_tag_and_digest_reference() {
        // Tag + digest: the digest wins, and the tag must NOT leak into the
        // repository (it corrupted the auth scope and the manifests URL).
        let digest = "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let r =
            Reference::parse(&format!("cgr.dev/chainguard/wolfi-base:latest@{digest}")).unwrap();
        assert_eq!(r.registry, "cgr.dev");
        assert_eq!(r.repository, "chainguard/wolfi-base");
        assert_eq!(r.tag, digest);
    }

    #[test]
    fn parses_digest_reference_with_registry_port() {
        // The port's ':' must not be mistaken for a tag separator when
        // stripping the tag half of a digest reference.
        let digest = "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let r = Reference::parse(&format!("localhost:5000/img@{digest}")).unwrap();
        assert_eq!(r.registry, "localhost:5000");
        assert_eq!(r.repository, "img");
        assert_eq!(r.tag, digest);
    }

    #[test]
    fn registry_host_strips_port_and_brackets() {
        assert_eq!(registry_host("registry.lan:5000"), "registry.lan");
        assert_eq!(registry_host("registry.lan"), "registry.lan");
        assert_eq!(registry_host("[::1]:5000"), "::1");
        assert_eq!(registry_host("10.0.0.8:5000"), "10.0.0.8");
    }

    #[test]
    fn insecure_registry_entries_match_exact_or_bare_host() {
        let entries = vec!["registry.lan:5000".to_string(), "10.0.0.8".to_string()];
        // exact host:port entry
        assert!(is_insecure_registry_in("registry.lan:5000", &entries));
        // bare-host entry matches any port on that host
        assert!(is_insecure_registry_in("10.0.0.8:5000", &entries));
        assert!(is_insecure_registry_in("10.0.0.8", &entries));
        // a host:port entry does not cover other ports
        assert!(!is_insecure_registry_in("registry.lan:9999", &entries));
        assert!(!is_insecure_registry_in("ghcr.io", &entries));
        // loopback needs no entry
        assert!(is_insecure_registry_in("localhost:5000", &[]));
    }

    #[test]
    fn loopback_registries_use_http() {
        assert!(is_loopback_registry("localhost:5000"));
        assert!(is_loopback_registry("127.0.0.1:5000"));
        assert!(is_loopback_registry("[::1]:5000"));
        assert!(!is_loopback_registry("ghcr.io"));
        assert!(!is_loopback_registry("registry.example.com:5000"));
        assert_eq!(
            Reference::parse("localhost:5000/me/dev:v1")
                .unwrap()
                .registry_url(),
            "http://localhost:5000"
        );
        assert_eq!(
            Reference::parse("ghcr.io/me/dev:v1")
                .unwrap()
                .registry_url(),
            "https://ghcr.io"
        );
    }

    fn platform_entry(arch: &str, os: &str, digest: &str) -> Descriptor {
        Descriptor {
            media_type: MEDIA_TYPE_OCI_MANIFEST.to_string(),
            size: 1,
            digest: digest.to_string(),
            annotations: Default::default(),
            platform: Some(crate::manifest::Platform {
                architecture: arch.to_string(),
                os: os.to_string(),
                os_version: None,
                os_features: vec![],
                variant: None,
            }),
        }
    }

    #[test]
    fn upsert_replaces_same_platform_and_preserves_others() {
        let existing = vec![
            platform_entry("amd64", "linux", "sha256:old-amd64"),
            platform_entry("arm64", "linux", "sha256:arm64"),
        ];
        let out = upsert_platform_manifest(
            existing,
            platform_entry("amd64", "linux", "sha256:new-amd64"),
        );
        assert_eq!(out.len(), 2);
        let digests: Vec<&str> = out.iter().map(|d| d.digest.as_str()).collect();
        assert!(digests.contains(&"sha256:new-amd64"));
        assert!(digests.contains(&"sha256:arm64"));
        assert!(!digests.contains(&"sha256:old-amd64"));
    }

    #[test]
    fn upsert_distinguishes_platforms_by_os_version() {
        // Two windows entries differing only by os.version must not collide.
        let win = |ver: &str, digest: &str| Descriptor {
            media_type: MEDIA_TYPE_OCI_MANIFEST.to_string(),
            size: 1,
            digest: digest.to_string(),
            annotations: Default::default(),
            platform: Some(crate::manifest::Platform {
                architecture: "amd64".to_string(),
                os: "windows".to_string(),
                os_version: Some(ver.to_string()),
                os_features: vec![],
                variant: None,
            }),
        };
        let out = upsert_platform_manifest(
            vec![win("10.0.20348", "sha256:2022")],
            win("10.0.17763", "sha256:2019"),
        );
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn upsert_treats_arm64_no_variant_as_v8() {
        // mise writes arm64 with no variant; buildx writes arm64/v8. Pushing
        // the former must replace the latter, not add a duplicate.
        let with_variant = Descriptor {
            media_type: MEDIA_TYPE_OCI_MANIFEST.to_string(),
            size: 1,
            digest: "sha256:buildx-arm64v8".to_string(),
            annotations: Default::default(),
            platform: Some(crate::manifest::Platform {
                architecture: "arm64".to_string(),
                os: "linux".to_string(),
                os_version: None,
                os_features: vec![],
                variant: Some("v8".to_string()),
            }),
        };
        let out = upsert_platform_manifest(
            vec![with_variant],
            platform_entry("arm64", "linux", "sha256:mise-arm64"),
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].digest, "sha256:mise-arm64");
    }

    #[test]
    fn platform_identity_normalizes_arch() {
        // A config using the Rust-style arch name matches the normalized host.
        assert_eq!(
            platform_identity_parts("x86_64", "linux", None, None),
            platform_identity_parts("amd64", "linux", None, None)
        );
        assert_eq!(
            platform_identity_parts("aarch64", "linux", None, None),
            platform_identity_parts("arm64", "linux", Some("v8"), None)
        );
    }

    #[test]
    fn upsert_is_deterministically_ordered() {
        let a = upsert_platform_manifest(
            vec![platform_entry("arm64", "linux", "sha256:a")],
            platform_entry("amd64", "linux", "sha256:b"),
        );
        let b = upsert_platform_manifest(
            vec![platform_entry("amd64", "linux", "sha256:b")],
            platform_entry("arm64", "linux", "sha256:a"),
        );
        let order = |v: &[Descriptor]| v.iter().map(|d| d.digest.clone()).collect::<Vec<_>>();
        assert_eq!(order(&a), order(&b));
    }

    #[test]
    fn parses_bearer_challenge() {
        let www = r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io""#;
        match parse_auth_challenge(www) {
            Some(AuthChallenge::Bearer { realm, service }) => {
                assert_eq!(realm, "https://auth.docker.io/token");
                assert_eq!(service.as_deref(), Some("registry.docker.io"));
            }
            _ => panic!("expected bearer challenge"),
        }
    }

    #[test]
    fn parses_basic_challenge() {
        assert!(matches!(
            parse_auth_challenge(r#"Basic realm="registry""#),
            Some(AuthChallenge::Basic)
        ));
    }

    #[test]
    fn bearer_challenge_without_realm_is_none() {
        assert!(parse_auth_challenge("Bearer service=\"x\"").is_none());
        assert!(parse_auth_challenge("Negotiate").is_none());
    }

    #[test]
    fn bearer_challenge_preserves_commas_inside_quotes() {
        // A realm query string and an echoed scope both contain commas that a
        // naive split(',') would truncate at.
        let www = r#"Bearer realm="https://auth.example.com/token?a=1,b=2",service="reg,istry",scope="repository:me/app:pull,push""#;
        match parse_auth_challenge(www) {
            Some(AuthChallenge::Bearer { realm, service }) => {
                assert_eq!(realm, "https://auth.example.com/token?a=1,b=2");
                assert_eq!(service.as_deref(), Some("reg,istry"));
            }
            _ => panic!("expected bearer challenge"),
        }
    }

    #[test]
    fn challenge_params_handle_unquoted_and_spaced_values() {
        let params = parse_challenge_params(r#" realm=https://x/token , service="y" "#);
        assert_eq!(
            params[0],
            ("realm".to_string(), "https://x/token".to_string())
        );
        assert_eq!(params[1], ("service".to_string(), "y".to_string()));
    }

    #[test]
    fn parses_digest_reference_with_registry() {
        let digest = "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let r = Reference::parse(&format!("ghcr.io/foo/bar@{digest}")).unwrap();
        assert_eq!(r.registry, "ghcr.io");
        assert_eq!(r.repository, "foo/bar");
        assert_eq!(r.tag, digest);
    }
}
