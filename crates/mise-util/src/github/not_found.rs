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
//! must see a release that is published while they run. An answer is kept for
//! the token it was given to: GitHub also says "not found" for a private
//! repository the token cannot read, and a tool can bring its own token.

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

/// By lookup, then by the token it was made with, as [`token_scope`] gives it.
/// `None` stands for every token.
type Releases = HashMap<String, HashMap<Option<String>, (Instant, RememberedNotFound)>>;
static RELEASES: LazyLock<Mutex<Releases>> = LazyLock::new(Default::default);

/// The token that applies at `api_url` now, and any login in that URL, as a
/// hash, to keep no copy of them.
/// This can run the user's credential helper, so no lock is held around it.
fn token_scope(api_url: &str) -> String {
    crate::hash::hash_to_str(&(api_url, super::resolve_token_for_api_url(api_url)))
}

pub(super) fn remembered_release(api_url: &str, key: &str) -> Option<RememberedNotFound> {
    let recent = |scope: &Option<String>| {
        let releases = RELEASES.lock().unwrap();
        let (since, not_found) = releases.get(key)?.get(scope)?;
        (since.elapsed() < REMEMBER_FOR).then(|| not_found.clone())
    };
    if let Some(not_found) = recent(&None) {
        return Some(not_found);
    }
    // mise-versions answers most lookups without a token, so one is resolved
    // only when there is an answer that depends on it.
    if !RELEASES.lock().unwrap().contains_key(key) {
        return None;
    }
    recent(&Some(token_scope(api_url)))
}

/// Remembers `err` if it says that the release does not exist. Both ways
/// callers recognise a 404 have to agree, so that the repeated error reads the
/// same to all of them. A 404 from GitHub after mise-versions failed is not
/// remembered: a cached release stands in for that error, not for this one.
/// Nor is one that mise-versions could not be sure of.
pub(super) fn remember_release(api_url: &str, key: &str, err: &jdx_err::Report) {
    if crate::http::error_code(err) == Some(404)
        && crate::versions_host::is_not_found(err)
        && !crate::versions_host::is_temporarily_unavailable(err)
    {
        let not_found = RememberedNotFound(format!("{err:#}"));
        if not_found.0.ends_with(super::MIRROR_404_UNSURE) {
            return;
        }
        let scope = (!not_found.0.ends_with(super::MIRROR_404)).then(|| token_scope(api_url));
        RELEASES
            .lock()
            .unwrap()
            .entry(key.to_string())
            .or_default()
            .insert(scope, (Instant::now(), not_found));
    }
}

/// What an answer says about whether there are attestations.
enum Found {
    None,
    Some,
    /// The lookup failed.
    Unknown,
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
        let question = format!("{owner}/{repo}:{digest}").to_ascii_lowercase();
        let key =
            crate::hash::hash_to_str(&(api_url, question, predicate_type, token_scope(api_url)));
        let cell = ATTESTATIONS.lock().unwrap().entry(key).or_default().clone();
        Self { cell: Some(cell) }
    }

    /// `ask`, unless GitHub has just said there are no attestations. `none`
    /// is that answer, and `found` reads one.
    ///
    /// Callers that come while the first is asking wait for it. If it learns
    /// anything but "none", they go on side by side, so a slow or failing API
    /// does not hold them up one after another.
    async fn unless_none<T, E>(
        self,
        none: impl FnOnce() -> Result<T, E>,
        found: impl FnOnce(&Result<T, E>) -> Found,
        ask: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        let Some(cell) = self.cell else {
            return ask.await;
        };
        let mut first = Some(cell.lock().await);
        match first.as_deref() {
            Some(Asked::None(since)) if since.elapsed() < REMEMBER_FOR => return none(),
            Some(Asked::Other) => first = None,
            _ => {}
        }
        let answer = ask.await;
        let mut asked = match first {
            Some(asked) => asked,
            None => cell.lock().await,
        };
        match found(&answer) {
            Found::None => *asked = Asked::None(Instant::now()),
            Found::Some => *asked = Asked::Other,
            // Leaves a "none" that a lookup beside this one got.
            Found::Unknown => {
                if !matches!(*asked, Asked::None(since) if since.elapsed() < REMEMBER_FOR) {
                    *asked = Asked::Other;
                }
            }
        }
        answer
    }

    /// `ask` probes for attestations.
    pub(super) async fn detect(
        self,
        ask: impl Future<Output = Result<bool, DetectError>>,
    ) -> Result<bool, DetectError> {
        let found = |found: &Result<bool, DetectError>| match found {
            Ok(false) => Found::None,
            Ok(true) => Found::Some,
            Err(_) => Found::Unknown,
        };
        self.unless_none(|| Ok(false), found, ask).await
    }

    /// `ask` fetches the attestations.
    pub(super) async fn fetch(
        self,
        ask: impl Future<Output = Result<Vec<Attestation>, AttestationError>>,
    ) -> Result<Vec<Attestation>, AttestationError> {
        let found = |fetched: &Result<Vec<Attestation>, AttestationError>| match fetched {
            Ok(attestations) if attestations.is_empty() => Found::None,
            Ok(_) => Found::Some,
            Err(_) => Found::Unknown,
        };
        self.unless_none(|| Ok(vec![]), found, ask).await
    }

    /// `ask` fetches the attestations and verifies the artifact with them.
    pub(super) async fn verify(
        self,
        ask: impl Future<Output = Result<bool, AttestationError>>,
    ) -> Result<bool, AttestationError> {
        let found = |verified: &Result<bool, AttestationError>| match verified {
            Err(AttestationError::NoAttestations) => Found::None,
            Err(err) if super::sigstore::is_api_failure(err) => Found::Unknown,
            // Attestations that do not verify are there all the same.
            Ok(_) | Err(_) => Found::Some,
        };
        self.unless_none(|| Err(AttestationError::NoAttestations), found, ask)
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
            .insert("forgotten".into(), [(None, (long_ago, not_found))].into());
        assert!(remembered_release(super::super::API_URL, "forgotten").is_none());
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
        // That last answer is one to remember.
        assert!(!lookup().detect(async { panic!("again") }).await.unwrap());
    }

    #[tokio::test]
    async fn none_is_remembered_after_a_failure() {
        let lookup = || AttestationLookup::new(None, "owner", "failed", DIGEST, None);
        let failed = || AttestationError::Api("503".into());
        lookup()
            .detect(async { Err(DetectError::Fetch(failed())) })
            .await
            .unwrap_err();
        assert!(!lookup().detect(async { Ok(false) }).await.unwrap());
        assert!(!lookup().detect(async { panic!("again") }).await.unwrap());
    }

    #[test]
    fn a_404_that_a_cached_release_can_stand_in_for_is_not_remembered() {
        let missing = || jdx_err::err!("HTTP status client error (404 Not Found)");
        let after_mirror_failed: jdx_err::Report = crate::versions_host::GithubRetryFailed::new(
            "release v1 of owner/tool404",
            &jdx_err::err!("503"),
            missing(),
        )
        .into();
        let url = super::super::API_URL;
        remember_release(url, "tool404", &after_mirror_failed);
        assert!(remembered_release(url, "tool404").is_none());
        remember_release(url, "tool404", &missing());
        assert!(remembered_release(url, "tool404").is_some());
    }

    #[test]
    fn another_login_in_the_url_asks_for_itself() {
        let missing = jdx_err::err!("HTTP status client error (404 Not Found)");
        remember_release("https://a:x@ghe.test/api/v3", "login", &missing);
        assert!(remembered_release("https://a:x@ghe.test/api/v3", "login").is_some());
        assert!(remembered_release("https://b:y@ghe.test/api/v3", "login").is_none());
    }

    #[tokio::test]
    async fn found_attestations_replace_an_earlier_none() {
        let lookup = || AttestationLookup::new(None, "owner", "raced", DIGEST, None);
        assert!(lookup().detect(async { Ok(true) }).await.unwrap());
        // Two lookups side by side: this one is answered last.
        let slow = lookup().detect(async {
            assert!(!lookup().detect(async { Ok(false) }).await.unwrap());
            Ok(true)
        });
        assert!(slow.await.unwrap());
        assert!(lookup().verify(async { Ok(true) }).await.unwrap());
    }

    #[tokio::test]
    async fn another_token_asks_for_itself() {
        let env = |token: &str| {
            indexmap::IndexMap::from([(
                "MISE_GITHUB_TOKEN".to_string(),
                crate::env_value::EnvValue::from(token.to_string()),
            )])
        };
        let url = super::super::API_URL;
        let missing = jdx_err::err!("HTTP status client error (404 Not Found)");
        crate::env::with_install_env(env("one"), async {
            remember_release(url, "private", &missing);
            assert!(remembered_release(url, "private").is_some());
        })
        .await;
        crate::env::with_install_env(env("two"), async {
            assert!(remembered_release(url, "private").is_none());
            // Every token is told that a public repository has no such tag.
            let public = jdx_err::err!("v1 not found {}", super::super::MIRROR_404);
            remember_release(url, "public", &public);
            let unsure = jdx_err::err!("v1 not found {}", super::super::MIRROR_404_UNSURE);
            assert!(crate::versions_host::is_not_found(&unsure));
            remember_release(url, "unsure", &unsure);
            assert!(remembered_release(url, "unsure").is_none());
        })
        .await;
        assert!(remembered_release(url, "public").is_some());
    }
}
