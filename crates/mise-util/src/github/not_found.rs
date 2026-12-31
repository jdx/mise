//! What GitHub, or mise-versions for it, said does not exist, remembered for
//! the rest of the command.
//!
//! What is found is cached elsewhere, but a "not found" was asked for again by
//! every caller: `mise lock` guesses a release's tag, and probes and verifies
//! an artifact's attestations, once per platform, so one command could send
//! the same request a dozen times. Each counts against GitHub's rate limit.
//!
//! Only a definite "not found" is remembered, never a failed lookup, and only
//! in memory for [`REMEMBER_FOR`]: `mise mcp` and other long-lived processes
//! must see a release that is published while they run.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use mise_sigstore::{Attestation, AttestationError};

use super::sigstore::DetectError;

const REMEMBER_FOR: Duration = Duration::from_secs(5 * 60);

/// A release lookup answered from memory, worded as the 404 it repeats.
/// [`crate::http::error_code`] and [`crate::versions_host::is_not_found`]
/// know it as one.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub(crate) struct RememberedNotFound(String);

static RELEASES: LazyLock<Mutex<HashMap<String, (Instant, RememberedNotFound)>>> =
    LazyLock::new(Default::default);

pub(super) fn remembered_release(key: &str) -> Option<RememberedNotFound> {
    let releases = RELEASES.lock().unwrap();
    let (since, not_found) = releases.get(key)?;
    (since.elapsed() < REMEMBER_FOR).then(|| not_found.clone())
}

/// Remembers `err` if it says that the release does not exist. Both ways
/// callers recognise a 404 have to agree, so that the repeated error reads the
/// same to all of them.
pub(super) fn remember_release(key: &str, err: &jdx_err::Report) {
    if crate::http::error_code(err) == Some(404) && crate::versions_host::is_not_found(err) {
        let not_found = RememberedNotFound(format!("{err:#}"));
        RELEASES
            .lock()
            .unwrap()
            .insert(key.to_string(), (Instant::now(), not_found));
    }
}

#[derive(Default)]
enum Asked {
    #[default]
    NotYet,
    /// GitHub had no attestations.
    None(Instant),
    /// GitHub had some, or the lookup failed.
    Other,
}

type AskedCell = Arc<tokio::sync::Mutex<Asked>>;
static ATTESTATIONS: LazyLock<Mutex<HashMap<String, AskedCell>>> = LazyLock::new(Default::default);

/// One question to GitHub's attestations API.
pub(super) struct AttestationLookup {
    /// `None` when every caller has to ask for itself.
    cell: Option<AskedCell>,
}

impl AttestationLookup {
    /// `digest` is the artifact's SHA-256, with or without its `sha256:`.
    pub(super) fn new(
        api_url: Option<&str>,
        owner: &str,
        repo: &str,
        digest: &str,
        predicate_type: Option<&str>,
    ) -> Self {
        if mise_settings::Settings::get().paranoid.provenance() {
            return Self { cell: None };
        }
        let api_url = api_url.unwrap_or(super::API_URL).trim_end_matches('/');
        let digest = digest.strip_prefix("sha256:").unwrap_or(digest);
        let key = crate::hash::hash_to_str(&(
            api_url,
            format!("{owner}/{repo}").to_ascii_lowercase(),
            digest.to_ascii_lowercase(),
            predicate_type,
        ));
        let cell = ATTESTATIONS.lock().unwrap().entry(key).or_default().clone();
        Self { cell: Some(cell) }
    }

    /// `ask`, unless GitHub has just said there are no attestations. `none`
    /// is that answer, and `is_none` recognises it.
    ///
    /// Callers that come while the first is asking wait for it. If it learns
    /// anything but "none", they go on side by side, so a slow or failing API
    /// does not hold them up one after another.
    async fn unless_none<T, E>(
        self,
        none: impl FnOnce() -> Result<T, E>,
        is_none: impl FnOnce(&Result<T, E>) -> bool,
        ask: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        let Some(cell) = self.cell else {
            return ask.await;
        };
        let mut asked = cell.lock().await;
        match *asked {
            Asked::None(since) if since.elapsed() < REMEMBER_FOR => return none(),
            Asked::Other => {
                drop(asked);
                return ask.await;
            }
            Asked::None(_) | Asked::NotYet => {}
        }
        let answer = ask.await;
        *asked = if is_none(&answer) {
            Asked::None(Instant::now())
        } else {
            Asked::Other
        };
        answer
    }

    /// `ask` probes for attestations.
    pub(super) async fn detect(
        self,
        ask: impl Future<Output = Result<bool, DetectError>>,
    ) -> Result<bool, DetectError> {
        self.unless_none(|| Ok(false), |found| matches!(found, Ok(false)), ask)
            .await
    }

    /// `ask` fetches the attestations.
    pub(super) async fn fetch(
        self,
        ask: impl Future<Output = Result<Vec<Attestation>, AttestationError>>,
    ) -> Result<Vec<Attestation>, AttestationError> {
        self.unless_none(
            || Ok(vec![]),
            |found| matches!(found, Ok(attestations) if attestations.is_empty()),
            ask,
        )
        .await
    }

    /// `ask` fetches the attestations and verifies the artifact with them.
    pub(super) async fn verify(
        self,
        ask: impl Future<Output = Result<bool, AttestationError>>,
    ) -> Result<bool, AttestationError> {
        self.unless_none(
            || Err(AttestationError::NoAttestations),
            |verified| matches!(verified, Err(AttestationError::NoAttestations)),
            ask,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::super::get_release_for_url_with_versions_host;
    use super::super::sigstore::detect_attestations;
    use super::*;

    const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    async fn mock(
        server: &mut mockito::Server,
        path: &str,
        status: usize,
        times: usize,
    ) -> mockito::Mock {
        server
            .mock("GET", path)
            .match_query(mockito::Matcher::Any)
            .with_status(status)
            .with_header("content-type", "application/json")
            .with_body(r#"{"message":"answer"}"#)
            .expect(times)
            .create_async()
            .await
    }

    #[tokio::test]
    async fn a_missing_release_is_asked_for_once() {
        let mut server = mockito::Server::new_async().await;
        let repo = "owner/missing-release-asked-once";
        let missing = mock(
            &mut server,
            &format!("/repos/{repo}/releases/tags/v1"),
            404,
            1,
        )
        .await;
        let url = server.url();
        let ask = || get_release_for_url_with_versions_host(&url, repo, "v1", false);

        let (a, b) = tokio::join!(ask(), ask());
        for err in [a.unwrap_err(), b.unwrap_err(), ask().await.unwrap_err()] {
            assert!(crate::versions_host::is_not_found(&err), "{err:#}");
            assert_eq!(crate::http::error_code(&err), Some(404));
            assert!(err.to_string().contains("404 Not Found"), "{err:#}");
        }
        missing.assert_async().await;
    }

    #[tokio::test]
    async fn a_refused_release_is_asked_for_again() {
        let mut server = mockito::Server::new_async().await;
        let repo = "owner/refused-release-404";
        let refused = mock(
            &mut server,
            &format!("/repos/{repo}/releases/tags/v1"),
            403,
            2,
        )
        .await;
        for _ in 0..2 {
            get_release_for_url_with_versions_host(&server.url(), repo, "v1", false)
                .await
                .unwrap_err();
        }
        refused.assert_async().await;
    }

    #[test]
    fn a_missing_release_is_forgotten_in_time() {
        let Some(long_ago) = Instant::now().checked_sub(REMEMBER_FOR) else {
            return; // the machine has just started
        };
        let not_found = RememberedNotFound("404".into());
        RELEASES
            .lock()
            .unwrap()
            .insert("forgotten".into(), (long_ago, not_found));
        assert!(remembered_release("forgotten").is_none());
    }

    #[tokio::test]
    async fn missing_attestations_are_asked_for_once() {
        let mut server = mockito::Server::new_async().await;
        let repo = "missing-attestations";
        let path = format!("/repos/owner/{repo}/attestations/{DIGEST}");
        let missing = mock(&mut server, &path, 404, 1).await;
        let url = server.url();
        let ask = || detect_attestations("owner", repo, &url, DIGEST, false);

        let (a, b) = tokio::join!(ask(), ask());
        assert!(!a.unwrap());
        assert!(!b.unwrap());
        assert!(!ask().await.unwrap());
        missing.assert_async().await;
    }

    #[tokio::test]
    async fn a_refused_attestation_lookup_is_repeated() {
        let mut server = mockito::Server::new_async().await;
        let repo = "refused-attestations";
        let path = format!("/repos/owner/{repo}/attestations/{DIGEST}");
        let refused = mock(&mut server, &path, 403, 2).await;
        for _ in 0..2 {
            detect_attestations("owner", repo, &server.url(), DIGEST, false)
                .await
                .unwrap_err();
        }
        refused.assert_async().await;
    }

    #[tokio::test]
    async fn verifying_does_not_ask_after_a_probe_found_nothing() {
        let lookup = || AttestationLookup::new(None, "owner", "probed", DIGEST, None);
        assert!(!lookup().detect(async { Ok(false) }).await.unwrap());
        let verified = lookup().verify(async { panic!("asked again") }).await;
        assert!(matches!(verified, Err(AttestationError::NoAttestations)));

        // Another predicate type is another question.
        let typed = AttestationLookup::new(None, "owner", "probed", DIGEST, Some("sbom"));
        assert!(typed.detect(async { Ok(true) }).await.unwrap());
    }

    #[tokio::test]
    async fn found_attestations_are_asked_for_again() {
        let lookup = || AttestationLookup::new(None, "owner", "found", DIGEST, None);
        assert!(lookup().detect(async { Ok(true) }).await.unwrap());
        assert!(lookup().verify(async { Ok(true) }).await.unwrap());
        assert!(!lookup().detect(async { Ok(false) }).await.unwrap());
    }
}
