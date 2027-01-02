use reqwest::header::HeaderMap;
use reqwest::{Client, ClientBuilder, StatusCode, Url};
use std::sync::Arc;
use std::sync::{LazyLock, OnceLock};
use std::time::Duration;
use tokio::sync::watch;

/// The default of mise's `http_timeout` setting.
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

static HTTP_TIMEOUT: OnceLock<fn() -> Duration> = OnceLock::new();

/// Sets how long the vfox HTTP clients wait to connect and between reads. It is
/// read once, when the first request builds the clients.
pub fn set_http_timeout(timeout: fn() -> Duration) {
    let _ = HTTP_TIMEOUT.set(timeout);
}

fn http_timeout() -> Duration {
    HTTP_TIMEOUT
        .get()
        .map_or(DEFAULT_HTTP_TIMEOUT, |timeout| timeout())
}

/// A server that stops sending would otherwise keep a request waiting for as
/// long as the connection stays open.
fn client_builder(timeout: Duration) -> ClientBuilder {
    ClientBuilder::new()
        .user_agent(format!("vfox.rs/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(timeout)
        .read_timeout(timeout)
}

// A client that cannot be built (e.g. no CA certificates on the system) is
// kept as an error and reported by the request that needs it, as mise's own
// HTTP client does, instead of aborting the process.
static CLIENT: LazyLock<Result<Client, String>> = LazyLock::new(|| {
    let timeout = http_timeout();
    mise_tls::build_client(|| client_builder(timeout)).map_err(|err| error_chain(&err))
});

static NO_REDIRECT_CLIENT: LazyLock<Result<Client, String>> = LazyLock::new(|| {
    let timeout = http_timeout();
    mise_tls::build_client(|| client_builder(timeout).redirect(reqwest::redirect::Policy::none()))
        .map_err(|err| error_chain(&err))
});

/// Writes can have side effects, even when the server fails to respond.
/// Disable reqwest's own protocol retries as well as redirect handling.
pub(crate) fn write_client() -> Result<&'static Client, String> {
    static CLIENT: LazyLock<Result<Client, String>> = LazyLock::new(|| {
        let timeout = http_timeout();
        mise_tls::build_client(|| {
            client_builder(timeout)
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
        })
        .map_err(|err| error_chain(&err))
    });
    initialized(&CLIENT)
}

pub(crate) fn client() -> Result<&'static Client, String> {
    initialized(&CLIENT)
}

/// Client that never follows redirects, for requests that carry plugin headers
/// and have to decide per hop which headers to forward.
pub(crate) fn no_redirect_client() -> Result<&'static Client, String> {
    initialized(&NO_REDIRECT_CLIENT)
}

/// `builder error` alone hides the cause, such as missing CA certificates.
fn error_chain(err: &dyn std::error::Error) -> String {
    let mut message = err.to_string();
    let mut source = err.source();
    while let Some(err) = source {
        message.push_str(&format!(": {err}"));
        source = err.source();
    }
    message
}

fn initialized(client: &Result<Client, String>) -> Result<&Client, String> {
    client
        .as_ref()
        .map_err(|err| format!("Could not initialize the HTTP client: {err}"))
}

/// Reports a download's progress as bytes written so far and the total from
/// `Content-Length`, when the server sent one. A retried attempt starts again
/// from `0`.
pub(crate) type DownloadProgress = dyn Fn(u64, Option<u64>) + Send + Sync;

pub(crate) const URL_REWRITER_REGISTRY_KEY: &str = "url_rewriter_fn";
pub(crate) const HTTP_HEADERS_RESOLVER_REGISTRY_KEY: &str = "http_headers_resolver_fn";
/// Resolves the default headers of a request: called with the URL requested and the URL the
/// plugin named, before the URL rewriter ran.
pub(crate) type HttpHeadersResolver = Arc<dyn Fn(&Url, &Url) -> HeaderMap + Send + Sync>;

/// The variables a GitHub token is read from when vfox runs on its own, in
/// precedence order.
const GITHUB_TOKEN_ENV_VARS: [&str; 3] = ["MISE_GITHUB_TOKEN", "GITHUB_API_TOKEN", "GITHUB_TOKEN"];

/// The GitHub token for a request to GitHub's API: what the application's
/// resolver returns, then the token it configured, then the token variables of
/// the environment (`env` reads one).
///
/// The environment is read only when there is no resolver, which is standalone
/// vfox. An application that registers one has already decided what those
/// variables mean for a request to github.com, so its empty answer is final.
/// mise leaves out a `GITHUB_TOKEN` holding the OAuth token it exported for
/// another GitHub host, and reading the variable here would send that token to
/// github.com after all.
pub(crate) fn choose_github_token(
    resolver: Option<&dyn Fn() -> Option<String>>,
    configured: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    let nonblank = |token: String| {
        let token = token.trim();
        (!token.is_empty()).then(|| token.to_string())
    };
    resolver
        .and_then(|resolve| resolve())
        .and_then(nonblank)
        .or_else(|| configured.map(str::to_string).and_then(nonblank))
        .or_else(|| {
            if resolver.is_some() {
                return None;
            }
            GITHUB_TOKEN_ENV_VARS
                .into_iter()
                .find_map(|key| env(key).and_then(nonblank))
        })
}

static HTTP_CANCELLATION: LazyLock<HttpCancellation> = LazyLock::new(Default::default);

#[derive(Clone)]
pub(crate) struct HttpCancellation {
    signal: watch::Sender<()>,
}

pub(crate) struct HttpCancellationReceiver {
    signal: watch::Receiver<()>,
}

impl Default for HttpCancellation {
    fn default() -> Self {
        Self {
            signal: watch::channel(()).0,
        }
    }
}

impl HttpCancellation {
    pub(crate) fn cancel(&self) {
        self.signal.send_replace(());
    }

    pub(crate) fn subscribe(&self) -> HttpCancellationReceiver {
        HttpCancellationReceiver {
            signal: self.signal.subscribe(),
        }
    }
}

impl HttpCancellationReceiver {
    pub(crate) async fn cancelled(&mut self) {
        let _ = self.signal.changed().await;
    }
}

/// Cancel in-flight HTTP operations started by vfox plugins.
pub fn cancel_http_requests() {
    HTTP_CANCELLATION.cancel();
}

pub(crate) fn http_cancellation() -> &'static HttpCancellation {
    &HTTP_CANCELLATION
}

/// Default retry attempts when MISE_HTTP_RETRIES is unset. Mirrors the
/// `http_retries` setting default in the main mise crate.
const DEFAULT_HTTP_RETRIES: usize = 3;

/// Backoff schedule (ms) shared with the main mise crate. Hand-rolled rather
/// than using ExponentialBackoff::from_millis (which is geometric in the base
/// value) so the human-readable cadence is obvious. Jitter is applied per delay.
#[cfg(not(test))]
const BACKOFF_SCHEDULE_MS: &[u64] = &[200, 1_000, 4_000, 15_000];

// Unit tests validate retry outcomes rather than production wall-clock delays.
#[cfg(test)]
const BACKOFF_SCHEDULE_MS: &[u64] = &[2, 10, 40, 150];

/// Read MISE_HTTP_RETRIES so vfox honors the same opt-out as the rest of mise.
/// vfox is a separate crate without access to mise's Settings layer, so the env
/// var is the only shared signal.
fn http_retries() -> usize {
    std::env::var("MISE_HTTP_RETRIES")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_HTTP_RETRIES)
}

/// Total attempts = retries + initial attempt.
pub(crate) fn http_retry_attempts() -> usize {
    http_retries().saturating_add(1)
}

/// Retry policy for the attestation client (`mise-sigstore`), so vfox's
/// attestation traffic honors `MISE_HTTP_RETRIES` like the rest of vfox's HTTP
/// rather than hardcoding a default at the call site. Timeout and backoff use
/// `mise-sigstore`'s defaults.
pub(crate) fn sigstore_retry_config() -> mise_sigstore::RetryConfig {
    mise_sigstore::RetryConfig {
        retries: http_retries(),
        ..Default::default()
    }
}

pub(crate) fn should_retry_status(status: StatusCode) -> bool {
    let code = status.as_u16();
    code == 408 || code == 429 || (500..600).contains(&code)
}

pub(crate) fn is_transient(err: &reqwest::Error) -> bool {
    if err.is_timeout() || err.is_connect() || err.is_body() {
        return true;
    }
    if let Some(status) = err.status() {
        return should_retry_status(status);
    }
    false
}

/// Backoff for the `n`-th retry (0-indexed). Falls back to the longest delay
/// in the schedule for retries beyond it. A small uniform jitter in [50%, 100%]
/// of the base avoids thundering herd while keeping delays at least half the
/// nominal value.
pub(crate) fn retry_delay(attempt: usize) -> Duration {
    let base_ms = BACKOFF_SCHEDULE_MS
        .get(attempt)
        .copied()
        .unwrap_or_else(|| *BACKOFF_SCHEDULE_MS.last().unwrap());
    // Cheap deterministic-ish jitter from the system clock — vfox is a small
    // crate and pulling in `rand` just for this isn't worth it.
    let jitter_pct = 50
        + (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() % 50)
            .unwrap_or(0)) as u64;
    Duration::from_millis(base_ms * jitter_pct / 100)
}

/// Most decoded bytes `http.get` and `http.try_get` hold in memory. reqwest
/// inflates compressed replies transparently, so a few KiB on the wire can
/// otherwise become gigabytes.
/// Lower in tests, which have to send more than this to reach it.
pub(crate) const MAX_BODY_BYTES: usize = if cfg!(test) {
    1024 * 1024
} else {
    128 * 1024 * 1024
};

/// The body as text, decoded like [`reqwest::Response::text`], or the inner
/// error once it passes [`MAX_BODY_BYTES`]. The outer error is the transfer's.
pub(crate) async fn text_limited(
    mut resp: reqwest::Response,
) -> Result<Result<String, String>, reqwest::Error> {
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if bytes.len() + chunk.len() > MAX_BODY_BYTES {
            return Ok(Err(format!(
                "response body from {} is larger than {MAX_BODY_BYTES} bytes",
                resp.url()
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    // Rebuilt so the charset in `Content-Type` decodes it as before.
    let mut buffered = http::Response::new(bytes);
    *buffered.headers_mut() = std::mem::take(resp.headers_mut());
    reqwest::Response::from(buffered).text().await.map(Ok)
}

/// Writes the body to `file` as it arrives, so a download is never held in
/// memory whole. The outer error is the transfer's, which the caller may
/// retry; the inner one is the file's.
pub(crate) async fn write_body(
    mut resp: reqwest::Response,
    file: &mut tokio::fs::File,
    progress: Option<&DownloadProgress>,
) -> Result<std::io::Result<()>, reqwest::Error> {
    use tokio::io::AsyncWriteExt;

    let total = resp.content_length();
    let mut written = 0u64;
    if let Some(progress) = progress {
        progress(0, total);
    }
    while let Some(chunk) = resp.chunk().await? {
        if let Err(err) = file.write_all(&chunk).await {
            return Ok(Err(err));
        }
        written += chunk.len() as u64;
        if let Some(progress) = progress {
            progress(written, total);
        }
    }
    Ok(file.sync_all().await)
}

/// Downloads with `send` (retried as a whole on transient failures) to
/// `path`, streaming the body instead of buffering it. `send` returns `None`
/// when there is nothing to download, which is passed on. The outer error is
/// the transfer's, the inner one the file's.
///
/// The body goes to a temporary file beside `path`, which replaces `path` only
/// once the whole body has arrived. A failed or cancelled download leaves an
/// existing file at `path` as it was, and removes its temporary file, also
/// when the future is dropped.
pub(crate) async fn download_to_file<F, Fut>(
    url: &str,
    path: &std::path::Path,
    progress: Option<&DownloadProgress>,
    mut send: F,
) -> Result<std::io::Result<Option<()>>, reqwest::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<reqwest::Response>, reqwest::Error>>,
{
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    let downloaded = retry_async(url, || {
        let send = send();
        async move {
            let Some(resp) = send.await? else {
                return Ok(Ok(None));
            };
            let resp = resp.error_for_status()?;
            let (temp, file) = match temp_file_in(dir) {
                Ok(created) => created,
                Err(err) => return Ok(Err(err)),
            };
            let mut file = tokio::fs::File::from_std(file);
            let written = write_body(resp, &mut file, progress).await?;
            // Closed before the rename, which Windows refuses on an open file.
            drop(file);
            Ok(written.map(|()| Some(temp)))
        }
    })
    .await?;
    Ok(match downloaded {
        Ok(Some(temp)) => replace_with(temp, path, dir).map(Some),
        Ok(None) => Ok(None),
        Err(err) => Err(err),
    })
}

/// A temporary file in `dir`, removed when dropped, owner-only while the
/// download is written.
///
/// Opened with `std::fs` rather than by tempfile, which on Windows marks its
/// files `FILE_ATTRIBUTE_TEMPORARY` and relies on `persist` to clear it again;
/// the download is moved into place with `std::fs::rename` instead (see
/// [`replace_with`]), so the mark would stay on the installed file. tempfile
/// still picks the name and removes the file on drop.
fn temp_file_in(dir: &std::path::Path) -> std::io::Result<(TempDownload, std::fs::File)> {
    let temp = tempfile::Builder::new()
        .prefix(".vfox-download-")
        .make_in(dir, |path| {
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            options.open(path)
        })?;
    let file = temp.as_file().try_clone()?;
    Ok((temp, file))
}

type TempDownload = tempfile::NamedTempFile<std::fs::File>;

/// Moves the finished download `temp` to `path`, with the permissions `path`
/// already has, or for a new file the ones a file created in `dir` gets under
/// the user's umask, as before downloads went through a temporary file.
fn replace_with(
    temp: TempDownload,
    path: &std::path::Path,
    dir: &std::path::Path,
) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let permissions = match std::fs::metadata(path) {
            Ok(existing) => existing.permissions(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                default_file_permissions(dir)?
            }
            Err(err) => return Err(err),
        };
        std::fs::set_permissions(temp.path(), permissions)?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    // `std::fs::rename`, not `NamedTempFile::persist`: on Windows persist does
    // not get the extended-length path handling `std::fs` applies, and fails
    // well before `MAX_PATH` (mise measured it breaking at a 253-character
    // target where `fs::rename` succeeded at 415). Closing the file first lets
    // the rename replace an existing target there. The `TempPath` is held
    // until the rename succeeds, so any failure still removes the temporary
    // file; only then is cleanup turned off. Not `keep()`: on Windows that
    // resets the attributes of the old path, which no longer exists.
    let mut temp = temp.into_temp_path();
    std::fs::rename(&temp, path)?;
    temp.disable_cleanup(true);
    Ok(())
}

/// The permissions a file created in `dir` gets: mode 0666 masked by the
/// umask (and any default ACL), read from a probe file because the umask
/// cannot be read without changing it for every thread.
#[cfg(unix)]
fn default_file_permissions(dir: &std::path::Path) -> std::io::Result<std::fs::Permissions> {
    use std::os::unix::fs::PermissionsExt;

    let probe = tempfile::Builder::new()
        .prefix(".vfox-mode-")
        .permissions(std::fs::Permissions::from_mode(0o666))
        .tempfile_in(dir)?;
    probe.as_file().metadata().map(|m| m.permissions())
}

/// Retry an async operation that issues a request AND extracts the body.
/// Use for download/text/bytes flows where mid-stream failures (is_body()) need
/// to restart the whole request. Warns immediately on each transient failure
/// (so users see flakiness without waiting through the backoff). Successful
/// rescues and final exhaustion don't get extra warnings — the caller surfaces
/// the outcome.
pub(crate) async fn retry_async<F, Fut, T>(
    url: &str,
    mut f: F,
) -> std::result::Result<T, reqwest::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<T, reqwest::Error>>,
{
    let attempts = http_retry_attempts().max(1);
    let mut last_err: Option<reqwest::Error> = None;
    for attempt in 0..attempts {
        match f().await {
            Ok(value) => return Ok(value),
            Err(err) => {
                if !is_transient(&err) || attempt + 1 >= attempts {
                    return Err(err);
                }
                let delay = retry_delay(attempt);
                log::warn!(
                    "HTTP {} attempt {} failed (transient): {}; retrying in {:?}",
                    url,
                    attempt + 1,
                    err,
                    delay
                );
                last_err = Some(err);
                tokio::time::sleep(delay).await;
            }
        }
    }
    Err(last_err.expect("retry loop should always return"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn mode(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn a_download_is_private_until_it_replaces_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let (temp, _file) = temp_file_in(dir.path()).unwrap();
        assert_eq!(mode(temp.path()), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn a_new_download_gets_the_mode_a_created_file_gets() {
        let dir = tempfile::tempdir().unwrap();
        let created = dir.path().join("created");
        std::fs::File::create(&created).unwrap();
        let target = dir.path().join("downloaded");
        let (temp, _file) = temp_file_in(dir.path()).unwrap();
        replace_with(temp, &target, dir.path()).unwrap();
        assert_eq!(mode(&target), mode(&created));
        // The probe and the temporary file are gone.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_download_keeps_the_mode_of_the_file_it_replaces() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("downloaded");
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        let (temp, _file) = temp_file_in(dir.path()).unwrap();
        std::fs::write(temp.path(), "new").unwrap();
        replace_with(temp, &target, dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        assert_eq!(mode(&target), 0o640);
    }

    #[test]
    fn a_failed_replace_removes_the_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        // A non-empty directory where the download should go: the rename fails.
        let target = dir.path().join("downloaded");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("inside"), "x").unwrap();
        let (temp, file) = temp_file_in(dir.path()).unwrap();
        drop(file);
        let temp_path = temp.path().to_path_buf();
        assert!(replace_with(temp, &target, dir.path()).is_err());
        assert!(!temp_path.exists());
        assert!(target.join("inside").exists());
    }

    #[tokio::test]
    async fn a_server_that_stops_answering_times_out() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount(&server)
            .await;
        let client = mise_tls::build_client(|| client_builder(Duration::from_millis(100))).unwrap();
        let err = client.get(server.uri()).send().await.unwrap_err();
        assert!(err.is_timeout(), "{err}");
    }

    #[test]
    fn a_client_that_failed_to_build_is_an_error() {
        let failed: Result<Client, String> = Err("No CA certificates were loaded".to_string());
        let err = initialized(&failed).unwrap_err();
        assert_eq!(
            err,
            "Could not initialize the HTTP client: No CA certificates were loaded"
        );
    }
}
