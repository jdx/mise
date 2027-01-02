//! Sole mise-internal bridge to the `mise-sigstore` crate.
//!
//! Every call mise makes into `mise_sigstore` goes through this module. Callers never
//! touch the underlying crate directly and never pass a GitHub token — the token is resolved
//! internally via [`crate::github::resolve_token_for_api_url`], which walks the full chain
//! (env vars → `credential_command` → `github_tokens.toml` → gh CLI → git credential fill).
//!
//! ## Why this exists
//!
//! Before this module, three sigstore call sites (`src/backend/aqua.rs`,
//! `src/plugins/core/python.rs`, `src/plugins/core/ruby.rs`) passed
//! `crate::env::GITHUB_TOKEN.as_deref()` — env vars only — while the github backend used the
//! full chain. That asymmetry left `mise lock` issuing unauthenticated attestation requests,
//! which hit GitHub's 60/hour IP rate limit after the second run.
//!
//! Concentrating the `mise_sigstore` surface here makes the asymmetry
//! structurally impossible: wrapper signatures omit the token argument, so callers cannot
//! re-introduce the bug without first editing this file.
//!
//! ## Default API URL
//!
//! Functions that accept `api_url: Option<&str>` fall back to [`crate::github::API_URL`]
//! (`"https://api.github.com"`) when `None` is passed. The default must be a full URL so
//! [`crate::github::resolve_token_for_api_url`] can parse the host correctly; a bare hostname
//! would be silently misrouted for GitHub Enterprise Server tenants. After token resolution,
//! the API URL is routed through [`crate::http::apply_url_replacements`] so attestation
//! requests follow the same trusted proxy/cache replacements as normal mise HTTP requests. A
//! replacement that changes the host drops the token, which was resolved for the original host.

use std::path::Path;

use super::not_found::AttestationLookup;
use mise_sigstore::sources::github::GitHubSource;
use mise_sigstore::{ArtifactRef, AttestationClient, AttestationSource, FetchParams, RetryConfig};

pub use mise_sigstore::{
    Attestation, AttestationError, CosignIdentity, SlsaArtifact, SlsaSignerIdentity,
    bundle_deployment_environment,
};

/// Result alias that matches `mise_sigstore`'s internal convention.
type AttestationResult<T> = std::result::Result<T, AttestationError>;

type VerificationCell = std::sync::Arc<tokio::sync::OnceCell<bool>>;
static INVOCATION_VERIFICATIONS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, VerificationCell>>,
> = std::sync::LazyLock::new(Default::default);

async fn shared_verification(
    key: String,
    verification: impl std::future::Future<Output = AttestationResult<bool>>,
) -> AttestationResult<bool> {
    let settings = mise_settings::Settings::get();
    if !settings.generate_lockfiles() || settings.force_provenance_verify() {
        return verification.await;
    }
    let cell = INVOCATION_VERIFICATIONS
        .lock()
        .unwrap()
        .entry(key)
        .or_default()
        .clone();
    cell.get_or_try_init(|| verification).await.copied()
}

#[derive(Debug)]
enum CachedAttestationVerification {
    /// These repositories (`owner/repo`) made attestations that verified.
    Verified(Vec<String>),
    Retry(Option<AttestationError>),
}

fn classify_cached_attestation_verification(
    result: AttestationResult<Vec<String>>,
) -> CachedAttestationVerification {
    match result {
        Ok(sources) if !sources.is_empty() => CachedAttestationVerification::Verified(sources),
        Ok(_) => CachedAttestationVerification::Retry(None),
        Err(err) => CachedAttestationVerification::Retry(Some(err)),
    }
}

/// Resolve a GitHub token for an optional API base URL, defaulting to [`crate::github::API_URL`].
fn resolve_token_for_wrapper(api_url: Option<&str>) -> Option<String> {
    let url = api_url.unwrap_or(crate::github::API_URL);
    crate::github::resolve_token_for_api_url(url)
}

/// Apply `url_replacements` to the attestation API base URL with the credential rules
/// [`crate::http`] applies to any rewritten request: credentials resolved for the original
/// host are dropped when the rule changes the host, then an HTTPS-to-HTTP downgrade is
/// refused for whatever credentials are left.
///
/// `token` is the token resolved for `api_url`. Returns the URL to use and the token that
/// may still be sent to it.
fn routed_api_url(
    api_url: &str,
    token: Option<String>,
) -> AttestationResult<(String, Option<String>)> {
    let Ok(mut url) = url::Url::parse(api_url) else {
        debug!("invalid GitHub attestation API URL, skipping url_replacements: {api_url}");
        return Ok((api_url.to_string(), token));
    };
    let original = url.clone();
    crate::http::apply_url_replacements(&mut url);
    // mise-sigstore builds the Authorization header itself, so the token is scoped here,
    // as `clear_cross_host_credentials` scopes the headers of a mise request. The
    // rewrite already left the URL's own login behind on another server.
    let token = token.filter(|_| crate::http::same_server(&original, &url));
    crate::http::ensure_secure_url_replacement(&original, &url, token.is_some())
        .map_err(|err| AttestationError::Verification(err.to_string()))?;
    if url == original {
        Ok((api_url.to_string(), token))
    } else {
        Ok((url.to_string(), token))
    }
}

/// Route the public-good TUF repository through an explicit URL replacement.
type TufMirror = (String, Option<reqwest::header::HeaderValue>);

/// Use mise's configured TUF route for a verification performed by an embedded backend.
pub fn verify_with_tuf_mirror<'a, F>(
    verification: F,
) -> futures_util::future::BoxFuture<'a, F::Output>
where
    F: std::future::Future + Send + 'a,
{
    // Keep the scoped verification's future layout out of the backend's async
    // state machine. Deep install paths otherwise exceed the MSRV query limit.
    Box::pin(async move {
        mise_sigstore::with_tuf_mirror(routed_tuf_mirror(tuf_netrc_authorization), verification)
            .await
    })
}

fn tuf_netrc_authorization(
    destination: &url::Url,
    original: &url::Url,
) -> Option<reqwest::header::HeaderValue> {
    crate::http::rewritten_request_netrc_headers(destination, original)
        .remove(reqwest::header::AUTHORIZATION)
}

fn routed_tuf_mirror(
    netrc_authorization: impl FnOnce(&url::Url, &url::Url) -> Option<reqwest::header::HeaderValue>,
) -> Option<TufMirror> {
    let original = url::Url::parse(mise_sigstore::DEFAULT_TUF_URL).ok()?;
    let mut url = original.clone();
    crate::http::apply_url_replacements(&mut url);
    if url == original {
        return None;
    }

    // Resolve credentials only after rewriting and only for HTTPS. Explicit
    // mirror userinfo keeps precedence, as it does in the shared HTTP client.
    if let Err(err) = crate::http::ensure_secure_url_replacement(&original, &url, false) {
        warn!("{err}; ignoring insecure Sigstore TUF URL replacement");
        return None;
    }
    let authorization =
        if url.scheme() == "https" && url.username().is_empty() && url.password().is_none() {
            netrc_authorization(&url, &original)
        } else {
            None
        };
    Some((url.to_string(), authorization))
}

/// Build a [`RetryConfig`] from mise's HTTP settings so attestation requests
/// retry and time out exactly like the rest of mise's HTTP traffic rather than
/// using a policy hardcoded in the `mise-sigstore` crate.
fn mise_retry_config() -> RetryConfig {
    let settings = mise_settings::Settings::get();
    RetryConfig {
        timeout: crate::network::http_timeout(&settings),
        retries: crate::network::http_retries(&settings).max(0) as usize,
        ..RetryConfig::default()
    }
}

fn attestation_client(api_url: &str) -> AttestationResult<AttestationClient> {
    let (base_url, token) = routed_api_url(api_url, resolve_token_for_wrapper(Some(api_url)))?;
    let mut builder = AttestationClient::builder()
        .base_url(&base_url)
        .retry_config(mise_retry_config());
    if let Some(token) = token.as_deref() {
        builder = builder.github_token(token);
    }
    builder.build()
}

/// Verify a GitHub artifact attestation for a file on disk.
///
/// Applies configured URL replacements to the API base URL before dispatching to
/// [`mise_sigstore::verify_github_attestation_with_base_url_and_digest`].
///
/// `tags` are the tags the release that `artifact_path` was downloaded for may
/// have; an attestation that names another tag does not count. Empty skips
/// that check.
pub async fn verify_attestation(
    artifact_path: &Path,
    owner: &str,
    repo: &str,
    tags: &[String],
    expected_workflow: Option<&str>,
    api_url: Option<&str>,
    use_versions_host: bool,
) -> AttestationResult<bool> {
    if !mise_settings::Settings::get().generate_lockfiles() {
        return Box::pin(verify_attestation_uncached(
            artifact_path,
            owner,
            repo,
            tags,
            expected_workflow,
            api_url,
            use_versions_host,
        ))
        .await;
    }
    let digest = mise_sigstore::calculate_file_digest(artifact_path).await?;
    let key = format!(
        "github:{owner}/{repo}:{tags:?}:{digest}:{expected_workflow:?}:{api_url:?}:{use_versions_host}"
    );
    // Boxed: every caller up to the install holds this large future inline,
    // which overflows a debug build's stack.
    shared_verification(
        key,
        Box::pin(verify_attestation_uncached(
            artifact_path,
            owner,
            repo,
            tags,
            expected_workflow,
            api_url,
            use_versions_host,
        )),
    )
    .await
}

async fn verify_attestation_uncached(
    artifact_path: &Path,
    owner: &str,
    repo: &str,
    tags: &[String],
    expected_workflow: Option<&str>,
    api_url: Option<&str>,
    use_versions_host: bool,
) -> AttestationResult<bool> {
    let mut digest = None;
    let mut mirror_err = None;
    let mut rejected = None;
    let mut confirming = None;
    if use_versions_host_for_attestations(api_url, use_versions_host) {
        let artifact_digest = mise_sigstore::calculate_file_digest(artifact_path).await?;
        match verify_with_mirror(
            artifact_path,
            owner,
            repo,
            tags,
            expected_workflow,
            None,
            &artifact_digest,
        )
        .await
        {
            MirrorVerdict::Done(result) => return result,
            MirrorVerdict::AskGithub => {}
            MirrorVerdict::ConfirmWithGithub(err) => {
                rejected = Some(err);
                confirming = Some(KeptRejection::new(
                    &format!("{owner}/{repo}"),
                    &artifact_digest,
                    tags,
                    expected_workflow,
                    None,
                ));
            }
            MirrorVerdict::RetryGithub(err) => mirror_err = Some(err),
        }
        digest = Some(artifact_digest);
    }
    let digest = match digest {
        Some(digest) => digest,
        None => mise_sigstore::calculate_file_digest(artifact_path).await?,
    };

    let (base_url, token) = routed_api_url(
        api_url.unwrap_or(crate::github::API_URL),
        resolve_token_for_wrapper(api_url),
    )?;
    // Boxed, as below, so that the lookup does not hold copies of it inline.
    let ask = Box::pin(verify_with_tuf_mirror(
        mise_sigstore::verify_github_attestation_with_base_url_and_digest(
            mise_sigstore::GithubAttestationRequest {
                artifact_path,
                owner,
                repo,
                tags,
                token: token.as_deref(),
                signer_workflow: expected_workflow,
                base_url: Some(&base_url),
                digest: Some(&digest),
                retry_config: mise_retry_config(),
            },
        ),
    ));
    // An answer from before mise-versions' set was rejected cannot confirm
    // the rejection, so that is always asked.
    let result = if rejected.is_some() {
        ask.await
    } else {
        AttestationLookup::new(api_url, owner, repo, &digest, None)
            .verify(ask)
            .await
    };
    let result = accept_renamed_repository(owner, repo, api_url, result).await;
    if let Some(kept) = &confirming {
        kept.settle(&result);
    }
    result.map_err(|err| {
        rejection_stands(
            after_mirror_failure(err, owner, repo, mirror_err.as_ref()),
            rejected,
        )
    })
}

/// Attestations name the repository as it was when they were made, so after
/// a rename or transfer GitHub lists some under a name that was not
/// requested. Accept those when GitHub confirms both names are one
/// repository. [`crate::github::canonical_repo`] refuses to answer when
/// `url_replacements` reroutes the API: the host that picked the
/// attestations must not also vouch for the rename.
async fn accept_renamed_repository(
    owner: &str,
    repo: &str,
    api_url: Option<&str>,
    result: AttestationResult<bool>,
) -> AttestationResult<bool> {
    let on_github = api_url.is_none_or(|url| url.trim_end_matches('/') == crate::github::API_URL);
    match result {
        Err(AttestationError::RepositoryMismatch { found, .. })
            if on_github && crate::github::attested_by_repository(owner, repo, &found).await =>
        {
            Ok(true)
        }
        result => result,
    }
}

/// What [`verify_attestation_with_predicate_type`] verifies: the arguments of
/// [`verify_attestation`], and the predicate type to keep.
pub struct PredicateAttestationRequest<'a> {
    pub artifact_path: &'a Path,
    pub owner: &'a str,
    pub repo: &'a str,
    pub tags: &'a [String],
    pub expected_workflow: Option<&'a str>,
    pub predicate_type: Option<&'a str>,
    pub api_url: Option<&'a str>,
    pub use_versions_host: bool,
}

/// Verify a GitHub artifact attestation filtered by predicate type.
///
/// mise-versions serves every attestation for a digest, so the filter is
/// applied here, the way GitHub's `predicate_type` parameter applies it.
pub async fn verify_attestation_with_predicate_type(
    request: PredicateAttestationRequest<'_>,
) -> AttestationResult<bool> {
    let PredicateAttestationRequest {
        artifact_path,
        owner,
        repo,
        tags,
        expected_workflow,
        predicate_type,
        api_url,
        use_versions_host,
    } = request;
    let Some(predicate_type) = predicate_type else {
        return verify_attestation(
            artifact_path,
            owner,
            repo,
            tags,
            expected_workflow,
            api_url,
            use_versions_host,
        )
        .await;
    };

    let artifact_digest = mise_sigstore::calculate_file_digest(artifact_path).await?;
    let mut mirror_err = None;
    let mut rejected = None;
    let mut confirming = None;
    if use_versions_host_for_attestations(api_url, use_versions_host) {
        match verify_with_mirror(
            artifact_path,
            owner,
            repo,
            tags,
            expected_workflow,
            Some(predicate_type),
            &artifact_digest,
        )
        .await
        {
            MirrorVerdict::Done(result) => return result,
            MirrorVerdict::AskGithub => {}
            MirrorVerdict::ConfirmWithGithub(err) => {
                rejected = Some(err);
                confirming = Some(KeptRejection::new(
                    &format!("{owner}/{repo}"),
                    &artifact_digest,
                    tags,
                    expected_workflow,
                    Some(predicate_type),
                ));
            }
            MirrorVerdict::RetryGithub(err) => mirror_err = Some(err),
        }
    }
    let client = attestation_client(api_url.unwrap_or(crate::github::API_URL))?;
    let ask = Box::pin(async {
        let attestations = client
            .fetch_attestations(FetchParams {
                owner: owner.to_string(),
                repo: Some(format!("{owner}/{repo}")),
                digest: format!("sha256:{artifact_digest}"),
                limit: 30,
                predicate_type: Some(predicate_type.to_string()),
            })
            .await
            .map_err(|err| after_mirror_failure(err, owner, repo, mirror_err.as_ref()))?;
        Ok(attestations)
    });
    // As in `verify_attestation_uncached`, a rejection is always confirmed anew.
    let fetched = if rejected.is_some() {
        ask.await
    } else {
        AttestationLookup::new(api_url, owner, repo, &artifact_digest, Some(predicate_type))
            .fetch(ask)
            .await
    };
    let result = match fetched {
        Ok(attestations) => {
            let result =
                verify_with_tuf_mirror(mise_sigstore::verify_github_attestation_with_attestations(
                    artifact_path,
                    &attestations,
                    owner,
                    repo,
                    tags,
                    expected_workflow,
                ))
                .await;
            accept_renamed_repository(owner, repo, api_url, result).await
        }
        Err(err) => Err(rejection_stands(err, rejected)),
    };
    if let Some(kept) = &confirming {
        kept.settle(&result);
    }
    result
}

/// Reason the pre-download attestation probe could not complete.
///
/// Preserved as two variants so callers can log distinct warnings for a misconfigured
/// endpoint (source creation) versus an API/network error (fetch). The original inline
/// pre-wrapper code at `src/backend/github.rs` emitted different messages for each; the
/// wrapper keeps that signal instead of flattening both into one error string.
#[derive(Debug)]
pub enum DetectError {
    /// Attestation source/client construction rejected the base URL.
    SourceCreation(AttestationError),
    /// The attestations endpoint returned an error (403 rate-limit, 5xx, network failure).
    Fetch(AttestationError),
}

impl std::fmt::Display for DetectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DetectError::SourceCreation(e) => write!(f, "{e}"),
            DetectError::Fetch(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for DetectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DetectError::SourceCreation(e) => Some(e),
            DetectError::Fetch(e) => Some(e),
        }
    }
}

/// Probe the GitHub attestation API for the given digest without downloading the artifact.
///
/// Returns `Ok(true)` if any attestations exist for the digest. Used at lock time to decide
/// whether `ProvenanceType::GithubAttestations` should be recorded before committing to a
/// full download + verify.
pub async fn detect_attestations(
    owner: &str,
    repo: &str,
    api_url: &str,
    digest: &str,
    use_versions_host: bool,
) -> Result<bool, DetectError> {
    let mut mirror_err = None;
    let mut rejected = None;
    if use_versions_host_for_attestations(Some(api_url), use_versions_host) {
        match detect_with_mirror(owner, repo, digest, None).await {
            MirrorVerdict::Done(found) => return found,
            MirrorVerdict::AskGithub => {}
            MirrorVerdict::ConfirmWithGithub(err) => {
                rejected = Some((err, probed_records(owner, repo, digest)));
            }
            MirrorVerdict::RetryGithub(err) => mirror_err = Some(err),
        }
    }

    let ask = Box::pin(async {
        let (base_url, token) = routed_api_url(api_url, resolve_token_for_wrapper(Some(api_url)))
            .map_err(DetectError::SourceCreation)?;
        let source = GitHubSource::with_base_url(owner, repo, token.as_deref(), &base_url)
            .map_err(DetectError::SourceCreation)?;
        let artifact_ref = ArtifactRef::from_digest(digest);
        let attestations = source
            .fetch_attestations(&artifact_ref)
            .await
            .map_err(|err| {
                DetectError::Fetch(after_mirror_failure(err, owner, repo, mirror_err.as_ref()))
            })?;
        Ok(!attestations.is_empty())
    });
    let found = if rejected.is_some() {
        ask.await
    } else {
        AttestationLookup::new(Some(api_url), owner, repo, digest, None)
            .detect(ask)
            .await
    };
    github_probe_verdict(found, rejected, None)
}

/// The records kept for `owner/repo` at `digest`, read before GitHub is
/// asked to confirm a probe ([`github_probe_verdict`]).
fn probed_records(owner: &str, repo: &str, digest: &str) -> KeptRejection {
    KeptRejection::for_probe(&format!("{owner}/{repo}"), &sha256_digest(digest))
}

/// GitHub's answer to a probe, `found`, once mise-versions' answer was
/// `rejected` ([`MirrorVerdict::ConfirmWithGithub`]), with the artifact's
/// records as they were before GitHub was asked: GitHub confirming that
/// there are no attestations settles every one of them
/// ([`KeptRejection::settle_artifact`]), unless the lookup was filtered by
/// `predicate_type`, which leaves attestations of other types unasked for.
/// The rejection stands when GitHub cannot answer ([`rejection_stands`]).
/// GitHub finding attestations leaves the records as they are, so that the
/// verification that follows has GitHub confirm a "none" from mise-versions
/// too ([`verify_with_mirror`]).
fn github_probe_verdict(
    found: Result<bool, DetectError>,
    rejected: Option<(AttestationError, KeptRejection)>,
    predicate_type: Option<&str>,
) -> Result<bool, DetectError> {
    let Some((rejected, records)) = rejected else {
        return found;
    };
    match found {
        Ok(found) => {
            if !found && predicate_type.is_none() {
                records.settle_artifact();
            }
            Ok(found)
        }
        Err(DetectError::SourceCreation(err)) => Err(DetectError::SourceCreation(
            rejection_stands(err, Some(rejected)),
        )),
        Err(DetectError::Fetch(err)) => {
            Err(DetectError::Fetch(rejection_stands(err, Some(rejected))))
        }
    }
}

/// `digest` with the `sha256:` prefix GitHub's API takes.
fn sha256_digest(digest: &str) -> String {
    if digest.contains(':') {
        digest.to_string()
    } else {
        format!("sha256:{digest}")
    }
}

/// Probe the GitHub attestation API for the given digest and predicate type.
/// From mise-versions, filtered here, as in
/// [`verify_attestation_with_predicate_type`].
pub async fn detect_attestations_with_predicate_type(
    owner: &str,
    repo: &str,
    api_url: &str,
    digest: &str,
    predicate_type: Option<&str>,
    use_versions_host: bool,
) -> Result<bool, DetectError> {
    let Some(predicate_type) = predicate_type else {
        return detect_attestations(owner, repo, api_url, digest, use_versions_host).await;
    };
    let mut mirror_err = None;
    let mut rejected = None;
    if use_versions_host_for_attestations(Some(api_url), use_versions_host) {
        match detect_with_mirror(owner, repo, digest, Some(predicate_type)).await {
            MirrorVerdict::Done(found) => return found,
            MirrorVerdict::AskGithub => {}
            MirrorVerdict::ConfirmWithGithub(err) => {
                rejected = Some((err, probed_records(owner, repo, digest)));
            }
            MirrorVerdict::RetryGithub(err) => mirror_err = Some(err),
        }
    }

    let ask = Box::pin(async {
        let client = attestation_client(api_url).map_err(DetectError::SourceCreation)?;
        let attestations = client
            .fetch_attestations(FetchParams {
                owner: owner.to_string(),
                repo: Some(format!("{owner}/{repo}")),
                digest: sha256_digest(digest),
                limit: 30,
                predicate_type: Some(predicate_type.to_string()),
            })
            .await
            .map_err(|err| {
                DetectError::Fetch(after_mirror_failure(err, owner, repo, mirror_err.as_ref()))
            })?;
        Ok(!attestations.is_empty())
    });
    let found = if rejected.is_some() {
        ask.await
    } else {
        AttestationLookup::new(Some(api_url), owner, repo, digest, Some(predicate_type))
            .detect(ask)
            .await
    };
    github_probe_verdict(found, rejected, Some(predicate_type))
}

/// Whether mise-versions saying an artifact has no attestations is taken as
/// final. A wrong "none" skips verification, and a lockfile written after it
/// records no provenance, so paranoid mode confirms it with GitHub instead,
/// at the cost of one API call per unattested artifact. "Yes" needs no
/// confirmation: it only leads to verification.
/// How long a set of attestations from mise-versions is kept on disk.
const MIRRORED_ATTESTATIONS_TTL: std::time::Duration =
    std::time::Duration::from_secs(7 * 24 * 60 * 60);

type MirroredAttestations = Option<Vec<mise_sigstore::Attestation>>;
type MirroredAttestationsCell = std::sync::Arc<tokio::sync::OnceCell<MirroredAttestations>>;
static MIRRORED_ATTESTATIONS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, MirroredAttestationsCell>>,
> = std::sync::LazyLock::new(Default::default);

/// mise-versions' attestations for `repo` at `digest`, asked for once per
/// command and kept in the cache dir.
///
/// The set for a digest only grows, and every caller verifies what it gets
/// against the artifact and asks GitHub when that fails, so a kept set
/// answers as well as a fresh one. `mise lock` asks for one digest to detect
/// provenance and again to verify it, and again for every platform sharing
/// the artifact; reinstalling a build asks again. Within a command every
/// answer is shared; only a non-empty set is written to disk, since an empty
/// one may predate the attestation. Paranoid mode always asks.
///
/// Routing is checked before either cache is read: once `url_replacements`
/// sends this repository's endpoints elsewhere, that replacement is the only
/// source, and a set kept from mise-versions earlier must not answer for it.
async fn mirrored_attestations(repo: &str, digest: &str) -> jdx_err::Result<MirroredAttestations> {
    if !crate::versions_host::enabled_for_github_repo(repo) {
        return Ok(None);
    }
    if mise_settings::Settings::get().paranoid.provenance() {
        return crate::versions_host::github_attestations(repo, digest).await;
    }
    let key = mirrored_attestations_key(repo, digest);
    let cell = MIRRORED_ATTESTATIONS
        .lock()
        .unwrap()
        .entry(key.clone())
        .or_default()
        .clone();
    cell.get_or_try_init(async || {
        mirrored_attestations_cache(&key)
            .get_or_try_init_async_if(
                || crate::versions_host::github_attestations(repo, digest),
                keep_mirrored_attestations,
            )
            .await
    })
    .await
    .cloned()
}

fn mirrored_attestations_key(repo: &str, digest: &str) -> String {
    format!(
        "attestations-{}",
        crate::hash::hash_to_str(&(repo.to_ascii_lowercase(), digest))
    )
}

fn mirrored_attestations_cache(key: &str) -> crate::cache::CacheManager<MirroredAttestations> {
    crate::cache::CacheManagerBuilder::new(
        attestations_cache_dir().join(format!("{key}.msgpack.z")),
    )
    .with_fresh_duration(Some(MIRRORED_ATTESTATIONS_TTL))
    .build()
}

/// Where kept attestations and rejections ([`KeptRejection`]) are written:
/// the cache dir, or in a test the temporary one it set up.
fn attestations_cache_dir() -> std::path::PathBuf {
    #[cfg(test)]
    if let Some(dir) = tests::TEST_CACHE_DIR.with_borrow(Clone::clone) {
        return dir;
    }
    crate::dirs::CACHE.join("github")
}

/// Only a complete set is kept: one missing a bundle is asked for again next
/// time rather than failing for a week.
fn keep_mirrored_attestations(attestations: &MirroredAttestations) -> bool {
    attestations
        .as_ref()
        .is_some_and(|a| !a.is_empty() && a.iter().all(|a| a.has_inline_bundle()))
}

/// mise-versions' attestations for `repo` at `digest`, asked for again past
/// the copy [`mirrored_attestations`] keeps, which may predate one GitHub
/// added since. A complete answer replaces that copy, on disk and for the
/// rest of this command, so later checks don't ask again. Any other answer
/// drops it: the copy has just failed its caller, and left in place it would
/// go on telling probes of attestations mise-versions no longer has.
async fn refreshed_mirrored_attestations(
    repo: &str,
    digest: &str,
) -> jdx_err::Result<MirroredAttestations> {
    let fresh = crate::versions_host::github_attestations(repo, digest).await?;
    if mise_settings::Settings::get().paranoid.provenance() {
        return Ok(fresh);
    }
    if keep_mirrored_attestations(&fresh) {
        let key = mirrored_attestations_key(repo, digest);
        if let Err(err) = mirrored_attestations_cache(&key).write(&fresh) {
            debug!("failed to keep refreshed attestations for {repo}: {err:#}");
        }
        MIRRORED_ATTESTATIONS.lock().unwrap().insert(
            key,
            std::sync::Arc::new(tokio::sync::OnceCell::new_with(Some(fresh.clone()))),
        );
    } else {
        forget_mirrored_attestations(repo, digest);
    }
    Ok(fresh)
}

/// Drop the copy [`mirrored_attestations`] keeps for `repo` at `digest`, on
/// disk and for the rest of this command, so that neither a probe nor a later
/// command answers from it.
fn forget_mirrored_attestations(repo: &str, digest: &str) {
    let key = mirrored_attestations_key(repo, digest);
    if let Err(err) = mirrored_attestations_cache(&key).clear() {
        debug!("failed to drop kept attestations for {repo}: {err:#}");
    }
    MIRRORED_ATTESTATIONS.lock().unwrap().remove(&key);
}

/// What mise has learned about one artifact's attestations under one policy
/// (the tags, signer workflow and predicate type asked for), kept once a set
/// mise-versions served for the artifact was rejected.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
enum KeptAnswer {
    /// A set mise-versions served was checked and refused, for this reason.
    Rejected(String),
    /// GitHub's attestations verified the artifact.
    Present,
    /// GitHub has no attestations of the policy's predicate type for it.
    Absent {
        /// The generation of the records when GitHub was asked: another
        /// policy's record up to it was there before GitHub answered.
        cutoff: u64,
        /// The rejection this answer replaced, and its generation. It
        /// settles the rejection for this policy only: GitHub said nothing
        /// about attestations of other types.
        rejected: Option<(String, u64)>,
    },
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct KeptRecord {
    answer: KeptAnswer,
    /// The generation it was written at ([`KeptRecords::generation`]).
    generation: u64,
}

impl KeptRecord {
    /// Why this record has another policy, or the probe, have GitHub
    /// confirm a "none" from mise-versions, and the generation of that
    /// evidence.
    fn evidence(&self) -> Option<(KeptEvidence<'_>, u64)> {
        match &self.answer {
            KeptAnswer::Rejected(rejection) => {
                Some((KeptEvidence::Rejected(rejection), self.generation))
            }
            KeptAnswer::Present => Some((KeptEvidence::Present, self.generation)),
            KeptAnswer::Absent { rejected, .. } => rejected
                .as_ref()
                .map(|(rejection, generation)| (KeptEvidence::Rejected(rejection), *generation)),
        }
    }
}

enum KeptEvidence<'a> {
    Rejected(&'a str),
    Present,
}

/// An artifact's records, by policy.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct KeptRecords {
    /// A random number the file is given when it is made, never 0. A file
    /// that is removed, or cannot be read, starts its count again under
    /// another one, so generations compare only within one `epoch`.
    epoch: u64,
    /// The last generation given out: each change, made under the lock,
    /// takes the next one, so a record's generation says which changes it
    /// came after, whatever the clocks say. The file is kept when it holds
    /// no records, so that the count does not start again.
    generation: u64,
    by_policy: std::collections::BTreeMap<String, KeptRecord>,
}

/// The records kept for one artifact once a set of attestations
/// mise-versions served for it was rejected, one per policy, in one file.
///
/// A rejected set is dropped, and mise-versions asked again
/// ([`refreshed_mirrored_attestations`]), so without a record the next
/// command would find nothing kept and take a "none" from mise-versions as
/// final. The rejection is written before the set is dropped, so a command
/// stopped in between still leaves it. Only a set that was checked and
/// refused is recorded ([`is_rejection`]): one left unchecked because a
/// trust root could not be loaded rejects nothing.
///
/// While a record says that a set was rejected, or that GitHub's
/// attestations verified the artifact, a "none" or a failed lookup from
/// mise-versions has GitHub confirm the digest ([`unless_rejected`]), and
/// the rejection stands when GitHub cannot answer ([`rejection_stands`]).
/// A verification reads its own policy's record first; with none of its
/// own, any other policy's counts, since the lock-time probe may have just
/// had GitHub find attestations. After GitHub found none for its own, so
/// does one written after GitHub was asked. The probe
/// ([`detect_with_mirror`]) has no policy and reads them all.
///
/// Answers settle records ([`KeptRejection::settle`]): a set from
/// mise-versions that verifies drops its policy's record; GitHub verifying
/// records that attestations are present, and GitHub finding none of a
/// predicate type records that for the policy, leaving other types'
/// records as they are, and the rejection it replaces for the probe and
/// other policies. Only GitHub finding no attestations at all, in an
/// unfiltered lookup, settles every policy's record.
///
/// An answer settles only the records it has seen
/// ([`KeptRejection::covers`]): those there when the `KeptRejection` was
/// made, before mise-versions or GitHub was asked, and those it wrote
/// itself. A record another command writes meanwhile stays.
struct KeptRejection {
    full: String,
    /// The file holding the artifact's records.
    key: String,
    /// This policy's record in it, or `None` for the probe.
    policy: Option<String>,
    /// Whether the policy names a predicate type, so that GitHub's "none"
    /// for it says nothing about attestations of other types.
    typed: bool,
    /// The epoch and generation of the records when this was made: `(0, 0)`
    /// when there were none.
    seen: (u64, u64),
    /// The epoch and generation of the last change this made.
    written: std::sync::Mutex<Option<(u64, u64)>>,
}

impl KeptRejection {
    fn new(
        full: &str,
        artifact_digest: &str,
        tags: &[String],
        expected_workflow: Option<&str>,
        predicate_type: Option<&str>,
    ) -> Self {
        let digest = format!("sha256:{artifact_digest}");
        Self::seeing(Self {
            full: full.to_string(),
            key: Self::artifact_key(full, &digest),
            policy: Some(crate::hash::hash_to_str(&(
                tags,
                expected_workflow,
                predicate_type,
            ))),
            typed: predicate_type.is_some(),
            seen: (0, 0),
            written: Default::default(),
        })
    }

    /// The records for `full` at `digest` (`sha256:<hex>`), as the lock-time
    /// probe, which has no policy, reads them.
    fn for_probe(full: &str, digest: &str) -> Self {
        Self::seeing(Self {
            full: full.to_string(),
            key: Self::artifact_key(full, digest),
            policy: None,
            typed: false,
            seen: (0, 0),
            written: Default::default(),
        })
    }

    fn seeing(mut self) -> Self {
        let records = self.records();
        self.seen = (records.epoch, records.generation);
        self
    }

    /// The last generation of the records in `epoch` that were there when
    /// this was made: 0 if the file has been made again since.
    fn seen_in(&self, epoch: u64) -> u64 {
        let (seen_epoch, generation) = self.seen;
        if seen_epoch == epoch { generation } else { 0 }
    }

    /// Whether the record at `generation` of the records in `epoch` was
    /// there when this was made, or this wrote it.
    fn covers(&self, epoch: u64, generation: u64) -> bool {
        generation <= self.seen_in(epoch)
            || *self.written.lock().unwrap() == Some((epoch, generation))
    }

    fn artifact_key(full: &str, digest: &str) -> String {
        let artifact = (full.to_ascii_lowercase(), digest.to_ascii_lowercase());
        format!(
            "attestation-answers-{}",
            crate::hash::hash_to_str(&artifact)
        )
    }

    fn cache(&self) -> crate::cache::CacheManager<KeptRecords> {
        crate::cache::CacheManagerBuilder::new(
            attestations_cache_dir().join(format!("{}.msgpack.z", self.key)),
        )
        .build()
    }

    fn records(&self) -> KeptRecords {
        let cache = self.cache();
        if !cache.has_fresh_value() {
            return KeptRecords::default();
        }
        cache.get_cached().unwrap_or_else(|err| {
            debug!(
                "failed to read the attestation answers kept for {}: {err:#}",
                self.full
            );
            KeptRecords::default()
        })
    }

    /// Why GitHub has to confirm a "none" or a failed lookup from
    /// mise-versions, if it has to.
    fn load(&self) -> Option<AttestationError> {
        let records = self.records();
        let own = self
            .policy
            .as_ref()
            .and_then(|policy| records.by_policy.get(policy));
        let evidence = match own.map(|own| &own.answer) {
            Some(KeptAnswer::Rejected(rejection)) => KeptEvidence::Rejected(rejection),
            Some(KeptAnswer::Present) => KeptEvidence::Present,
            // GitHub's "none" for this policy stands, unless another
            // policy's record came after GitHub was asked.
            own => {
                let cutoff = match own {
                    Some(KeptAnswer::Absent { cutoff, .. }) => Some(*cutoff),
                    _ => None,
                };
                records
                    .by_policy
                    .iter()
                    .filter(|(policy, _)| Some(*policy) != self.policy.as_ref())
                    .filter_map(|(_, record)| record.evidence())
                    .find(|(_, generation)| cutoff.is_none_or(|cutoff| *generation > cutoff))?
                    .0
            }
        };
        let full = &self.full;
        let why = match evidence {
            KeptEvidence::Rejected(rejection) => format!(
                "attestations mise-versions served for {full} were rejected, and nothing has settled this artifact since: {rejection}"
            ),
            KeptEvidence::Present => format!(
                "GitHub's attestations for {full} verified this artifact, and mise-versions does not have them"
            ),
        };
        Some(AttestationError::Verification(why))
    }

    /// Change the artifact's records under a lock, so that concurrent
    /// commands keep each other's, and give the change the next generation,
    /// which `change` receives. One lock serves every artifact: it is held
    /// only to read and write one small file, and leaves no lock file behind
    /// per artifact. Whether the change was written.
    fn update(&self, change: impl FnOnce(&mut KeptRecords, u64)) -> bool {
        let lock = crate::lock_file::LockFile::at(&kept_answers_lock_path()).lock();
        let _lock = match lock {
            Ok(lock) => lock,
            Err(err) => {
                debug!(
                    "failed to lock the attestation answers kept for {}: {err:#}",
                    self.full
                );
                return false;
            }
        };
        let mut records = self.records();
        if records.epoch == 0 {
            records = KeptRecords {
                epoch: rand::random::<u64>().max(1),
                ..KeptRecords::default()
            };
        }
        records.generation += 1;
        let generation = records.generation;
        change(&mut records, generation);
        if let Err(err) = self.cache().write(&records) {
            debug!(
                "failed to keep the attestation answers for {}: {err:#}",
                self.full
            );
            return false;
        }
        *self.written.lock().unwrap() = Some((records.epoch, generation));
        true
    }

    /// Record that a set mise-versions served was rejected under this
    /// policy. Whether it was written.
    fn keep(&self, rejection: &AttestationError) -> bool {
        let Some(policy) = &self.policy else {
            return false;
        };
        let answer = KeptAnswer::Rejected(rejection.to_string());
        self.update(|records, generation| {
            records
                .by_policy
                .insert(policy.clone(), KeptRecord { answer, generation });
        })
    }

    /// Record mise-versions' `verdict`: a verification drops this policy's
    /// record, if it has seen it, and a rejection replaces it.
    fn record(&self, verdict: &MirrorVerdict) {
        match verdict {
            MirrorVerdict::Done(Ok(_)) => {
                let Some(policy) = &self.policy else {
                    return;
                };
                let seen = |records: &KeptRecords| {
                    records
                        .by_policy
                        .get(policy)
                        .is_some_and(|record| self.covers(records.epoch, record.generation))
                };
                if seen(&self.records()) {
                    self.update(|records, _| {
                        if seen(records) {
                            records.by_policy.remove(policy);
                        }
                    });
                }
            }
            MirrorVerdict::Done(Err(err)) if is_rejection(err) => {
                self.keep(err);
            }
            _ => {}
        }
    }

    /// GitHub's `result`, once it was asked to confirm the artifact
    /// ([`MirrorVerdict::ConfirmWithGithub`]). This is made before GitHub
    /// is asked.
    fn settle(&self, result: &AttestationResult<bool>) {
        match result {
            Ok(_) => self.settle_policy(|_, _| KeptAnswer::Present),
            Err(AttestationError::NoAttestations) if self.typed => {
                self.settle_policy(|previous, cutoff| KeptAnswer::Absent {
                    cutoff,
                    rejected: previous.and_then(|previous| match &previous.answer {
                        KeptAnswer::Rejected(rejection) => {
                            Some((rejection.clone(), previous.generation))
                        }
                        KeptAnswer::Absent { rejected, .. } => rejected.clone(),
                        KeptAnswer::Present => None,
                    }),
                })
            }
            Err(AttestationError::NoAttestations) => self.settle_artifact(),
            Err(_) => {}
        }
    }

    /// Replace this policy's record with GitHub's answer, made from the
    /// record it replaces and the last generation there before GitHub was
    /// asked, unless that record came after GitHub was asked.
    fn settle_policy(&self, answer: impl FnOnce(Option<&KeptRecord>, u64) -> KeptAnswer) {
        let Some(policy) = &self.policy else {
            return;
        };
        self.update(|records, generation| {
            let epoch = records.epoch;
            let previous = records.by_policy.get(policy);
            if previous.is_none_or(|previous| self.covers(epoch, previous.generation)) {
                let answer = answer(previous, self.seen_in(epoch));
                records
                    .by_policy
                    .insert(policy.clone(), KeptRecord { answer, generation });
            }
        });
    }

    /// GitHub, asked without a predicate type, has no attestations for the
    /// artifact: every record, and every rejection a typed "none" kept, from
    /// before GitHub was asked is settled.
    fn settle_artifact(&self) {
        let carried = |epoch: u64, record: &KeptRecord| match &record.answer {
            KeptAnswer::Absent {
                rejected: Some((_, generation)),
                ..
            } => self.covers(epoch, *generation),
            _ => false,
        };
        let records = self.records();
        let any_seen = records.by_policy.values().any(|record| {
            self.covers(records.epoch, record.generation) || carried(records.epoch, record)
        });
        if !any_seen {
            return;
        }
        self.update(|records, _| {
            let epoch = records.epoch;
            records
                .by_policy
                .retain(|_, record| !self.covers(epoch, record.generation));
            for record in records.by_policy.values_mut() {
                if carried(epoch, record)
                    && let KeptAnswer::Absent { rejected, .. } = &mut record.answer
                {
                    *rejected = None;
                }
            }
        });
    }
}

fn kept_answers_lock_path() -> std::path::PathBuf {
    attestations_cache_dir().join("attestation-answers.lock")
}

/// The verdict on attestations from mise-versions for `full` that verify but
/// were made by `made_by`: `Continue` with the rejection to ask
/// mise-versions again. A kept set is dropped and asked for again, since one
/// wrong answer would otherwise fail the artifact for as long as it is kept,
/// with nobody asked; a fresh one is refused. Either way the rejection is
/// written to `kept` before the set is dropped, and when it cannot be, the
/// set stays and the rejection is the verdict. Paranoid mode has GitHub
/// answer instead.
fn foreign_attestations_verdict(
    full: &str,
    digest: &str,
    made_by: &str,
    fresh: bool,
    kept: &KeptRejection,
) -> std::ops::ControlFlow<MirrorVerdict, AttestationError> {
    use std::ops::ControlFlow;
    if !mirror_may_answer_none() {
        warn!(
            "mise-versions returned attestations for {full} made by {made_by}; verifying with GitHub instead"
        );
        return ControlFlow::Break(MirrorVerdict::AskGithub);
    }
    let rejection = AttestationError::Verification(if fresh {
        format!("the attestations mise-versions has for {full} were made by {made_by}")
    } else {
        format!("the attestations mise-versions had for {full} were made by {made_by}")
    });
    if !kept.keep(&rejection) {
        return ControlFlow::Break(MirrorVerdict::Done(Err(rejection)));
    }
    forget_mirrored_attestations(full, digest);
    if fresh {
        return ControlFlow::Break(MirrorVerdict::Done(Err(rejection)));
    }
    debug!(
        "GitHub attestations kept for {full} were made by {made_by}; asking mise-versions again"
    );
    ControlFlow::Continue(rejection)
}

/// What mise-versions settled about an artifact's attestations: `T` is a
/// verification's result, or a probe's.
enum MirrorVerdict<T = AttestationResult<bool>> {
    /// The answer: verified, or why not.
    Done(T),
    /// GitHub has to answer: paranoid mode confirming what mise-versions
    /// said, or a repository mise-versions doesn't know (a private one) while
    /// the user has a token to read it with.
    AskGithub,
    /// mise-versions has no attestations for an artifact whose earlier set
    /// it served was rejected ([`foreign_attestations_verdict`],
    /// [`kept_set_rejection`]). GitHub has
    /// to confirm that there are none; if GitHub cannot answer, the rejection
    /// stands ([`rejection_stands`]).
    ConfirmWithGithub(AttestationError),
    /// mise-versions failed in a way GitHub is asked to make up for (see
    /// [`crate::github::MirrorAnswer`]). GitHub answers, and when its
    /// lookup fails too, the error names both failures; whether that fails
    /// the install is `provenance_api_failures_fatal`'s to say, as for any
    /// failed lookup.
    RetryGithub(jdx_err::Report),
}

/// The verdict once mise-versions failed to answer for `full`.
fn mirror_error_verdict(full: &str, err: jdx_err::Report) -> MirrorVerdict {
    if crate::versions_host::retries_on_github(&err) {
        return MirrorVerdict::RetryGithub(err);
    }
    MirrorVerdict::Done(Err(mirror_failure(full, &err)))
}

/// GitHub's attestation `err` for `owner/repo`, after mise-versions failed
/// with `mirror_err`: a failed lookup names both failures and stays a lookup
/// failure ([`is_api_failure`]); anything else, such as an attestation that
/// doesn't verify, is GitHub's answer alone.
fn after_mirror_failure(
    err: AttestationError,
    owner: &str,
    repo: &str,
    mirror_err: Option<&jdx_err::Report>,
) -> AttestationError {
    match mirror_err {
        Some(mirror_err) if is_api_failure(&err) => {
            let failed = crate::versions_host::GithubRetryFailed::new(
                &format!("GitHub attestations of {owner}/{repo}"),
                mirror_err,
                jdx_err::Report::new(err),
            );
            AttestationError::Api(format!("{:#}", jdx_err::Report::new(failed)))
        }
        _ => err,
    }
}

/// mise-versions' answer after it was asked again because the set it served
/// before was `rejected`. Only a verification, or another rejection
/// ([`is_rejection`]), replaces that rejection. "No attestations", a failed
/// lookup (a 404 for an unknown repository, a set without its bundles, an
/// error), a set left unchecked (a trust root that could not be loaded, an
/// artifact that could not be read) and a referral to GitHub do not erase
/// it: GitHub has to confirm the digest
/// ([`MirrorVerdict::ConfirmWithGithub`]), and the rejection stands when
/// GitHub cannot answer. Otherwise a failure [`KeptRejection::record`] does
/// not keep would take the rejection's place, and the next command would
/// find nothing kept.
fn unless_rejected(
    verdict: MirrorVerdict,
    rejected: &mut Option<AttestationError>,
) -> MirrorVerdict {
    let Some(rejection) = rejected.take() else {
        return verdict;
    };
    match verdict {
        MirrorVerdict::Done(Ok(verified)) => MirrorVerdict::Done(Ok(verified)),
        MirrorVerdict::Done(Err(err)) if is_rejection(&err) => MirrorVerdict::Done(Err(err)),
        MirrorVerdict::Done(Err(_))
        | MirrorVerdict::AskGithub
        | MirrorVerdict::ConfirmWithGithub(_)
        | MirrorVerdict::RetryGithub(_) => MirrorVerdict::ConfirmWithGithub(rejection),
    }
}

/// Why a set mise-versions served earlier was rejected, from `err`, the
/// reason it did not verify: one naming another release's tag, say. The
/// refresh asked for then has to settle the digest ([`unless_rejected`]).
/// Only a rejection counts ([`is_rejection`]).
fn kept_set_rejection(err: Option<AttestationError>) -> Option<AttestationError> {
    err.filter(is_rejection)
}

/// Whether `err` says attestations were checked and refused. "No
/// attestations", a failed lookup, a trust root that could not be loaded
/// (so no signature was checked) and an artifact that could not be read
/// reject nothing.
fn is_rejection(err: &AttestationError) -> bool {
    !matches!(
        err,
        AttestationError::NoAttestations | AttestationError::TrustRoot(_) | AttestationError::Io(_)
    ) && !is_api_failure(err)
}

/// GitHub's `err` when it was asked to confirm that an artifact whose set
/// mise-versions served was `rejected` has no attestations: if GitHub could
/// not answer, the rejection stands.
fn rejection_stands(err: AttestationError, rejected: Option<AttestationError>) -> AttestationError {
    match rejected {
        Some(rejected) if is_api_failure(&err) => rejected,
        _ => err,
    }
}

/// Verify `artifact_path` against mise-versions' attestations for `owner/repo`,
/// keeping only those of `predicate_type` when it is set.
///
/// Normal usage asks api.github.com, whose rate limit is 60 requests an hour
/// without a token, only when mise-versions errors
/// ([`MirrorVerdict::RetryGithub`]). A set kept from an earlier command may
/// predate an attestation GitHub added since, so one that doesn't verify is
/// asked for again before the failure stands; mise-versions refreshes its own
/// copy within half an hour of a release. So is one that verifies but was
/// made by another repository ([`foreign_attestations_verdict`]).
async fn verify_with_mirror(
    artifact_path: &Path,
    owner: &str,
    repo: &str,
    tags: &[String],
    expected_workflow: Option<&str>,
    predicate_type: Option<&str>,
    artifact_digest: &str,
) -> MirrorVerdict {
    let full = format!("{owner}/{repo}");
    if !crate::versions_host::enabled_for_github_repo(&full) {
        // url_replacements reroutes this repository's attestations; the
        // replacement answers, not mise-versions.
        return MirrorVerdict::AskGithub;
    }
    let digest = format!("sha256:{artifact_digest}");
    // What is kept about the artifact under this policy, across commands
    // ([`KeptRejection`]).
    let kept = KeptRejection::new(
        &full,
        artifact_digest,
        tags,
        expected_workflow,
        predicate_type,
    );
    // Why the kept set was rejected, if it was: then only a fresh answer that
    // settles the digest replaces that rejection ([`unless_rejected`]).
    let mut rejected = None;
    let verdict = async {
        for fresh in [false, true] {
            let found = if fresh {
                refreshed_mirrored_attestations(&full, &digest).await
            } else {
                mirrored_attestations(&full, &digest).await
            };
            let attestations = match found {
                Ok(Some(attestations)) => attestations,
                Ok(None) => {
                    return verdict_after_attestation_404(
                        &full,
                        repo_listing(&full).await,
                        !mirror_may_answer_none(),
                        || resolve_token_for_wrapper(None).is_some(),
                    );
                }
                // Paranoid mode has GitHub confirm mise-versions anyway, so it
                // asks GitHub when mise-versions can't answer.
                Err(_) if !mirror_may_answer_none() => return MirrorVerdict::AskGithub,
                Err(err) => return mirror_error_verdict(&full, err),
            };
            trace!(
                "got {} GitHub attestations for {full}@{digest} from mise-versions",
                attestations.len()
            );
            if attestations.is_empty() {
                // Not kept on disk, so already as fresh as mise-versions has it.
                return no_attestations_verdict(&full);
            }
            // Before the predicate filter, which can't read a missing bundle and
            // would pass it off as "no attestations".
            if attestations.iter().any(|a| !a.has_inline_bundle()) {
                if !fresh {
                    continue;
                }
                if !mirror_may_answer_none() {
                    return MirrorVerdict::AskGithub;
                }
                return MirrorVerdict::Done(Err(AttestationError::Api(format!(
                    "mise-versions returned attestations for {full} without their bundles"
                ))));
            }
            let selected: Vec<_> = attestations
                .into_iter()
                .filter(|a| predicate_type.is_none_or(|p| a.matches_predicate_type(p)))
                .collect();
            if selected.is_empty() {
                if fresh {
                    return no_attestations_verdict(&full);
                }
                continue;
            }
            match classify_cached_attestation_verification(
                verify_with_tuf_mirror(mise_sigstore::verify_github_attestation_sources(
                    artifact_path,
                    &selected,
                    tags,
                    expected_workflow,
                ))
                .await,
            ) {
                // Anyone can attest any digest from their own repository;
                // GitHub's API only lists the requested repository's, but a
                // mirror could list anyone's.
                CachedAttestationVerification::Verified(sources)
                    if crate::github::attested_by_repository(owner, repo, &sources).await =>
                {
                    return MirrorVerdict::Done(Ok(true));
                }
                CachedAttestationVerification::Verified(sources) => {
                    let made_by = sources.join(", ");
                    match foreign_attestations_verdict(&full, &digest, &made_by, fresh, &kept) {
                        std::ops::ControlFlow::Break(verdict) => return verdict,
                        std::ops::ControlFlow::Continue(rejection) => rejected = Some(rejection),
                    }
                }
                CachedAttestationVerification::Retry(err) if fresh => {
                    if !mirror_may_answer_none() {
                        debug!(
                            "mise-versions GitHub attestations did not verify for {full}; \
                             paranoid mode asks GitHub"
                        );
                        return MirrorVerdict::AskGithub;
                    }
                    return MirrorVerdict::Done(Err(err.unwrap_or_else(|| {
                        AttestationError::Verification(format!(
                            "no attestation mise-versions has for {full} verified this artifact"
                        ))
                    })));
                }
                CachedAttestationVerification::Retry(err) => {
                    debug!(
                        "GitHub attestations kept for {full} did not verify; asking mise-versions again"
                    );
                    rejected = kept_set_rejection(err);
                    // On disk before the refresh drops the set, so that a
                    // command stopped in between still leaves it; when it
                    // cannot be written, the set stays and the rejection is
                    // the verdict.
                    if let Some(rejection) = rejected.take_if(|r| !kept.keep(r)) {
                        return MirrorVerdict::Done(Err(rejection));
                    }
                }
            }
        }
        unreachable!("the second pass always returns")
    }
    .await;
    if rejected.is_none() {
        // A rejection made in an earlier command, or under another policy,
        // stands until something settles the artifact ([`KeptRejection`]).
        rejected = kept.load();
    }
    let verdict = unless_rejected(verdict, &mut rejected);
    kept.record(&verdict);
    verdict
}

/// Whether mise-versions' attestations for `owner/repo` at `digest` include
/// any of `predicate_type` (any at all when `None`), with the same verdicts
/// as [`verify_with_mirror`].
async fn detect_with_mirror(
    owner: &str,
    repo: &str,
    digest: &str,
    predicate_type: Option<&str>,
) -> MirrorVerdict<Result<bool, DetectError>> {
    let full = format!("{owner}/{repo}");
    if !crate::versions_host::enabled_for_github_repo(&full) {
        // Rerouted by url_replacements, as in `verify_with_mirror`.
        return MirrorVerdict::AskGithub;
    }
    let digest = sha256_digest(digest);
    let verdict = probe_mirror(&full, &digest, predicate_type).await;
    // A set mise-versions served for this artifact was rejected, in this
    // command or an earlier one ([`KeptRejection`]): only a "yes" stands,
    // which leads to verification. Taking a "none" as final would let
    // `mise lock` write the entry without provenance.
    match KeptRejection::for_probe(&full, &digest).load() {
        Some(rejection) => probe_unless_rejected(verdict, rejection),
        None => verdict,
    }
}

/// [`unless_rejected`] for a probe: once a set mise-versions served for the
/// artifact was rejected, anything but finding attestations has GitHub
/// confirm the digest, and the rejection stands when GitHub cannot answer.
fn probe_unless_rejected(
    verdict: MirrorVerdict<Result<bool, DetectError>>,
    rejection: AttestationError,
) -> MirrorVerdict<Result<bool, DetectError>> {
    match verdict {
        MirrorVerdict::Done(Ok(true)) => MirrorVerdict::Done(Ok(true)),
        MirrorVerdict::Done(Err(DetectError::Fetch(err))) if is_rejection(&err) => {
            MirrorVerdict::Done(Err(DetectError::Fetch(err)))
        }
        _ => MirrorVerdict::ConfirmWithGithub(rejection),
    }
}

/// What mise-versions says about whether `full` has attestations at
/// `digest`, before any kept rejection is consulted.
async fn probe_mirror(
    full: &str,
    digest: &str,
    predicate_type: Option<&str>,
) -> MirrorVerdict<Result<bool, DetectError>> {
    // As in `verify_with_mirror`: a set kept from earlier may predate the
    // attestation looked for, so a miss is asked of mise-versions again.
    for fresh in [false, true] {
        let found = if fresh {
            refreshed_mirrored_attestations(full, digest).await
        } else {
            mirrored_attestations(full, digest).await
        };
        let attestations = match found {
            Ok(Some(attestations)) => attestations,
            Ok(None) => {
                return detect_verdict(verdict_after_attestation_404(
                    full,
                    repo_listing(full).await,
                    !mirror_may_answer_none(),
                    || resolve_token_for_wrapper(None).is_some(),
                ));
            }
            Err(_) if !mirror_may_answer_none() => return MirrorVerdict::AskGithub,
            Err(err) => return detect_verdict(mirror_error_verdict(full, err)),
        };
        trace!(
            "got {} GitHub attestation probes for {full}@{digest} from mise-versions",
            attestations.len()
        );
        // Only a predicate filter reads the bundles; whether any attestation
        // exists doesn't depend on them.
        if predicate_type.is_some() && attestations.iter().any(|a| !a.has_inline_bundle()) {
            if !fresh {
                continue;
            }
            if !mirror_may_answer_none() {
                return MirrorVerdict::AskGithub;
            }
            return MirrorVerdict::Done(Err(DetectError::Fetch(AttestationError::Api(format!(
                "mise-versions returned attestations for {full} without their bundles"
            )))));
        }
        let found = attestations
            .iter()
            .any(|a| predicate_type.is_none_or(|p| a.matches_predicate_type(p)));
        // An empty set is never kept on disk, so it is already fresh.
        if found || attestations.is_empty() || fresh {
            if !found && !mirror_may_answer_none() {
                debug!(
                    "mise-versions has no attestations for {full}@{digest}; paranoid mode asks GitHub"
                );
                return MirrorVerdict::AskGithub;
            }
            return MirrorVerdict::Done(Ok(found));
        }
    }
    unreachable!("the second pass always returns")
}

fn no_attestations_verdict(full: &str) -> MirrorVerdict {
    if mirror_may_answer_none() {
        MirrorVerdict::Done(Err(AttestationError::NoAttestations))
    } else {
        debug!("mise-versions has no GitHub attestations for {full}; paranoid mode asks GitHub");
        MirrorVerdict::AskGithub
    }
}

/// What mise-versions' release listing says about a repository whose
/// attestations it answered 404 for.
enum RepoListing {
    /// It lists the repository: a public one with no attestations for that
    /// digest.
    Listed,
    /// A 404 here too: the repository is private or gone.
    Unknown,
    /// The listing failed, so mise can't tell which.
    Failed(jdx_err::Report),
}

async fn repo_listing(full: &str) -> RepoListing {
    match crate::versions_host::github_releases(full, 1).await {
        Ok(Some(_)) => RepoListing::Listed,
        Ok(None) => RepoListing::Unknown,
        Err(err) => RepoListing::Failed(err),
    }
}

/// The verdict after mise-versions answered 404 for `full`'s attestations.
/// A failed listing is a failed lookup, not "no attestations": that would
/// let the install go on unchecked. It is retried on GitHub when
/// mise-versions errored ([`mirror_error_verdict`]), and
/// `provenance_api_failures_fatal` decides what a failed lookup does.
/// Paranoid mode asks GitHub instead.
fn verdict_after_attestation_404(
    full: &str,
    listing: RepoListing,
    paranoid: bool,
    has_token: impl FnOnce() -> bool,
) -> MirrorVerdict {
    match listing {
        RepoListing::Listed if paranoid => MirrorVerdict::AskGithub,
        RepoListing::Listed => MirrorVerdict::Done(Err(AttestationError::NoAttestations)),
        // Only here is a token needed, so only here is it resolved: that
        // may run the user's credential helper.
        // Paranoid mode has GitHub confirm what mise-versions can't settle.
        RepoListing::Unknown if paranoid => MirrorVerdict::AskGithub,
        RepoListing::Unknown => unknown_repo_verdict(full, has_token()),
        RepoListing::Failed(_) if paranoid => MirrorVerdict::AskGithub,
        RepoListing::Failed(err) => mirror_error_verdict(full, err),
    }
}

/// A verification's verdict for a probe: no attestations is `Ok(false)` and
/// any other failure a fetch error.
fn detect_verdict(verdict: MirrorVerdict) -> MirrorVerdict<Result<bool, DetectError>> {
    match verdict {
        MirrorVerdict::AskGithub => MirrorVerdict::AskGithub,
        MirrorVerdict::ConfirmWithGithub(err) => MirrorVerdict::ConfirmWithGithub(err),
        MirrorVerdict::RetryGithub(err) => MirrorVerdict::RetryGithub(err),
        MirrorVerdict::Done(Err(AttestationError::NoAttestations)) => {
            MirrorVerdict::Done(Ok(false))
        }
        MirrorVerdict::Done(Err(err)) => MirrorVerdict::Done(Err(DetectError::Fetch(err))),
        MirrorVerdict::Done(Ok(found)) => MirrorVerdict::Done(Ok(found)),
    }
}

/// mise-versions doesn't serve `full`, which is private or gone. Only the
/// user's token can read a private repository's attestations; the
/// attestation client sends a token, not netrc credentials.
fn unknown_repo_verdict(full: &str, has_token: bool) -> MirrorVerdict {
    if has_token {
        debug!("mise-versions does not know {full}; asking GitHub, which may hold it privately");
        return MirrorVerdict::AskGithub;
    }
    MirrorVerdict::Done(Err(AttestationError::Api(format!(
        "GitHub repository {full} not found (404 from mise-versions.jdx.dev, which mise asks \
         before api.github.com). If the repository is private, set GITHUB_TOKEN; to ask \
         GitHub directly, set use_versions_host = false."
    ))))
}

fn mirror_failure(full: &str, err: &jdx_err::Report) -> AttestationError {
    AttestationError::Api(format!(
        "{} {err:#}",
        crate::github::versions_host_failure(&format!("GitHub attestations of {full}"))
    ))
}

fn mirror_may_answer_none() -> bool {
    !mise_settings::Settings::get().paranoid.provenance()
}

fn use_versions_host_for_attestations(api_url: Option<&str>, use_versions_host: bool) -> bool {
    if !use_versions_host || !crate::versions_host::enabled_for_github_metadata() {
        return false;
    }

    api_url
        .unwrap_or(crate::github::API_URL)
        .trim_end_matches('/')
        == crate::github::API_URL
}

/// Verify SLSA provenance for an already-downloaded artifact. Passthrough — no token needed.
pub async fn verify_slsa_provenance(
    artifact_path: &Path,
    provenance_path: &Path,
    min_level: u8,
    signer: SlsaSignerIdentity<'_>,
) -> AttestationResult<bool> {
    let verify = async {
        let result = verify_with_tuf_mirror(mise_sigstore::verify_slsa_provenance(
            artifact_path,
            provenance_path,
            min_level,
            signer,
        ))
        .await;
        match renamed_slsa_source(&result, provenance_path, signer, None).await {
            Some(renamed) => {
                verify_with_tuf_mirror(mise_sigstore::verify_slsa_provenance(
                    artifact_path,
                    provenance_path,
                    min_level,
                    SlsaSignerIdentity {
                        source_repository: Some(&renamed),
                        ..signer
                    },
                ))
                .await
            }
            None => result,
        }
    };
    if !mise_settings::Settings::get().generate_lockfiles() {
        return verify.await;
    }
    let artifact_digest = mise_sigstore::calculate_file_digest(artifact_path).await?;
    let provenance_digest = mise_sigstore::calculate_file_digest(provenance_path).await?;
    let key = format!(
        "slsa:{artifact_digest}:{provenance_digest}:{min_level}:{}:{}:{:?}:{:?}",
        signer.identity, signer.issuer, signer.source_repository, signer.source_tag
    );
    shared_verification(key, verify).await
}

pub async fn verify_slsa_provenance_artifacts(
    provenance_path: &Path,
    artifacts: &[SlsaArtifact],
    min_level: u8,
    signer: SlsaSignerIdentity<'_>,
) -> AttestationResult<bool> {
    verify_slsa_provenance_artifacts_with(provenance_path, artifacts, min_level, signer, None).await
}

/// Stands in for GitHub's answer to "are these one repository?" in tests.
type ConfirmRename<'a> = Option<&'a (dyn Fn(&str, &str, &str) -> bool + Sync)>;

async fn verify_slsa_provenance_artifacts_with(
    provenance_path: &Path,
    artifacts: &[SlsaArtifact],
    min_level: u8,
    signer: SlsaSignerIdentity<'_>,
    confirm: ConfirmRename<'_>,
) -> AttestationResult<bool> {
    let result = verify_with_tuf_mirror(mise_sigstore::verify_slsa_provenance_artifacts(
        provenance_path,
        artifacts,
        min_level,
        signer,
    ))
    .await;
    match renamed_slsa_source(&result, provenance_path, signer, confirm).await {
        Some(renamed) => {
            verify_with_tuf_mirror(mise_sigstore::verify_slsa_provenance_artifacts(
                provenance_path,
                artifacts,
                min_level,
                SlsaSignerIdentity {
                    source_repository: Some(&renamed),
                    ..signer
                },
            ))
            .await
        }
        None => result,
    }
}

/// When `result` failed because the provenance was built in a repository
/// `signer` doesn't accept, the name `signer.source_repository` had when it
/// was built, if GitHub confirms that both names are one repository (renamed
/// or transferred since). Provenance names the repository as it was when it
/// was signed. The caller verifies again in full with that name.
///
/// Only api.github.com itself can confirm a rename:
/// [`crate::github::canonical_repo`] refuses when `url_replacements`
/// reroutes it, since that host may have served the provenance.
async fn renamed_slsa_source(
    result: &AttestationResult<bool>,
    provenance_path: &Path,
    signer: SlsaSignerIdentity<'_>,
    confirm: ConfirmRename<'_>,
) -> Option<String> {
    if result.is_ok() {
        return None;
    }
    let (owner, repo) = signer
        .source_repository
        .and_then(mise_sigstore::normalize_github_repository)?
        .split_once('/')?;
    let unaccepted =
        mise_sigstore::slsa_provenance_unaccepted_source_repositories(provenance_path, signer)
            .await
            .ok()?;
    // A handful at most; each one costs GitHub API requests.
    for other in unaccepted.into_iter().take(3) {
        let confirmed = match confirm {
            Some(confirm) => confirm(owner, repo, &other),
            None => {
                crate::github::attested_by_repository(owner, repo, std::slice::from_ref(&other))
                    .await
            }
        };
        if confirmed {
            debug!("SLSA provenance for {owner}/{repo} was built in {other}, its former name");
            return Some(other);
        }
    }
    None
}

pub fn is_slsa_subject_mismatch(error: &AttestationError) -> bool {
    mise_sigstore::is_slsa_subject_mismatch(error)
}

pub fn is_api_failure(error: &AttestationError) -> bool {
    matches!(error, AttestationError::Api(_) | AttestationError::Http(_))
}

/// Verify a keyless Cosign signature or bundle against the expected signer
/// identity. Passthrough — no token needed.
pub async fn verify_cosign_signature(
    artifact_path: &Path,
    sig_or_bundle_path: &Path,
    identity: &CosignIdentity,
) -> AttestationResult<bool> {
    if !mise_settings::Settings::get().generate_lockfiles() {
        return verify_with_tuf_mirror(mise_sigstore::verify_cosign_signature(
            artifact_path,
            sig_or_bundle_path,
            identity,
        ))
        .await;
    }
    let artifact_digest = mise_sigstore::calculate_file_digest(artifact_path).await?;
    let signature_digest = mise_sigstore::calculate_file_digest(sig_or_bundle_path).await?;
    // The identity is part of the key: a result shared across callers must
    // not let a verification with weaker constraints satisfy a stricter one.
    let key = format!("cosign:{artifact_digest}:{signature_digest}:{identity:?}");
    shared_verification(
        key,
        verify_with_tuf_mirror(mise_sigstore::verify_cosign_signature(
            artifact_path,
            sig_or_bundle_path,
            identity,
        )),
    )
    .await
}

/// Verify a Cosign signature against a public key. Passthrough — no token needed.
pub async fn verify_cosign_signature_with_key(
    artifact_path: &Path,
    sig_or_bundle_path: &Path,
    public_key_path: &Path,
) -> AttestationResult<bool> {
    verify_with_tuf_mirror(mise_sigstore::verify_cosign_signature_with_key(
        artifact_path,
        sig_or_bundle_path,
        public_key_path,
    ))
    .await
}

/// Verify attestations against a sha512 digest and return the `owner/repo`
/// each verified one was built from. Passthrough — no token needed, but the TUF
/// root follows `url_replacements` like every other check here.
pub async fn verify_github_attestation_sources_for_sha512(
    sha512: &[u8],
    attestations: &[Attestation],
    signer_workflow: Option<&str>,
) -> AttestationResult<Vec<String>> {
    verify_with_tuf_mirror(mise_sigstore::verify_github_attestation_sources_for_sha512(
        sha512,
        attestations,
        signer_workflow,
    ))
    .await
}

/// [`verify_github_attestation_sources_for_sha512`] for GitHub Actions or
/// gitlab.com CI provenance; each source is `github.com/owner/repo` or
/// `gitlab.com/group/project`.
pub async fn verify_forge_attestation_sources_for_sha512(
    sha512: &[u8],
    attestations: &[Attestation],
) -> AttestationResult<Vec<String>> {
    verify_with_tuf_mirror(mise_sigstore::verify_forge_attestation_sources_for_sha512(
        sha512,
        attestations,
    ))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// The cache dir [`attestations_cache_dir`] answers with in this
        /// test, set by [`temp_cache`].
        pub(super) static TEST_CACHE_DIR: std::cell::RefCell<Option<std::path::PathBuf>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Kept attestations and rejections go to a temporary dir until this is
    /// dropped, instead of the cache dir of whoever runs the tests.
    struct TempCache {
        _dir: tempfile::TempDir,
    }

    impl Drop for TempCache {
        fn drop(&mut self) {
            TEST_CACHE_DIR.set(None);
        }
    }

    fn temp_cache() -> TempCache {
        let dir = tempfile::tempdir().unwrap();
        TEST_CACHE_DIR.set(Some(dir.path().to_path_buf()));
        TempCache { _dir: dir }
    }

    fn listed() -> RepoListing {
        RepoListing::Listed
    }
    fn unknown() -> RepoListing {
        RepoListing::Unknown
    }
    /// A listing that failed with `status` (`None`: no connection).
    fn failed_with(status: Option<u16>) -> RepoListing {
        RepoListing::Failed(
            crate::versions_host::VersionsHostUnavailable {
                status,
                message: format!("HTTP {status:?}"),
                html_body: false,
            }
            .into(),
        )
    }
    fn failed() -> RepoListing {
        failed_with(Some(503))
    }

    #[test]
    fn test_attestation_404_verdict_by_listing() {
        let verdict = |listing, paranoid, has_token| {
            verdict_after_attestation_404("o/r", listing, paranoid, || has_token)
        };
        // Listed: a public repository without attestations for the digest.
        assert!(matches!(
            verdict(listed(), false, false),
            MirrorVerdict::Done(Err(AttestationError::NoAttestations))
        ));
        // Unknown: private or gone; GitHub only with a token.
        assert!(matches!(
            verdict(unknown(), false, false),
            MirrorVerdict::Done(Err(AttestationError::Api(_)))
        ));
        assert!(matches!(
            verdict(unknown(), false, true),
            MirrorVerdict::AskGithub
        ));
        // Failed listing: never "no attestations". mise-versions erroring
        // (no connection, 429, 5xx) retries the lookup on GitHub, token or
        // not; a 403 (the mirror disabled) is a failed lookup.
        for listing in [failed(), failed_with(None), failed_with(Some(429))] {
            assert!(matches!(
                verdict(listing, false, false),
                MirrorVerdict::RetryGithub(_)
            ));
        }
        assert!(matches!(
            verdict(failed(), false, true),
            MirrorVerdict::RetryGithub(_)
        ));
        assert!(matches!(
            verdict(failed_with(Some(403)), false, false),
            MirrorVerdict::Done(Err(AttestationError::Api(_)))
        ));
        // Paranoid mode asks GitHub whenever mise-versions can't settle it.
        assert!(matches!(
            verdict(listed(), true, false),
            MirrorVerdict::AskGithub
        ));
        // An unlisted repository without a token: paranoid mode still asks GitHub.
        assert!(matches!(
            verdict(unknown(), true, false),
            MirrorVerdict::AskGithub
        ));
        assert!(matches!(
            verdict(failed(), true, false),
            MirrorVerdict::AskGithub
        ));
    }

    #[test]
    fn test_attestation_404_resolves_a_token_only_for_an_unknown_repo() {
        // Resolving a token may run a credential helper; a listed repository
        // or a failed listing never needs one.
        for listing in [listed(), failed()] {
            let _ = verdict_after_attestation_404("o/r", listing, false, || {
                panic!("token resolved for a repository mise-versions can answer for")
            });
        }
    }

    #[test]
    fn test_attestation_404_probe_by_listing() {
        let probe = |listing, paranoid, has_token| {
            detect_verdict(verdict_after_attestation_404(
                "o/r",
                listing,
                paranoid,
                || has_token,
            ))
        };
        assert!(matches!(
            probe(listed(), false, false),
            MirrorVerdict::Done(Ok(false))
        ));
        assert!(matches!(
            probe(unknown(), false, false),
            MirrorVerdict::Done(Err(DetectError::Fetch(AttestationError::Api(_))))
        ));
        assert!(matches!(
            probe(unknown(), false, true),
            MirrorVerdict::AskGithub
        ));
        assert!(matches!(
            probe(failed(), false, false),
            MirrorVerdict::RetryGithub(_)
        ));
        assert!(matches!(
            probe(failed_with(Some(403)), false, false),
            MirrorVerdict::Done(Err(DetectError::Fetch(AttestationError::Api(_))))
        ));
        assert!(matches!(
            probe(listed(), true, false),
            MirrorVerdict::AskGithub
        ));
        assert!(matches!(
            probe(failed(), true, false),
            MirrorVerdict::AskGithub
        ));
    }

    #[test]
    fn test_github_failure_after_mirror_failure_names_both() {
        let mirror_err: jdx_err::Report = crate::versions_host::VersionsHostUnavailable {
            status: Some(503),
            message: "HTTP status server error (503 Service Unavailable)".to_string(),
            html_body: false,
        }
        .into();
        let err = after_mirror_failure(
            AttestationError::Api("HTTP 403 rate limit exceeded".to_string()),
            "o",
            "r",
            Some(&mirror_err),
        );
        // Still a failed lookup, for provenance_api_failures_fatal.
        assert!(is_api_failure(&err));
        let message = err.to_string();
        assert!(message.contains("mise-versions.jdx.dev"), "{message}");
        assert!(message.contains("503 Service Unavailable"), "{message}");
        assert!(message.contains("api.github.com"), "{message}");
        assert!(message.contains("rate limit exceeded"), "{message}");
        // GitHub's own answer stands alone.
        assert!(matches!(
            after_mirror_failure(
                AttestationError::NoAttestations,
                "o",
                "r",
                Some(&mirror_err)
            ),
            AttestationError::NoAttestations
        ));
        assert!(matches!(
            after_mirror_failure(AttestationError::Api("x".into()), "o", "r", None),
            AttestationError::Api(m) if m == "x"
        ));
    }
    use crate::env as mise_env;
    use confique::Layer;

    const TOKEN_ENV_VARS: &[&str] = &[
        "MISE_GITHUB_TOKEN",
        "GITHUB_API_TOKEN",
        "GITHUB_TOKEN",
        "MISE_GITHUB_ENTERPRISE_TOKEN",
    ];

    struct SettingsGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl SettingsGuard {
        fn new(replacements: Option<indexmap::IndexMap<String, String>>) -> Self {
            Self::with_versions_host(replacements, None)
        }

        fn with_versions_host(
            replacements: Option<indexmap::IndexMap<String, String>>,
            use_versions_host: Option<bool>,
        ) -> Self {
            let lock = crate::testing::lock_ignoring_poison(&crate::testing::SETTINGS_LOCK);
            let mut settings = mise_settings::SettingsPartial::empty();
            settings.url_replacements = replacements;
            settings.use_versions_host = use_versions_host;
            // Paranoid provenance has GitHub confirm mise-versions, which
            // these tests do not expect unless they turn it on themselves.
            settings.paranoid = Some(mise_settings::Paranoid::none());
            crate::testing::reset_settings(Some(settings));
            Self { _lock: lock }
        }
    }

    impl Drop for SettingsGuard {
        fn drop(&mut self) {
            crate::testing::reset_settings(None);
        }
    }

    /// RAII guard: snapshots the tracked token env vars on construction, clears them for the
    /// test body, and restores the original values on drop — including when a test panics.
    struct TokenEnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl TokenEnvGuard {
        fn new() -> Self {
            let saved: Vec<_> = TOKEN_ENV_VARS
                .iter()
                .map(|name| (*name, std::env::var(name).ok()))
                .collect();
            for name in TOKEN_ENV_VARS {
                mise_env::remove_var(name);
            }
            Self { saved }
        }
    }

    impl Drop for TokenEnvGuard {
        fn drop(&mut self) {
            for (name, value) in std::mem::take(&mut self.saved) {
                match value {
                    Some(v) => mise_env::set_var(name, v),
                    None => mise_env::remove_var(name),
                }
            }
        }
    }

    #[test]
    fn test_resolve_token_wrapper_uses_env_var_with_default_url() {
        let _lock = crate::testing::lock_ignoring_poison(&crate::github::TEST_ENV_LOCK);
        let _env = TokenEnvGuard::new();
        mise_env::set_var("GITHUB_TOKEN", "ghp_wrapper_default");

        let resolved = resolve_token_for_wrapper(None);
        assert_eq!(
            resolved.as_deref(),
            Some("ghp_wrapper_default"),
            "env var should flow through the wrapper with the default API URL"
        );
    }

    #[test]
    fn test_resolve_token_wrapper_uses_env_var_with_explicit_api_url() {
        let _lock = crate::testing::lock_ignoring_poison(&crate::github::TEST_ENV_LOCK);
        let _env = TokenEnvGuard::new();
        mise_env::set_var("MISE_GITHUB_TOKEN", "ghp_explicit_api");

        let resolved = resolve_token_for_wrapper(Some(crate::github::API_URL));
        assert_eq!(
            resolved.as_deref(),
            Some("ghp_explicit_api"),
            "explicit api.github.com URL should resolve identically to the default"
        );
    }

    #[test]
    fn test_resolve_token_wrapper_respects_enterprise_api_url() {
        let _lock = crate::testing::lock_ignoring_poison(&crate::github::TEST_ENV_LOCK);
        let _env = TokenEnvGuard::new();
        mise_env::set_var("GITHUB_TOKEN", "ghp_public_only");
        mise_env::set_var("MISE_GITHUB_ENTERPRISE_TOKEN", "ghp_enterprise_only");

        // An enterprise API URL must parse and route to the enterprise token, proving the
        // wrapper passes a full URL (not a bare hostname) to `resolve_token_for_api_url`.
        let resolved =
            resolve_token_for_wrapper(Some("https://github.enterprise.example.com/api/v3"));
        assert_eq!(
            resolved.as_deref(),
            Some("ghp_enterprise_only"),
            "enterprise api_url should resolve the enterprise token, not the public one"
        );

        // And the default (None) must still pick the public token.
        let resolved_default = resolve_token_for_wrapper(None);
        assert_eq!(
            resolved_default.as_deref(),
            Some("ghp_public_only"),
            "default api_url should still resolve the public token"
        );
    }

    /// Guard that seeds the `github_tokens.toml` test override and clears it on drop.
    struct TokensFileOverrideGuard;

    impl TokensFileOverrideGuard {
        fn set(host: &str, token: &str) -> Self {
            let mut map = std::collections::HashMap::new();
            map.insert(host.to_string(), token.to_string());
            *crate::github::test_support::TOKENS_FILE_OVERRIDE
                .write()
                .unwrap() = Some(map);
            Self
        }
    }

    impl Drop for TokensFileOverrideGuard {
        fn drop(&mut self) {
            *crate::github::test_support::TOKENS_FILE_OVERRIDE
                .write()
                .unwrap() = None;
        }
    }

    #[test]
    fn test_resolve_token_wrapper_uses_github_tokens_toml_source() {
        // Proves the wrapper delegates all the way through `resolve_token` to the
        // non-env-var sources — here, the `github_tokens.toml` path (source #4). Without
        // this, a future regression could short-circuit on env vars and silently pass all
        // prior tests.
        let _lock = crate::testing::lock_ignoring_poison(&crate::github::TEST_ENV_LOCK);
        let _env = TokenEnvGuard::new();
        let _tokens_file = TokensFileOverrideGuard::set("github.com", "ghp_from_tokens_file");

        let resolved = resolve_token_for_wrapper(None);
        assert_eq!(
            resolved.as_deref(),
            Some("ghp_from_tokens_file"),
            "wrapper should resolve tokens from github_tokens.toml when env vars are empty"
        );
    }

    #[test]
    fn test_is_api_failure_excludes_malformed_payloads() {
        assert!(is_api_failure(&AttestationError::Api(
            "rate limited".into()
        )));
        assert!(!is_api_failure(&AttestationError::Json(
            serde_json::from_str::<serde_json::Value>("{").unwrap_err()
        )));
    }

    #[tokio::test]
    async fn test_mirrored_attestations_survive_the_disk_cache() {
        // The bundle is arbitrary JSON; it has to come back out of the
        // msgpack cache file as the same value for verification to use it.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("attestations.msgpack.z");
        let bundle = serde_json::json!({
            "mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json",
            "verificationMaterial": {"tlogEntries": [{"logIndex": "1", "integratedTime": 2}]},
            "dsseEnvelope": {"payload": "e30=", "signatures": [{"sig": "AA=="}]},
        });
        let attestation: mise_sigstore::Attestation =
            serde_json::from_value(serde_json::json!({"bundle": bundle, "bundle_url": null}))
                .unwrap();
        let write = crate::cache::CacheManagerBuilder::new(&path)
            .with_fresh_duration(Some(MIRRORED_ATTESTATIONS_TTL))
            .build::<MirroredAttestations>();
        write.write(&Some(vec![attestation])).unwrap();

        let read = crate::cache::CacheManagerBuilder::new(&path)
            .with_fresh_duration(Some(MIRRORED_ATTESTATIONS_TTL))
            .build::<MirroredAttestations>();
        let cached = read
            .get_or_try_init_async_if(
                async || -> jdx_err::Result<MirroredAttestations> {
                    panic!("a fresh cached set must not be fetched again")
                },
                |a| a.as_ref().is_some_and(|a| !a.is_empty()),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cached.len(), 1);
        assert!(cached[0].has_inline_bundle());
        assert_eq!(
            serde_json::to_value(&cached[0]).unwrap()["bundle"],
            bundle,
            "the bundle changed on its way through the cache"
        );
    }

    #[test]
    fn test_cached_attestation_verification_accepts_only_success() {
        assert!(matches!(
            classify_cached_attestation_verification(Ok(vec!["jdx/mise".to_string()])),
            CachedAttestationVerification::Verified(sources) if sources == ["jdx/mise"]
        ));
        assert!(matches!(
            classify_cached_attestation_verification(Ok(vec![])),
            CachedAttestationVerification::Retry(None)
        ));

        let outcome = classify_cached_attestation_verification(Err(
            AttestationError::WorkflowMismatch("stale cached signer".to_string()),
        ));
        assert!(matches!(
            outcome,
            CachedAttestationVerification::Retry(Some(AttestationError::WorkflowMismatch(_)))
        ));
    }

    /// slsa-github-generator provenance for sops v3.9.0, built in
    /// getsops/sops, which was mozilla/sops until its transfer.
    fn sops_provenance() -> &'static Path {
        Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../mise-sigstore/tests/fixtures/sops_v3_9_0.intoto.jsonl"
        ))
    }

    fn sops_artifact() -> SlsaArtifact {
        SlsaArtifact {
            name: "sops-v3.9.0.linux.amd64".to_string(),
            sha256: "0d65660fbe785647ff4f1764d7f69edf598f79d6d79ebbef4a501909b6ff6b82".to_string(),
        }
    }

    /// The generator's identity, expecting sops under its former name.
    const SOPS_SIGNER_BEFORE_TRANSFER: SlsaSignerIdentity<'static> = SlsaSignerIdentity {
        identity: "https://github.com/slsa-framework/slsa-github-generator/.github/workflows/generator_generic_slsa3.yml@refs/tags/v2.0.0",
        issuer: "https://token.actions.githubusercontent.com",
        source_repository: Some("mozilla/sops"),
        source_tag: None,
    };

    /// Verifies the sops provenance against `SOPS_SIGNER_BEFORE_TRANSFER`,
    /// with `confirm` standing in for api.github.com's answer to whether two
    /// names are one repository. Each verification is a full Sigstore check,
    /// so each test runs only one to stay within the per-test time limit.
    fn verify_sops_rename(
        confirm: &(dyn Fn(&str, &str, &str) -> bool + Sync),
    ) -> AttestationResult<bool> {
        let _settings = SettingsGuard::new(None);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(verify_slsa_provenance_artifacts_with(
                sops_provenance(),
                &[sops_artifact()],
                1,
                SOPS_SIGNER_BEFORE_TRANSFER,
                Some(confirm),
            ))
    }

    #[test]
    fn test_slsa_refuses_a_rename_github_does_not_confirm() {
        // Without GitHub's word, provenance built in getsops/sops is not
        // mozilla/sops's.
        let err = verify_sops_rename(&|_, _, _| false).unwrap_err();
        assert!(err.to_string().contains("built in getsops/sops"), "{err}");
    }

    #[test]
    fn test_slsa_accepts_a_rename_github_confirms() {
        // api.github.com says getsops/sops is mozilla/sops, transferred.
        let confirmed = verify_sops_rename(&|owner, repo, other| {
            (owner, repo, other) == ("mozilla", "sops", "getsops/sops")
        });
        assert!(confirmed.unwrap());
    }

    fn verify_sops_v3_9_0_as(tag: &str) -> AttestationResult<bool> {
        let _settings = SettingsGuard::new(None);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(verify_slsa_provenance_artifacts(
                sops_provenance(),
                &[sops_artifact()],
                1,
                SlsaSignerIdentity {
                    source_repository: Some("getsops/sops"),
                    source_tag: Some(tag),
                    ..SOPS_SIGNER_BEFORE_TRANSFER
                },
            ))
    }

    #[test]
    fn test_slsa_rejects_provenance_of_another_release() {
        // A host serving sops v3.9.0's genuine artifact and provenance as
        // v3.10.0: the generator signs every release with one identity.
        let err = verify_sops_v3_9_0_as("v3.10.0").unwrap_err();
        assert!(
            err.to_string()
                .contains("built from refs/tags/v3.9.0, expected refs/tags/v3.10.0"),
            "{err}"
        );
    }

    #[test]
    fn test_slsa_accepts_provenance_of_its_release() {
        assert!(verify_sops_v3_9_0_as("v3.9.0").unwrap());
    }

    #[test]
    fn test_slsa_rename_cannot_be_confirmed_by_a_mirror() {
        // A host standing in for api.github.com claims both names are one
        // repository. It must not get to vouch for the provenance it may
        // have served.
        let mut mirror = mockito::Server::new();
        let lookups = ["mozilla/sops", "getsops/sops"].map(|repo| {
            mirror
                .mock("GET", format!("/repos/{repo}").as_str())
                .with_header("content-type", "application/json")
                .with_body(r#"{"id": 1, "full_name": "getsops/sops"}"#)
                .expect(0)
                .create()
        });
        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            "https://api.github.com".to_string() => mirror.url(),
        }));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let err = runtime
            .block_on(verify_slsa_provenance_artifacts(
                sops_provenance(),
                &[sops_artifact()],
                1,
                SOPS_SIGNER_BEFORE_TRANSFER,
            ))
            .unwrap_err();
        assert!(err.to_string().contains("built in getsops/sops"), "{err}");
        for lookup in lookups {
            lookup.assert();
        }
    }

    #[test]
    fn test_rerouted_api_cannot_confirm_a_rename() {
        // The host that stands in for api.github.com also picked the
        // attestations, so it must not get to say that the repository that
        // made them is the requested one under an older name.
        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            "https://api.github.com".to_string() => "https://github-proxy.invalid".to_string(),
        }));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let err = runtime
            .block_on(crate::github::canonical_repo("erlang/rebar3"))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("only GitHub can confirm a repository rename"),
            "{err}"
        );

        let result = runtime.block_on(accept_renamed_repository(
            "erlang",
            "rebar3",
            None,
            Err(AttestationError::RepositoryMismatch {
                expected: "erlang/rebar3".to_string(),
                found: vec!["jdx/mise".to_string()],
            }),
        ));
        assert!(
            matches!(result, Err(AttestationError::RepositoryMismatch { .. })),
            "{result:?}"
        );
    }

    fn original_host_token() -> Option<String> {
        Some("ghp_original_host".to_string())
    }

    #[test]
    fn test_routed_api_url_applies_simple_url_replacement() {
        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            "https://api.github.com".to_string() => "https://github-proxy.example.com".to_string(),
        }));

        let (routed, token) =
            routed_api_url(crate::github::API_URL, original_host_token()).unwrap();

        assert_eq!(routed, "https://github-proxy.example.com/");
        // The token was resolved for api.github.com; the proxy does not get it.
        assert_eq!(token, None);
    }

    #[test]
    fn test_routed_api_url_applies_regex_url_replacement() {
        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            "regex:^https://api\\.github\\.com".to_string() => "https://github-proxy.example.com/api".to_string(),
        }));

        let (routed, token) =
            routed_api_url(crate::github::API_URL, original_host_token()).unwrap();

        assert_eq!(routed, "https://github-proxy.example.com/api/");
        assert_eq!(token, None);
    }

    #[test]
    fn test_routed_api_url_keeps_original_url_without_replacement() {
        let _settings = SettingsGuard::new(None);

        let (routed, token) =
            routed_api_url(crate::github::API_URL, original_host_token()).unwrap();

        assert_eq!(routed, crate::github::API_URL);
        assert_eq!(token, original_host_token());
    }

    #[test]
    fn test_routed_api_url_keeps_token_on_same_host_replacement() {
        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            "https://api.github.com".to_string() => "https://api.github.com/proxy".to_string(),
        }));

        let (routed, token) =
            routed_api_url(crate::github::API_URL, original_host_token()).unwrap();

        assert_eq!(routed, "https://api.github.com/proxy/");
        assert_eq!(token, original_host_token());
    }

    #[test]
    fn test_routed_api_url_drops_inherited_userinfo_on_cross_host_replacement() {
        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            "regex:^https://(.*)ghe\\.example\\.com".to_string()
                => "https://${1}github-proxy.example.com".to_string(),
        }));

        let (routed, token) = routed_api_url(
            "https://user:password@ghe.example.com/api/v3",
            original_host_token(),
        )
        .unwrap();

        assert_eq!(routed, "https://github-proxy.example.com/api/v3");
        assert_eq!(token, None);
    }

    #[test]
    fn test_routed_api_url_rejects_credential_downgrade() {
        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            "https://api.github.com".to_string() => "http://api.github.com".to_string(),
        }));

        let err = routed_api_url(crate::github::API_URL, original_host_token()).unwrap_err();

        assert!(err.to_string().contains("refusing to send credentials"));
        assert!(!is_api_failure(&err));
    }

    #[test]
    fn test_routed_api_url_drops_token_on_another_port_of_the_host() {
        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            "https://api.github.com".to_string() => "https://api.github.com:8443".to_string(),
        }));

        let (routed, token) =
            routed_api_url(crate::github::API_URL, original_host_token()).unwrap();

        assert_eq!(routed, "https://api.github.com:8443/");
        assert_eq!(token, None);
    }

    #[test]
    fn test_routed_api_url_drops_token_on_cross_host_downgrade() {
        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            "https://api.github.com".to_string() => "http://github-proxy.example.com".to_string(),
        }));

        let (routed, token) =
            routed_api_url(crate::github::API_URL, original_host_token()).unwrap();

        assert_eq!(routed, "http://github-proxy.example.com/");
        assert_eq!(token, None);
    }

    #[test]
    fn test_routed_api_url_rejects_userinfo_downgrade_without_token() {
        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            "https://api.github.com".to_string()
                => "http://user:password@github-proxy.example.com".to_string(),
        }));

        let err = routed_api_url(crate::github::API_URL, None).unwrap_err();

        assert!(err.to_string().contains("refusing to send credentials"));
        assert!(!err.to_string().contains("password"));
        assert!(!is_api_failure(&err));
    }

    #[test]
    fn test_routed_tuf_url_applies_url_replacement() {
        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            "https://tuf-repo-cdn.sigstore.dev".to_string()
                => "https://tuf-mirror.example.com".to_string(),
        }));

        let expected = reqwest::header::HeaderValue::from_static("Basic dGVzdDp0ZXN0");
        let routed = routed_tuf_mirror(|url, original| {
            assert_eq!(original.host_str(), Some("tuf-repo-cdn.sigstore.dev"));
            assert_eq!(url.host_str(), Some("tuf-mirror.example.com"));
            Some(expected.clone())
        });

        assert_eq!(
            routed,
            Some((
                "https://tuf-mirror.example.com/".to_string(),
                Some(expected)
            ))
        );
    }

    #[test]
    fn test_routed_tuf_url_none_without_replacement() {
        let _settings = SettingsGuard::new(None);

        assert_eq!(
            routed_tuf_mirror(|_, _| panic!("must not look up credentials")),
            None
        );
    }

    #[test]
    fn test_routed_tuf_url_ignores_userinfo_downgrade() {
        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            "https://tuf-repo-cdn.sigstore.dev".to_string()
                => "http://user:password@tuf-mirror.example.com".to_string(),
        }));

        assert_eq!(
            routed_tuf_mirror(|_, _| panic!("must not look up credentials")),
            None
        );
    }

    #[test]
    fn test_routed_tuf_url_does_not_add_netrc_for_http_or_explicit_credentials() {
        for replacement in [
            "http://tuf-mirror.example.com/",
            "https://explicit:password@tuf-mirror.example.com/",
        ] {
            let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
                format!("{}/", mise_sigstore::DEFAULT_TUF_URL) => replacement.to_string(),
            }));
            assert_eq!(
                routed_tuf_mirror(|_, _| panic!("must not look up credentials")),
                Some((replacement.to_string(), None)),
            );
        }
    }

    #[test]
    fn test_tuf_mirror_netrc_in_project_tool_scope() {
        // netrc is cached for the lifetime of the process. Isolate this test
        // so it neither reads a real login nor shares state with other tests.
        const CHILD: &str = "MISE_TEST_TUF_NETRC_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "github::sigstore::tests::test_tuf_mirror_netrc_in_project_tool_scope",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let netrc_file = dir.path().join("netrc");
        std::fs::write(
            &netrc_file,
            "machine tuf-mirror.example.com login test password test\n",
        )
        .unwrap();
        let mut settings = mise_settings::SettingsPartial::empty();
        settings.netrc = Some(true);
        settings.netrc_file = Some(netrc_file);
        settings.url_replacements = Some(indexmap::indexmap! {
            format!("{}/", mise_sigstore::DEFAULT_TUF_URL)
                => "https://tuf-mirror.example.com/tuf/".to_string(),
        });
        crate::testing::reset_settings(Some(settings));

        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(crate::untrusted_hosts::with_tool_scope(false, async {
                let (route, auth) = routed_tuf_mirror(tuf_netrc_authorization).unwrap();
                let route = url::Url::parse(&route).unwrap();
                assert!(crate::http::netrc_headers(&route).is_empty());
                assert_eq!(
                    auth.unwrap(),
                    reqwest::header::HeaderValue::from_static("Basic dGVzdDp0ZXN0"),
                );
            }));
    }

    #[test]
    fn test_use_versions_host_for_attestations_respects_setting() {
        let _settings = SettingsGuard::with_versions_host(None, Some(false));

        assert!(!use_versions_host_for_attestations(
            Some(crate::github::API_URL),
            true
        ));
    }

    #[test]
    fn test_use_versions_host_for_attestations_defers_to_url_replacements() {
        // GitHub routed elsewhere (a proxy, a mirror, a fixture): the
        // replacement is the only source of GitHub data.
        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            "https://api.github.com".to_string() => "https://github-proxy.example.com".to_string(),
        }));

        assert!(!use_versions_host_for_attestations(
            Some(crate::github::API_URL),
            true
        ));
    }

    #[tokio::test]
    async fn test_mirrored_attestations_defer_to_a_repository_url_replacement() {
        // A set this command already got from mise-versions, then a rule that
        // reroutes only this repository: the kept set must not answer for it.
        let repo = "acme/attested-tool";
        let digest = "sha256:0";
        let key = format!(
            "attestations-{}",
            crate::hash::hash_to_str(&(repo.to_ascii_lowercase(), digest))
        );
        let attestation: mise_sigstore::Attestation =
            serde_json::from_value(serde_json::json!({"bundle": {}, "bundle_url": null})).unwrap();
        let cell = MirroredAttestationsCell::default();
        cell.set(Some(vec![attestation])).unwrap();
        MIRRORED_ATTESTATIONS.lock().unwrap().insert(key, cell);

        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            "https://api.github.com/repos/acme/attested-tool/".to_string()
                => "https://github-proxy.example.com/repos/acme/attested-tool/".to_string(),
        }));
        assert!(mirrored_attestations(repo, digest).await.unwrap().is_none());
    }

    /// Keep `attestations` for `repo` at `digest` as [`mirrored_attestations`]
    /// does, on disk and for this command.
    fn keep_for_test(repo: &str, digest: &str, attestations: MirroredAttestations) {
        assert!(
            TEST_CACHE_DIR.with_borrow(Option::is_some),
            "set up a temp_cache() before keeping attestations"
        );
        let key = mirrored_attestations_key(repo, digest);
        mirrored_attestations_cache(&key)
            .write(&attestations)
            .unwrap();
        let cell = MirroredAttestationsCell::default();
        cell.set(attestations).unwrap();
        MIRRORED_ATTESTATIONS.lock().unwrap().insert(key, cell);
    }

    fn kept_on_disk(repo: &str, digest: &str) -> bool {
        mirrored_attestations_cache(&mirrored_attestations_key(repo, digest)).has_fresh_value()
    }

    fn kept_in_this_command(repo: &str, digest: &str) -> bool {
        MIRRORED_ATTESTATIONS
            .lock()
            .unwrap()
            .contains_key(&mirrored_attestations_key(repo, digest))
    }

    #[test]
    fn test_kept_attestations_of_another_repository_are_dropped_and_asked_again() {
        let _settings = SettingsGuard::new(None);
        let _cache = temp_cache();
        let repo = "acme/kept-by-another";
        let digest = "sha256:1";
        let attestation: mise_sigstore::Attestation =
            serde_json::from_value(serde_json::json!({"bundle": {}, "bundle_url": null})).unwrap();
        keep_for_test(repo, digest, Some(vec![attestation.clone()]));
        assert!(kept_on_disk(repo, digest));
        let kept = KeptRejection::new(repo, "1", &[], None, None);

        // the set kept from an earlier command: its rejection is written,
        // then the set is asked for again, and gone
        let std::ops::ControlFlow::Continue(rejection) =
            foreign_attestations_verdict(repo, digest, "evil/tool", false, &kept)
        else {
            panic!("a kept foreign set was not asked for again");
        };
        assert!(rejection.to_string().contains("made by evil/tool"));
        assert!(
            kept.load()
                .is_some_and(|err| err.to_string().contains("made by evil/tool")),
            "the rejection was not written before the set was dropped"
        );
        assert!(
            !kept_on_disk(repo, digest),
            "the foreign set stayed on disk"
        );
        assert!(!kept_in_this_command(repo, digest));

        // the answer mise-versions gives now is refused
        let verdict = foreign_attestations_verdict(repo, digest, "evil/tool", true, &kept);
        assert!(
            matches!(
                verdict,
                std::ops::ControlFlow::Break(MirrorVerdict::Done(Err(
                    AttestationError::Verification(ref msg)
                ))) if msg.contains("made by evil/tool")
            ),
            "a fresh set made by another repository must fail"
        );

        // when the rejection cannot be written, the kept set stays and the
        // rejection is the verdict, so no command takes a "none" after it
        let other = "acme/unwritable";
        keep_for_test(other, digest, Some(vec![attestation]));
        // a directory where the lock goes: the records cannot be changed
        std::fs::remove_file(kept_answers_lock_path()).unwrap();
        std::fs::create_dir(kept_answers_lock_path()).unwrap();
        let unwritable = KeptRejection::new(other, "1", &[], None, None);
        assert!(matches!(
            foreign_attestations_verdict(other, digest, "evil/tool", false, &unwritable),
            std::ops::ControlFlow::Break(MirrorVerdict::Done(Err(AttestationError::Verification(
                _
            ))))
        ));
        assert!(
            kept_on_disk(other, digest),
            "the set was dropped unrecorded"
        );
    }

    /// After a kept set made by another repository is rejected, mise-versions
    /// answering "none" when asked again does not let an optional verification
    /// pass: GitHub has to confirm it, and the rejection stands when GitHub
    /// cannot answer.
    #[test]
    fn test_an_empty_refresh_does_not_erase_a_rejected_set() {
        let rejection = || AttestationError::Verification("made by evil/tool".to_string());
        let none = || MirrorVerdict::Done(Err(AttestationError::NoAttestations));

        let mut rejected = Some(rejection());
        assert!(matches!(
            unless_rejected(none(), &mut rejected),
            MirrorVerdict::ConfirmWithGithub(AttestationError::Verification(ref msg))
                if msg.contains("evil/tool")
        ));
        // with nothing rejected, "none" stays mise-versions' answer
        assert!(matches!(
            unless_rejected(none(), &mut None),
            MirrorVerdict::Done(Err(AttestationError::NoAttestations))
        ));
        // a verification is kept
        assert!(matches!(
            unless_rejected(MirrorVerdict::Done(Ok(true)), &mut Some(rejection())),
            MirrorVerdict::Done(Ok(true))
        ));
        // so is a failure that cannot be skipped
        assert!(matches!(
            unless_rejected(
                MirrorVerdict::Done(Err(AttestationError::Verification("other".to_string()))),
                &mut Some(rejection())
            ),
            MirrorVerdict::Done(Err(AttestationError::Verification(ref msg))) if msg == "other"
        ));
        // a set left unchecked, because the signing keys could not be loaded
        // or the artifact could not be read, rejects nothing and so does not
        // replace the rejection, which `KeptRejection::record` would not keep
        let unchecked = [
            AttestationError::TrustRoot("tuf-repo-cdn.sigstore.dev unreachable".to_string()),
            AttestationError::Io(std::io::Error::other("read failed")),
        ];
        for err in unchecked {
            let what = err.to_string();
            assert!(
                matches!(
                    unless_rejected(MirrorVerdict::Done(Err(err)), &mut Some(rejection())),
                    MirrorVerdict::ConfirmWithGithub(AttestationError::Verification(ref msg))
                        if msg.contains("evil/tool")
                ),
                "{what} replaced the rejection"
            );
        }
    }

    /// A refresh that fails to look the digest up, after a kept set made by
    /// another repository was rejected, does not turn that rejection into a
    /// failed lookup that optional verification skips: GitHub has to confirm
    /// the digest.
    #[test]
    fn test_a_failed_refresh_does_not_erase_a_rejected_set() {
        let rejection = || AttestationError::Verification("made by evil/tool".to_string());
        let full = "owner/tool";
        let refreshes = [
            (
                "a 404 for a repository mise-versions does not list",
                verdict_after_attestation_404(full, RepoListing::Unknown, false, || false),
            ),
            (
                "a 404 GitHub is asked about with a token",
                verdict_after_attestation_404(full, RepoListing::Unknown, false, || true),
            ),
            (
                "a failed repository listing",
                verdict_after_attestation_404(
                    full,
                    RepoListing::Failed(jdx_err::err!("connection reset")),
                    false,
                    || false,
                ),
            ),
            (
                "attestations without their bundles",
                MirrorVerdict::Done(Err(AttestationError::Api(format!(
                    "mise-versions returned attestations for {full} without their bundles"
                )))),
            ),
            (
                "a lookup error",
                MirrorVerdict::Done(Err(mirror_failure(full, &jdx_err::err!("502")))),
            ),
            (
                "a lookup error GitHub is asked to make up for",
                MirrorVerdict::RetryGithub(jdx_err::err!("503")),
            ),
        ];
        for (what, verdict) in refreshes {
            assert!(
                matches!(
                    unless_rejected(verdict, &mut Some(rejection())),
                    MirrorVerdict::ConfirmWithGithub(AttestationError::Verification(ref msg))
                        if msg.contains("evil/tool")
                ),
                "{what} must keep the rejection"
            );
        }

        // with nothing rejected, a failed lookup stays a failed lookup
        assert!(matches!(
            unless_rejected(
                verdict_after_attestation_404(full, RepoListing::Unknown, false, || false),
                &mut None
            ),
            MirrorVerdict::Done(Err(AttestationError::Api(_)))
        ));
    }

    /// A kept set that fails to verify, such as one naming another release's
    /// tag, is a rejection a refresh with none does not erase; "none" and a
    /// failed lookup reject nothing.
    #[test]
    fn test_a_kept_set_that_failed_is_not_erased_by_an_empty_refresh() {
        let wrong_tag = || {
            AttestationError::Verification(
                "the attestation was made for refs/tags/v1.0.0, expected refs/tags/v2.0.0"
                    .to_string(),
            )
        };
        let mut rejected = kept_set_rejection(Some(wrong_tag()));
        assert!(matches!(
            unless_rejected(
                MirrorVerdict::Done(Err(AttestationError::NoAttestations)),
                &mut rejected
            ),
            MirrorVerdict::ConfirmWithGithub(AttestationError::Verification(ref msg))
                if msg.contains("refs/tags/v1.0.0")
        ));
        let mut rejected = kept_set_rejection(Some(AttestationError::WorkflowMismatch(
            "release.yml".to_string(),
        )));
        assert!(matches!(
            unless_rejected(
                MirrorVerdict::RetryGithub(jdx_err::err!("503")),
                &mut rejected
            ),
            MirrorVerdict::ConfirmWithGithub(AttestationError::WorkflowMismatch(_))
        ));

        assert!(kept_set_rejection(None).is_none());
        assert!(kept_set_rejection(Some(AttestationError::NoAttestations)).is_none());
        assert!(kept_set_rejection(Some(AttestationError::Api("502".to_string()))).is_none());
        // a set left unchecked because its signing keys could not be loaded,
        // or an artifact that could not be read, rejects nothing either
        assert!(
            kept_set_rejection(Some(AttestationError::TrustRoot(
                "tuf-repo-cdn.sigstore.dev unreachable".to_string()
            )))
            .is_none()
        );
        assert!(
            kept_set_rejection(Some(AttestationError::Io(std::io::Error::other(
                "read failed"
            ))))
            .is_none()
        );
    }

    #[test]
    fn test_github_failing_to_confirm_keeps_the_rejection() {
        let rejection = || AttestationError::Verification("made by evil/tool".to_string());

        // GitHub could not answer: the rejection stands
        let err = rejection_stands(AttestationError::Api("503".to_string()), Some(rejection()));
        assert!(
            matches!(err, AttestationError::Verification(ref msg) if msg.contains("evil/tool"))
        );
        // GitHub confirmed there are none
        assert!(matches!(
            rejection_stands(AttestationError::NoAttestations, Some(rejection())),
            AttestationError::NoAttestations
        ));
        // nothing was rejected: GitHub's failure is the error
        assert!(matches!(
            rejection_stands(AttestationError::Api("503".to_string()), None),
            AttestationError::Api(_)
        ));
    }

    /// A mise-versions stand-in that has no attestations for any digest, with
    /// the settings that route mise-versions to it.
    fn empty_mise_versions() -> SettingsGuard {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for mut stream in server.incoming().flatten() {
                let mut request = [0; 4096];
                let _ = stream.read(&mut request);
                let body = r#"{"attestations":[]}"#;
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        // Set explicitly, so MISE_USE_VERSIONS_HOST=false cannot skip the test.
        SettingsGuard::with_versions_host(
            Some(indexmap::indexmap! {
                "https://mise-versions.jdx.dev".to_string() => url,
            }),
            Some(true),
        )
    }

    #[tokio::test]
    async fn test_a_refresh_that_keeps_nothing_drops_the_kept_set() {
        let _settings = empty_mise_versions();
        let _cache = temp_cache();
        let repo = "acme/refreshed-empty";
        let digest = "sha256:2";
        let attestation: mise_sigstore::Attestation =
            serde_json::from_value(serde_json::json!({"bundle": {}, "bundle_url": null})).unwrap();
        keep_for_test(repo, digest, Some(vec![attestation]));
        assert!(kept_on_disk(repo, digest));

        let fresh = refreshed_mirrored_attestations(repo, digest).await.unwrap();
        assert_eq!(fresh.map(|a| a.len()), Some(0));
        assert!(
            !kept_on_disk(repo, digest),
            "the superseded set stayed on disk"
        );
        assert!(!kept_in_this_command(repo, digest));
    }

    /// A rejection outlives the command that made it: the next one finds
    /// nothing kept and mise-versions answering "none", and still has GitHub
    /// confirm the digest instead of passing an optional verification.
    #[tokio::test]
    async fn test_a_rejection_outlives_the_command_that_made_it() {
        let _settings = empty_mise_versions();
        let _cache = temp_cache();
        let owner = "acme";
        let repo = "rejected-before";
        let full = format!("{owner}/{repo}");
        let digest = "3".repeat(64);
        let tags = vec!["v1.0.0".to_string()];
        let kept = KeptRejection::new(&full, &digest, &tags, None, None);

        // the command that rejected the set, then had GitHub confirm
        let rejection = AttestationError::Verification("made by evil/tool".to_string());
        assert!(kept.keep(&rejection));

        let verdict =
            verify_with_mirror(Path::new("unread"), owner, repo, &tags, None, None, &digest).await;
        let MirrorVerdict::ConfirmWithGithub(err) = verdict else {
            panic!("mise-versions answering none erased a kept rejection");
        };
        assert!(
            matches!(err, AttestationError::Verification(ref msg) if msg.contains("evil/tool")),
            "{err}"
        );
        // GitHub cannot answer: the rejection stands, and stays kept
        assert!(matches!(
            rejection_stands(AttestationError::Api("503".to_string()), Some(err)),
            AttestationError::Verification(_)
        ));
        // asked before GitHub is, as `verify_attestation` does
        let confirming = || KeptRejection::new(&full, &digest, &tags, None, None);
        confirming().settle(&Err(AttestationError::Api("503".to_string())));
        assert!(kept.load().is_some());

        // another policy (another release's tag) has GitHub confirm too:
        // mise-versions served a set for this digest that was rejected
        let other_tag = vec!["v2.0.0".to_string()];
        let verify_other_tag = || {
            verify_with_mirror(
                Path::new("unread"),
                owner,
                repo,
                &other_tag,
                None,
                None,
                &digest,
            )
        };
        assert!(matches!(
            verify_other_tag().await,
            MirrorVerdict::ConfirmWithGithub(AttestationError::Verification(_))
        ));

        // GitHub confirming that there are none settles the artifact
        confirming().settle(&Err(AttestationError::NoAttestations));
        assert!(kept.load().is_none());
        assert!(matches!(
            verify_with_mirror(Path::new("unread"), owner, repo, &tags, None, None, &digest).await,
            MirrorVerdict::Done(Err(AttestationError::NoAttestations))
        ));
        assert!(matches!(
            verify_other_tag().await,
            MirrorVerdict::Done(Err(AttestationError::NoAttestations))
        ));
    }

    /// After a rejection under one policy, the lock-time probe has GitHub
    /// find attestations, and mise-versions then answers "none" to the
    /// verification under another policy (another tag and signer): the
    /// verification has GitHub confirm instead of reporting no attestations,
    /// which would let `mise lock` write the entry without provenance.
    /// GitHub saying there are none of one predicate type does not settle
    /// the artifact for an unfiltered probe or verification.
    #[tokio::test]
    async fn test_a_typed_none_or_a_probes_yes_keeps_the_rejection_for_verification() {
        let _settings = empty_mise_versions();
        let _cache = temp_cache();
        let owner = "acme";
        let repo = "typed-after-rejection";
        let full = format!("{owner}/{repo}");
        let digest = "8".repeat(64);
        let slsa = "https://slsa.dev/provenance/v1";
        KeptRejection::new(&full, &digest, &["v0.9.0".to_string()], None, None).record(
            &MirrorVerdict::Done(Err(AttestationError::Verification(
                "made for refs/tags/v0.9.0".to_string(),
            ))),
        );

        // GitHub has no attestations of one predicate type: the probe
        // filtered by it says none, and the unfiltered probe still asks
        let MirrorVerdict::ConfirmWithGithub(rejection) =
            detect_with_mirror(owner, repo, &digest, Some(slsa)).await
        else {
            panic!("the rejection was not read by a typed probe");
        };
        let probed = || probed_records(owner, repo, &digest);
        assert!(!github_probe_verdict(Ok(false), Some((rejection, probed())), Some(slsa)).unwrap());
        let MirrorVerdict::ConfirmWithGithub(rejection) =
            detect_with_mirror(owner, repo, &digest, None).await
        else {
            panic!("a typed none settled the unfiltered probe");
        };

        // a typed verification that GitHub finds none for settles only its
        // own policy: it takes mise-versions' "none" from then on, while
        // the probe and other policies still ask
        let tags = vec!["v1.0.0".to_string()];
        let typed = KeptRejection::new(&full, &digest, &tags, Some("release.yml"), Some(slsa));
        assert!(typed.load().is_some());
        typed.settle(&Err(AttestationError::NoAttestations));
        assert!(typed.load().is_none());
        assert!(matches!(
            verify_with_mirror(
                Path::new("unread"),
                owner,
                repo,
                &tags,
                Some("release.yml"),
                Some(slsa),
                &digest,
            )
            .await,
            MirrorVerdict::Done(Err(AttestationError::NoAttestations))
        ));
        assert!(
            KeptRejection::for_probe(&full, &format!("sha256:{digest}"))
                .load()
                .is_some()
        );
        // a rejection written since, under another policy, counts again
        let later = KeptRejection::new(&full, &digest, &["v0.8.0".to_string()], None, None);
        assert!(later.keep(&AttestationError::WorkflowMismatch(
            "release.yml".to_string()
        )));
        assert!(typed.load().is_some());
        later.record(&MirrorVerdict::Done(Ok(true)));
        assert!(typed.load().is_none());

        // the unfiltered probe has GitHub find attestations, and the
        // verification under another tag and signer, which has nothing kept
        // for its own policy, has GitHub confirm mise-versions' "none"
        assert!(github_probe_verdict(Ok(true), Some((rejection, probed())), None).unwrap());
        let verdict = verify_with_mirror(
            Path::new("unread"),
            owner,
            repo,
            &tags,
            Some("release.yml"),
            None,
            &digest,
        )
        .await;
        let MirrorVerdict::ConfirmWithGithub(err) = verdict else {
            panic!("the verification took mise-versions' none as final");
        };
        assert!(err.to_string().contains("refs/tags/v0.9.0"), "{err}");
        // GitHub cannot answer: the verification fails instead of passing
        // without provenance
        assert!(!is_api_failure(&rejection_stands(
            AttestationError::Api("503".to_string()),
            Some(err)
        )));

        // GitHub confirming, unfiltered, that there are none settles it
        KeptRejection::new(&full, &digest, &tags, Some("release.yml"), None)
            .settle(&Err(AttestationError::NoAttestations));
        assert!(matches!(
            detect_with_mirror(owner, repo, &digest, None).await,
            MirrorVerdict::Done(Ok(false))
        ));
    }

    /// `mise lock` probes an artifact after a set mise-versions served for it
    /// failed to verify, and mise-versions has none on the retry: the probe
    /// has GitHub confirm the digest instead of writing the entry without
    /// provenance, and the rejection stands when GitHub cannot answer.
    #[tokio::test]
    async fn test_a_probe_after_a_rejection_does_not_take_none_as_final() {
        let _settings = empty_mise_versions();
        let _cache = temp_cache();
        let owner = "acme";
        let repo = "probed-after-rejection";
        let full = format!("{owner}/{repo}");
        let digest = "5".repeat(64);

        // nothing rejected yet: mise-versions' "none" is the answer
        assert!(matches!(
            detect_with_mirror(owner, repo, &digest, None).await,
            MirrorVerdict::Done(Ok(false))
        ));

        // a fresh set that failed its check, as `verify_with_mirror` keeps it
        let tags = vec!["v1.0.0".to_string()];
        KeptRejection::new(&full, &digest, &tags, Some("release.yml"), None).record(
            &MirrorVerdict::Done(Err(AttestationError::Verification(
                "made for refs/tags/v0.9.0".to_string(),
            ))),
        );
        let probed = |digest: &str| probed_records(owner, repo, digest);

        // the probe matches no policy, with or without a predicate type, and
        // reads the digest in either spelling
        for (probed_digest, predicate_type) in [
            (digest.clone(), None),
            (format!("sha256:{digest}"), None),
            (digest.clone(), Some("https://slsa.dev/provenance/v1")),
        ] {
            let MirrorVerdict::ConfirmWithGithub(rejection) =
                detect_with_mirror(owner, repo, &probed_digest, predicate_type).await
            else {
                panic!(
                    "an empty mirror erased the rejection for {probed_digest} ({predicate_type:?})"
                );
            };
            assert!(
                rejection.to_string().contains("refs/tags/v0.9.0"),
                "{rejection}"
            );

            // GitHub cannot answer: the rejection stands, so the lockfile
            // is not written without provenance
            let err = github_probe_verdict(
                Err(DetectError::Fetch(AttestationError::Api("503".to_string()))),
                Some((rejection, probed(&probed_digest))),
                predicate_type,
            )
            .unwrap_err();
            let DetectError::Fetch(err) = err else {
                panic!("{err}");
            };
            assert!(!is_api_failure(&err), "{err}");
        }

        // another digest of the same repository was not rejected
        assert!(matches!(
            detect_with_mirror(owner, repo, &"6".repeat(64), None).await,
            MirrorVerdict::Done(Ok(false))
        ));

        // GitHub finding attestations leaves the rejection for verification
        let MirrorVerdict::ConfirmWithGithub(rejection) =
            detect_with_mirror(owner, repo, &digest, None).await
        else {
            panic!("the rejection was not kept");
        };
        assert!(github_probe_verdict(Ok(true), Some((rejection, probed(&digest))), None).unwrap());
        let MirrorVerdict::ConfirmWithGithub(rejection) =
            detect_with_mirror(owner, repo, &digest, None).await
        else {
            panic!("finding attestations settled the probe");
        };

        // GitHub confirming that there are none settles it for probes, and
        // for the verification under the policy that rejected the set
        assert!(
            !github_probe_verdict(Ok(false), Some((rejection, probed(&digest))), None).unwrap()
        );
        assert!(matches!(
            detect_with_mirror(owner, repo, &digest, None).await,
            MirrorVerdict::Done(Ok(false))
        ));
        assert!(matches!(
            verify_with_mirror(
                Path::new("unread"),
                owner,
                repo,
                &tags,
                Some("release.yml"),
                None,
                &digest,
            )
            .await,
            MirrorVerdict::Done(Err(AttestationError::NoAttestations))
        ));
    }

    /// GitHub verifying under one policy records that attestations are
    /// present, so the probe and other policies still have GitHub confirm a
    /// "none" from mise-versions; a set from mise-versions that verifies
    /// drops only its own policy's record.
    #[test]
    fn test_a_verification_settles_only_its_own_policy() {
        let _settings = SettingsGuard::new(None);
        let _cache = temp_cache();
        let full = "acme/verified-after-rejection";
        let digest = "7".repeat(64);
        let kept = KeptRejection::new(full, &digest, &[], None, None);
        let other = KeptRejection::new(full, &digest, &["v2.0.0".to_string()], None, None);
        let probe = KeptRejection::for_probe(full, &format!("sha256:{digest}"));

        kept.record(&MirrorVerdict::Done(Err(
            AttestationError::WorkflowMismatch("release.yml".to_string()),
        )));
        assert!(probe.load().is_some());
        assert!(other.load().is_some());

        // GitHub verifies: attestations are present, which the probe and
        // the other policy still read
        kept.settle(&Ok(true));
        for kept in [&kept, &other, &probe] {
            assert!(
                kept.load()
                    .is_some_and(|err| err.to_string().contains("verified this artifact")),
                "GitHub's verification was not kept"
            );
        }

        // a rejection under another policy outlives a verification under
        // this one, from GitHub or from mise-versions
        assert!(other.keep(&AttestationError::Verification(
            "made for refs/tags/v1.0.0".to_string()
        )));
        kept.record(&MirrorVerdict::Done(Ok(true)));
        assert!(
            probe
                .load()
                .is_some_and(|err| err.to_string().contains("refs/tags/v1.0.0"))
        );
        assert!(kept.load().is_some(), "another policy's rejection was lost");
    }

    /// GitHub's answer settles only records written before it was asked: a
    /// rejection another command writes while the request is in flight
    /// stays, for the policy that asked as for the probe.
    #[test]
    fn test_a_rejection_written_while_github_answers_stays() {
        let _settings = SettingsGuard::new(None);
        let _cache = temp_cache();
        let full = "acme/raced";
        let digest = "9".repeat(64);
        let slsa = "https://slsa.dev/provenance/v1";
        let untyped = || KeptRejection::new(full, &digest, &[], None, None);
        let typed = || KeptRejection::new(full, &digest, &[], None, Some(slsa));
        let rejection = || AttestationError::Verification("made by evil/tool".to_string());

        // made before GitHub is asked, as `verify_attestation` and the probe
        // make them
        let asking = untyped();
        let asking_typed = typed();
        let probing = KeptRejection::for_probe(full, &format!("sha256:{digest}"));
        // another command's rejections, written while GitHub answers
        assert!(untyped().keep(&rejection()));
        assert!(typed().keep(&rejection()));
        asking.settle(&Err(AttestationError::NoAttestations));
        probing.settle_artifact();
        asking_typed.settle(&Ok(true));
        asking_typed.settle(&Err(AttestationError::NoAttestations));
        for kept in [untyped(), typed()] {
            assert!(
                kept.load()
                    .is_some_and(|err| err.to_string().contains("evil/tool")),
                "a rejection written after GitHub was asked was settled"
            );
        }

        // asked after it was written, GitHub settles it
        untyped().settle(&Err(AttestationError::NoAttestations));
        assert!(untyped().load().is_none());
        assert!(typed().load().is_none());

        // a records file made again while GitHub answers counts from 1
        // again, under another epoch
        assert!(untyped().keep(&rejection()));
        let asking = untyped();
        let asking_typed = typed();
        let probing = KeptRejection::for_probe(full, &format!("sha256:{digest}"));
        untyped().cache().clear().unwrap();
        assert!(untyped().keep(&rejection()));
        assert!(typed().keep(&rejection()));
        asking.settle(&Err(AttestationError::NoAttestations));
        probing.settle_artifact();
        asking_typed.settle(&Ok(true));
        asking_typed.settle(&Err(AttestationError::NoAttestations));
        for kept in [untyped(), typed()] {
            assert!(
                kept.load()
                    .is_some_and(|err| err.to_string().contains("evil/tool")),
                "a rejection written to a records file made again was settled"
            );
        }
    }

    /// GitHub finding none of a predicate type settles its policy only
    /// against records it had seen: another policy's rejection written while
    /// GitHub answered still has the typed policy ask, and the rejection the
    /// typed "none" replaces still has the probe and other policies ask.
    #[test]
    fn test_a_typed_none_settles_only_what_it_saw_and_its_own_policy() {
        let _settings = SettingsGuard::new(None);
        let _cache = temp_cache();
        let full = "acme/typed-none";
        let digest = "a".repeat(64);
        let slsa = "https://slsa.dev/provenance/v1";
        let typed = || KeptRejection::new(full, &digest, &[], None, Some(slsa));
        let other = || KeptRejection::new(full, &digest, &["v2.0.0".to_string()], None, None);
        let probe = || KeptRejection::for_probe(full, &format!("sha256:{digest}"));
        let rejection = |why: &str| AttestationError::Verification(why.to_string());

        // a rejection under another policy, written while GitHub answers a
        // typed verification that has nothing of its own kept
        let asking = typed();
        assert!(other().keep(&rejection("made by evil/tool")));
        asking.settle(&Err(AttestationError::NoAttestations));
        assert!(
            typed()
                .load()
                .is_some_and(|err| err.to_string().contains("evil/tool")),
            "a typed none hid a rejection written while GitHub answered"
        );
        // the next typed "none", asked after it, settles it for that policy
        typed().settle(&Err(AttestationError::NoAttestations));
        assert!(typed().load().is_none());
        other().record(&MirrorVerdict::Done(Ok(true)));
        assert!(probe().load().is_none());

        // the typed policy's own rejection, settled by GitHub's typed "none",
        // still has the probe and an unfiltered verification ask
        assert!(typed().keep(&rejection("made for refs/tags/v0.9.0")));
        typed().settle(&Err(AttestationError::NoAttestations));
        assert!(typed().load().is_none());
        for kept in [probe(), other()] {
            assert!(
                kept.load()
                    .is_some_and(|err| err.to_string().contains("refs/tags/v0.9.0")),
                "a typed none dropped the rejection for other types"
            );
        }
        // another typed "none" keeps it too
        typed().settle(&Err(AttestationError::NoAttestations));
        assert!(probe().load().is_some());
        // GitHub finding none at all settles it
        probe().settle_artifact();
        assert!(probe().load().is_none());
        assert!(other().load().is_none());
    }

    /// A set from mise-versions that verifies drops only a rejection it had
    /// seen: one another command writes for the same policy meanwhile stays.
    #[test]
    fn test_a_mirror_verification_keeps_a_rejection_written_meanwhile() {
        let _settings = SettingsGuard::new(None);
        let _cache = temp_cache();
        let full = "acme/verified-meanwhile";
        let digest = "b".repeat(64);
        let kept = || KeptRejection::new(full, &digest, &[], None, None);

        let verifying = kept();
        assert!(kept().keep(&AttestationError::Verification(
            "made by evil/tool".to_string()
        )));
        verifying.record(&MirrorVerdict::Done(Ok(true)));
        assert!(
            kept().load().is_some(),
            "a verification dropped a rejection it had not seen"
        );

        // a verification that saw it drops it, as does one that wrote it
        kept().record(&MirrorVerdict::Done(Ok(true)));
        assert!(kept().load().is_none());
        let rejecting = kept();
        assert!(rejecting.keep(&AttestationError::WorkflowMismatch(
            "release.yml".to_string()
        )));
        rejecting.record(&MirrorVerdict::Done(Ok(true)));
        assert!(kept().load().is_none());
    }

    #[test]
    fn test_only_a_rejection_is_kept_and_a_verification_forgets_it() {
        let _settings = SettingsGuard::new(None);
        let _cache = temp_cache();
        let kept = KeptRejection::new("acme/kept-rejection", &"4".repeat(64), &[], None, None);

        // a set left unchecked because the signing keys could not be loaded
        kept.record(&MirrorVerdict::Done(Err(AttestationError::TrustRoot(
            "tuf-repo-cdn.sigstore.dev unreachable".to_string(),
        ))));
        kept.record(&MirrorVerdict::Done(Err(AttestationError::NoAttestations)));
        assert!(kept.load().is_none());

        // a fresh set that fails is kept
        kept.record(&MirrorVerdict::Done(Err(AttestationError::Verification(
            "made for refs/tags/v0.9.0".to_string(),
        ))));
        assert!(
            matches!(kept.load(), Some(AttestationError::Verification(ref msg)) if msg.contains("refs/tags/v0.9.0"))
        );
        // asking GitHub to confirm one loaded from an earlier command does
        // not write it again
        let loaded = kept.load().unwrap();
        kept.record(&MirrorVerdict::ConfirmWithGithub(loaded));
        let reloaded = kept.load().unwrap().to_string();
        assert_eq!(reloaded.matches("were rejected").count(), 1, "{reloaded}");

        // a set that verifies forgets it
        kept.record(&MirrorVerdict::Done(Ok(true)));
        assert!(kept.load().is_none());
    }

    #[test]
    fn test_path_specific_url_replacements_are_detected_per_repository() {
        // A rule that only reroutes one repository's releases leaves the bare
        // GitHub URLs alone, but still takes that repository off mise-versions.
        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            "https://api.github.com/repos/acme/tool/".to_string()
                => "https://github-proxy.example.com/repos/acme/tool/".to_string(),
        }));

        assert!(!crate::versions_host::github_is_url_replaced(None));
        assert!(crate::versions_host::github_is_url_replaced(Some(
            "acme/tool"
        )));
        assert!(!crate::versions_host::github_is_url_replaced(Some(
            "acme/other"
        )));
    }

    #[test]
    fn test_exact_release_url_replacements_are_honored() {
        // A rule for one release's API URL takes that release off mise-versions
        // and out of the mirrored cache entry, and leaves other tags alone.
        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            "https://api.github.com/repos/acme/tool/releases/tags/v2.0.0".to_string()
                => "https://github-proxy.example.com/acme/tool/v2.0.0".to_string(),
        }));

        assert!(crate::versions_host::github_release_is_url_replaced(
            "acme/tool",
            "v2.0.0"
        ));
        assert!(!crate::versions_host::github_release_is_url_replaced(
            "acme/tool",
            "v1.0.0"
        ));
        assert!(
            crate::github::release_cache_key_for_test("acme/tool", "v2.0.0").ends_with("direct")
        );
        assert!(
            crate::github::release_cache_key_for_test("acme/tool", "v1.0.0").ends_with("hosted-2")
        );
    }

    #[test]
    fn test_download_only_url_replacements_keep_mise_versions() {
        // Mirroring release downloads (the documented Artifactory example)
        // doesn't change where release metadata comes from.
        let _settings = SettingsGuard::new(Some(indexmap::indexmap! {
            r"regex:^https://github\.com/([^/]+)/([^/]+)/releases/download/(.+)".to_string()
                => "https://hub.example.com/artifactory/github/$1/$2/$3".to_string(),
        }));

        assert!(!crate::versions_host::github_is_url_replaced(Some(
            "acme/tool"
        )));
    }

    #[test]
    fn test_use_versions_host_for_attestations_respects_caller_gate() {
        let _settings = SettingsGuard::with_versions_host(None, Some(true));

        assert!(!use_versions_host_for_attestations(
            Some(crate::github::API_URL),
            false
        ));
        assert!(use_versions_host_for_attestations(
            Some(crate::github::API_URL),
            true
        ));
    }
}
