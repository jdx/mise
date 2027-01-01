use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use jdx_err::{Report, Result, WrapErr, bail, ensure, err};
use regex::Regex;
use reqwest::StatusCode;
use reqwest::header::{
    ACCEPT_ENCODING, AUTHORIZATION, CONTENT_RANGE, CONTENT_TYPE, COOKIE, DATE, ETAG, HeaderMap,
    HeaderName, HeaderValue, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE, LAST_MODIFIED,
    PROXY_AUTHORIZATION, RANGE,
};
use reqwest::{ClientBuilder, IntoUrl, Method, Response, ResponseBuilderExt};
use serde::{Deserialize, Serialize};
use std::sync::LazyLock as Lazy;
use tokio::io::AsyncWriteExt;
use tokio::sync::OnceCell;
use url::Url;

use crate::file::display_path;
use crate::netrc;
use crate::progress::SingleReport;
use crate::redactions::redact_url_userinfo;
use crate::time::format_duration;
use crate::{env, file};
use mise_settings::Settings;

mod cas;
pub mod decode_limit;

pub static HTTP: Lazy<Client> = Lazy::new(|| {
    Client::new_shared(
        crate::network::http_timeout(&Settings::get()),
        ClientKind::Http,
    )
});

/// HTTP client for streaming request bodies that can take longer than
/// `http_timeout` to transmit.
///
/// It keeps HTTP's connection timeout and redirect policy but omits reqwest's
/// read timeout. Reqwest starts that timer before a streaming request body has
/// finished sending, so applying it here would abort a healthy slow upload
/// before the server can send its response.
pub static HTTP_UPLOAD: Lazy<Client> = Lazy::new(|| {
    Client::new_shared_without_read_timeout(
        crate::network::http_timeout(&Settings::get()),
        ClientKind::Http,
    )
});

pub static HTTP_FETCH: Lazy<Client> = Lazy::new(|| {
    Client::new_shared(
        crate::network::configured_fetch_remote_versions_timeout(&Settings::get()),
        ClientKind::Fetch,
    )
});

/// Follows HTTPS-to-HTTP redirects, which [`HTTP`] refuses. Private so the only
/// way to use it is [`download_file_checksum_pinned`], which rejects the bytes
/// unless they match a checksum the caller already holds; the transport then
/// adds nothing to the integrity of the result. Mirror redirectors need this:
/// `ftpmirror.gnu.org`, the URL of every GNU formula, sends some regions to
/// plain-HTTP mirrors. Unix-only, like its one caller, brew source builds.
#[cfg(unix)]
static HTTP_CHECKSUM_PINNED: Lazy<Client> = Lazy::new(|| {
    Client::new_shared_with(
        crate::network::http_timeout(&Settings::get()),
        ClientKind::Http,
        Downgrade::FollowChecksumPinned,
    )
});

/// In-memory cache for HTTP text responses, useful for requests that are repeated
/// during a single operation (e.g., fetching SHASUMS256.txt for multiple platforms).
/// Each URL gets its own OnceCell to ensure concurrent requests for the same URL
/// wait for the first fetch to complete rather than all fetching simultaneously.
type CachedResult = Arc<OnceCell<Result<String, CachedFailure>>>;
static HTTP_CACHE: Lazy<Mutex<HashMap<String, CachedResult>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
/// Origins that returned a hard connection failure during a prefer-offline
/// process. Keep the original error text so a short-circuited request remains
/// actionable rather than hiding the reason the circuit opened.
static UNAVAILABLE_HTTP_HOSTS: Lazy<Mutex<HashMap<String, String>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
type RetryStateHandle = Arc<Mutex<RetryState>>;

/// A failed [`HttpClient::get_text_cached`] request, kept as text so every
/// caller of the URL can share it, along with whether it ever reached the
/// server so [`is_unreachable`] still recognizes it.
#[derive(Clone, Debug)]
struct CachedFailure {
    message: String,
    unreachable: bool,
}

impl std::fmt::Display for CachedFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CachedFailure {}

#[derive(Debug)]
struct UnavailableHttpHost {
    origin: String,
    cause: String,
}

impl std::fmt::Display for UnavailableHttpHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "HTTP host {} is unavailable after an earlier connection failure: {}",
            self.origin, self.cause
        )
    }
}

impl std::error::Error for UnavailableHttpHost {}

struct RetryState {
    headers: HeaderMap,
    use_netrc: bool,
    netrc_replacement_only: bool,
}

fn new_retry_state(headers: &HeaderMap, netrc_replacement_only: bool) -> RetryStateHandle {
    Arc::new(Mutex::new(RetryState {
        headers: headers.clone(),
        use_netrc: true,
        netrc_replacement_only,
    }))
}

/// `headers` with the credentials an earlier attempt settled on: a refreshed
/// token, or none once a token was rejected. Only Authorization is taken from the
/// saved state, which also holds that attempt's own Range and conditional headers.
fn with_saved_authorization(headers: &HeaderMap, retry_state: &RetryStateHandle) -> HeaderMap {
    let mut headers = headers.clone();
    match retry_state.lock().unwrap().headers.get(AUTHORIZATION) {
        Some(value) => {
            headers.insert(AUTHORIZATION, value.clone());
        }
        None => {
            headers.remove(AUTHORIZATION);
        }
    }
    headers
}

/// The headers and send options for the next attempt, which an earlier attempt
/// may have changed (a refreshed token, netrc turned off).
fn attempt_options(
    retry_state: &RetryStateHandle,
    error_for_status: bool,
) -> (HeaderMap, SendOnceOptions) {
    let (headers, use_netrc, netrc_replacement_only) = {
        let state = retry_state.lock().unwrap();
        (
            state.headers.clone(),
            state.use_netrc,
            state.netrc_replacement_only,
        )
    };
    let mut options = SendOnceOptions::new(Some(retry_state.clone()), use_netrc);
    options.netrc_replacement_only = netrc_replacement_only;
    let options = if error_for_status {
        options
    } else {
        options.allow_error_status()
    };
    (headers, options)
}

/// The headers and options for the https attempt after the http one could not
/// reach the server. A retry inside the http attempt may have settled on other
/// credentials first (netrc turned off after its login earned a 401, a refreshed
/// or dropped token) before it failed, so the https attempt starts from those.
fn https_fallback_attempt(
    headers: &HeaderMap,
    mut options: SendOnceOptions,
) -> (HeaderMap, SendOnceOptions) {
    let Some(retry_state) = options.retry_state.clone() else {
        return (headers.clone(), options);
    };
    let headers = with_saved_authorization(headers, &retry_state);
    options.use_netrc &= retry_state.lock().unwrap().use_netrc;
    (headers, options)
}

/// The parts of a request that stay fixed across retry attempts.
struct RetryableRequest<'a> {
    method: Method,
    url: Url,
    headers: &'a HeaderMap,
    verb_label: &'a str,
    retries: i64,
    error_for_status: bool,
}

#[derive(Clone)]
struct SendOnceOptions {
    use_netrc: bool,
    /// Apply netrc only when a URL replacement moved the request to another host.
    netrc_replacement_only: bool,
    retry_github_oauth_401: bool,
    error_for_status: bool,
    allow_range_not_satisfiable: bool,
    retry_state: Option<RetryStateHandle>,
}

impl SendOnceOptions {
    fn check_response(&self, response: Response) -> Result<Response> {
        if self.error_for_status
            && !(self.allow_range_not_satisfiable
                && response.status() == StatusCode::RANGE_NOT_SATISFIABLE)
        {
            check_status(&response)?;
        }
        Ok(response)
    }

    fn new(retry_state: Option<RetryStateHandle>, use_netrc: bool) -> Self {
        Self {
            use_netrc,
            netrc_replacement_only: false,
            retry_github_oauth_401: true,
            error_for_status: true,
            allow_range_not_satisfiable: false,
            retry_state,
        }
    }

    fn allow_error_status(mut self) -> Self {
        self.error_for_status = false;
        self
    }

    fn allow_range_not_satisfiable(mut self) -> Self {
        self.allow_range_not_satisfiable = true;
        self
    }

    fn recursive_retry(&self) -> Self {
        Self {
            use_netrc: false,
            netrc_replacement_only: false,
            retry_github_oauth_401: false,
            error_for_status: self.error_for_status,
            allow_range_not_satisfiable: self.allow_range_not_satisfiable,
            retry_state: self.retry_state.clone(),
        }
    }
}

/// Initial HTTP/2 flow-control windows; see `Client::_new_with`.
const HTTP2_STREAM_WINDOW: u32 = 32 * 1024 * 1024;
const HTTP2_CONNECTION_WINDOW: u32 = 64 * 1024 * 1024;

const PARTIAL_DOWNLOAD_STATE_VERSION: u8 = 3;
const PARTIAL_DOWNLOAD_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
enum DownloadValidator {
    Etag(String),
    LastModified {
        value: String,
        response_date: String,
    },
}

impl DownloadValidator {
    fn as_header_value(&self) -> &str {
        match self {
            Self::Etag(value) | Self::LastModified { value, .. } => value,
        }
    }

    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Etag(a), Self::Etag(b)) => a == b,
            (Self::LastModified { value: a, .. }, Self::LastModified { value: b, .. }) => a == b,
            _ => false,
        }
    }

    fn is_valid(&self) -> bool {
        match self {
            Self::Etag(value) => is_strong_entity_tag(value),
            Self::LastModified {
                value,
                response_date,
            } => is_strong_last_modified(value, response_date),
        }
    }
}

/// Whether a download may use the store. With `locked` or `paranoid` only a
/// pinned one may: the checksum is checked after the download, so a store that
/// was restored or shared can't change what gets installed, while an unpinned
/// download has nothing to check a kept file against.
fn cache_allowed(pin: Option<&str>) -> bool {
    let settings = Settings::get();
    settings.download_cache
        && (pin.is_some() || !(settings.locked || settings.paranoid.provenance()))
}

/// Whether a download of `url` pinned to `pin` would be answered from the store,
/// which needs no request. A kept file is found only under the URL it came from,
/// and is hashed here: a damaged one is dropped and does not count.
pub(crate) fn is_download_kept(url: &str, pin: &str) -> bool {
    cache_allowed(Some(pin))
        && Url::parse(url)
            .ok()
            .and_then(|url| cas::lookup_pin(pin, url.as_str()))
            .is_some_and(|hit| hit.verified().is_some())
}

/// How a download may use the store of finished downloads.
#[derive(Clone, Copy)]
struct CacheMode<'a> {
    /// The checksum the tool pinned, as `algo:hex`.
    pin: Option<&'a str>,
    enabled: bool,
}

/// How a download was satisfied.
struct Fetched {
    metadata: DownloadFileMetadata,
    /// A stored file answered the request, so nothing was written to the
    /// destination.
    stored: Option<PathBuf>,
    /// The validator that came with a complete response, for keeping it.
    validator: Option<DownloadValidator>,
    request_hash: String,
    /// The URL requested, which a kept file is pinned under.
    url: String,
}

/// Optional limits for a stored download.
#[derive(Clone, Copy, Debug, Default)]
pub struct DownloadOptions {
    pub max_bytes: Option<u64>,
    /// Cap the configured retry budget when the caller has an alternative URL.
    pub max_retries: Option<i64>,
    /// Give up on a server that sends almost nothing over a window this long,
    /// when the caller has an alternative URL. Without it, a server that
    /// trickles bytes is waited for until `http_download_timeout`.
    pub slow_window: Option<Duration>,
}

impl DownloadOptions {
    /// For one of several servers that have the same file: a single attempt,
    /// given up after [`alternative_timeout`] without real progress.
    pub fn with_alternatives() -> Self {
        Self {
            max_retries: Some(0),
            slow_window: Some(alternative_timeout()),
            ..Default::default()
        }
    }
}

/// How long to wait for a server when another one has the same file: a third of
/// `http_timeout`, 10 seconds by default.
pub fn alternative_timeout() -> Duration {
    crate::network::http_timeout(&Settings::get()) / 3
}

/// How long a download may take and how much it may write.
#[derive(Clone)]
struct DownloadLimits {
    /// For every attempt and backoff delay together.
    time: Duration,
    /// More fails the download. `None` for files that are streamed to disk
    /// and never read into memory whole.
    bytes: Option<u64>,
    /// Whether netrc may still be sent, shared by every attempt and restart of
    /// the download so a login the server rejected is not sent again.
    netrc: RetryStateHandle,
    retries: i64,
    /// See [`DownloadOptions::slow_window`].
    slow_window: Option<Duration>,
}

impl DownloadLimits {
    fn new(options: DownloadOptions, headers: &HeaderMap) -> Self {
        let settings = Settings::get();
        let retries = settings.http_retries;
        Self {
            time: crate::network::http_download_timeout(&settings),
            bytes: options.max_bytes,
            netrc: new_retry_state(headers, false),
            retries: retries.min(options.max_retries.unwrap_or(retries)),
            slow_window: options.slow_window,
        }
    }
}

/// What every attempt is told, and what an attempt learned beyond the bytes it
/// wrote.
#[derive(Default)]
struct AttemptOutcome {
    /// The most bytes the download may write.
    max_bytes: Option<u64>,
    /// The validator of the stored copy, sent so the server can confirm it.
    cond: Option<DownloadValidator>,
    /// The server confirmed the stored copy is current; nothing was written.
    not_modified: std::sync::atomic::AtomicBool,
    /// The validator that came with a complete response, for keeping it.
    validator: Mutex<Option<DownloadValidator>>,
    /// Whether netrc may still be sent; see [`DownloadLimits::netrc`].
    netrc: Option<RetryStateHandle>,
}

#[derive(Debug)]
struct DownloadSizeMismatch {
    expected: u64,
    actual: u64,
}

impl std::fmt::Display for DownloadSizeMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "downloaded file size mismatch: expected {} bytes, got {}",
            self.expected, self.actual
        )
    }
}

impl std::error::Error for DownloadSizeMismatch {}

/// A GitHub 403 that is really a rate limit.
///
/// GitHub answers an exhausted rate limit with 403, not 429, so without this
/// marker such a response is indistinguishable from a deterministic "you may
/// not do that" and [`is_transient`] declines to retry it — even though
/// `http_retries` documents 429 as retryable. Carrying the whole message means
/// the marker changes classification without changing what the user reads.
#[derive(Debug)]
struct GithubRateLimited(String);

impl std::fmt::Display for GithubRateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GithubRateLimited {}

/// A GitHub 401, or a 403 that is not a rate limit: what the request asked for
/// needs a token, or one that may do more. It carries the whole message, which
/// has no `reqwest::Error` to read the status from.
#[derive(Debug)]
struct GithubRefused(String);

impl std::fmt::Display for GithubRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GithubRefused {}

/// Whether GitHub refused a request for want of a token, or of a permission the
/// token does not have. Not for a rate limit, nor for what a mirror answered,
/// unless its URL is one of GitHub's API (`/api/v3/`): that passes on what GitHub
/// says.
pub fn is_github_refusal(err: &Report) -> bool {
    // GitHub does not always send the headers that tell a secondary limit.
    err.downcast_ref::<GithubRefused>()
        .is_some_and(|refused| !refused.0.contains("secondary rate limit"))
}

/// A response whose status is outside HTTP's 100–599 range.
///
/// reqwest's `error_for_status` only flags 4xx and 5xx, so a status such as
/// 618 passes as success and its body is taken for the content asked for.
/// GitHub's release-asset CDN answers some downloads with `618 jwt:expired`
/// when the signed redirect it just issued has already lapsed; mise then saved
/// that body as the artifact and failed later on a checksum or JSON parse.
/// A fresh request gets a fresh redirect, so [`is_transient`] retries this.
#[derive(Debug)]
struct NonstandardStatus {
    status: StatusCode,
    url: Url,
}

impl std::fmt::Display for NonstandardStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "HTTP status {} is not a valid response for {}",
            self.status.as_u16(),
            self.url
        )
    }
}

impl std::error::Error for NonstandardStatus {}

fn is_nonstandard_status(status: StatusCode) -> bool {
    !(100..600).contains(&status.as_u16())
}

/// Longest `Retry-After` the retry loop will wait out. Past this, retrying
/// within the backoff schedule only adds requests to a limiter that is still
/// blocking us, so the 429 is returned for the caller to fall back on.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

/// A 429 that told us how long to wait. Wraps the status error, so
/// [`error_code`] still sees the 429, and carries the message so what the user
/// reads is unchanged apart from the wait.
#[derive(Debug)]
struct RetryAfter {
    wait: Duration,
    message: String,
}

impl std::fmt::Display for RetryAfter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} (retry-after: {}s)",
            self.message,
            self.wait.as_secs()
        )
    }
}

/// How long to sleep before retrying: the scheduled backoff, or the wait the
/// server asked for if that is longer.
fn retry_delay(backoff: Duration, err: &Report) -> Duration {
    err.downcast_ref::<RetryAfter>()
        .map_or(backoff, |retry_after| backoff.max(retry_after.wait))
}

/// The error for a response whose status is not a success, as a request through [`Client`]
/// reports it: the URL in it has no credentials (see [`redact_error_url`]), and a 429 carries
/// its `Retry-After`, which [`retry_async_with_retries`] waits out.
pub fn check_status(response: &Response) -> Result<()> {
    if let Err(err) = response.error_for_status_ref().map_err(redact_error_url) {
        return Err(match retry_after(response) {
            Some(wait) => {
                let message = err.to_string();
                Report::new(err).wrap_err(RetryAfter { wait, message })
            }
            None => err.into(),
        });
    }
    if is_nonstandard_status(response.status()) {
        let mut url = response.url().clone();
        redact_url(&mut url);
        return Err(NonstandardStatus {
            status: response.status(),
            url,
        }
        .into());
    }
    Ok(())
}

/// The wait a 429 asked for, in delay-seconds form. An HTTP-date, which no
/// host we talk to sends, is ignored and the normal backoff applies.
fn retry_after(response: &Response) -> Option<Duration> {
    if response.status() != StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PartialDownloadState {
    version: u8,
    request_hash: String,
    validator: DownloadValidator,
    total_size: Option<u64>,
    effective_filename: Option<String>,
}

/// Safe response metadata exposed to download callers.
///
/// This intentionally contains only the final URL's decoded path basename.
/// Query strings, fragments, credentials, and the complete URL are never
/// persisted in resumable download state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DownloadFileMetadata {
    pub effective_filename: Option<String>,
}

type SharedDownload =
    std::sync::Arc<tokio::sync::OnceCell<(tempfile::TempDir, DownloadFileMetadata)>>;
static INVOCATION_DOWNLOADS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, SharedDownload>>,
> = std::sync::LazyLock::new(Default::default);

// Bound retained scratch space, excluding transfers still borrowed by callers.
// Active transfers are bounded by their callers' jobs limit and remain shared.
fn prune_shared_downloads(
    downloads: &mut std::collections::HashMap<String, SharedDownload>,
    max_bytes: u64,
    max_entries: usize,
) {
    let size = |entry: &SharedDownload| {
        entry
            .get()
            .and_then(|(directory, _)| {
                std::fs::metadata(directory.path().join("artifact"))
                    .ok()
                    .map(|m| m.len())
            })
            .unwrap_or(0)
    };
    let mut bytes: u64 = downloads.values().map(size).sum();
    let mut count = downloads.len();
    downloads.retain(|_, entry| {
        if (bytes > max_bytes || count > max_entries) && Arc::strong_count(entry) == 1 {
            bytes = bytes.saturating_sub(size(entry));
            count -= 1;
            false
        } else {
            true
        }
    });
}

/// The [`INVOCATION_DOWNLOADS`] entry for a download through `client`. The tool
/// scope is part of it: a download made for a tool from global config may have
/// carried netrc credentials that the work of a project tool does not get
/// ([`crate::untrusted_hosts::netrc_denied`]), so that work must not be handed
/// its result.
fn invocation_download_key(
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
    options: DownloadOptions,
) -> String {
    format!(
        "{client:p}:{}:{options:?}:{:?}",
        download_request_hash(url, headers),
        crate::untrusted_hosts::current_tool_scope()
    )
}

/// The [`HTTP_CACHE`] entry for a text request. Responses can depend on the
/// credentials (a token may select a repository), so the headers are part of it,
/// as a digest so the values are never kept in memory as plain text. So is the
/// tool scope, for the reason [`invocation_download_key`] gives and its reverse: a
/// body fetched without credentials for a project tool must not be handed to the
/// later work of a global tool, which would have sent them.
fn text_cache_key(url: &Url, headers: &HeaderMap) -> String {
    let scope = crate::untrusted_hosts::current_tool_scope();
    if headers.is_empty() {
        format!("{url}\n{scope:?}")
    } else {
        format!("{url}\n{scope:?}\n{}", header_digest(headers))
    }
}

/// Own temporary shared artifacts for this command, including cancellation paths.
pub struct InvocationDownloads;

impl Drop for InvocationDownloads {
    fn drop(&mut self) {
        release_invocation_downloads();
    }
}

/// Deletes this process's staged downloads. Call it before replacing the process with
/// `exec()`, which runs no destructors, so [`InvocationDownloads`] never gets to.
pub fn release_invocation_downloads() {
    INVOCATION_DOWNLOADS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    let scratch = INVOCATION_SCRATCH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(scratch) = scratch {
        scratch.remove();
    }
    let claimed: Vec<InvocationScratch> = CLAIMED_SCRATCH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain()
        .filter_map(|(_, scratch)| scratch)
        .collect();
    for scratch in claimed {
        scratch.remove();
    }
}

/// This process's folder under `invocation-downloads`, with the lock that marks it in use.
///
/// Folder `<name>` is owned by whoever holds the lock on `<name>.lock` beside it. The
/// lock is taken before the folder exists and the OS drops it when the process ends,
/// however it ends: by `exec()` (the file is opened close-on-exec), by a signal, or by
/// `process::exit`. So a later mise can tell a dead process's folder from a live one
/// and delete it, which destructors alone cannot do after a kill or an `exec()`.
struct InvocationScratch {
    dir: PathBuf,
    lock_path: PathBuf,
    lock: fslock::LockFile,
}

impl InvocationScratch {
    /// Claims a new folder, then deletes what dead processes left.
    fn claim(root: &Path, unlocked_max_age: Duration) -> Result<Self> {
        // Claims and sweeps take turns. A sweep that ran while a claim sat between
        // creating its lock file and locking it would take the new file for a dead
        // owner's: it could delete the file and, through a handle it still held to it,
        // the folder the owner then created. Folders are only ever claimed under this
        // lock, so whatever lock a sweep can take here belongs to a dead process.
        let mut claims = fslock::LockFile::open(&root.join(CLAIMS_LOCK))?;
        claims.lock()?;
        let lock_path = tempfile::Builder::new()
            .prefix("p")
            .suffix(".lock")
            .tempfile_in(root)?
            .into_temp_path()
            .keep()?;
        let mut lock = fslock::LockFile::open(&lock_path)?;
        ensure!(
            lock.try_lock()?,
            "could not lock {}",
            display_path(&lock_path)
        );
        let dir = scratch_dir_for(&lock_path);
        std::fs::create_dir(&dir)?;
        sweep_abandoned_scratch(root, &lock_path, unlocked_max_age);
        Ok(Self {
            dir,
            lock_path,
            lock,
        })
    }

    /// Whether this claim still holds its folder. Cache pruning and `mise cache clear` can
    /// delete the folder or its lock file under a long-running process. A lost lock file
    /// is put back and locked again, so later sweeps keep treating the folder as live and
    /// the downloads already staged in it stay usable. A lost folder cannot be restored.
    fn still_held(&mut self, root: &Path) -> Result<bool> {
        // Under the claims lock, like a claim, so no sweep runs between the checks below
        // or sees a put-back lock file unlocked.
        let mut claims = fslock::LockFile::open(&root.join(CLAIMS_LOCK))?;
        claims.lock()?;
        if !self.dir.is_dir() {
            return Ok(false);
        }
        // Opening creates the file if it is gone. The path may also name a different file
        // than the one this claim locked: one a sweep recreated after pruning unlinked
        // ours. Locking through a new handle tells them apart: it fails while the file
        // at the path is the one this claim holds, and succeeds on any other, which then
        // becomes this claim's lock.
        let mut lock = fslock::LockFile::open(&self.lock_path)?;
        if lock.try_lock()? {
            self.lock = lock;
        }
        Ok(true)
    }

    fn remove(self) {
        let removed = remove_scratch_dir(&self.dir);
        // Windows cannot delete a file another handle has open, so unlock first.
        drop(self.lock);
        // Keep the unlocked lock file if the folder is still there, so the next sweep
        // retries it rather than waiting a day to treat it as lockless.
        if removed {
            let _ = std::fs::remove_file(&self.lock_path);
        }
    }
}

static INVOCATION_SCRATCH: Mutex<Option<InvocationScratch>> = Mutex::new(None);

/// This process's folders under roots other than `invocation-downloads`, by root.
static CLAIMED_SCRATCH: Lazy<Mutex<HashMap<PathBuf, Option<InvocationScratch>>>> =
    Lazy::new(Default::default);

/// This process's folder under `root`, claimed as the download staging folder is: held
/// through a lock for as long as the process runs, deleted when it exits
/// ([`release_invocation_downloads`]), and deleted by a later claim under `root` once its
/// process is gone, however it ended. Nothing else should delete it, so `root` belongs
/// outside cache pruning: its folders are in use for as long as their lock is held, which
/// no file time shows.
pub fn claimed_scratch(root: &Path) -> Result<PathBuf> {
    let mut slots = CLAIMED_SCRATCH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    scratch_in(slots.entry(root.to_path_buf()).or_default(), root)
}

/// Held while a process claims a staging folder or sweeps abandoned ones. It is not a
/// folder and has no `.lock` extension, so sweeps pass over it.
const CLAIMS_LOCK: &str = ".claims";

/// Folders with no lock file beside them were left by mise versions that staged
/// downloads straight under `invocation-downloads`. Such a version may still be running,
/// so only delete them once no download could plausibly still be using them.
const UNLOCKED_SCRATCH_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// The folder this process stages its downloads in, created on first use. Creating it
/// also deletes what dead processes left, so the sweep costs nothing for commands that
/// download nothing.
pub fn invocation_scratch() -> Result<PathBuf> {
    scratch_in(
        &mut INVOCATION_SCRATCH.lock().unwrap(),
        &invocation_downloads_root(),
    )
}

/// `MISE_CACHE_DIR/invocation-downloads`, where processes claim their download staging.
/// Like any root of [`claimed_scratch`], it belongs outside cache pruning.
pub fn invocation_downloads_root() -> PathBuf {
    // Not TEMP: a download under a deep TEMP passes MAX_PATH on Windows,
    // and a lockfile must not depend on where TEMP points.
    crate::dirs::CACHE.join("invocation-downloads")
}

/// The staging folder `slot` holds under `root`, claimed again if something removed it.
fn scratch_in(slot: &mut Option<InvocationScratch>, root: &Path) -> Result<PathBuf> {
    // First, so a root that `mise cache clear` deleted is back before `.claims` in it
    // is opened.
    file::create_dir_all(root)?;
    if let Some(held) = slot.as_mut() {
        if held.still_held(root)? {
            return Ok(held.dir.clone());
        }
        debug!(
            "download staging {} was removed, claiming a new folder",
            display_path(&held.dir)
        );
        if let Some(lost) = slot.take() {
            lost.remove();
        }
    }
    let claimed = InvocationScratch::claim(root, UNLOCKED_SCRATCH_MAX_AGE)?;
    let dir = claimed.dir.clone();
    *slot = Some(claimed);
    Ok(dir)
}

fn scratch_dir_for(lock_path: &Path) -> PathBuf {
    lock_path.with_extension("")
}

/// Returns whether the folder is gone.
fn remove_scratch_dir(dir: &Path) -> bool {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => {
            debug!("failed to remove {}: {err}", display_path(dir));
            false
        }
    }
}

/// Deletes the staging folders of processes that ended without cleaning up: those whose
/// lock nobody holds, and lockless ones older than `unlocked_max_age`. Only call it with
/// [`CLAIMS_LOCK`] held, so no folder is between being named and being locked. It skips
/// `own_lock`, the caller's, without relying on the OS to refuse a second lock on it.
fn sweep_abandoned_scratch(root: &Path, own_lock: &Path, unlocked_max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == own_lock {
            continue;
        }
        if path.extension().is_some_and(|ext| ext == "lock") {
            let Ok(mut lock) = fslock::LockFile::open(&path) else {
                continue;
            };
            // Held: the owner is alive.
            if !matches!(lock.try_lock(), Ok(true)) {
                continue;
            }
            debug!(
                "removing abandoned download staging {}",
                display_path(&path)
            );
            let removed = remove_scratch_dir(&scratch_dir_for(&path));
            drop(lock);
            if removed {
                let _ = std::fs::remove_file(&path);
            }
        } else if entry.file_type().is_ok_and(|t| t.is_dir()) {
            let mut lock_name = entry.file_name();
            lock_name.push(".lock");
            if root.join(lock_name).exists() {
                continue;
            }
            let age = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|modified| SystemTime::now().duration_since(modified).ok());
            if age.is_some_and(|age| age >= unlocked_max_age) {
                debug!("removing stale download staging {}", display_path(&path));
                let _ = remove_scratch_dir(&path);
            }
        }
    }
}

fn download_filename_hint(url: &Url) -> Option<String> {
    let segment = url.path_segments()?.next_back()?;
    let filename = urlencoding::decode(segment).ok()?.into_owned();
    if filename.is_empty()
        || filename == "."
        || filename == ".."
        || filename.ends_with([' ', '.'])
        || filename.chars().any(|c| {
            c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        })
    {
        None
    } else {
        Some(filename)
    }
}

#[derive(Debug, Clone)]
struct PartialDownload {
    path: PathBuf,
    state_path: PathBuf,
    request_hash: String,
}

/// The prefix `tempfile` builds the download-state name from. Named so the length the hint
/// measures and the length that is actually created cannot drift apart.
const DOWNLOAD_STATE_PREFIX: &str = ".mise-download-state.";

/// Name the operation and the path, and add the platform hint the bare error does not carry.
///
/// Every downloaded file lands through `tempfile`, whose persist does **not** get the
/// extended-length path handling `std::fs` applies — `file::PreparedAtomicWrite::commit` records
/// the measurement: it breaks at a 253-character target while `fs::rename` on the same tree
/// succeeds at 415. So on Windows this is the first thing to fail as a directory approaches
/// `MAX_PATH`, and until now it failed as a bare `os error 3` with nothing naming the cause.
fn io_error(err: std::io::Error, doing: &str, path: &Path) -> jdx_err::Report {
    // The hint is resolved while `err` is still borrowable, then the error becomes the source and
    // the message the context -- the same order `PreparedAtomicWrite::commit` uses.
    let msg = file::with_io_hint(format!("{doing}: {}", display_path(path)), path, &err);
    jdx_err::Report::new(err).wrap_err(msg)
}

impl PartialDownload {
    fn new(destination: &Path, request_hash: String) -> Result<Self> {
        let parent = destination.parent().ok_or_else(|| {
            err!(
                "download destination has no parent: {}",
                destination.display()
            )
        })?;
        let filename = destination
            .file_name()
            .ok_or_else(|| {
                err!(
                    "download destination has no filename: {}",
                    destination.display()
                )
            })?
            .to_string_lossy();
        let partial_name = format!(".{filename}.mise-part");
        Ok(Self {
            path: parent.join(&partial_name),
            state_path: parent.join(format!("{partial_name}.json")),
            request_hash,
        })
    }

    fn load(&self) -> Result<Option<(PartialDownloadState, u64)>> {
        let state_bytes = match std::fs::read(&self.state_path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.remove_partial_if_exists()?;
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        let state: PartialDownloadState = match serde_json::from_slice(&state_bytes) {
            Ok(state) => state,
            Err(_) => {
                self.clear()?;
                return Ok(None);
            }
        };
        let partial_size = match std::fs::metadata(&self.path) {
            Ok(metadata) => metadata.len(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.remove_state_if_exists()?;
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        if state.version != PARTIAL_DOWNLOAD_STATE_VERSION
            || state.request_hash != self.request_hash
            || !state.validator.is_valid()
            || partial_size == 0
            || state.total_size.is_some_and(|total| partial_size > total)
        {
            self.clear()?;
            return Ok(None);
        }
        Ok(Some((state, partial_size)))
    }

    fn write_state(&self, state: &PartialDownloadState) -> Result<()> {
        let parent = self.state_path.parent().unwrap();
        // The name `tempfile` is about to generate, not the directory holding it: the hint decides
        // from the length of what it is given, and the generated name is 27 units longer than the
        // directory. Measuring the directory would leave a window where the temp path is over the
        // limit while the directory is under the hint's threshold, and the failure would go back
        // to being unexplained. `XXXXXX` stands in for the six random characters and is the same
        // length, so what is measured is what Windows sees.
        let temp_name = parent.join(format!("{DOWNLOAD_STATE_PREFIX}XXXXXX"));
        let mut temp = tempfile::NamedTempFile::with_prefix_in(DOWNLOAD_STATE_PREFIX, parent)
            .map_err(|err| io_error(err, "failed to create the download state file", &temp_name))?;
        serde_json::to_writer(&mut temp, state)?;
        temp.as_file_mut().sync_all()?;
        temp.persist(&self.state_path).map_err(|err| {
            io_error(
                err.error,
                "failed to write the download state file",
                &self.state_path,
            )
        })?;
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        self.remove_partial_if_exists()?;
        self.remove_state_if_exists()?;
        Ok(())
    }

    fn remove_partial_if_exists(&self) -> Result<()> {
        remove_file_if_exists(&self.path)
    }

    fn remove_state_if_exists(&self) -> Result<()> {
        remove_file_if_exists(&self.state_path)
    }

    fn persist(&self, destination: &Path) -> Result<()> {
        let temp_path = tempfile::TempPath::try_from_path(&self.path)?;
        if let Err(err) = temp_path.persist(destination) {
            let error = err.error;
            let _ = err.path.keep();
            return Err(io_error(
                error,
                "failed to move the downloaded file into place",
                destination,
            ));
        }
        self.remove_state_if_exists()?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedContentRange {
    Bytes { start: u64, end: u64, total: u64 },
    Unsatisfied { total: u64 },
}

fn remove_file_if_exists(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Removes completed download artifacts while retaining partial download pairs
/// for validation by a later invocation. Explicit backend purges still remove
/// the entire downloads directory.
pub fn cleanup_download_dir(path: &Path) -> Result<()> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let pair_path = name
            .strip_suffix(".mise-part.json")
            .map(|stem| path.join(format!("{stem}.mise-part")))
            .or_else(|| {
                name.strip_suffix(".mise-part")
                    .map(|_| path.join(format!("{name}.json")))
            });
        if name.starts_with('.')
            && pair_path.is_some_and(|pair_path| {
                pair_path.is_file()
                    && partial_file_is_recent(&entry.path())
                    && partial_file_is_recent(&pair_path)
            })
        {
            continue;
        }
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            file::remove_all(&path)?;
        } else {
            remove_file_if_exists(&path)?;
        }
    }
    if std::fs::read_dir(path)?.next().is_none() {
        std::fs::remove_dir(path)?;
    }
    Ok(())
}

fn partial_file_is_recent(path: &Path) -> bool {
    let Ok(modified) = std::fs::metadata(path).and_then(|metadata| metadata.modified()) else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .map_or(true, |age| age <= PARTIAL_DOWNLOAD_MAX_AGE)
}

fn update_download_hash(hasher: &mut blake3::Hasher, value: &[u8]) {
    hasher.update(&(value.len() as u64).to_le_bytes());
    hasher.update(value);
}

fn header_digest(headers: &HeaderMap) -> String {
    let mut hasher = blake3::Hasher::new();
    hash_headers(&mut hasher, headers);
    hasher.finalize().to_hex().to_string()
}

fn hash_headers(hasher: &mut blake3::Hasher, headers: &HeaderMap) {
    let mut header_values = headers
        .keys()
        .flat_map(|name| {
            headers
                .get_all(name)
                .iter()
                .map(move |value| (name.as_str().as_bytes(), value.as_bytes()))
        })
        .collect::<Vec<_>>();
    header_values.sort_unstable();
    for (name, value) in header_values {
        update_download_hash(hasher, name);
        update_download_hash(hasher, value);
    }
}

fn download_request_hash(url: &Url, headers: &HeaderMap) -> String {
    let mut hasher = blake3::Hasher::new();
    update_download_hash(&mut hasher, url.as_str().as_bytes());

    hash_headers(&mut hasher, headers);

    if let Some(replacements) = &Settings::get().url_replacements {
        for (pattern, replacement) in replacements {
            update_download_hash(&mut hasher, pattern.as_bytes());
            update_download_hash(&mut hasher, replacement.as_bytes());
        }
    }
    hasher.finalize().to_hex().to_string()
}

fn response_validator(headers: &HeaderMap) -> Option<DownloadValidator> {
    headers
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .filter(|value| is_strong_entity_tag(value))
        .map(|value| DownloadValidator::Etag(value.to_string()))
        .or_else(|| last_modified_validator(headers))
}

fn last_modified_header(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(LAST_MODIFIED)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
}

fn last_modified_validator(headers: &HeaderMap) -> Option<DownloadValidator> {
    let value = last_modified_header(headers)?;
    let response_date = headers.get(DATE)?.to_str().ok()?;
    is_strong_last_modified(value, response_date).then(|| DownloadValidator::LastModified {
        value: value.to_string(),
        response_date: response_date.to_string(),
    })
}

/// Whether `headers` hold a Last-Modified date that is no validator (one still
/// ahead of this clock, or with no `Date` to judge it by) and is not the date
/// `saved` was recorded with. It may name another file, so a partial download
/// is not resumed on it unless another validator confirms the saved one.
fn has_rejected_last_modified(headers: &HeaderMap, saved: &DownloadValidator) -> bool {
    last_modified_header(headers).is_some_and(|value| {
        last_modified_validator(headers).is_none()
            && !matches!(saved, DownloadValidator::LastModified { value: saved, .. } if saved == value)
    })
}

/// Whether `value` is exactly one entity-tag (RFC 9110 section 8.8.3), weak
/// or strong: an optional `W/`, then a quoted string with no quote or space
/// inside. Only that may be sent back in `If-None-Match`, where `*` and a list
/// of tags match files the tag never came with.
pub fn is_entity_tag(value: &str) -> bool {
    value
        .strip_prefix("W/")
        .unwrap_or(value)
        .strip_prefix('"')
        .and_then(|tag| tag.strip_suffix('"'))
        .is_some_and(|tag| tag.bytes().all(|b| b.is_ascii_graphic() && b != b'"'))
}

fn is_strong_entity_tag(value: &str) -> bool {
    !value.starts_with("W/") && is_entity_tag(value)
}

/// Whether `headers` hold an ETag that is not weak but is no entity-tag either.
/// It cannot be compared with the tag a partial download was saved with, yet
/// it may still name another file, so the bytes are not appended to the old ones.
fn has_unusable_entity_tag(headers: &HeaderMap) -> bool {
    headers
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| !value.starts_with("W/") && !is_entity_tag(value))
}

/// An HTTP date (`Last-Modified`, `Date`), parsed as RFC 2822, which the
/// IMF-fixdate HTTP sends is.
///
/// `None` for a leap second (`23:59:60`): jiff reads it as `23:59:59`, which
/// would make it equal to the second before it, so it is treated as a date that
/// cannot be ordered rather than as one that can be ordered wrongly.
pub fn parse_http_date(raw: &str) -> Option<jiff::Timestamp> {
    let raw = raw.trim();
    // jiff also takes whitespace around the colons (`23:59 :60`), so look at
    // the date with it removed. A minute of 60 is rejected by jiff anyway.
    // jiff accepts an RFC 2822 comment such as `(note:60)` only at the end, so
    // the time field always comes before the first `(`. Looking only at that
    // part also sidesteps escaped parentheses inside the comment.
    let time_part = raw.split('(').next().unwrap_or_default();
    let compact: String = time_part
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    let leap_second = compact.match_indices(":60").any(|(i, _)| {
        !compact[i + 3..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
    });
    if leap_second {
        return None;
    }
    jiff::fmt::rfc2822::DateTimeParser::new()
        .parse_timestamp(raw)
        .ok()
}

fn is_strong_last_modified(value: &str, response_date: &str) -> bool {
    let Some(last_modified) = parse_http_date(value) else {
        return false;
    };
    let Some(response_date) = parse_http_date(response_date) else {
        return false;
    };
    // A date still ahead of this clock, sent in `If-Modified-Since`, gets a 304
    // for every file the server publishes until then.
    last_modified <= jiff::Timestamp::now()
        && response_date.duration_since(last_modified) >= jiff::SignedDuration::from_secs(60)
}

fn parse_content_range(value: &str) -> Option<ParsedContentRange> {
    let value = value.strip_prefix("bytes ")?;
    let (range, total) = value.split_once('/')?;
    let total = total.parse::<u64>().ok()?;
    if range == "*" {
        return Some(ParsedContentRange::Unsatisfied { total });
    }
    let (start, end) = range.split_once('-')?;
    let start = start.parse::<u64>().ok()?;
    let end = end.parse::<u64>().ok()?;
    if start > end || end >= total {
        return None;
    }
    Some(ParsedContentRange::Bytes { start, end, total })
}

/// Download `url` to `path` and verify it against `sha256`, following a
/// redirect from HTTPS to HTTP if a mirror sends one. On a mismatch the file is
/// removed so no caller can pick up unverified bytes.
#[cfg(unix)]
pub async fn download_file_checksum_pinned<U: IntoUrl>(
    url: U,
    path: &Path,
    sha256: &str,
    pr: Option<&dyn SingleReport>,
) -> Result<()> {
    // Pinned, so a download that fails the check below is not kept.
    let pin = format!("sha256:{sha256}");
    HTTP_CHECKSUM_PINNED
        .download_file_pinned(url, path, Some(&pin), pr)
        .await?;
    verify_sha256_or_remove(path, sha256, pr)
}

#[cfg(unix)]
fn verify_sha256_or_remove(path: &Path, sha256: &str, pr: Option<&dyn SingleReport>) -> Result<()> {
    if let Err(err) = crate::hash::ensure_checksum(path, sha256, pr, "sha256") {
        let _ = file::remove_file(path);
        return Err(err);
    }
    Ok(())
}

/// Whether a client may follow a redirect from HTTPS to HTTP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Downgrade {
    Refuse,
    /// Only for `HTTP_CHECKSUM_PINNED`.
    #[cfg(unix)]
    FollowChecksumPinned,
}

/// Follow redirects as reqwest normally would, but refuse to step down from
/// HTTPS to HTTP part-way through.
///
/// `what` names the request in the error, since the two clients carry very
/// different traffic.
fn https_downgrade_policy(what: &'static str) -> reqwest::redirect::Policy {
    use reqwest::redirect::Policy;

    Policy::custom(move |attempt| {
        if is_https_downgrade(attempt.previous(), attempt.url()) {
            attempt.error(std::io::Error::other(format!(
                "refusing to redirect {what} from HTTPS to HTTP"
            )))
        } else {
            Policy::default().redirect(attempt)
        }
    })
}

pub fn is_https_downgrade(previous: &[Url], next: &Url) -> bool {
    previous
        .last()
        .is_some_and(|url| url.scheme() == "https" && next.scheme() != "https")
}

#[derive(Debug)]
pub struct Client {
    reqwest: Result<reqwest::Client, String>,
    /// Built on first use by [`Client::send_following_redirects`], which follows
    /// redirects itself so it can decide what each hop may carry.
    manual_redirects: std::sync::OnceLock<Result<reqwest::Client, String>>,
    /// The two clients above with every `Content-Encoding` decoder off, built
    /// on first use by [`Client::send_scoped`] for requests that ask for
    /// `identity`: downloads, whose bytes must be the ones the server sent.
    undecoded: std::sync::OnceLock<Result<reqwest::Client, String>>,
    undecoded_manual_redirects: std::sync::OnceLock<Result<reqwest::Client, String>>,
    timeout: Duration,
    /// What `reqwest` was built with, to build `undecoded` the same way.
    read_timeout: Option<Duration>,
    downgrade: Downgrade,
    kind: ClientKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientKind {
    Http,
    Fetch,
}

impl ClientKind {
    /// Names this client's traffic in the redirect error. Exhaustive, so a new
    /// kind cannot be added without deciding what to call it.
    fn redirect_subject(self) -> &'static str {
        match self {
            Self::Http => "a download",
            Self::Fetch => "a remote version request",
        }
    }
}

impl Client {
    #[doc(hidden)]
    pub fn new(timeout: Duration, kind: ClientKind) -> Result<Self> {
        Ok(Self {
            reqwest: Ok(Self::build(
                timeout,
                kind,
                Downgrade::Refuse,
                Some(timeout),
                true,
            )?),
            manual_redirects: Default::default(),
            undecoded: Default::default(),
            undecoded_manual_redirects: Default::default(),
            timeout,
            read_timeout: Some(timeout),
            downgrade: Downgrade::Refuse,
            kind,
        })
    }

    fn new_shared(timeout: Duration, kind: ClientKind) -> Self {
        Self::new_shared_with(timeout, kind, Downgrade::Refuse)
    }

    fn new_shared_without_read_timeout(timeout: Duration, kind: ClientKind) -> Self {
        Self {
            reqwest: Self::build(timeout, kind, Downgrade::Refuse, None, true)
                .map_err(|err| format!("{err:#}")),
            manual_redirects: Default::default(),
            undecoded: Default::default(),
            undecoded_manual_redirects: Default::default(),
            timeout,
            read_timeout: None,
            downgrade: Downgrade::Refuse,
            kind,
        }
    }

    fn new_shared_with(timeout: Duration, kind: ClientKind, downgrade: Downgrade) -> Self {
        Self {
            reqwest: Self::build(timeout, kind, downgrade, Some(timeout), true)
                .map_err(|err| format!("{err:#}")),
            manual_redirects: Default::default(),
            undecoded: Default::default(),
            undecoded_manual_redirects: Default::default(),
            timeout,
            read_timeout: Some(timeout),
            downgrade,
            kind,
        }
    }

    fn build(
        timeout: Duration,
        kind: ClientKind,
        downgrade: Downgrade,
        read_timeout: Option<Duration>,
        decode: bool,
    ) -> Result<reqwest::Client> {
        // Built through `build_client` so an empty system trust store falls back
        // to bundled roots; it may call this closure twice.
        Ok(mise_tls::build_client(|| {
            let builder = Self::_new_with(decode).connect_timeout(timeout);
            let builder = match read_timeout {
                Some(read_timeout) => builder.read_timeout(read_timeout),
                None => builder,
            };
            // Applied to every kind rather than per match arm, so no client can be
            // added — or edited back — into existence without it. Downloads are
            // checksum-verified where a checksum is known, but not every caller has
            // one, and a silent downgrade is worth refusing on its own. Redirects
            // are otherwise unchanged: the policy defers to the default for
            // anything that is not a downgrade. The one exception is
            // `HTTP_CHECKSUM_PINNED`, whose only caller verifies every byte.
            let policy = match downgrade {
                Downgrade::Refuse => https_downgrade_policy(kind.redirect_subject()),
                #[cfg(unix)]
                Downgrade::FollowChecksumPinned => reqwest::redirect::Policy::default(),
            };
            builder.redirect(policy)
        })?)
    }

    #[doc(hidden)]
    pub fn with_init_error(error: impl Into<String>) -> Self {
        Self {
            reqwest: Err(error.into()),
            manual_redirects: Default::default(),
            undecoded: Default::default(),
            undecoded_manual_redirects: Default::default(),
            timeout: Duration::from_secs(1),
            read_timeout: Some(Duration::from_secs(1)),
            downgrade: Downgrade::Refuse,
            kind: ClientKind::Http,
        }
    }

    /// Underlying reqwest client. Use sparingly — most callers should reach for
    /// the higher-level `get_*`/`json_*`/`post_json_*` helpers instead. This
    /// exists for callers that need request shapes those helpers don't cover
    /// (e.g. form-encoded POST in the GitHub OAuth flow) but still want the
    /// shared timeouts, gzip, and user-agent.
    pub fn reqwest(&self) -> Result<&reqwest::Client> {
        self.reqwest
            .as_ref()
            .map_err(|err| err!("Could not initialize the HTTP client: {err}"))
    }

    /// [`Client::reqwest`] without following redirects, for a request whose
    /// body no other server may get: a 307 or 308 would send it on.
    pub fn without_redirects(&self) -> Result<&reqwest::Client> {
        self.manual_redirects(true)
    }

    fn manual_redirects(&self, decode: bool) -> Result<&reqwest::Client> {
        let client = if decode {
            &self.manual_redirects
        } else {
            &self.undecoded_manual_redirects
        };
        client
            .get_or_init(|| {
                mise_tls::build_client(|| {
                    Self::_new_with(decode)
                        .read_timeout(self.timeout)
                        .connect_timeout(self.timeout)
                        .redirect(reqwest::redirect::Policy::none())
                })
                .map_err(|err| format!("{err:#}"))
            })
            .as_ref()
            .map_err(|err| err!("Could not initialize the HTTP client: {err}"))
    }

    /// [`Client::reqwest`] with every `Content-Encoding` decoder off: a body
    /// is the bytes the server sent. For a request that asks for `identity`,
    /// and for a caller that bounds what a response decompresses to by what
    /// was received (see [`decode_limit`]).
    pub fn undecoded(&self) -> Result<&reqwest::Client> {
        // What kept that one from being built would keep this one from it too.
        self.reqwest()?;
        self.undecoded
            .get_or_init(|| {
                Self::build(
                    self.timeout,
                    self.kind,
                    self.downgrade,
                    self.read_timeout,
                    false,
                )
                .map_err(|err| format!("{err:#}"))
            })
            .as_ref()
            .map_err(|err| err!("Could not initialize the HTTP client: {err}"))
    }

    /// Send `req`, following redirects ourselves when `headers` hold a credential that
    /// reqwest would forward to another host. reqwest only strips `Authorization`,
    /// `Cookie` and `Proxy-Authorization` on a cross-host redirect, so a header such as
    /// `X-Api-Key` would otherwise reach whatever host the server redirects to.
    ///
    /// The response to a request for `Accept-Encoding: identity` is returned as
    /// it was sent. reqwest decodes by the response's `Content-Encoding` alone,
    /// so a server that ignores `identity` could otherwise have a few kilobytes
    /// inflated to gigabytes, with the `Content-Length` that would have bounded
    /// them removed.
    async fn send_scoped(
        &self,
        method: &Method,
        url: &Url,
        headers: &HeaderMap,
        forward: &ForwardRules,
        timeout: Option<Duration>,
    ) -> std::result::Result<Response, SendError> {
        let decode = headers
            .get(ACCEPT_ENCODING)
            .is_none_or(|encoding| encoding != "identity");
        if !has_unscoped_credential(headers) && !forward.applies_to(headers) {
            let client = if decode {
                self.reqwest()
            } else {
                self.undecoded()
            };
            let mut req = client
                .map_err(|err| SendError::Refused(format!("{err:#}")))?
                .request(method.clone(), url.clone());
            if let Some(timeout) = timeout {
                req = req.timeout(timeout);
            }
            return req
                .headers(headers.clone())
                .send()
                .await
                .map_err(Into::into);
        }
        let client = self
            .manual_redirects(decode)
            .map_err(|err| SendError::Refused(format!("{err:#}")))?;
        let mut method = method.clone();
        let mut url = url.clone();
        let mut headers = headers.clone();
        for _ in 0..MAX_MANUAL_REDIRECTS {
            let mut req = client.request(method.clone(), url.clone());
            if let Some(timeout) = timeout {
                req = req.timeout(timeout);
            }
            let resp = req.headers(headers.clone()).send().await?;
            if !resp.status().is_redirection() {
                return Ok(resp);
            }
            let Some(location) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
            else {
                return Ok(resp);
            };
            let Ok(mut next) = url.join(location) else {
                return Ok(resp);
            };
            if is_https_downgrade(std::slice::from_ref(&url), &next) {
                return Err(SendError::Refused(
                    "refusing to redirect a request with credentials from HTTPS to HTTP"
                        .to_string(),
                ));
            }
            // Scheme and port count as a different origin, as they do for reqwest.
            if next.host() != url.host()
                || next.port_or_known_default() != url.port_or_known_default()
                || next.scheme() != url.scheme()
            {
                forward.retain_for(&mut headers, &url, &next);
                // Userinfo carried over from the previous URL is a credential too.
                let _ = next.set_username("");
                let _ = next.set_password(None);
            }
            if matches!(
                resp.status(),
                StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND | StatusCode::SEE_OTHER
            ) && method != Method::HEAD
            {
                method = Method::GET;
            }
            url = next;
        }
        Err(SendError::Refused(format!(
            "too many redirects (more than {MAX_MANUAL_REDIRECTS})"
        )))
    }

    fn _new() -> ClientBuilder {
        Self::_new_with(true)
    }

    /// With `decode`, gzip and zstd responses are inflated transparently.
    /// Without it, no `Content-Encoding` is: brotli and deflate are compiled
    /// in through other dependencies and are on by default once they are.
    fn _new_with(decode: bool) -> ClientBuilder {
        // hyper's default HTTP/2 flow-control windows (64 KiB) stall large
        // downloads on high-latency links at under half of curl's speed.
        let builder = ClientBuilder::new()
            .user_agent(crate::user_agent::get())
            .http2_initial_stream_window_size(HTTP2_STREAM_WINDOW)
            .http2_initial_connection_window_size(HTTP2_CONNECTION_WINDOW);
        if decode {
            builder.gzip(true).zstd(true)
        } else {
            builder.no_gzip().no_zstd().no_brotli().no_deflate()
        }
    }

    fn request_timeout(&self) -> Duration {
        match self.kind {
            ClientKind::Fetch if crate::network::bound_remote_version_lookups(&Settings::get()) => {
                self.timeout.min(Duration::from_secs(3))
            }
            _ => self.timeout,
        }
    }

    pub async fn get_bytes<U: IntoUrl>(&self, url: U) -> Result<impl AsRef<[u8]>> {
        self.get_bytes_with_headers(url, HeaderMap::new()).await
    }

    /// [`Client::get_bytes`] with `headers` layered over the host credentials.
    pub async fn get_bytes_with_headers<U: IntoUrl>(
        &self,
        url: U,
        headers: HeaderMap,
    ) -> Result<impl AsRef<[u8]>> {
        ensure!(
            !crate::network::offline(&Settings::get()),
            "offline mode is enabled"
        );
        let url = url.into_url()?;
        let headers = with_host_auth(&url, &headers)?;
        self.send_with_retries(
            RetryableRequest {
                method: Method::GET,
                url,
                headers: &headers,
                verb_label: "GET",
                retries: crate::network::http_retries(&Settings::get()),
                error_for_status: true,
            },
            |resp| async move {
                Ok(buffer_body(resp)
                    .await?
                    .bytes()
                    .await
                    .map_err(redact_error_url)?)
            },
        )
        .await
    }

    /// [`Client::get_bytes_with_headers`], also returning the status and the
    /// response headers. For a conditional request: a 304 is not an error
    /// status, so it comes back with an empty body, while a failure gets the
    /// same retries and credential handling as any checked request.
    pub async fn get_bytes_with_response_headers<U: IntoUrl>(
        &self,
        url: U,
        headers: HeaderMap,
    ) -> Result<(StatusCode, HeaderMap, Vec<u8>)> {
        ensure!(
            !crate::network::offline(&Settings::get()),
            "offline mode is enabled"
        );
        let url = url.into_url()?;
        let headers = with_host_auth(&url, &headers)?;
        self.send_with_retries(
            RetryableRequest {
                method: Method::GET,
                url,
                headers: &headers,
                verb_label: "GET",
                retries: crate::network::http_retries(&Settings::get()),
                error_for_status: true,
            },
            |resp| async move {
                let status = resp.status();
                let headers = resp.headers().clone();
                let body = buffer_body(resp)
                    .await?
                    .bytes()
                    .await
                    .map_err(redact_error_url)?;
                Ok((status, headers, body.to_vec()))
            },
        )
        .await
    }

    pub async fn get_async<U: IntoUrl>(&self, url: U) -> Result<Response> {
        let url = url.into_url()?;
        let headers = host_auth_headers(&url)?;
        self.get_async_with_headers(url, &headers).await
    }

    pub async fn get_async_with_headers<U: IntoUrl>(
        &self,
        url: U,
        headers: &HeaderMap,
    ) -> Result<Response> {
        ensure!(
            !crate::network::offline(&Settings::get()),
            "offline mode is enabled"
        );
        let url = url.into_url()?;
        let resp = self
            .send_with_https_fallback(Method::GET, url, headers, "GET")
            .await?;
        check_status(&resp)?;
        Ok(resp)
    }

    pub async fn get_async_with_headers_allow_error_status<U: IntoUrl>(
        &self,
        url: U,
        headers: &HeaderMap,
    ) -> Result<Response> {
        ensure!(
            !crate::network::offline(&Settings::get()),
            "offline mode is enabled"
        );
        let url = url.into_url()?;
        self.send_with_https_fallback_allow_error_status(Method::GET, url, headers, "GET")
            .await
    }

    /// [`Self::get_async_with_headers_allow_error_status`] for a request the
    /// caller can send elsewhere: at most `max_retries` retries, a 5xx among
    /// what is retried. The last attempt's response is returned whatever its
    /// status. A 429 is returned at once: another host beats waiting it out.
    pub(crate) async fn get_async_with_bounded_retries<U: IntoUrl>(
        &self,
        url: U,
        headers: &HeaderMap,
        max_retries: i64,
    ) -> Result<Response> {
        let settings = Settings::get();
        ensure!(
            !crate::network::offline(&settings),
            "offline mode is enabled"
        );
        let url = url.into_url()?;
        let retries = crate::network::http_retries(&settings).min(max_retries);
        let retry_state = new_retry_state(headers, false);
        let mut retries_left = retries;
        retry_async_with_retries("GET", &url, retries, || {
            let may_retry = retries_left > 0;
            retries_left -= 1;
            let url = url.clone();
            let (headers, options) = attempt_options(&retry_state, false);
            async move {
                let resp = self
                    .send_once_with_https_fallback_with_retry_headers(
                        Method::GET,
                        url,
                        &headers,
                        "GET",
                        options,
                    )
                    .await?;
                if may_retry && resp.status().is_server_error() {
                    check_status(&resp)?;
                }
                Ok(resp)
            }
        })
        .await
    }

    pub async fn head<U: IntoUrl>(&self, url: U) -> Result<Response> {
        let url = url.into_url()?;
        let headers = host_auth_headers(&url)?;
        self.head_async_with_headers(url, &headers).await
    }

    /// HEAD without `.netrc` credentials for the requested host (netrc for a
    /// URL-replacement host still applies). For reachability probes where a
    /// credentialed request changes the answer: github.com redirects an
    /// authenticated release download to a presigned URL that rejects HEAD.
    ///
    /// `max_retries` caps the retry budget below `http_retries`, so a probe
    /// with somewhere else to go can give up quickly.
    pub async fn head_without_netrc<U: IntoUrl>(
        &self,
        url: U,
        max_retries: i64,
    ) -> Result<Response> {
        // Before the credential lookup, which can refresh a GitHub OAuth token.
        ensure!(
            !crate::network::offline(&Settings::get()),
            "offline mode is enabled"
        );
        let url = url.into_url()?;
        let headers = host_auth_headers(&url)?;
        self.head_without_netrc_with(url, &headers, max_retries)
            .await
    }

    /// [`Self::head_without_netrc`] with `headers` in place of the credentials
    /// [`host_auth_headers`] adds by host alone, for a URL a third party chose,
    /// such as a link in a release (see [`TextRequest::without_host_auth`]).
    pub async fn head_without_netrc_or_host_auth<U: IntoUrl>(
        &self,
        url: U,
        headers: &HeaderMap,
        max_retries: i64,
    ) -> Result<Response> {
        ensure!(
            !crate::network::offline(&Settings::get()),
            "offline mode is enabled"
        );
        let url = url.into_url()?;
        let mut all = crate::github::media_type_headers(&url);
        all.extend(headers.clone());
        self.head_without_netrc_with(url, &all, max_retries).await
    }

    /// The HEAD of the two above; each checks offline mode first.
    async fn head_without_netrc_with(
        &self,
        url: Url,
        headers: &HeaderMap,
        max_retries: i64,
    ) -> Result<Response> {
        let retry_state = new_retry_state(headers, true);
        let resp = retry_async_with_retries(
            "HEAD",
            &url,
            crate::network::http_retries(&Settings::get()).min(max_retries),
            || async {
                let (headers, options) = attempt_options(&retry_state, true);
                self.send_once_with_https_fallback_with_retry_headers(
                    Method::HEAD,
                    url.clone(),
                    &headers,
                    "HEAD",
                    options,
                )
                .await
            },
        )
        .await?;
        check_status(&resp)?;
        Ok(resp)
    }

    pub async fn head_async_with_headers<U: IntoUrl>(
        &self,
        url: U,
        headers: &HeaderMap,
    ) -> Result<Response> {
        ensure!(
            !crate::network::offline(&Settings::get()),
            "offline mode is enabled"
        );
        let url = url.into_url()?;
        let resp = self
            .send_with_https_fallback(Method::HEAD, url, headers, "HEAD")
            .await?;
        check_status(&resp)?;
        Ok(resp)
    }

    pub async fn get_text<U: IntoUrl>(&self, url: U) -> Result<String> {
        self.get_text_request(url).send().await
    }

    pub fn get_text_request<U: IntoUrl>(&self, url: U) -> TextRequest<'_> {
        // Defer surfacing an invalid URL to `send()` (which returns `Result`) so a
        // bad URL is reported as an error instead of panicking here. See #3547.
        TextRequest {
            client: self,
            url: url.into_url().map_err(|e| e.to_string()),
            extra_headers: HeaderMap::new(),
            retries: crate::network::http_retries(&Settings::get()),
            allow_html: false,
            host_auth: true,
            max_bytes: MAX_BODY_BYTES,
        }
    }

    /// Like get_text but caches results in memory for the duration of the process.
    /// Useful when the same URL will be requested multiple times (e.g., SHASUMS256.txt
    /// when locking multiple platforms). Concurrent requests for the same URL will
    /// wait for the first fetch to complete.
    pub async fn get_text_cached<U: IntoUrl>(&self, url: U) -> Result<String> {
        self.get_text_cached_with_headers(url, &HeaderMap::new())
            .await
    }

    /// [`Self::get_text_cached`] with extra request headers. The cache is keyed by
    /// [`text_cache_key`]: the URL, the headers and the tool scope.
    pub async fn get_text_cached_with_headers<U: IntoUrl>(
        &self,
        url: U,
        headers: &HeaderMap,
    ) -> Result<String> {
        let url = url.into_url()?;
        let key = text_cache_key(&url, headers);

        // Get or create the OnceCell for this URL
        let cell = {
            let mut cache = HTTP_CACHE.lock().unwrap();
            cache.entry(key).or_default().clone()
        };

        // Initialize the cell if needed - concurrent callers will wait
        let result = cell
            .get_or_init(|| {
                let url = url.clone();
                async move {
                    match self.get_text_request(url).headers(headers).send().await {
                        Ok(text) => Ok(text),
                        Err(err) => Err(CachedFailure {
                            message: err.to_string(),
                            unreachable: is_unreachable(&err),
                        }),
                    }
                }
            })
            .await;

        match result {
            Ok(text) => Ok(text.clone()),
            Err(err) => Err(err.clone().into()),
        }
    }

    pub async fn get_html<U: IntoUrl>(&self, url: U) -> Result<String> {
        let url = url.into_url()?;
        let headers = host_auth_headers(&url)?;
        self.get_html_with_headers(url, &headers).await
    }

    pub async fn get_html_with_headers<U: IntoUrl>(
        &self,
        url: U,
        headers: &HeaderMap,
    ) -> Result<String> {
        let url = url.into_url()?;
        let resp = self.get_async_with_headers(url.clone(), headers).await?;
        let is_html = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|content_type| content_type.to_str().ok())
            .is_some_and(|content_type| {
                let media_type = content_type
                    .split_once(';')
                    .map_or(content_type, |(media_type, _)| media_type)
                    .trim()
                    .to_ascii_lowercase();
                // `+html` covers PEP 691 (`application/vnd.pypi.simple.v1+html`)
                media_type == "text/html" || media_type.ends_with("+html")
            });
        if !is_html {
            bail!("Got non-HTML text from {}", log_url(&url));
        }
        let read = async {
            Ok(buffer_body(resp)
                .await?
                .text()
                .await
                .map_err(redact_error_url)?)
        };
        read_body_within(
            crate::network::http_download_timeout(&Settings::get()),
            &url,
            read,
        )
        .await
    }

    pub async fn json_headers<T, U: IntoUrl>(&self, url: U) -> Result<(T, HeaderMap)>
    where
        T: serde::de::DeserializeOwned,
    {
        let url = url.into_url()?;
        let headers = host_auth_headers(&url)?;
        self.json_headers_with_headers(url, &headers).await
    }

    pub async fn json_headers_with_headers<T, U: IntoUrl>(
        &self,
        url: U,
        headers: &HeaderMap,
    ) -> Result<(T, HeaderMap)>
    where
        T: serde::de::DeserializeOwned,
    {
        ensure!(
            !crate::network::offline(&Settings::get()),
            "offline mode is enabled"
        );
        let url = url.into_url()?;
        self.send_with_retries(
            RetryableRequest {
                method: Method::GET,
                url,
                headers,
                verb_label: "GET",
                retries: crate::network::http_retries(&Settings::get()),
                error_for_status: true,
            },
            |resp| async move {
                let headers = resp.headers().clone();
                let resp = buffer_body(resp).await?;
                let url = resp.url().clone();
                let body = resp.bytes().await.map_err(redact_error_url)?;
                let json = parse_json(&body)
                    .wrap_err_with(|| format!("failed to parse JSON from {}", log_url(&url)))?;
                Ok((json, headers))
            },
        )
        .await
    }

    pub async fn json<T, U: IntoUrl>(&self, url: U) -> Result<T>
    where
        T: serde::de::DeserializeOwned,
    {
        self.json_headers(url).await.map(|(json, _)| json)
    }

    /// Like json but caches raw JSON text in memory for the duration of the process.
    /// Useful when the same URL will be requested multiple times (e.g., zig index.json
    /// when locking multiple platforms). Concurrent requests for the same URL will
    /// wait for the first fetch to complete.
    pub async fn json_cached<T, U: IntoUrl>(&self, url: U) -> Result<T>
    where
        T: serde::de::DeserializeOwned,
    {
        let text = self.get_text_cached(url).await?;
        parse_json(text.as_bytes())
    }

    pub async fn json_with_headers<T, U: IntoUrl>(&self, url: U, headers: &HeaderMap) -> Result<T>
    where
        T: serde::de::DeserializeOwned,
    {
        self.json_headers_with_headers(url, headers)
            .await
            .map(|(json, _)| json)
    }

    pub async fn download_file<U: IntoUrl>(
        &self,
        url: U,
        path: &Path,
        pr: Option<&dyn SingleReport>,
    ) -> Result<()> {
        self.download_file_with_metadata(url, path, pr)
            .await
            .map(|_| ())
    }

    /// [`Client::download_file`] for a file mise then reads whole into memory,
    /// such as a remote task file. The server decides how much it sends, so the
    /// download fails once more than `max_bytes` have arrived, instead of
    /// filling the disk and then memory.
    pub async fn download_file_limited<U: IntoUrl>(
        &self,
        url: U,
        path: &Path,
        max_bytes: u64,
        pr: Option<&dyn SingleReport>,
    ) -> Result<()> {
        let url = url.into_url()?;
        let headers = host_auth_headers(&url)?;
        self.download_file_with_headers_limited(url, path, &headers, max_bytes, pr)
            .await
    }

    /// [`Client::download_file_limited`] with `headers` and no credentials that
    /// [`host_auth_headers`] adds by host alone, for a URL a third party chose.
    pub async fn download_file_with_headers_limited(
        &self,
        url: Url,
        path: &Path,
        headers: &HeaderMap,
        max_bytes: u64,
        pr: Option<&dyn SingleReport>,
    ) -> Result<()> {
        self.download_file_with_pin_limited(
            url.clone(),
            path,
            headers,
            None,
            pr,
            DownloadOptions {
                max_bytes: Some(max_bytes),
                ..Default::default()
            },
        )
        .await?;
        ensure_download_within(path, &url, max_bytes)
    }

    pub async fn download_file_with_metadata<U: IntoUrl>(
        &self,
        url: U,
        path: &Path,
        pr: Option<&dyn SingleReport>,
    ) -> Result<DownloadFileMetadata> {
        let url = url.into_url()?;
        let headers = host_auth_headers(&url)?;
        self.download_file_with_headers_metadata(url, path, &headers, pr)
            .await
    }

    pub async fn download_file_with_headers<U: IntoUrl>(
        &self,
        url: U,
        path: &Path,
        headers: &HeaderMap,
        pr: Option<&dyn SingleReport>,
    ) -> Result<()> {
        self.download_file_with_headers_metadata(url, path, headers, pr)
            .await
            .map(|_| ())
    }

    pub async fn download_file_with_headers_metadata<U: IntoUrl>(
        &self,
        url: U,
        path: &Path,
        headers: &HeaderMap,
        pr: Option<&dyn SingleReport>,
    ) -> Result<DownloadFileMetadata> {
        self.download_file_with_pin(url, path, headers, None, pr)
            .await
    }

    /// Like [`Client::download_file`], for a tool that pinned `pin`
    /// (`algo:hex`). A download kept earlier under that checksum is used
    /// without a request once it hashes to the pin again. The caller still
    /// verifies the result.
    pub async fn download_file_pinned<U: IntoUrl>(
        &self,
        url: U,
        path: &Path,
        pin: Option<&str>,
        pr: Option<&dyn SingleReport>,
    ) -> Result<DownloadFileMetadata> {
        let url = url.into_url()?;
        let headers = host_auth_headers(&url)?;
        self.download_file_with_pin(url, path, &headers, pin, pr)
            .await
    }

    pub async fn download_file_with_pin<U: IntoUrl>(
        &self,
        url: U,
        path: &Path,
        headers: &HeaderMap,
        pin: Option<&str>,
        pr: Option<&dyn SingleReport>,
    ) -> Result<DownloadFileMetadata> {
        self.download_file_with_pin_limited(url, path, headers, pin, pr, DownloadOptions::default())
            .await
    }

    async fn download_file_with_pin_limited<U: IntoUrl>(
        &self,
        url: U,
        path: &Path,
        headers: &HeaderMap,
        pin: Option<&str>,
        pr: Option<&dyn SingleReport>,
        options: DownloadOptions,
    ) -> Result<DownloadFileMetadata> {
        let url = url.into_url()?;
        if Settings::get().generate_lockfiles() {
            let key = invocation_download_key(self, &url, headers, options);
            let shared = {
                let mut downloads = INVOCATION_DOWNLOADS.lock().unwrap();
                let entry = downloads.entry(key).or_default();
                // Cache pruning or `mise cache clear` can delete a staged download under a
                // long-running process. Download it again rather than copy from nothing.
                if entry
                    .get()
                    .is_some_and(|(directory, _)| !directory.path().join("artifact").is_file())
                {
                    *entry = SharedDownload::default();
                }
                entry.clone()
            };
            let (directory, metadata) = shared
                .get_or_try_init(|| async {
                    let directory = tempfile::tempdir_in(invocation_scratch()?)?;
                    let metadata = self
                        .download_file_with_headers_timeout(
                            url.clone(),
                            &directory.path().join("artifact"),
                            headers,
                            pin,
                            pr,
                            DownloadLimits::new(options, headers),
                        )
                        .await?;
                    Ok::<_, jdx_err::Report>((directory, metadata))
                })
                .await?;
            if let Some(parent) = path.parent() {
                file::create_dir_all(parent)?;
            }
            let partial = PartialDownload::new(path, download_request_hash(&url, headers))?;
            let lock_path = partial.path.clone();
            let _download_lock = tokio::task::spawn_blocking(move || {
                crate::lock_file::LockFile::new(&lock_path).lock()
            })
            .await??;
            partial.clear()?;
            file::copy(directory.path().join("artifact"), &partial.path)?;
            partial.persist(path)?;
            let metadata = metadata.clone();
            drop(shared);
            prune_shared_downloads(
                &mut INVOCATION_DOWNLOADS.lock().unwrap(),
                512 * 1024 * 1024,
                64,
            );
            return Ok(metadata);
        }
        self.download_file_with_headers_timeout(
            url,
            path,
            headers,
            pin,
            pr,
            DownloadLimits::new(options, headers),
        )
        .await
    }

    async fn download_file_with_headers_timeout<U: IntoUrl>(
        &self,
        url: U,
        path: &Path,
        headers: &HeaderMap,
        pin: Option<&str>,
        pr: Option<&dyn SingleReport>,
        limits: DownloadLimits,
    ) -> Result<DownloadFileMetadata> {
        let use_cache = cache_allowed(pin);
        let cache = CacheMode {
            pin,
            enabled: use_cache,
        };
        let fetched = self
            .download_file_inner(url, path, headers, cache, pr, limits)
            .await?;
        if let Some(blob) = fetched.stored {
            let dest = path.to_path_buf();
            tokio::task::spawn_blocking(move || cas::place(&blob, &dest, false)).await??;
            return Ok(fetched.metadata);
        }
        if use_cache {
            // Best effort: a download that can't be kept is still a download.
            let path = path.to_path_buf();
            let pin = pin.map(str::to_string);
            let effective_filename = fetched.metadata.effective_filename.clone();
            let kept = tokio::task::spawn_blocking(move || {
                cas::store(
                    &path,
                    cas::Keep {
                        request_hash: &fetched.request_hash,
                        url: &fetched.url,
                        pin: pin.as_deref(),
                        validator: fetched.validator.as_ref(),
                        effective_filename,
                    },
                )
            })
            .await;
            if let Ok(Err(err)) | Err(err) = kept.map_err(Report::from) {
                debug!("could not keep the download: {err:#}");
            }
        }
        Ok(fetched.metadata)
    }

    /// [`Client::download_file_linked`] with the automatic host credentials, for
    /// callers that send no headers of their own.
    pub async fn download_file_stored<U: IntoUrl>(
        &self,
        url: U,
        dest: &Path,
        pin: Option<&str>,
        pr: Option<&dyn SingleReport>,
    ) -> Result<DownloadFileMetadata> {
        let url = url.into_url()?;
        let headers = host_auth_headers(&url)?;
        self.download_file_linked(url, dest, &headers, pin, pr)
            .await
    }

    /// Like [`Client::download_file_pinned`], but the download is kept in the
    /// store first and `dest` is a link to it where the filesystem allows one,
    /// so the bytes exist once. Across devices, or without a store, it is a
    /// copy. For callers that only read the file: a change through the link
    /// would change the stored file, which is hashed again before it is reused.
    pub async fn download_file_linked<U: IntoUrl>(
        &self,
        url: U,
        dest: &Path,
        headers: &HeaderMap,
        pin: Option<&str>,
        pr: Option<&dyn SingleReport>,
    ) -> Result<DownloadFileMetadata> {
        self.download_file_linked_with_options(
            url,
            dest,
            headers,
            pin,
            pr,
            DownloadOptions::default(),
        )
        .await
    }

    /// [`Client::download_file_linked`] with download size and retry limits.
    pub async fn download_file_linked_with_options<U: IntoUrl>(
        &self,
        url: U,
        dest: &Path,
        headers: &HeaderMap,
        pin: Option<&str>,
        pr: Option<&dyn SingleReport>,
        options: DownloadOptions,
    ) -> Result<DownloadFileMetadata> {
        let url = url.into_url()?;
        let metadata = self
            .download_file_linked_inner(url.clone(), dest, headers, pin, pr, options)
            .await?;
        if let Some(max_bytes) = options.max_bytes {
            ensure_download_within(dest, &url, max_bytes)?;
        }
        Ok(metadata)
    }

    async fn download_file_linked_inner(
        &self,
        url: Url,
        dest: &Path,
        headers: &HeaderMap,
        pin: Option<&str>,
        pr: Option<&dyn SingleReport>,
        options: DownloadOptions,
    ) -> Result<DownloadFileMetadata> {
        let name = dest
            .file_name()
            .ok_or_else(|| err!("download destination has no filename: {}", dest.display()))?
            .to_string_lossy()
            .to_string();
        let request_hash = download_request_hash(&url, headers);
        let staging = (cache_allowed(pin) && !Settings::get().generate_lockfiles())
            .then(|| cas::staging_path(&request_hash, &name))
            .flatten();
        let Some(staging) = staging else {
            return self
                .download_file_with_pin_limited(url, dest, headers, pin, pr, options)
                .await;
        };
        // Installs of the same request share `staging`. Hold it from the
        // download until the file is in the store or in place, so another
        // install can't replace or remove it in between. The download itself
        // locks its partial file, a different lock.
        let lock_path = staging.clone();
        let _staging_lock =
            tokio::task::spawn_blocking(move || crate::lock_file::LockFile::new(&lock_path).lock())
                .await??;
        let cache = CacheMode { pin, enabled: true };
        let fetched = self
            .download_file_inner(
                url,
                &staging,
                headers,
                cache,
                pr,
                DownloadLimits::new(options, headers),
            )
            .await?;
        let blob = match fetched.stored {
            Some(blob) => Some(blob),
            None => {
                let staged = staging.clone();
                let pin = pin.map(str::to_string);
                let effective_filename = fetched.metadata.effective_filename.clone();
                let validator = fetched.validator.clone();
                let hash = fetched.request_hash.clone();
                let fetched_url = fetched.url.clone();
                tokio::task::spawn_blocking(move || {
                    cas::ingest(
                        &staged,
                        cas::Keep {
                            request_hash: &hash,
                            url: &fetched_url,
                            pin: pin.as_deref(),
                            validator: validator.as_ref(),
                            effective_filename,
                        },
                    )
                })
                .await??
            }
        };
        let dest = dest.to_path_buf();
        // With nothing to index it by (no validator, no pin), or a pin it
        // doesn't match, the staged file is the download itself.
        let (source, link) = match &blob {
            Some(blob) => (blob.clone(), true),
            None => (staging.clone(), false),
        };
        tokio::task::spawn_blocking(move || cas::place(&source, &dest, link)).await??;
        if blob.is_none() {
            let _ = file::remove_file(&staging);
        }
        Ok(fetched.metadata)
    }

    /// With `use_cache`, a download kept under `pin` is reused outright, and one
    /// kept for the same request is offered to the server for revalidation and
    /// reused on `304 Not Modified`.
    async fn download_file_inner<U: IntoUrl>(
        &self,
        url: U,
        path: &Path,
        headers: &HeaderMap,
        cache: CacheMode<'_>,
        pr: Option<&dyn SingleReport>,
        limits: DownloadLimits,
    ) -> Result<Fetched> {
        let total_timeout = limits.time;
        let CacheMode {
            pin,
            enabled: use_cache,
        } = cache;
        let started = Instant::now();
        let url = url.into_url()?;
        let request_hash = download_request_hash(&url, headers);
        // A pinned download kept earlier needs no request, so this comes before
        // the offline check.
        if use_cache && let Some(hit) = pin.and_then(|pin| cas::lookup_pin(pin, url.as_str())) {
            let effective_filename = hit.effective_filename.clone();
            if let Some(blob) = tokio::task::spawn_blocking(move || hit.verified()).await? {
                return Ok(Fetched {
                    metadata: DownloadFileMetadata { effective_filename },
                    stored: Some(blob),
                    validator: None,
                    request_hash,
                    url: url.to_string(),
                });
            }
        }
        ensure!(
            !crate::network::offline(&Settings::get()),
            "offline mode is enabled"
        );
        debug!(
            "GET Downloading {} to {}",
            log_url(&url),
            display_path(path)
        );
        let parent = path.parent().unwrap();
        file::create_dir_all(parent)?;
        let partial = PartialDownload::new(path, download_request_hash(&url, headers))?;
        // Backends may already hold a lock for the destination while they
        // download it (for example rustup-init). Lock the downloader-owned
        // partial path instead so concurrent transfers are serialized without
        // recursively acquiring the caller's destination lock.
        let lock_path = partial.path.clone();
        let _download_lock =
            tokio::task::spawn_blocking(move || crate::lock_file::LockFile::new(&lock_path).lock())
                .await??;
        let attempt = Arc::new(AtomicUsize::new(0));
        let progress = Arc::new(DownloadProgress::default());
        let cached = if use_cache {
            cas::lookup_url(&request_hash, pin)
        } else {
            None
        };
        let outcome = Arc::new(AttemptOutcome {
            max_bytes: limits.bytes,
            netrc: Some(limits.netrc.clone()),
            cond: cached.as_ref().map(|c| c.validator.clone()),
            ..Default::default()
        });

        // Retry the whole transfer, resuming a validated partial response when
        // possible. send_once_with_https_fallback_allow_416 (not
        // send_with_https_fallback) is used inside to avoid retry-on-retry.
        let download = retry_async_with_retries("GET", &url, limits.retries, || {
            let attempt = attempt.clone();
            let progress = progress.clone();
            let request_url = url.clone();
            let partial = partial.clone();
            let outcome = outcome.clone();
            async move {
                if attempt.fetch_add(1, Ordering::Relaxed) > 0
                    && let Some(pr) = pr
                {
                    pr.retrying();
                }
                progress.start_attempt();
                // Boxed: inlined, this future nests deeply enough to overflow
                // the compiler's layout query depth in some callers.
                Box::pin(self.download_file_attempt(
                    request_url,
                    headers,
                    &partial,
                    pr,
                    &progress,
                    &outcome,
                ))
                .await
            }
        });

        // Warn (once) when the transfer crawls, instead of silently waiting out
        // the whole budget: a throttled host that trickles bytes never trips the
        // per-read `http_timeout`, and shims queued behind this install's lock
        // would otherwise wait with no hint of why.
        // With another server to turn to, the transfer is given up instead.
        let download = async {
            if let Some(window) = limits.slow_window {
                return tokio::select! {
                    result = download => result,
                    rate = wait_until_too_slow(window, &progress) => {
                        // As after a timeout below: keeps only a resumable partial.
                        if let Err(err) = partial.load() {
                            debug!("failed to validate abandoned partial download: {err:#}");
                        }
                        Err(err!(
                            "gave up on {}: it sent {}/s over {}",
                            log_url(&url),
                            bytesize::ByteSize::b(rate).display().iec(),
                            format_duration(window),
                        ))
                    }
                };
            }
            tokio::select! {
                result = download => result,
                never = warn_when_download_is_slow(&url, &progress) => match never {},
            }
        };

        let metadata = match tokio::time::timeout(total_timeout, download).await {
            Ok(result) => result?,
            Err(_) => {
                // A timeout cancels the transfer future before its normal cleanup
                // runs. Loading the sidecar removes an unvalidated partial while
                // preserving a resumable one.
                if let Err(err) = partial.load() {
                    debug!("failed to validate partial download after timeout: {err:#}");
                }
                return Err(DownloadTimedOut {
                    timeout: total_timeout,
                    url: log_url(&url).into_owned(),
                    attempt: attempt.load(Ordering::Relaxed),
                    received: progress.attempt.load(Ordering::Relaxed),
                }
                .into());
            }
        };

        // Complete the atomic rename after the cancellable transfer budget. A
        // blocking task cannot be cancelled once it starts, so keeping it out
        // of `timeout` prevents us from returning an error while it can still
        // install the destination in the background.
        let path = path.to_path_buf();
        if outcome.not_modified.load(Ordering::Relaxed)
            && let Some(cached) = cached
        {
            let effective_filename = cached.effective_filename();
            let hit = cached.into_hit();
            if let Some(blob) = tokio::task::spawn_blocking(move || hit.verified()).await? {
                return Ok(Fetched {
                    metadata: DownloadFileMetadata { effective_filename },
                    stored: Some(blob),
                    validator: None,
                    request_hash,
                    url: url.to_string(),
                });
            }
            // The stored file no longer matches what was recorded: fetch it again.
            drop(_download_lock);
            let cache = CacheMode {
                pin,
                enabled: false,
            };
            // What is left of the budget, not a fresh one.
            let remaining = total_timeout
                .checked_sub(started.elapsed())
                .filter(|left| !left.is_zero())
                .ok_or_else(|| {
                    err!(
                        "HTTP download timed out after {} for {}",
                        format_duration(total_timeout),
                        log_url(&url)
                    )
                })?;
            let limits = DownloadLimits {
                time: remaining,
                ..limits
            };
            return Box::pin(self.download_file_inner(url, &path, headers, cache, pr, limits))
                .await;
        }
        let persist_path = path.clone();
        tokio::task::spawn_blocking(move || partial.persist(&persist_path)).await??;
        let validator = outcome.validator.lock().unwrap().take();
        Ok(Fetched {
            metadata,
            stored: None,
            validator,
            request_hash,
            url: url.to_string(),
        })
    }

    async fn download_file_attempt(
        &self,
        url: Url,
        headers: &HeaderMap,
        partial: &PartialDownload,
        pr: Option<&dyn SingleReport>,
        progress: &DownloadProgress,
        outcome: &AttemptOutcome,
    ) -> Result<DownloadFileMetadata> {
        let max_bytes = outcome.max_bytes;
        let too_large = |max: u64| {
            err!(
                "download from {} is larger than {}",
                log_url(&url),
                bytesize::ByteSize::b(max).display().iec()
            )
        };
        let mut restarted_without_resume = false;
        loop {
            let resume = if restarted_without_resume {
                None
            } else {
                partial.load()?
            };
            if let Some((state, partial_size)) = &resume
                && state.total_size == Some(*partial_size)
            {
                if let Some(pr) = pr {
                    pr.set_length(*partial_size);
                    pr.set_position(*partial_size);
                }
                return Ok(DownloadFileMetadata {
                    effective_filename: state.effective_filename.clone(),
                });
            }

            let offset = resume.as_ref().map(|(_, size)| *size).unwrap_or(0);
            let netrc_state = outcome.netrc.as_ref().expect("download sets netrc state");
            let mut request_headers = with_saved_authorization(headers, netrc_state);
            request_headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
            let mut conditional = false;
            if resume.is_none()
                && let Some(cond) = &outcome.cond
            {
                conditional = true;
                match cond {
                    DownloadValidator::Etag(value) => {
                        request_headers.insert(IF_NONE_MATCH, HeaderValue::from_str(value)?);
                    }
                    DownloadValidator::LastModified { value, .. } => {
                        request_headers.insert(IF_MODIFIED_SINCE, HeaderValue::from_str(value)?);
                    }
                }
            }
            if let Some((state, _)) = &resume {
                request_headers.insert(RANGE, HeaderValue::from_str(&format!("bytes={offset}-"))?);
                request_headers.insert(
                    IF_RANGE,
                    HeaderValue::from_str(state.validator.as_header_value())?,
                );
            }

            let mut resp = self
                .send_once_with_https_fallback_allow_416(
                    Method::GET,
                    url.clone(),
                    &request_headers,
                    "GET",
                    netrc_state,
                )
                .await?;
            let response_filename = download_filename_hint(resp.url());
            // A relayed response comes from the local adapter (`localhost`);
            // the upstream GitHub host is the one actually sending the bytes.
            #[cfg(unix)]
            let served_by = if github_relay_socket(&url).is_some() {
                &url
            } else {
                resp.url()
            };
            #[cfg(not(unix))]
            let served_by = resp.url();
            progress.served_by(served_by);

            if conditional && resp.status() == StatusCode::NOT_MODIFIED {
                outcome.not_modified.store(true, Ordering::Relaxed);
                return Ok(DownloadFileMetadata::default());
            }
            *outcome.validator.lock().unwrap() = (resp.status() != StatusCode::PARTIAL_CONTENT)
                .then(|| response_validator(resp.headers()))
                .flatten();

            if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE {
                if let Some(ParsedContentRange::Unsatisfied { total }) = resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok())
                    .and_then(parse_content_range)
                {
                    debug!("range request at offset {offset} was unsatisfied for {total} bytes");
                }
                partial.clear()?;
                if offset > 0 && !restarted_without_resume {
                    restarted_without_resume = true;
                    continue;
                }
                resp.error_for_status_ref().map_err(redact_error_url)?;
            }

            let (write_offset, total_size, validator, resumable, effective_filename) =
                if resp.status() == StatusCode::PARTIAL_CONTENT {
                    let Some((state, _)) = resume else {
                        partial.clear()?;
                        if !restarted_without_resume {
                            restarted_without_resume = true;
                            continue;
                        }
                        bail!("server returned partial content without a resumable request");
                    };
                    let content_range = resp
                        .headers()
                        .get(CONTENT_RANGE)
                        .and_then(|value| value.to_str().ok())
                        .and_then(parse_content_range);
                    let Some(ParsedContentRange::Bytes { start, end, total }) = content_range
                    else {
                        partial.clear()?;
                        if restarted_without_resume {
                            bail!("server returned an invalid Content-Range response");
                        }
                        restarted_without_resume = true;
                        continue;
                    };
                    let validator = response_validator(resp.headers());
                    let response_length_matches = resp
                        .content_length()
                        .is_none_or(|length| length == end - start + 1);
                    if start != offset
                        || end + 1 != total
                        || !response_length_matches
                        || state.total_size.is_some_and(|expected| expected != total)
                        || validator
                            .as_ref()
                            .is_some_and(|value| !value.matches(&state.validator))
                        // A Last-Modified date that matched the saved one
                        // confirms the file; an unquoted ETag beside it does
                        // not undo that.
                        || (has_unusable_entity_tag(resp.headers())
                            && !matches!(validator, Some(DownloadValidator::LastModified { .. })))
                        // A date that is no validator confirms nothing either.
                        || (validator.is_none()
                            && has_rejected_last_modified(resp.headers(), &state.validator))
                    {
                        partial.clear()?;
                        if restarted_without_resume {
                            bail!("server returned inconsistent partial content");
                        }
                        restarted_without_resume = true;
                        continue;
                    }
                    // Keep the filename associated with the bytes already on disk.
                    // A redirect target may change between requests even when the
                    // server accepts the validator and Range header. Replacing the
                    // stored hint could make the completed bytes use a different
                    // archive format than the response that started the partial.
                    let effective_filename = state.effective_filename;
                    let validator = validator.unwrap_or(state.validator);
                    (
                        offset,
                        Some(total),
                        Some(validator),
                        true,
                        effective_filename,
                    )
                } else {
                    partial.clear()?;
                    let total_size = resp.content_length();
                    let validator = response_validator(resp.headers());
                    let resumable = total_size.is_some() && validator.is_some();
                    (
                        0,
                        total_size,
                        validator.filter(|_| resumable),
                        resumable,
                        response_filename,
                    )
                };

            if let Some(max) = max_bytes
                && total_size.is_some_and(|total| total > max)
            {
                partial.clear()?;
                return Err(too_large(max));
            }

            let state = validator.map(|validator| PartialDownloadState {
                version: PARTIAL_DOWNLOAD_STATE_VERSION,
                request_hash: partial.request_hash.clone(),
                validator,
                total_size,
                effective_filename: effective_filename.clone(),
            });
            if let Some(state) = &state {
                partial.write_state(state)?;
            } else {
                partial.remove_state_if_exists()?;
            }

            if let Some(pr) = pr {
                if let Some(total_size) = total_size {
                    pr.set_length(total_size);
                }
                pr.set_position(write_offset);
            }
            let mut file = tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .append(write_offset > 0)
                .truncate(write_offset == 0)
                .open(&partial.path)
                .await?;
            let mut over_limit = false;
            let transfer = async {
                let mut written = write_offset;
                while let Some(chunk) = resp.chunk().await.map_err(redact_error_url)? {
                    if crate::cancel::is_cancelled() {
                        bail!("download cancelled by user");
                    }
                    written += chunk.len() as u64;
                    if let Some(max) = max_bytes
                        && written > max
                    {
                        over_limit = true;
                        return Err(too_large(max));
                    }
                    file.write_all(&chunk).await?;
                    progress
                        .attempt
                        .fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    if let Some(pr) = pr {
                        pr.inc(chunk.len() as u64);
                    }
                }
                Ok::<_, Report>(())
            }
            .await;
            progress.received.store(true, Ordering::Relaxed);
            // Outside the transfer, so it also runs when the transfer failed.
            // `tokio::fs::File` buffers writes and dropping one does not flush,
            // so a transfer that dies part way through was leaving the bytes it
            // had already received unwritten — the resume then asked for a range
            // starting before them and downloaded them again. Whether any of it
            // survived depended on when the background flush happened to land.
            let persisted = async {
                file.shutdown().await?;
                file.sync_all().await?;
                Ok::<_, Report>(())
            }
            .await;
            // Before `clear()`: flushing into a file that has just been removed
            // would recreate it.
            if transfer.is_err()
                && (!resumable || over_limit)
                && let Err(err) = partial.clear()
            {
                debug!("failed to remove unvalidated partial download: {err:#}");
            }
            transfer?;
            persisted?;

            if let Some(total_size) = total_size {
                let actual_size = tokio::fs::metadata(&partial.path).await?.len();
                if actual_size != total_size {
                    return Err(DownloadSizeMismatch {
                        expected: total_size,
                        actual: actual_size,
                    }
                    .into());
                }
            }
            return Ok(DownloadFileMetadata { effective_filename });
        }
    }

    async fn send_with_https_fallback(
        &self,
        method: Method,
        url: Url,
        headers: &HeaderMap,
        verb_label: &str,
    ) -> Result<Response> {
        self.send_with_https_fallback_with_retries(
            method,
            url,
            headers,
            verb_label,
            crate::network::http_retries(&Settings::get()),
            true,
        )
        .await
    }

    async fn send_with_https_fallback_allow_error_status(
        &self,
        method: Method,
        url: Url,
        headers: &HeaderMap,
        verb_label: &str,
    ) -> Result<Response> {
        self.send_with_https_fallback_with_retries(
            method,
            url,
            headers,
            verb_label,
            crate::network::http_retries(&Settings::get()),
            false,
        )
        .await
    }

    async fn send_with_https_fallback_with_retries(
        &self,
        method: Method,
        url: Url,
        headers: &HeaderMap,
        verb_label: &str,
        retries: i64,
        error_for_status: bool,
    ) -> Result<Response> {
        let retry_state = new_retry_state(headers, false);
        retry_async_with_retries(verb_label, &url, retries, || async {
            let (headers, options) = attempt_options(&retry_state, error_for_status);
            self.send_once_with_https_fallback_with_retry_headers(
                method.clone(),
                url.clone(),
                &headers,
                verb_label,
                options,
            )
            .await
        })
        .await
    }

    /// Send with retries, turning the response into `T` inside the retried unit.
    /// reqwest resolves a request once the headers arrive, so reading the body
    /// after the retry loop leaves a mid-body connection drop unretried.
    /// Reading the body is bounded by `http_download_timeout`, as a file
    /// download is.
    async fn send_with_retries<T, F, Fut>(&self, req: RetryableRequest<'_>, read: F) -> Result<T>
    where
        F: Fn(Response) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        self.send_with_retries_body_timeout(
            req,
            read,
            crate::network::http_download_timeout(&Settings::get()),
        )
        .await
    }

    async fn send_with_retries_body_timeout<T, F, Fut>(
        &self,
        req: RetryableRequest<'_>,
        read: F,
        body_timeout: Duration,
    ) -> Result<T>
    where
        F: Fn(Response) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let retry_state = new_retry_state(req.headers, false);
        retry_async_with_retries(req.verb_label, &req.url, req.retries, || async {
            let (headers, options) = attempt_options(&retry_state, req.error_for_status);
            let resp = self
                .send_once_with_https_fallback_with_retry_headers(
                    req.method.clone(),
                    req.url.clone(),
                    &headers,
                    req.verb_label,
                    options,
                )
                .await?;
            read_body_within(body_timeout, &req.url, read(resp)).await
        })
        .await
    }

    /// One attempt with http→https fallback, no retry. Used as the inner step
    /// for both `send_with_https_fallback` (which adds retry) and
    /// `download_file_with_headers` (which has its own outer retry covering the
    /// chunk stream). Splitting this out avoids retry × retry blowup.
    /// The fallback only fires on connection-level errors (corporate proxy
    /// blocking plain http), not on HTTP status errors — falling back to https
    /// after the server already returned a 4xx/5xx makes no sense.
    async fn send_once_with_https_fallback_allow_416(
        &self,
        method: Method,
        url: Url,
        headers: &HeaderMap,
        verb_label: &str,
        netrc_state: &RetryStateHandle,
    ) -> Result<Response> {
        let use_netrc = netrc_state.lock().unwrap().use_netrc;
        self.send_once_with_https_fallback_with_retry_headers(
            method,
            url,
            headers,
            verb_label,
            SendOnceOptions::new(Some(netrc_state.clone()), use_netrc)
                .allow_range_not_satisfiable(),
        )
        .await
    }

    async fn send_once_with_https_fallback_with_retry_headers(
        &self,
        method: Method,
        url: Url,
        headers: &HeaderMap,
        verb_label: &str,
        options: SendOnceOptions,
    ) -> Result<Response> {
        match self
            .send_once_with_retry_headers(
                method.clone(),
                url.clone(),
                headers,
                verb_label,
                options.clone(),
            )
            .await
        {
            Ok(resp) => Ok(resp),
            Err(err) if url.scheme() == "http" && is_unreachable(&err) => {
                let mut url = url;
                url.set_scheme("https").unwrap();
                let (headers, options) = https_fallback_attempt(headers, options);
                self.send_once_with_retry_headers(method, url, &headers, verb_label, options)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    async fn send_once_with_retry_headers(
        &self,
        method: Method,
        url: Url,
        headers: &HeaderMap,
        verb_label: &str,
        options: SendOnceOptions,
    ) -> Result<Response> {
        self.send_once_inner(method, url, headers, verb_label, options)
            .await
    }

    async fn send_once_inner(
        &self,
        method: Method,
        mut url: Url,
        headers: &HeaderMap,
        verb_label: &str,
        options: SendOnceOptions,
    ) -> Result<Response> {
        let original_url = url.clone();
        let (headers, forward_rules) = split_forward_rules(headers);
        let headers = &headers;
        crate::resolve_progress::fetching(&url);
        #[cfg(unix)]
        if let Some(socket) = github_relay_socket(&url) {
            let response = crate::github_relay::unix::request(
                std::path::Path::new(&socket),
                method,
                &url,
                headers,
            )
            .await?;
            // This path returns before the GitHub 403 handling below, so without
            // this a relayed rate limit stays a bare status error that
            // `is_transient` calls deterministic and never retries. The relay
            // authenticates upstream itself, so report auth from the headers we
            // sent rather than claiming a token we do not hold. If the adapter
            // does not forward the rate-limit headers this simply does not
            // match, leaving the previous behaviour.
            if options.error_for_status
                && is_github_forbidden(&url, &response)
                && is_github_rate_limited(&response)
            {
                let status_error = response
                    .error_for_status_ref()
                    .expect_err("403 response should be an error");
                let status_error = redact_error_url(status_error);
                let used_github_token = headers.contains_key(AUTHORIZATION);
                let rate_limit = github_rate_limit_summary(&response);
                let body = read_bounded_error_body(response, self.timeout).await;
                return Err(github_forbidden_report(
                    status_error,
                    used_github_token,
                    rate_limit,
                    true,
                    &body,
                ));
            }
            return options.check_response(response);
        }
        apply_url_replacements(&mut url);
        crate::resolve_progress::fetching(&url);
        let host_key = http_host_key(&url);
        if crate::network::prefer_offline(&Settings::get())
            && let Some(host) = &host_key
            && let Some(cause) = UNAVAILABLE_HTTP_HOSTS.lock().unwrap().get(host).cloned()
        {
            return Err(UnavailableHttpHost {
                origin: host.clone(),
                cause,
            }
            .into());
        }
        debug!("{} {}", verb_label, log_url(&url));

        // Apply netrc credentials after URL replacement.
        //
        // netrc is treated as a *fallback*, mirroring curl's behavior: an
        // explicit Authorization header (e.g. the forge token resolved by
        // `host_auth_headers` from GITHUB_TOKEN/gh/github_tokens.toml) wins
        // over netrc. The one exception is when a URL replacement actually
        // redirected the request to a different URL — in that case the
        // pre-existing credentials were built for the *original* host and are
        // removed before netrc credentials scoped to the new host are applied.
        // This preserves the #7164 use case
        // (replace a public URL with a private mirror authenticated via
        // netrc) without clobbering forge tokens on un-redirected requests.
        let mut final_headers = headers.clone();
        clear_cross_host_credentials(&mut final_headers, &original_url, &url);
        // A redirect follows only the rules whose header survived host scoping, so a
        // netrc login added below for a replacement host never inherits a rule written
        // for the original host's header. Retries re-attach the full rules because they
        // start again from the original URL.
        let redirect_rules = forward_rules.scoped_to(&final_headers);
        // Refuse the downgrade for credentials that survive host scoping: a same-server
        // rewrite keeps the original Authorization, and userinfo written into the rule
        // itself is sent as-is. This runs before netrc because netrc credentials are
        // scoped to the *replacement* host by the user, who already gets them sent to a
        // plain `http://` URL with no rewrite involved — a rewrite must not be stricter
        // than the direct request, or an http mirror fronting an https origin (#7164)
        // becomes unusable.
        ensure_secure_replacement_credentials(&original_url, &url, &final_headers)?;
        // Set when netrc changed the Authorization header, on the original host or on
        // the host a URL replacement sent the request to.
        let mut netrc_fallback_used = false;
        if options.use_netrc
            && !(options.netrc_replacement_only && url.host() == original_url.host())
        {
            let before = final_headers.get(AUTHORIZATION).cloned();
            final_headers = with_netrc_fallback(final_headers, &original_url, &url)?;
            netrc_fallback_used = final_headers.get(AUTHORIZATION) != before.as_ref();
        }

        let request_timeout = self.request_timeout();
        let timeout = matches!(self.kind, ClientKind::Fetch).then_some(request_timeout);
        let resp = match self
            .send_scoped(&method, &url, &final_headers, &redirect_rules, timeout)
            .await
        {
            Ok(resp) => resp,
            Err(SendError::Refused(message)) => return Err(err!(message)),
            Err(SendError::Reqwest(err)) => {
                let err = err.without_url();
                if crate::network::prefer_offline(&Settings::get())
                    && is_hard_connection_failure(&err)
                    && let Some(host) = host_key
                {
                    UNAVAILABLE_HTTP_HOSTS
                        .lock()
                        .unwrap()
                        .insert(host, err.to_string());
                }
                if err.is_timeout() {
                    let (setting, env_var) = match self.kind {
                        ClientKind::Http => ("http_timeout", "MISE_HTTP_TIMEOUT"),
                        ClientKind::Fetch => (
                            "fetch_remote_versions_timeout",
                            "MISE_FETCH_REMOTE_VERSIONS_TIMEOUT",
                        ),
                    };
                    let hint = format!(
                        "HTTP timed out after {} for {} (change with `{}` or env `{}`).",
                        format_duration(request_timeout),
                        log_url(&url),
                        setting,
                        env_var
                    );
                    // wrap_err preserves the underlying reqwest::Error in the chain so
                    // is_transient() can still classify this as a retryable timeout.
                    return Err(Report::new(err).wrap_err(hint));
                }
                return Err(err.into());
            }
        };
        if *env::MISE_LOG_HTTP {
            eprintln!("{} {} {}", verb_label, log_url(&url), resp.status());
        }
        debug!("{} {} {}", verb_label, log_url(&url), resp.status());
        display_github_rate_limit(&resp);
        if options.retry_github_oauth_401
            && let Some(stale_access_token) =
                stale_github_oauth_unauthorized_token(&original_url, &final_headers, &resp)
            && let Some(host) = original_url.host_str()
        {
            match crate::github::oauth::refresh_cached_token_for_host(host, &stale_access_token)
                .await
            {
                Ok(Some(token)) => {
                    let mut headers = headers.clone();
                    if let Ok(value) = HeaderValue::from_str(format!("Bearer {token}").as_str()) {
                        crate::github::remember_token_source(
                            host,
                            &token,
                            crate::github::TokenSource::GithubOauth,
                        );
                        headers.insert(AUTHORIZATION, value);
                        forward_rules.attach_to(&mut headers);
                        if let Some(retry_state) = &options.retry_state {
                            *retry_state.lock().unwrap() = RetryState {
                                headers: headers.clone(),
                                use_netrc: false,
                                netrc_replacement_only: false,
                            };
                        }
                        debug!(
                            "{} {} retrying with refreshed GitHub OAuth token after 401",
                            verb_label,
                            log_url(&url)
                        );
                        return Box::pin(self.send_once_inner(
                            method,
                            original_url,
                            &headers,
                            verb_label,
                            options.recursive_retry(),
                        ))
                        .await;
                    } else {
                        debug!(
                            "refreshed GitHub OAuth token contains invalid header bytes; skipping retry"
                        );
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    crate::github::oauth::log_refresh_error(&err);
                }
            }
        }
        // A stale netrc login earns a 401 even from hosts that serve the resource
        // anonymously (a public GitLab release asset, or a public mirror a URL
        // replacement points at). netrc is only a fallback, so retry once without it
        // rather than fail; a mirror that needs the login fails the same way again. Callers that read the status
        // themselves (`allow_error_status`) keep the 401, and a response from
        // another origin after a redirect never saw the netrc header.
        if netrc_fallback_used
            && options.error_for_status
            && resp.status() == StatusCode::UNAUTHORIZED
            && resp.url().origin() == url.origin()
        {
            let mut headers = headers.clone();
            forward_rules.attach_to(&mut headers);
            debug!(
                "{} {} retrying without netrc credentials after 401",
                verb_label,
                log_url(&url)
            );
            // Later attempts of an outer retry loop must not resend the rejected login.
            if let Some(retry_state) = &options.retry_state {
                *retry_state.lock().unwrap() = RetryState {
                    headers: headers.clone(),
                    use_netrc: false,
                    netrc_replacement_only: false,
                };
            }
            return Box::pin(self.send_once_inner(
                method,
                original_url,
                &headers,
                verb_label,
                options.recursive_retry(),
            ))
            .await;
        }
        // raw.githubusercontent.com answers a token it does not accept (expired,
        // revoked) with a 404 rather than a 401, even for a public repository, so
        // the file looks missing. Retry once without the token: a public file
        // then arrives, and a private one is the same 404 as before. Callers that
        // read the status themselves get the retried response too, so a rejected
        // token cannot make a file they probe for look absent.
        if let Some(token) = raw_content_token_to_drop(&url, resp.status(), &final_headers) {
            let token_source = url
                .host_str()
                .and_then(|host| crate::github::token_source_for_token(host, token));
            let mut headers = final_headers.clone();
            headers.remove(AUTHORIZATION);
            forward_rules.attach_to(&mut headers);
            if let Some(retry_state) = &options.retry_state {
                *retry_state.lock().unwrap() = RetryState {
                    headers: headers.clone(),
                    use_netrc: false,
                    netrc_replacement_only: false,
                };
            }
            debug!(
                "{} {} retrying without GitHub auth after 404",
                verb_label,
                log_url(&url)
            );
            let retried = Box::pin(self.send_once_inner(
                method,
                original_url,
                &headers,
                verb_label,
                options.recursive_retry(),
            ))
            .await?;
            if retried.status().is_success() {
                warn_once!("{}", rejected_raw_token_warning(token_source.as_ref()));
            }
            return Ok(retried);
        }
        if options.error_for_status && is_github_unauthorized(&url, &resp) {
            // A static invalid/expired token (env var, gh CLI, ...) produces a 401
            // that the OAuth-refresh path above cannot recover. Surface a clear
            // error naming the token source instead of a bare status error. See #7218.
            let status_error = resp
                .error_for_status_ref()
                .expect_err("401 response should be an error");
            let status_error = redact_error_url(status_error);
            let used_github_token = final_headers.contains_key(AUTHORIZATION);
            // Use the source captured when this exact token was added to the request.
            // A netrc/caller-provided header must not be blamed on an unrelated token.
            let token_source = final_headers
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .zip(original_url.host_str())
                .and_then(|(token, host)| crate::github::token_source_for_token(host, token));
            let body = read_bounded_error_body(resp, self.timeout).await;
            return Err(github_unauthorized_report(
                status_error,
                used_github_token,
                token_source.as_ref(),
                &body,
            ));
        }
        if options.error_for_status && is_github_forbidden(&url, &resp) {
            let status = resp.status();
            let status_error = resp
                .error_for_status_ref()
                .expect_err("403 response should be an error");
            let status_error = redact_error_url(status_error);
            let used_github_token = final_headers.contains_key(AUTHORIZATION);
            let rate_limit = github_rate_limit_summary(&resp);
            let rate_limited = is_github_rate_limited(&resp);
            let body = read_bounded_error_body(resp, self.timeout).await;
            // Retry without auth when the response mentions IP allow lists: GitHub App
            // installation tokens (`ghs_*`) get 403 on public API resources for orgs with IP
            // allow lists; stripping auth avoids that path.
            // https://github.com/orgs/community/discussions/191185
            // https://github.com/jdx/mise/discussions/9119
            // Kept to api.github.com: stripping Authorization and re-sending is
            // a response to that specific GitHub.com behaviour, not something
            // to start doing against an enterprise host.
            if used_github_token
                && url.host_str() == Some("api.github.com")
                && body.contains("IP allow list")
            {
                let mut headers = final_headers;
                headers.remove(AUTHORIZATION);
                forward_rules.attach_to(&mut headers);
                debug!(
                    "{} {} retrying without GitHub auth after {}",
                    verb_label,
                    log_url(&url),
                    status
                );
                return Box::pin(self.send_once_inner(
                    method,
                    original_url,
                    &headers,
                    verb_label,
                    options.recursive_retry(),
                ))
                .await;
            }
            return Err(github_forbidden_report(
                status_error,
                used_github_token,
                rate_limit,
                rate_limited,
                &body,
            ));
        }
        options.check_response(resp)
    }
}

pub struct TextRequest<'a> {
    client: &'a Client,
    // Parsed lazily by `get_text_request`; an invalid URL surfaces as an error in
    // `send()` rather than a panic. See #3547.
    url: Result<Url, String>,
    extra_headers: HeaderMap,
    retries: i64,
    allow_html: bool,
    host_auth: bool,
    max_bytes: usize,
}

impl TextRequest<'_> {
    pub fn headers(mut self, headers: &HeaderMap) -> Self {
        self.extra_headers.extend(headers.clone());
        self
    }

    pub fn retries(mut self, retries: i64) -> Self {
        self.retries = retries;
        self
    }

    /// Cap the configured retry budget, including when it is already zero.
    pub fn max_retries(mut self, max_retries: i64) -> Self {
        self.retries = self.retries.min(max_retries);
        self
    }

    /// Accept an HTML body instead of rejecting it, for callers that parse
    /// arbitrary content such as directory listings.
    pub fn allow_html(mut self) -> Self {
        self.allow_html = true;
        self
    }

    /// Leave out the credentials [`host_auth_headers`] adds by host alone, for a
    /// URL that a third party chose, such as a link in a release. Sending them
    /// would fetch for the third party whatever the user can read there; the
    /// caller passes the credentials the request is meant to carry with
    /// [`Self::headers`]. A netrc login still follows the tool's scope, as
    /// on any other request for the tool: a trusted tool sends it, and a
    /// project tool in safe mode does not, except to a host an operator's URL
    /// replacement sent the request to, when project config does not name
    /// that host (see [`crate::untrusted_hosts::netrc_denied_on_replacement_host`]).
    pub fn without_host_auth(mut self) -> Self {
        self.host_auth = false;
        self
    }

    /// Fail once the decoded body passes `limit` bytes instead of
    /// [`MAX_BODY_BYTES`], for a document that is much smaller when genuine
    /// and is parsed before anything has verified it.
    pub fn max_bytes(mut self, limit: usize) -> Self {
        self.max_bytes = limit;
        self
    }

    pub async fn send(mut self) -> Result<String> {
        ensure!(
            !crate::network::offline(&Settings::get()),
            "offline mode is enabled"
        );
        let mut url = self.url.clone().map_err(|e| err!(e))?;
        // Merge GitHub headers with any extra headers provided
        // Without host auth no token is looked up, but a GitHub API URL still
        // gets the media type, or the Contents API answers with JSON.
        let mut headers = if self.host_auth {
            host_auth_headers(&url)?
        } else {
            crate::github::media_type_headers(&url)
        };
        headers.extend(self.extra_headers.clone());
        let max_bytes = self.max_bytes;
        let text = self
            .client
            .send_with_retries(
                RetryableRequest {
                    method: Method::GET,
                    url: url.clone(),
                    headers: &headers,
                    verb_label: "GET",
                    retries: self.retries,
                    error_for_status: true,
                },
                |resp| async move {
                    Ok(buffer_body_with_limit(resp, max_bytes)
                        .await?
                        .text()
                        .await
                        .map_err(redact_error_url)?)
                },
            )
            .await?;
        if !self.allow_html && text.starts_with("<!DOCTYPE html>") {
            if url.scheme() == "http" {
                // try with https since http may be blocked
                url.set_scheme("https").unwrap();
                self.url = Ok(url);
                return Box::pin(self.send()).await;
            }
            bail!("Got HTML instead of text from {}", log_url(&url));
        }
        Ok(text)
    }
}

/// Matches what [`is_github_unauthorized`] accepts, so a GitHub Enterprise
/// Server host gets the same 403 report and rate-limit classification as
/// api.github.com rather than a bare status error.
fn is_github_forbidden(url: &Url, resp: &Response) -> bool {
    resp.status() == StatusCode::FORBIDDEN && crate::github::is_github_api_url(url)
}

fn is_github_unauthorized(url: &Url, resp: &Response) -> bool {
    resp.status() == StatusCode::UNAUTHORIZED && crate::github::is_github_api_url(url)
}

/// Fails, removing `path`, when a download capped at `max_bytes` came out
/// larger. The transfer enforces the cap as bytes arrive, but a download can
/// also be satisfied without a transfer: a stored copy the server says is
/// still current, a pinned copy, or a partial download that was already
/// complete, any of which an uncapped download of the same URL may have left.
fn ensure_download_within(path: &Path, url: &Url, max_bytes: u64) -> Result<()> {
    if std::fs::metadata(path)?.len() > max_bytes {
        let _ = std::fs::remove_file(path);
        bail!(
            "download from {} is larger than {}",
            log_url(url),
            bytesize::ByteSize::b(max_bytes).display().iec()
        );
    }
    Ok(())
}

/// Awaits `read`, which reads a response body, for at most `timeout`. Only
/// `Fetch` requests carry a total request timeout; on the `Http` client the
/// idle `read_timeout` restarts whenever a byte arrives, so a body that
/// trickles in needs its own deadline. The error is not a reqwest timeout, so
/// it is not retried.
async fn read_body_within<T>(
    timeout: Duration,
    url: &Url,
    read: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(timeout, read).await {
        Ok(result) => result,
        Err(_) => Err(BodyTimedOut {
            timeout,
            url: log_url(url).into_owned(),
        }
        .into()),
    }
}

/// A response body that did not finish arriving within `http_download_timeout`.
/// A caller that falls back when a host is unavailable can treat it as that.
#[derive(Debug, thiserror::Error)]
#[error(
    "HTTP response body timed out after {} for {url} (change with `http_download_timeout` or env `MISE_HTTP_DOWNLOAD_TIMEOUT`)",
    format_duration(*timeout)
)]
pub struct BodyTimedOut {
    timeout: Duration,
    url: String,
}

/// A file download, retries included, that did not finish within
/// `http_download_timeout`.
#[derive(Debug, thiserror::Error)]
#[error(
    "HTTP download timed out after {} for {url} (attempt {attempt}, {received} bytes received; change with `http_download_timeout` or env `MISE_HTTP_DOWNLOAD_TIMEOUT`)",
    format_duration(*timeout)
)]
struct DownloadTimedOut {
    timeout: Duration,
    url: String,
    attempt: usize,
    received: u64,
}

/// Most decoded bytes a successful response may hold in memory when mise parses
/// it rather than saving it to a file. The client inflates gzip and zstd
/// transparently, so neither `Content-Length` nor the bytes on the wire bound
/// what `json()`, `text()` or `bytes()` collect: a 1 MiB gzip reply can inflate
/// to 1 GiB. The largest documents read this way, Homebrew's formula list and
/// GitHub release pages, are a few tens of MiB. Downloads stream to disk and
/// are not affected; a caller that parses something larger passes its own
/// limit to [`buffer_body_with_limit`].
/// Lower in tests, which have to send more than this to reach it.
pub const MAX_BODY_BYTES: usize = if cfg!(test) {
    1024 * 1024
} else {
    128 * 1024 * 1024
};

/// [`buffer_body_with_limit`] with [`MAX_BODY_BYTES`].
pub async fn buffer_body(resp: Response) -> Result<Response> {
    buffer_body_with_limit(resp, MAX_BODY_BYTES).await
}

/// The error [`buffer_body_with_limit`] fails with when a body passes its
/// limit, so a caller can tell a server that sent too much from one that
/// could not be reached. It can sit anywhere in the error's chain.
#[derive(Debug)]
pub struct BodyTooLarge {
    url: String,
    limit: usize,
}

impl BodyTooLarge {
    /// Whether `err` is, or was caused by, a body over its limit.
    pub fn is_cause_of(err: &jdx_err::Report) -> bool {
        err.chain().any(|cause| cause.is::<Self>())
    }
}

impl std::fmt::Display for BodyTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "response body from {} is larger than {}",
            self.url,
            bytesize::ByteSize::b(self.limit as u64).display().iec()
        )
    }
}

impl std::error::Error for BodyTooLarge {}

/// Reads the decoded body chunk by chunk, failing once it passes `limit`, and
/// returns the response with the body buffered, ready for `json()`, `text()`
/// or `bytes()`. Those collect whatever the server sends, so call this first.
/// The read is also bounded by `http_download_timeout`. Neither failure is a
/// transport error, so neither is retried.
pub async fn buffer_body_with_limit(mut resp: Response, limit: usize) -> Result<Response> {
    let too_large = |url: &Url| {
        jdx_err::Report::new(BodyTooLarge {
            url: log_url(url).into_owned(),
            limit,
        })
    };
    if resp
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(too_large(resp.url()));
    }
    // Bounded in time as well as size: a caller may hold a response from a
    // client with only an idle read timeout, which a body that trickles in a
    // byte at a time never trips.
    let url = resp.url().clone();
    let read = async {
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(redact_error_url)? {
            if bytes.len() + chunk.len() > limit {
                return Err(too_large(resp.url()));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    };
    let bytes = read_body_within(
        crate::network::http_download_timeout(&Settings::get()),
        &url,
        read,
    )
    .await?;
    let mut buffered = ::http::Response::builder()
        .status(resp.status())
        .version(resp.version())
        .url(resp.url().clone())
        .body(bytes)?;
    *buffered.headers_mut() = std::mem::take(resp.headers_mut());
    Ok(buffered.into())
}

/// Most values (scalars, arrays and objects) a JSON document from the network
/// may hold. [`MAX_BODY_BYTES`] bounds the text but not what it is parsed into:
/// as a `serde_json::Value`, `[0],` is four bytes of text and about 360 bytes
/// of memory, so a body within that limit could take over 10 GiB. A document
/// at this many values takes about 1.5 GiB at worst. A body has to average
/// under 32 bytes of text a value to hold them within the byte limit, so a
/// document of real data, such as a GitHub release page, reaches that limit
/// first. Lower in tests, which have to send more than this to reach it.
pub const MAX_JSON_VALUES: usize = if cfg!(test) { 10_000 } else { 4_000_000 };

/// Parses JSON that a server sent, failing before anything is built from it if
/// it holds more than [`MAX_JSON_VALUES`] values. Use it instead of `json()` or
/// `serde_json::from_slice` on a body that only [`buffer_body`] has bounded.
pub fn parse_json<T: serde::de::DeserializeOwned>(json: &[u8]) -> Result<T> {
    ensure_json_values_bounded(json)?;
    Ok(serde_json::from_slice(json)?)
}

/// Fails when `text`, read as JSON, could hold more than [`MAX_JSON_VALUES`]
/// values. For a body that an expression may parse with `fromJSON`, checked
/// before the expression runs.
pub fn ensure_json_values_bounded(text: &[u8]) -> Result<()> {
    ensure!(
        json_value_count(text) <= MAX_JSON_VALUES,
        "JSON document holds more than {MAX_JSON_VALUES} values"
    );
    Ok(())
}

/// An upper bound on the values in `json`, without parsing it: every value but
/// the outermost follows a `[` or a `,`, or is a member whose name follows a
/// `{` or a `,`, so there are no more values than those three outside strings.
pub fn json_value_count(json: &[u8]) -> usize {
    let (mut values, mut in_string, mut escaped) = (1, false, false);
    for &byte in json {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b',' | b'[' | b'{' => values += 1,
                _ => {}
            }
        }
    }
    values
}

/// Maximum body bytes buffered when building a GitHub error report, so an
/// oversized or slow-trickling error response can't exhaust memory. The overall
/// request timeout bounds the time; this bounds the memory.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Reads at most [`MAX_ERROR_BODY_BYTES`] of the response body for use in an
/// error message, streaming chunk-by-chunk instead of buffering the whole body,
/// and abandoning the read after `deadline` so a slowly-trickling response can't
/// block indefinitely (the `Http` client has no overall request timeout, only an
/// idle `read_timeout`). On timeout the partial body is dropped and "" returned.
pub async fn read_bounded_error_body(resp: Response, deadline: Duration) -> String {
    let read = async move {
        let mut resp = resp;
        let mut bytes = Vec::new();
        while let Ok(Some(chunk)) = resp.chunk().await {
            let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(bytes.len());
            if remaining == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        }
        String::from_utf8_lossy(&bytes).to_string()
    };
    tokio::time::timeout(deadline, read)
        .await
        .unwrap_or_default()
}

/// The GitHub token a raw.githubusercontent.com request should be retried
/// without: the one it carried when the answer was a 404. Any scheme, unlike
/// `is_github_raw_content_url`, whose https rule keeps a token off cleartext:
/// dropping a token can never leak one.
fn raw_content_token_to_drop<'a>(
    url: &Url,
    status: StatusCode,
    headers: &'a HeaderMap,
) -> Option<&'a str> {
    if status != StatusCode::NOT_FOUND || url.host_str() != Some("raw.githubusercontent.com") {
        return None;
    }
    headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

/// What to tell the user when raw.githubusercontent.com served a file only once
/// mise stopped sending their GitHub token: the token is not being accepted, and
/// the requests that need it (private repositories, the API) will fail too.
fn rejected_raw_token_warning(token_source: Option<&crate::github::TokenSource>) -> String {
    let source = match token_source {
        Some(crate::github::TokenSource::EnvVar(var)) => format!("token in `{var}`"),
        Some(source) => format!("token from {source}"),
        None => "configured GitHub token".to_string(),
    };
    format!(
        "GitHub did not accept the {source}: raw.githubusercontent.com answered 404 until mise \
         retried without it. Check that it is valid and not expired with `mise token github` — \
         see https://mise.jdx.dev/dev-tools/github-tokens.html"
    )
}

fn github_unauthorized_report(
    status_error: reqwest::Error,
    used_github_token: bool,
    token_source: Option<&crate::github::TokenSource>,
    body: &str,
) -> Report {
    // Only report a token when one was actually sent: the process may have a
    // GitHub token env var set that wasn't applied to this request.
    let auth = if !used_github_token {
        "no".to_string()
    } else {
        token_source
            .map(|source| format!("yes (token from {source})"))
            .unwrap_or_else(|| "yes".to_string())
    };
    let body = format_response_body(body);
    let hint = if used_github_token {
        let source = match token_source {
            Some(crate::github::TokenSource::EnvVar(var)) => format!("token in `{var}`"),
            Some(source) => format!("token from {source}"),
            None => "configured GitHub token".to_string(),
        };
        format!(
            "\nhint: the {source} was rejected by GitHub (401 Unauthorized). Verify it is a \
             valid, non-expired token for this host with the required scopes — see \
             https://mise.jdx.dev/dev-tools/github-tokens.html"
        )
    } else {
        String::new()
    };
    GithubRefused(format!(
        "{status_error}\ngithub auth: {auth}\ngithub response: {body}{hint}"
    ))
    .into()
}

fn github_forbidden_report(
    status_error: reqwest::Error,
    used_github_token: bool,
    rate_limit: Option<String>,
    rate_limited: bool,
    body: &str,
) -> Report {
    let token_status = if used_github_token { "yes" } else { "no" };
    let rate_limit = rate_limit
        .map(|summary| format!("\ngithub rate limit: {summary}"))
        .unwrap_or_default();
    let body = format_response_body(body);
    let message =
        format!("{status_error}\ngithub auth: {token_status}{rate_limit}\ngithub response: {body}");
    if rate_limited {
        return GithubRateLimited(message).into();
    }
    GithubRefused(message).into()
}

/// Whether a GitHub 403 is a rate limit rather than a refusal.
///
/// `x-ratelimit-remaining: 0` covers the primary limit; `retry-after` covers
/// the secondary limits, which can arrive with quota still on the clock. Mirrors
/// what [`display_github_rate_limit`] reports so the two cannot disagree.
fn is_github_rate_limited(resp: &Response) -> bool {
    let headers = resp.headers();
    let exhausted = headers
        .get("x-ratelimit-remaining")
        .and_then(|h| h.to_str().ok())
        .is_some_and(|remaining| remaining == "0");
    exhausted || headers.contains_key("retry-after")
}

fn format_response_body(body: &str) -> String {
    const MAX_BODY_CHARS: usize = 4096;
    if body.trim().is_empty() {
        return "<empty>".to_string();
    }

    let mut chars = body.chars();
    let mut formatted: String = chars.by_ref().take(MAX_BODY_CHARS).collect();
    if chars.next().is_some() {
        formatted.push_str("\n<truncated>");
    }
    formatted
}

fn github_rate_limit_summary(resp: &Response) -> Option<String> {
    let headers = resp.headers();
    let limit = headers
        .get("x-ratelimit-limit")
        .and_then(|h| h.to_str().ok());
    let remaining = headers
        .get("x-ratelimit-remaining")
        .and_then(|h| h.to_str().ok());
    let resource = headers
        .get("x-ratelimit-resource")
        .and_then(|h| h.to_str().ok());
    let reset = headers
        .get("x-ratelimit-reset")
        .and_then(|h| h.to_str().ok());

    if limit.is_none() && remaining.is_none() && resource.is_none() && reset.is_none() {
        return None;
    }

    Some(format!(
        "{}/{}{}{}",
        remaining.unwrap_or("?"),
        limit.unwrap_or("?"),
        resource
            .map(|resource| format!(" ({resource})"))
            .unwrap_or_default(),
        reset
            .map(|reset| format!(", resets at {reset}"))
            .unwrap_or_default()
    ))
}

fn stale_github_oauth_unauthorized_token(
    url: &Url,
    headers: &HeaderMap,
    resp: &Response,
) -> Option<String> {
    if resp.status() != StatusCode::UNAUTHORIZED || !crate::github::is_github_api_url(url) {
        return None;
    }
    let host = url.host_str()?;
    let token = crate::github::oauth::cached_access_token_for_host(host)?;
    let header_token = headers
        .get(AUTHORIZATION)
        .and_then(|header| header.to_str().ok())
        .and_then(|header| header.strip_prefix("Bearer "))?;
    if header_token == token {
        Some(header_token.to_string())
    } else {
        None
    }
}

pub fn error_code(e: &Report) -> Option<u16> {
    // The real status first: a message can mention 404 without being one, such
    // as a 429 whose `Retry-After` is 404 seconds.
    if let Some(status) = e
        .downcast_ref::<reqwest::Error>()
        .and_then(reqwest::Error::status)
    {
        return Some(status.as_u16());
    }
    if e.downcast_ref::<crate::github::RememberedNotFound>()
        .is_some()
    {
        return Some(StatusCode::NOT_FOUND.as_u16());
    }
    // GitHub's 401 and 403 are never one, though the message has the URL, and an
    // owner or a repository can have 404 in its name.
    if e.downcast_ref::<GithubRefused>().is_some()
        || e.downcast_ref::<GithubRateLimited>().is_some()
    {
        return None;
    }
    if e.to_string().contains("404") {
        // TODO: not this when I can figure out how to use eyre properly
        return Some(404);
    }
    None
}

/// The automatic host credentials for `url` (a forge token, say) with `headers` layered
/// on top, so a configured header replaces the one of the same name and every other
/// automatic header is kept. Every request that takes caller headers sends this.
pub fn with_host_auth(url: &Url, headers: &HeaderMap) -> Result<HeaderMap> {
    let mut merged = host_auth_headers(url)?;
    merged.extend(headers.clone());
    Ok(merged)
}

pub fn host_auth_headers(url: &Url) -> Result<HeaderMap> {
    // raw.githubusercontent.com is not an API host, but a private repository's
    // files are a 404 without the token, so it is routed here too. `get_headers`
    // decides what each host actually gets.
    if crate::github::is_github_api_url(url) || crate::github::is_github_raw_content_url(url) {
        // A host that a project tool's URL named in safe mode; see
        // `untrusted_hosts`. No token is looked up for it, so one that cannot be
        // sent cannot fail the request either. The media type headers stay, so
        // what is public there still downloads.
        if crate::untrusted_hosts::host_auth_denied(url) {
            return Ok(crate::github::media_type_headers(url));
        }
        return crate::github::get_headers(url.as_str(), crate::github::API_URL);
    }

    // A generic URL does not carry the configured GitHub Enterprise, GitLab or
    // Forgejo API origin, so it cannot establish a safe trust boundary for those
    // tokens. Their backend-specific callers must pass the request and API URLs
    // directly to the corresponding `get_headers` function.
    Ok(HeaderMap::new())
}

/// Decide whether netrc credentials should be applied to a request.
///
/// netrc is a *fallback*: an explicit Authorization header (e.g. a forge
/// token resolved from GITHUB_TOKEN/gh/github_tokens.toml) takes precedence
/// over netrc, matching curl's behavior. The exception is a URL replacement
/// that redirected the request to a *different host*: the existing auth
/// header was built for the original host and is likely wrong for the
/// replacement target, so netrc (which is itself scoped to the new host) is
/// allowed to override it. A same-host rewrite (e.g. a path-only replacement)
/// keeps the existing auth, since the forge token is still valid for that host.
fn netrc_should_apply(host_changed: bool, has_existing_auth: bool) -> bool {
    host_changed || !has_existing_auth
}

const MAX_MANUAL_REDIRECTS: usize = 10;

enum SendError {
    Reqwest(reqwest::Error),
    /// A refusal that is not a transport failure, so it is neither retried nor
    /// classified as a timeout.
    Refused(String),
}

impl From<reqwest::Error> for SendError {
    fn from(err: reqwest::Error) -> Self {
        Self::Reqwest(err)
    }
}

/// A credential header that reqwest does not remove on a cross-host redirect.
fn has_unscoped_credential(headers: &HeaderMap) -> bool {
    headers.iter().any(|(name, value)| {
        is_credential_header(name, value)
            && name != AUTHORIZATION
            && name != COOKIE
            && name != PROXY_AUTHORIZATION
    })
}

/// Prefix of the internal headers that carry [`ForwardRules`] alongside the real ones, so
/// they travel through every retry and cache key without a parallel argument. They are
/// removed before a request is built and are never sent.
const FORWARD_RULE_PREFIX: &str = "x-mise-forward-";

/// Whether `name` is reserved for forwarding rules and cannot be used as a request header.
pub fn is_reserved_header_name(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with(FORWARD_RULE_PREFIX)
}

/// Whether `pattern` is a host an allowlist may contain: an exact hostname, or `*.` followed
/// by a suffix for its subdomains. A bare `*` is refused so the list cannot mean "everywhere".
pub fn is_valid_forward_host(pattern: &str) -> bool {
    let host = pattern.strip_prefix("*.").unwrap_or(pattern);
    !host.is_empty()
        && !host.contains('*')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        && !host.starts_with('.')
        && !host.ends_with('.')
}

/// Encode "`name` may follow a redirect to these hosts" as an internal header.
pub fn forward_rule_header(
    name: &HeaderName,
    hosts: &[String],
) -> Result<(HeaderName, HeaderValue)> {
    for host in hosts {
        ensure!(is_valid_forward_host(host), "invalid forward host `{host}`");
    }
    Ok((
        HeaderName::from_bytes(format!("{FORWARD_RULE_PREFIX}{}", name.as_str()).as_bytes())?,
        HeaderValue::from_str(&hosts.join(","))?,
    ))
}

/// Which hosts each request header may be forwarded to after a cross-host redirect.
/// Everything not listed is dropped, so the default is to forward nothing.
#[derive(Debug, Default)]
struct ForwardRules(HashMap<HeaderName, Vec<String>>);

impl ForwardRules {
    /// Re-encode the rules onto `headers`, for a request that is sent again after
    /// [`split_forward_rules`] took them off.
    fn attach_to(&self, headers: &mut HeaderMap) {
        for (name, hosts) in &self.0 {
            if let Ok((rule_name, rule_value)) = forward_rule_header(name, hosts) {
                headers.insert(rule_name, rule_value);
            }
        }
    }

    fn applies_to(&self, headers: &HeaderMap) -> bool {
        self.0.keys().any(|name| headers.contains_key(name))
    }

    /// The rules whose header is still in `headers`. A rule speaks for the value the
    /// caller set, so once that value is gone a header of the same name added later,
    /// such as a netrc login for a replacement host, stays on the host it was added for.
    fn scoped_to(&self, headers: &HeaderMap) -> Self {
        Self(
            self.0
                .iter()
                .filter(|(name, _)| headers.contains_key(*name))
                .map(|(name, hosts)| (name.clone(), hosts.clone()))
                .collect(),
        )
    }

    /// Cross-origin hop to `next`: drop every credential header that is not allowed to
    /// reach `next`. A header dropped here stays dropped for the rest of the chain.
    fn retain_for(&self, headers: &mut HeaderMap, previous: &Url, next: &Url) {
        let host = next.host_str().unwrap_or_default();
        // Forwarding is for secrets, so it never steps down to plain HTTP. A chain that
        // is already plain HTTP, because the user wrote an `http://` URL, stays allowed.
        let secure = next.scheme() == "https" || previous.scheme() == "http";
        let dropped = headers
            .iter()
            .filter(|(name, value)| is_credential_header(name, value))
            .filter(|(name, _)| {
                !(secure
                    && self
                        .0
                        .get(*name)
                        .is_some_and(|patterns| host_matches_any(patterns, host)))
            })
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        for name in dropped {
            headers.remove(name);
        }
    }
}

fn host_matches_any(patterns: &[String], host: &str) -> bool {
    // DNS names are case-insensitive, and so are both sides of the comparison.
    let host = host.to_ascii_lowercase();
    patterns.iter().any(|pattern| {
        let pattern = pattern.to_ascii_lowercase();
        match pattern.strip_prefix("*.") {
            Some(suffix) => host
                .strip_suffix(suffix)
                .is_some_and(|rest| rest.ends_with('.') && rest.len() > 1),
            None => pattern == host,
        }
    })
}

/// Separate the real request headers from the internal forwarding rules.
fn split_forward_rules(headers: &HeaderMap) -> (HeaderMap, ForwardRules) {
    let mut real = HeaderMap::new();
    let mut rules = HashMap::new();
    for (name, value) in headers {
        if let Some(target) = name.as_str().strip_prefix(FORWARD_RULE_PREFIX) {
            if let (Ok(target), Ok(value)) =
                (HeaderName::from_bytes(target.as_bytes()), value.to_str())
            {
                rules.insert(
                    target,
                    value.split(',').map(str::to_string).collect::<Vec<_>>(),
                );
            }
        } else {
            real.append(name.clone(), value.clone());
        }
    }
    (real, ForwardRules(rules))
}

fn is_credential_header(name: &HeaderName, value: &HeaderValue) -> bool {
    if value.is_sensitive()
        || name == AUTHORIZATION
        || name == PROXY_AUTHORIZATION
        || name == COOKIE
    {
        return true;
    }
    let name = name.as_str();
    name == "api-key"
        || name == "x-api-key"
        || name.ends_with("-api-key")
        || name.contains("token")
        || name.contains("secret")
        || name.contains("credential")
}

/// Whether a URL rewrite keeps a request on the server its credentials were
/// written for: the same host and the same port. A port is another server, so
/// `https://host/` and `https://host:8443/` differ. A change of scheme between
/// the defaults (`https://host/` to `http://host/`) is the same server reached in
/// the clear; credentials stay with it so that
/// [`ensure_secure_url_replacement`] refuses the downgrade instead of sending
/// the request without them. A port written out is the same server as the
/// default it names, so `http://host:443/` and `https://host/` are one too.
pub fn same_server(original_url: &Url, url: &Url) -> bool {
    url.host() == original_url.host()
        && (url.port() == original_url.port()
            || url.port_or_known_default() == original_url.port_or_known_default())
}

/// Drop the credential headers scoped to the original server ([`same_server`])
/// before contacting a replacement one.
///
/// The userinfo of `url` is left alone. [`apply_url_replacements`] never carries
/// a URL's own login to another server, so a login on a rewritten URL for
/// another server is one the rule wrote, for the server it names, even when it
/// is the same login the original URL had.
pub fn clear_cross_host_credentials(headers: &mut HeaderMap, original_url: &Url, url: &Url) {
    if same_server(original_url, url) {
        return;
    }
    let credential_headers = headers
        .iter()
        .filter(|(name, value)| is_credential_header(name, value))
        .map(|(name, _)| name.clone())
        .collect::<Vec<_>>();
    for name in credential_headers {
        headers.remove(name);
    }
}

/// The headers of a request for `original_url` that the URL replacements sent
/// to `url` (the same URL when no rule applied), with the netrc login for `url`
/// added where netrc applies ([`replacement_netrc_credentials`]). For
/// [`Client`] and for a library that drives a client of its own.
pub fn with_netrc_fallback(headers: HeaderMap, original_url: &Url, url: &Url) -> Result<HeaderMap> {
    // Another port of the same host is another server, which takes no netrc login (netrc names
    // a host). An `http.credentials` entry can name the port, though, and one the operator
    // wrote for this destination is the credential for it, as for a rewrite to another host.
    if url.host() == original_url.host() && !same_server(original_url, url) {
        // Only an entry that names this port: a bare-host entry was written for the server
        // the request was meant for.
        let configured = if !netrc_can_apply(&headers, original_url, url)
            || crate::untrusted_hosts::netrc_denied(url)
        {
            HeaderMap::new()
        } else {
            let mut configured = HeaderMap::new();
            if let Some(value) = crate::http_credentials::port_authorization(url) {
                configured.insert(AUTHORIZATION, value);
            }
            configured
        };
        let headers = apply_netrc_credentials(headers, original_url, url, configured);
        // It is still the host the request was for, so a rewrite from HTTPS to HTTP sends
        // nothing in the clear, as for the same server. Another host is the way to reach a
        // plain HTTP mirror (#7164).
        ensure_secure_replacement_credentials(original_url, url, &headers)?;
        return Ok(headers);
    }
    // In safe mode a project tool gets netrc credentials only on a host that
    // an operator's replacement rule sent the request to.
    let netrc = || {
        if url.host() == original_url.host() {
            netrc_headers(url)
        } else {
            replacement_netrc_headers(url)
        }
    };
    replacement_netrc_credentials(headers, original_url, url, netrc)
}

/// Add the netrc credentials `netrc` looks up to a request rewritten from
/// `original_url` to `url` ([`apply_netrc_credentials`]).
///
/// netrc names a host, not a port or a scheme, so on the original host its
/// login is the one written for the server the request was meant for. A
/// rewrite to another port of that host reaches another server
/// ([`same_server`]) and takes no netrc login, and a rewrite of that host from
/// HTTPS to HTTP refuses to send one in the clear, as it does for any other
/// credential ([`ensure_secure_replacement_credentials`]). A rewrite to
/// another host takes that host's netrc login, even over HTTP: the user wrote
/// it for the replacement (#7164).
fn replacement_netrc_credentials(
    final_headers: HeaderMap,
    original_url: &Url,
    url: &Url,
    netrc: impl FnOnce() -> HeaderMap,
) -> Result<HeaderMap> {
    // The lookup can run a credential command, so it is skipped when its result could not be
    // applied anyway (an `Authorization` that stays, or a login in the URL).
    let can_apply = netrc_can_apply(&final_headers, original_url, url);
    let netrc = || {
        if can_apply { netrc() } else { HeaderMap::new() }
    };
    if url.host() != original_url.host() {
        return Ok(apply_netrc_credentials(
            final_headers,
            original_url,
            url,
            netrc(),
        ));
    }
    if !same_server(original_url, url) {
        return Ok(final_headers);
    }
    let final_headers = apply_netrc_credentials(final_headers, original_url, url, netrc());
    ensure_secure_replacement_credentials(original_url, url, &final_headers)?;
    Ok(final_headers)
}

/// Whether [`apply_netrc_credentials`] could take a netrc credential for this request, which
/// is when looking one up is worth doing.
fn netrc_can_apply(final_headers: &HeaderMap, original_url: &Url, url: &Url) -> bool {
    url.password().is_none()
        && netrc_should_apply(
            url.host() != original_url.host(),
            final_headers.contains_key(AUTHORIZATION),
        )
}

/// Merge `netrc` credentials into `final_headers`, honoring the fallback
/// policy in [`netrc_should_apply`]. `original_url` is the URL before any
/// `apply_url_replacements` rewrite and `url` is the (possibly rewritten)
/// URL actually being requested; a change of *host* means the request was
/// redirected to a different server, which lets netrc supply replacement-host
/// authentication after original-host credentials have been removed. Netrc
/// values are `insert`ed so only one Authorization value is present.
fn apply_netrc_credentials(
    mut final_headers: HeaderMap,
    original_url: &Url,
    url: &Url,
    netrc: HeaderMap,
) -> HeaderMap {
    // Compare host only: netrc lookup and forge-token selection are both
    // host-scoped, so a path/query-only rewrite on the same host must not
    // let netrc clobber a still-valid forge token.
    // A full login in the URL (the user's, or a replacement rule's) is the
    // credential written for this request, and reqwest sends it as Authorization;
    // a netrc header would replace it, which curl does not do either. A URL with
    // only a user name still takes its password from netrc, as in curl, and
    // [`netrc_authorization`] keeps that to the entry for the same user.
    if url.password().is_some() {
        return final_headers;
    }
    let host_changed = url.host() != original_url.host();
    let has_auth = final_headers.contains_key(AUTHORIZATION);
    if netrc_should_apply(host_changed, has_auth) {
        for (name, value) in netrc {
            if let Some(name) = name {
                final_headers.insert(name, value);
            }
        }
    }
    final_headers
}

/// Reject credentials when a URL replacement downgrades an HTTPS request to HTTP.
pub fn ensure_secure_replacement_credentials(
    original_url: &Url,
    url: &Url,
    headers: &HeaderMap,
) -> Result<()> {
    let has_credentials = headers
        .iter()
        .any(|(name, value)| is_credential_header(name, value));
    ensure_secure_url_replacement(original_url, url, has_credentials)
}

pub fn ensure_secure_url_replacement(
    original_url: &Url,
    url: &Url,
    has_credentials: bool,
) -> Result<()> {
    let downgraded = original_url.scheme() == "https" && url.scheme() == "http";
    let has_credentials = has_credentials || !url.username().is_empty() || url.password().is_some();
    ensure!(
        !downgraded || !has_credentials,
        "refusing to send credentials over an HTTPS-to-HTTP URL replacement"
    );
    Ok(())
}

/// Get HTTP Basic authentication headers from netrc file for the given URL
pub fn netrc_headers(url: &Url) -> HeaderMap {
    // A request for a project tool in safe mode, or for a host a project URL
    // option named; see `untrusted_hosts`.
    if crate::untrusted_hosts::netrc_denied(url) {
        return HeaderMap::new();
    }
    netrc_credential_headers(url)
}

/// [`netrc_headers`] for a URL that a URL replacement moved to another host.
pub fn replacement_netrc_headers(url: &Url) -> HeaderMap {
    if crate::untrusted_hosts::netrc_denied_on_replacement_host(url) {
        return HeaderMap::new();
    }
    netrc_credential_headers(url)
}

/// [`netrc_headers`] for a request to `request` that a client made for
/// `named`, a URL the URL replacements may have moved before the request was
/// sent. When an operator's replacement sends `named` to another host, that
/// mirror keeps its login in safe mode, as on the default download path, and
/// so do the redirects it sends to its own origin (which reqwest would follow
/// with the login); every other host gets [`netrc_headers`].
pub fn rewritten_request_netrc_headers(request: &Url, named: &Url) -> HeaderMap {
    let mut mirror = named.clone();
    apply_url_replacements(&mut mirror);
    if mirror.host() != named.host() && request.origin() == mirror.origin() {
        replacement_netrc_headers(request)
    } else if mirror.host() == named.host()
        && request.origin() == mirror.origin()
        && !same_server(named, request)
    {
        // A rewrite to another port or scheme of the same host reaches another server, which
        // takes no netrc login and only an `http.credentials` entry that names its port, and
        // nothing in the clear for a request that was for HTTPS, as in the shared client.
        let mut headers = HeaderMap::new();
        if !(named.scheme() == "https" && request.scheme() == "http")
            && request.password().is_none()
            && !crate::untrusted_hosts::netrc_denied(request)
            && let Some(value) = crate::http_credentials::port_authorization(request)
        {
            headers.insert(AUTHORIZATION, value);
        }
        headers
    } else if mirror.scheme() == "https" && request.scheme() == "http" {
        // A redirect from an HTTPS download to HTTP (the URL after the operator's replacements,
        // which is the one the first request goes to): the server chose that, so no credential
        // follows it, as the shared client refuses to send one there. Only an operator's own
        // replacement (above) may move a request to a plain HTTP mirror.
        HeaderMap::new()
    } else {
        netrc_headers(request)
    }
}

fn netrc_credential_headers(url: &Url) -> HeaderMap {
    let mut headers = HeaderMap::new();
    // A host's `http.credentials` entry is the user's explicit choice for it,
    // so it comes before whatever the netrc file holds for the same host.
    if let Some(value) = crate::http_credentials::authorization(url) {
        headers.insert(reqwest::header::AUTHORIZATION, value);
        return headers;
    }
    if let Some(host) = url.host_str()
        && let Some((login, password)) = netrc::get_credentials(host, url.port_or_known_default())
        && let Some(value) = netrc_authorization(url, &login, &password)
    {
        headers.insert(reqwest::header::AUTHORIZATION, value);
    }
    headers
}

/// The Basic Authorization header for a netrc entry. A URL that names a user
/// takes the entry only when its login is that user, as curl does; otherwise
/// the URL's user would be sent with another user's password.
pub(crate) fn netrc_authorization(url: &Url, login: &str, password: &str) -> Option<HeaderValue> {
    // A URL with a user and a password carries the login written for this
    // request, as on the default download path: netrc does not replace it.
    if url.password().is_some() {
        return None;
    }
    // Compare the decoded name, so `a%40b` and `%75ser` in the URL match the
    // logins `a@b` and `user`. A name that does not decode takes no entry.
    if !url.username().is_empty()
        && urlencoding::decode(url.username()).ok().as_deref() != Some(login)
    {
        return None;
    }
    let credentials = BASE64_STANDARD.encode(format!("{login}:{password}"));
    let mut value = HeaderValue::from_str(&format!("Basic {credentials}")).ok()?;
    // Debug output of the request must not show a login that base64 only encodes.
    value.set_sensitive(true);
    Some(value)
}

/// Resolve the `rel="next"` target of a `Link` header against the URL it came from.
///
/// Forge APIs are inconsistent about this: an absolute URL is the common case, but a
/// root-relative or relative target is legal and appears from instances behind a proxy.
/// Shared by [`crate::github`] and [`crate::gitlab`] so their pagination loops resolve
/// the next page the same way — the two drifted apart once already (#6318).
pub fn resolve_pagination_url(current: &str, next: &str) -> Result<String> {
    if next.starts_with("http://") || next.starts_with("https://") {
        return Ok(next.to_string());
    }
    let base = url::Url::parse(current)
        .wrap_err_with(|| format!("invalid pagination base URL: {current}"))?;
    if next.starts_with('/') {
        return Ok(format!("{}{next}", base.origin().ascii_serialization()));
    }
    base.join(next)
        .map(|u| u.to_string())
        .wrap_err_with(|| format!("invalid pagination URL: {next}"))
}

/// Apply URL replacements based on settings configuration
/// Supports both simple string replacement and regex patterns (prefixed with "regex:")
/// The GitHub relay socket to send `url` through instead of the network,
/// when mise runs behind a relay adapter.
#[cfg(unix)]
fn github_relay_socket(url: &Url) -> Option<std::ffi::OsString> {
    if matches!(url.host_str(), Some("github.com" | "api.github.com")) {
        std::env::var_os("MISE_GITHUB_RELAY_SOCKET")
    } else {
        None
    }
}

/// Splits a `url_replacements` replacement into the scheme it starts with, if
/// it has one, the authority (`user:password@host:port`) after that, and the
/// rest. A replacement need not be a whole URL: `mirror.example.com/github`
/// starts with its authority. The URL parser reads the authority of an `http`,
/// `https`, `ws`, `wss` or `ftp` URL after any run of `/` and `\` that follows
/// the colon, so `https:////user:password@host/` and `https:\user:password@host/`
/// both name `host`; other schemes need `//`. That holds only where the
/// replacement starts the URL (`at_url_start`): written after the start, as a
/// hostname rule's is, `https:secret@mirror.example` is a login and a host.
fn split_replacement(replacement: &str, at_url_start: bool) -> (Option<&str>, &str, &str) {
    const AUTHORITY_END: [char; 4] = ['/', '\\', '?', '#'];
    let special = special_scheme(replacement).filter(|_| at_url_start);
    let (scheme, rest) = match (special, replacement.split_once("//")) {
        (Some((scheme, rest)), _) => (Some(scheme), rest.trim_start_matches(['/', '\\'])),
        (None, Some((scheme, rest)))
            if !scheme.contains(AUTHORITY_END) && !scheme.contains('@') =>
        {
            (scheme.strip_suffix(':').filter(|s| !s.is_empty()), rest)
        }
        _ => (None, replacement),
    };
    let (authority, rest) = rest.split_at(rest.find(AUTHORITY_END).unwrap_or(rest.len()));
    (scheme, authority, rest)
}

/// The scheme and the rest of a replacement that starts with an `http`, `https`,
/// `ws`, `wss` or `ftp` scheme, which the URL parser reads the authority of
/// after any run of `/` and `\` that follows the colon, an empty one included:
/// `https:user:password@host/` names `host`.
fn special_scheme(replacement: &str) -> Option<(&str, &str)> {
    replacement.split_once(':').filter(|(scheme, _)| {
        matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "ws" | "wss" | "ftp"
        )
    })
}

/// Whether a replacement with an `@` that does not start with a special scheme
/// ([`special_scheme`]) puts more than `//`, or a backslash, in front of where
/// its authority would be: `///user:password@host/`, `\\user:password@host/`,
/// `git:///user:password@host/`. There is no authority there, so mise cannot
/// tell which server a login in it is for ([`replacement_credentials`]), and the
/// text would land in whatever part of the URL the key matched, such as the
/// query of a request to another host. Such a rule is refused. Only the text
/// where a URL parser would look for that server, up to the next `/`, `\`, `?`
/// or `#`, can hold such a login: `file:///opt/mirror/@scope/` has an `@` in
/// its path and is a replacement like any other.
fn ambiguous_replacement_authority(replacement: &str) -> bool {
    let parsed = without_url_tabs(trim_url_start(replacement));
    // Without an `@` there is no login to misplace, so `file:///opt/mirror/`
    // and other paths are replacements like any other.
    if special_scheme(&parsed).is_some() || !parsed.contains('@') {
        return false;
    }
    let is_scheme = |scheme: &str| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    };
    let rest = match parsed.split_once(':') {
        Some((scheme, rest)) if is_scheme(scheme) => rest,
        _ => &parsed,
    };
    let after_lead = rest.trim_start_matches(['/', '\\']);
    let lead = &rest[..rest.len() - after_lead.len()];
    let server = after_lead
        .split(['/', '\\', '?', '#'])
        .next()
        .unwrap_or_default();
    (lead.len() > 2 || lead.contains('\\')) && server.contains('@')
}

/// The front of a `url_replacements` replacement that carries credentials, up
/// to the end of its authority: `https://user:password@mirror.example.com` of
/// `https://user:password@mirror.example.com/github/`. The replacement is read
/// as the URL parser reads it, which drops every tab and line break and the
/// controls and spaces at the start, so `https:/<TAB>/user:password@host/` has
/// credentials too. The front is returned as written, tabs and line breaks
/// included, so a regex rule's `$1<TAB>.example.com` still ends its capture
/// name where the rewrite does when it is expanded.
fn replacement_credentials(replacement: &str) -> Option<&str> {
    let replacement = trim_url_start(replacement);
    let parsed = without_url_tabs(replacement);
    // Read as the start of a URL, which finds a login in the most spellings: a
    // replacement written further in still has one in its authority.
    let (_, authority, rest) = split_replacement(&parsed, true);
    if !authority
        .rsplit_once('@')
        .is_some_and(|(userinfo, _)| !userinfo.is_empty())
    {
        return None;
    }
    // The end of the front in `replacement`: after as many kept characters as
    // the parsed front has, and before the tabs and line breaks that follow it.
    let mut kept = parsed.len() - rest.len();
    let end = replacement
        .char_indices()
        .find(|&(_, c)| {
            if is_url_tab(c) {
                return false;
            }
            if kept == 0 {
                return true;
            }
            kept -= c.len_utf8();
            false
        })
        .map_or(replacement.len(), |(i, _)| i);
    Some(&replacement[..end])
}

/// The controls and spaces the URL parser drops from the start of a URL.
fn trim_url_start(url: &str) -> &str {
    url.trim_start_matches(|c: char| c <= ' ')
}

/// Tabs and line breaks, which the URL parser drops wherever they are.
fn is_url_tab(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r')
}

/// `url` as the URL parser reads it, without its tabs and line breaks.
fn without_url_tabs(url: &str) -> String {
    url.chars().filter(|&c| !is_url_tab(c)).collect()
}

/// Credentials written into a `url_replacements` rule are for the server that
/// rule names. A key matches anywhere in the URL text, though: in the path or
/// query of a URL on another host, or in front of the rest of a longer host
/// name, and the rewrite would send them there. So a rule that carries
/// credentials applies only when `url`, its result, has them as its own
/// userinfo and is on the scheme, host and port that `server` names. `server`
/// is the rule's [`replacement_credentials`] with any regex captures expanded;
/// a capture that brought more than a piece of the scheme or authority has
/// moved the credentials somewhere else. `at_url_start` is whether the rule
/// matched at the start of the URL, so that the replacement starts the result
/// and a leading `https:` is its scheme rather than a login.
fn credentials_in_place(server: &str, url: &Url, at_url_start: bool) -> bool {
    let server = without_url_tabs(trim_url_start(server));
    let (scheme, authority, rest) = split_replacement(&server, at_url_start);
    let scheme = scheme.unwrap_or(url.scheme());
    rest.is_empty()
        && Url::parse(&format!("{scheme}://{authority}/")).is_ok_and(|named| {
            named.scheme() == url.scheme()
                && named.username() == url.username()
                && named.password() == url.password()
                && named.host() == url.host()
                && named.port_or_known_default() == url.port_or_known_default()
        })
}

/// `url` without its userinfo.
fn without_userinfo(url: &Url) -> Url {
    let mut bare = url.clone();
    // Clearing fails only for URLs that cannot have userinfo, which have none.
    let _ = bare.set_password(None);
    let _ = bare.set_username("");
    bare
}

/// Gives `rewritten` the userinfo of `original` back when the rule kept the
/// request on the same server ([`same_server`]) and wrote no userinfo of its
/// own. A login is for its own server, so a rewrite to another one goes without
/// it.
fn restore_same_host_userinfo(original: &Url, rewritten: &mut Url) {
    let has_userinfo = |url: &Url| !url.username().is_empty() || url.password().is_some();
    if !has_userinfo(original) || has_userinfo(rewritten) || !same_server(original, rewritten) {
        return;
    }
    // Both are on the same host, so both can hold userinfo.
    let _ = rewritten.set_username(original.username());
    let _ = rewritten.set_password(original.password());
}

/// Rewrites `url` with the first `url_replacements` rule that changes it.
///
/// Rules match the URL without its userinfo, so a capture cannot carry a
/// login into the path of the rewritten URL, and a key such as
/// `https://github.com/` matches a URL that has a login. The login stays only
/// when the rewrite keeps the host ([`restore_same_host_userinfo`]); a rule
/// that writes credentials of its own applies only where they end up as the
/// userinfo of the server it names ([`credentials_in_place`]), and otherwise is
/// skipped for this URL so later rules are tried. A rule whose replacement
/// has a login but names no server for it is skipped for every URL
/// ([`ambiguous_replacement_authority`]).
pub fn apply_url_replacements(url: &mut Url) {
    let settings = Settings::get();
    if let Some(replacements) = &settings.url_replacements {
        let original = url.clone();
        let url_string = without_userinfo(url).to_string();

        for (pattern, replacement) in replacements {
            if ambiguous_replacement_authority(replacement) {
                warn_once!(
                    "Ignoring URL replacement for '{pattern}': its replacement has a login after more \
                     than '//' or after a backslash, so it names no server for it; write it as \
                     'https://host/...' or 'host/...'"
                );
                continue;
            }
            if let Some(pattern_without_prefix) = pattern.strip_prefix("regex:") {
                // Regex replacement
                if let Ok(regex) = Regex::new(pattern_without_prefix) {
                    let new_url_string = regex.replace(&url_string, replacement.as_str());
                    // Only proceed if the URL actually changed
                    if new_url_string != url_string
                        && let Ok(new_url) = new_url_string.parse::<Url>()
                        && replacement_credentials(replacement).is_none_or(|server| {
                            regex.captures(&url_string).is_some_and(|captures| {
                                let mut expanded = String::new();
                                captures.expand(server, &mut expanded);
                                let at_url_start = captures.get(0).is_some_and(|m| m.start() == 0);
                                credentials_in_place(&expanded, &new_url, at_url_start)
                            })
                        })
                    {
                        *url = new_url;
                        restore_same_host_userinfo(&original, url);
                        trace!(
                            "Replaced URL using regex '{}': {} -> {}",
                            pattern_without_prefix,
                            log_url(&original),
                            log_url(url)
                        );
                        return; // Apply only the first matching replacement
                    }
                } else {
                    warn!(
                        "Invalid regex pattern in URL replacement: {}",
                        pattern_without_prefix
                    );
                }
            } else {
                // Simple string replacement
                if url_string.contains(pattern) {
                    // A rule that writes a login replaces only the first match, the one
                    // [`credentials_in_place`] checks is the server: replacing every
                    // match would also put the login wherever else the pattern occurs,
                    // such as a path or query naming the same host.
                    let new_url_string = if replacement_credentials(replacement).is_some() {
                        url_string.replacen(pattern, replacement, 1)
                    } else {
                        url_string.replace(pattern, replacement)
                    };
                    // Only proceed if the URL actually changed
                    if new_url_string != url_string
                        && let Ok(new_url) = new_url_string.parse::<Url>()
                        && replacement_credentials(replacement).is_none_or(|server| {
                            credentials_in_place(server, &new_url, url_string.starts_with(pattern))
                        })
                    {
                        *url = new_url;
                        restore_same_host_userinfo(&original, url);
                        trace!(
                            "Replaced URL using string replacement '{}': {} -> {}",
                            pattern,
                            log_url(&original),
                            log_url(url)
                        );
                        return; // Apply only the first matching replacement
                    }
                }
            }
        }
    }
}

/// `url` for a log line or error message, without the credentials it may embed:
/// its userinfo, and the values of its query parameters (see [`redact_query`]).
fn log_url(url: &Url) -> std::borrow::Cow<'_, str> {
    let mut redacted = url.clone();
    let mut changed = redact_path_token(&mut redacted);
    if let Some(query) = url.query() {
        let query_redacted = redact_query(query);
        if query_redacted != query {
            redacted.set_query(Some(&query_redacted));
            changed = true;
        }
    }
    if changed {
        redact_url_userinfo(redacted.as_str()).into_owned().into()
    } else {
        redact_url_userinfo(url.as_str())
    }
}

/// Hides the token in a `/t/<token>/` path, where anaconda.org and conda channel
/// servers built like it take a channel token, in the path rather than the query.
/// Returns whether the URL changed.
fn redact_path_token(url: &mut Url) -> bool {
    let Some(segments) = url.path_segments() else {
        return false;
    };
    let mut segments: Vec<&str> = segments.collect();
    let mut changed = false;
    for i in 1..segments.len() {
        if segments[i - 1] == "t" && !segments[i].is_empty() && segments[i] != "[redacted]" {
            segments[i] = "[redacted]";
            changed = true;
        }
    }
    if changed {
        let path = format!("/{}", segments.join("/"));
        url.set_path(&path);
    }
    changed
}

/// A query string with the value of each parameter replaced by `[redacted]`.
///
/// Signed URLs and API keys travel in the query (`?private_token=`,
/// `?X-Amz-Signature=`), and mise cannot tell those from harmless parameters by
/// name. Names are kept, and so are the short numbers of the paging parameters
/// mise sends (`page=2`, `per_page=100`, `limit=100`), which keep paged requests
/// readable; a short number under any other name (`token=123456`) is hidden.
fn redact_query(query: &str) -> String {
    query
        .split('&')
        .map(|pair| {
            let (name, value) = match pair.split_once('=') {
                Some((name, value)) => (Some(name), value),
                None => (None, pair),
            };
            // Only the paging parameters mise sends keep a short number, so a
            // numeric token (`token=123456`) is hidden like any other value.
            let paging = name.is_some_and(|name| matches!(name, "page" | "per_page" | "limit"));
            let harmless = value.is_empty()
                || (paging && value.len() <= 6 && value.bytes().all(|b| b.is_ascii_digit()));
            match (name, harmless) {
                (_, true) => pair.to_string(),
                (Some(name), false) => format!("{name}=[redacted]"),
                (None, false) => "[redacted]".to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// `err` with the URL it reports (`for url (...)`, the last hop after
/// redirects) stripped of its credentials, as [`log_url`] shows URLs. The error
/// keeps its kind and status, so retry decisions are unaffected.
pub fn redact_error_url(mut err: reqwest::Error) -> reqwest::Error {
    if let Some(url) = err.url_mut() {
        redact_url(url);
    }
    err
}

/// Strips credentials, secret query values and path tokens from a URL that
/// goes into an error message.
fn redact_url(url: &mut Url) {
    let _ = url.set_username("");
    let _ = url.set_password(None);
    if let Some(query) = url.query().map(redact_query) {
        url.set_query(Some(&query));
    }
    redact_path_token(url);
}

fn display_github_rate_limit(resp: &Response) {
    let status = resp.status().as_u16();
    if status == 403 || status == 429 {
        let remaining = resp
            .headers()
            .get("x-ratelimit-remaining")
            .and_then(|r| r.to_str().ok());
        if remaining.is_some_and(|r| r == "0") {
            if let Some(reset_time) = resp
                .headers()
                .get("x-ratelimit-reset")
                .and_then(|h| h.to_str().ok())
                .and_then(|s| s.parse::<i64>().ok())
                .and_then(|ts| jiff::Timestamp::from_second(ts).ok())
            {
                warn!(
                    "GitHub rate limit exceeded. Resets at {}",
                    reset_time
                        .to_zoned_datetime(jiff::tz::TimeZone::system())
                        .strftime("%Y-%m-%d %H:%M:%S %:z")
                );
            }
            return;
        }
        // retry-after header is processed only if x-ratelimit-remaining is not 0 or is missing
        if let Some(retry_after) = resp
            .headers()
            .get("retry-after")
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
        {
            warn!(
                "GitHub rate limit exceeded. Retry after {} seconds",
                retry_after
            );
        }
    }
}

pub fn default_backoff_strategy(retries: i64) -> impl Iterator<Item = Duration> {
    // Hand-rolled schedule (with jitter): ~200ms / ~1s / ~4s / ~15s, then 15s
    // for every retry beyond the schedule. The trailing repeat matters because
    // `MISE_HTTP_RETRIES` can be set arbitrarily high — a fixed-length array
    // would silently cap retries at its length. tokio_retry's ExponentialBackoff
    // ::from_millis is geometric in the base (base, base*base, …) so picking a
    // base that gives nice human-scale delays is awkward; explicit is clearer.
    // Retry tests assert attempts and outcomes, not wall-clock sleeping.
    let schedule = if crate::testing::in_tests() {
        [2u64, 10, 40, 150]
    } else {
        [200u64, 1_000, 4_000, 15_000]
    };
    schedule
        .into_iter()
        .chain(std::iter::repeat(15_000))
        .map(Duration::from_millis)
        .map(equal_jitter)
        .take(retries.max(0) as usize)
}

/// Jitter the duration to a random value in `[d/2, d)` — "equal jitter" per
/// AWS's backoff guidance. Avoids tokio_retry's `jitter` which can return
/// near-zero (its range is `[0, d)`), defeating the point of backoff.
fn equal_jitter(d: Duration) -> Duration {
    let factor = 0.5 + rand::random::<f64>() * 0.5;
    Duration::from_secs_f64(d.as_secs_f64() * factor)
}

/// True if the error is a network-layer connection problem (no status received).
/// Used to decide when http→https fallback makes sense: only when the http
/// attempt never reached the server, not when the server returned a status.
fn is_connection_error(err: &Report) -> bool {
    err.chain().any(|e| {
        let Some(reqwest_err) = e.downcast_ref::<reqwest::Error>() else {
            return false;
        };
        (reqwest_err.is_connect() || reqwest_err.is_timeout()) && reqwest_err.status().is_none()
    })
}

/// True if a request failed without reaching the server: a connection failure,
/// a timeout, or a host already marked unavailable. Unlike [`is_transient`],
/// HTTP statuses and other errors from the server or the caller never match.
pub fn is_unreachable(err: &Report) -> bool {
    is_connection_error(err)
        || is_unavailable_http_host_error(err)
        || err.chain().any(|err| {
            err.downcast_ref::<CachedFailure>()
                .is_some_and(|failure| failure.unreachable)
        })
}

fn http_host_key(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    let port = url.port_or_known_default()?;
    Some(format!("{}://{host}:{port}", url.scheme()))
}

fn is_unavailable_http_host_error(err: &Report) -> bool {
    err.chain()
        .any(|err| err.downcast_ref::<UnavailableHttpHost>().is_some())
}

/// hyper-util exposes DNS failures in the error chain as a `dns error` source,
/// but reqwest intentionally erases the concrete connector type. Match that
/// stable connector error label rather than platform-specific getaddrinfo text.
fn is_dns_error(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(err);
    while let Some(source) = current {
        if source.to_string() == "dns error" {
            return true;
        }
        current = source.source();
    }
    false
}

fn is_hard_connection_failure(err: &reqwest::Error) -> bool {
    is_dns_error(err) || (err.is_connect() && !err.is_timeout())
}

fn is_serde_error(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur = err.source();
    while let Some(e) = cur {
        if e.is::<serde_json::Error>() {
            return true;
        }
        cur = e.source();
    }
    false
}

/// Classifies an error as transient (should retry) vs permanent.
/// Walks the error chain so wrapped errors (e.g. our timeout hint) still match.
pub fn is_transient(err: &Report) -> bool {
    if is_dns_error(err.as_ref()) {
        return false;
    }
    if err
        .downcast_ref::<RetryAfter>()
        .is_some_and(|r| r.wait > MAX_RETRY_AFTER)
    {
        return false;
    }
    is_temporary(err)
}

/// Whether `err` says the file could not be had right now, rather than that it
/// is missing or wrong: trying again later can succeed. Unlike
/// [`is_transient`], which decides whether to retry within this request, this
/// includes a DNS failure, a server that asked for a long wait, and a transfer
/// that used up `http_download_timeout`.
pub fn is_unavailable(err: &Report) -> bool {
    is_unreachable(err)
        || is_temporary(err)
        || err.chain().any(|e| {
            e.is::<BodyTimedOut>()
                || e.is::<DownloadTimedOut>()
                || e.downcast_ref::<crate::versions_host::GithubRetryFailed>()
                    .is_some_and(|failed| failed.unavailable())
        })
}

fn is_temporary(err: &Report) -> bool {
    err.chain().any(|e| {
        if e.downcast_ref::<DownloadSizeMismatch>().is_some() {
            return true;
        }
        if e.downcast_ref::<std::io::Error>()
            .is_some_and(|err| err.kind() == std::io::ErrorKind::TimedOut)
        {
            return true;
        }
        // GitHub answers a rate limit with 403, which the status check below
        // treats as deterministic. Classify it with the 429 it means.
        if e.downcast_ref::<GithubRateLimited>().is_some()
            || e.downcast_ref::<NonstandardStatus>().is_some()
        {
            return true;
        }
        let Some(reqwest_err) = e.downcast_ref::<reqwest::Error>() else {
            return false;
        };
        // Network-layer failures: connect refused, timeout, mid-stream body drop.
        if reqwest_err.is_timeout() || reqwest_err.is_connect() || reqwest_err.is_body() {
            return true;
        }
        // reqwest stamps a failed body read as `Decode`. An HTTP/2 stream reset
        // mid-download arrives as a `Decode` wrapping an `h2::Error` with no
        // nested `Body` error. Deserialization failures (serde) are
        // deterministic, so only transport-level decode failures retry.
        if reqwest_err.is_decode() && !is_serde_error(reqwest_err) {
            return true;
        }
        // Send failures that never produced a response: the connection was
        // established but the request did not complete, so no application logic
        // ran and a retry is safe. This covers HTTP/2 stream errors such as
        // REFUSED_STREAM (which RFC 9113 §8.7 defines as "the request was not
        // processed", i.e. safely retryable) and connections closed before the
        // response started. These are not is_connect(), because connecting
        // succeeded, and they carry no status, so without this they fall through
        // and fail on the first attempt regardless of `http_retries`.
        if reqwest_err.is_request() && reqwest_err.status().is_none() {
            return true;
        }
        // Status errors: 5xx server errors plus 408 (Request Timeout) and
        // 429 (Too Many Requests). Other 4xx are deterministic — don't retry.
        if let Some(status) = reqwest_err.status() {
            let code = status.as_u16();
            return code == 408 || code == 429 || (500..600).contains(&code);
        }
        false
    })
}

/// Retry an async operation on transient errors using `default_backoff_strategy`.
/// Emits a warn! immediately on each transient failure so the user sees flaky
/// infrastructure as it's happening, instead of waiting through the backoff
/// schedule. Successful rescues and final exhaustion don't get extra warnings
/// — the caller surfaces the outcome.
///
/// Uses the configured `http_retries` rather than `network::http_retries`: the
/// prefer-offline zero-retry budget bounds remote-version lookups, but an
/// artifact download that `mise exec`/a shim triggered is an install and must
/// retry like `mise install` does.
pub async fn retry_async<F, Fut, T>(verb_label: &str, url: &Url, f: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    retry_async_with_retries(verb_label, url, Settings::get().http_retries, f).await
}

pub async fn retry_async_with_retries<F, Fut, T>(
    verb_label: &str,
    url: &Url,
    retries: i64,
    mut f: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut backoff = default_backoff_strategy(retries);
    let mut attempt: usize = 1;
    loop {
        let started_at = Instant::now();
        match f().await {
            Ok(value) => return Ok(value),
            Err(err) => {
                if !is_transient(&err) {
                    return Err(err);
                }
                let Some(delay) = backoff.next() else {
                    return Err(err);
                };
                let delay = retry_delay(delay, &err);
                warn!(
                    "HTTP {} {} attempt {} failed after {} (transient): {}; retrying in {:?}",
                    verb_label,
                    log_url(url),
                    attempt,
                    format_duration(started_at.elapsed()),
                    err,
                    delay
                );
                crate::resolve_progress::retrying(url, attempt + 1, delay);
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
        }
    }
}

/// Averaged over a full [`SLOW_DOWNLOAD_WINDOW`], throughput below this is
/// reported. At 16 KiB/s the default 30 minute `http_download_timeout` covers
/// under 30 MB, so a typical tool archive would not finish in time.
const SLOW_DOWNLOAD_BYTES_PER_SEC: u64 = 16 * 1024;
const SLOW_DOWNLOAD_WINDOW: Duration = Duration::from_secs(60);
const SLOW_DOWNLOAD_SAMPLE_INTERVAL: Duration = Duration::from_secs(5);

/// Progress of a retried download. `attempt` restarts at zero on each retry
/// (the timeout error reports it per attempt); `total` never goes backwards,
/// which the slow-download watchdog relies on.
#[derive(Default)]
struct DownloadProgress {
    attempt: AtomicU64,
    earlier_attempts: AtomicU64,
    /// Server of the latest response, after `url_replacements` and redirects
    /// (the upstream GitHub host for relayed responses).
    served_by: Mutex<Option<ServedBy>>,
    /// The attempt's body has ended and only writing it to disk is left, which
    /// says nothing about the server.
    received: std::sync::atomic::AtomicBool,
}

/// When a host started serving a download, so throughput can be split
/// exactly between hosts when a retry lands somewhere else.
#[derive(Clone, Debug, PartialEq)]
struct ServedBy {
    host: String,
    since: Instant,
    total_at_start: u64,
}

impl DownloadProgress {
    fn served_by(&self, url: &Url) {
        let Some(host) = url.host_str() else {
            return;
        };
        let mut served_by = self.served_by.lock().unwrap();
        if served_by.as_ref().is_none_or(|s| s.host != host) {
            *served_by = Some(ServedBy {
                host: host.to_string(),
                since: Instant::now(),
                total_at_start: self.total(),
            });
        }
    }

    fn start_attempt(&self) {
        self.received.store(false, Ordering::Relaxed);
        self.earlier_attempts
            .fetch_add(self.attempt.swap(0, Ordering::Relaxed), Ordering::Relaxed);
    }

    fn total(&self) -> u64 {
        self.earlier_attempts.load(Ordering::Relaxed) + self.attempt.load(Ordering::Relaxed)
    }
}

/// Tracks transfer throughput over tumbling windows of a monotonic byte total.
struct SlowDownloadDetector {
    window: Duration,
    window_start: Instant,
    window_start_total: u64,
}

impl SlowDownloadDetector {
    fn new(now: Instant, window: Duration) -> Self {
        Self {
            window,
            window_start: now,
            window_start_total: 0,
        }
    }

    /// Starts a fresh window, discarding what the current one measured.
    fn restart(&mut self, now: Instant, total: u64) {
        self.window_start = now;
        self.window_start_total = total;
    }

    /// Records the bytes received so far across all attempts and, once a full
    /// window has elapsed, returns that window's rate in bytes/sec if it was
    /// too slow.
    fn observe(&mut self, now: Instant, total: u64) -> Option<u64> {
        let elapsed = now.duration_since(self.window_start);
        if elapsed < self.window {
            return None;
        }
        let bytes = total.saturating_sub(self.window_start_total);
        self.window_start = now;
        self.window_start_total = total;
        let rate = (bytes as f64 / elapsed.as_secs_f64()) as u64;
        (rate < SLOW_DOWNLOAD_BYTES_PER_SEC).then_some(rate)
    }
}

/// Decides, sample by sample, whether a download has been slow and which host
/// to blame. Each host is measured on its own: when a retry lands on another
/// host, the outgoing host's window ends exactly where the new host started.
struct SlowDownloadWatch {
    detector: SlowDownloadDetector,
    host: Option<String>,
}

impl SlowDownloadWatch {
    fn new(now: Instant) -> Self {
        Self {
            detector: SlowDownloadDetector::new(now, SLOW_DOWNLOAD_WINDOW),
            host: None,
        }
    }

    /// Returns the host to blame (if known) and its rate when a full window
    /// was too slow.
    fn sample(
        &mut self,
        now: Instant,
        total: u64,
        served_by: Option<&ServedBy>,
    ) -> Option<(Option<String>, u64)> {
        if let Some(served) = served_by
            && self.host.as_deref() != Some(served.host.as_str())
        {
            let previous = self.host.replace(served.host.clone());
            let slow = self.detector.observe(served.since, served.total_at_start);
            self.detector.restart(served.since, served.total_at_start);
            if let Some(rate) = slow {
                return Some((previous, rate));
            }
        }
        self.detector
            .observe(now, total)
            .map(|rate| (self.host.clone(), rate))
    }
}

/// Runs alongside a download and never completes. Warns at most once.
///
/// Names only the host: download URLs can carry credentials in their userinfo,
/// query, or path (presigned URLs), and this is a warning, not a debug line.
async fn warn_when_download_is_slow(
    url: &Url,
    progress: &DownloadProgress,
) -> std::convert::Infallible {
    let mut watch = SlowDownloadWatch::new(Instant::now());
    let mut ticks = tokio::time::interval(SLOW_DOWNLOAD_SAMPLE_INTERVAL);
    ticks.tick().await;
    let (host, rate) = loop {
        ticks.tick().await;
        let served_by = progress.served_by.lock().unwrap().clone();
        if let Some(sample) = watch.sample(Instant::now(), progress.total(), served_by.as_ref()) {
            break sample;
        }
    };
    let host = host
        .or_else(|| url.host_str().map(str::to_string))
        .unwrap_or_else(|| "the server".to_string());
    warn!(
        "download from {} is very slow ({}/s over the last minute). \
         mise keeps trying until `http_download_timeout` runs out; \
         if the host is throttling this connection, switching to a mirror may help",
        host,
        bytesize::ByteSize::b(rate).display().iec(),
    );
    std::future::pending().await
}

/// Runs alongside a download and returns the rate, in bytes/sec, of the first
/// `window` in which the server sent less than [`SLOW_DOWNLOAD_BYTES_PER_SEC`].
async fn wait_until_too_slow(window: Duration, progress: &DownloadProgress) -> u64 {
    let mut detector = SlowDownloadDetector::new(Instant::now(), window);
    loop {
        tokio::time::sleep(window.min(Duration::from_secs(1))).await;
        if let Some(rate) = detector.observe(Instant::now(), progress.total())
            && !progress.received.load(Ordering::Relaxed)
        {
            return rate;
        }
    }
}

#[cfg(test)]
mod tests;
