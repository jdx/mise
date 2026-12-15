use super::*;

pub struct GithubAttestationRequest<'a> {
    pub artifact_path: &'a Path,
    pub owner: &'a str,
    pub repo: &'a str,
    /// The tags the release being verified may have (`v1.2.3`, not
    /// `refs/tags/v1.2.3`). An attestation that names another tag does not
    /// count. Empty skips the check.
    pub tags: &'a [String],
    pub token: Option<&'a str>,
    pub signer_workflow: Option<&'a str>,
    pub base_url: Option<&'a str>,
    pub digest: Option<&'a str>,
    pub retry_config: RetryConfig,
}

pub async fn verify_github_attestation(
    artifact_path: &Path,
    owner: &str,
    repo: &str,
    token: Option<&str>,
    signer_workflow: Option<&str>,
    retry_config: RetryConfig,
) -> Result<bool> {
    verify_github_attestation_inner(GithubAttestationRequest {
        artifact_path,
        owner,
        repo,
        tags: &[],
        token,
        signer_workflow,
        base_url: None,
        digest: None,
        retry_config,
    })
    .await
}

pub async fn verify_github_attestation_with_base_url(
    artifact_path: &Path,
    owner: &str,
    repo: &str,
    token: Option<&str>,
    signer_workflow: Option<&str>,
    base_url: &str,
    retry_config: RetryConfig,
) -> Result<bool> {
    verify_github_attestation_inner(GithubAttestationRequest {
        artifact_path,
        owner,
        repo,
        tags: &[],
        token,
        signer_workflow,
        base_url: Some(base_url),
        digest: None,
        retry_config,
    })
    .await
}

pub async fn verify_github_attestation_with_base_url_and_digest(
    request: GithubAttestationRequest<'_>,
) -> Result<bool> {
    verify_github_attestation_inner(request).await
}

/// Verify attestations fetched for `owner/repo`; one of them must verify and
/// name that repository (see [`AttestationError::RepositoryMismatch`]), and
/// none of the tags but `tags` (see [`GithubAttestationRequest::tags`]).
pub async fn verify_github_attestation_with_attestations(
    artifact_path: &Path,
    attestations: &[Attestation],
    owner: &str,
    repo: &str,
    tags: &[String],
    signer_workflow: Option<&str>,
) -> Result<bool> {
    if attestations.is_empty() {
        return Err(AttestationError::NoAttestations);
    }

    let artifact = tokio::fs::read(artifact_path).await?;
    let mut trust_roots = TrustRoots::default();
    verify_attestation_bundles(
        attestations,
        &artifact,
        &format!("{owner}/{repo}"),
        tags,
        signer_workflow,
        &mut trust_roots,
    )
    .await
}

/// Verify attestations that did not come from GitHub's attestations API for
/// the repository (a cache or mirror, say), and return the repository each
/// verified attestation vouches for, as `owner/repo`.
///
/// `/repos/{owner}/{repo}/attestations` only lists attestations made in that
/// repository. Held attestations carry no such guarantee — any repository can
/// attest any digest — so the caller must check the returned repositories.
/// An attestation that verifies but names no repository is not returned, nor
/// is one that names a tag other than `tags` (see
/// [`GithubAttestationRequest::tags`]).
pub async fn verify_github_attestation_sources(
    artifact_path: &Path,
    attestations: &[Attestation],
    tags: &[String],
    signer_workflow: Option<&str>,
) -> Result<Vec<String>> {
    if attestations.is_empty() {
        return Err(AttestationError::NoAttestations);
    }

    let artifact = tokio::fs::read(artifact_path).await?;
    verify_github_attestation_sources_for_artifact(
        Artifact::from(artifact.as_slice()),
        attestations,
        tags,
        signer_workflow,
    )
    .await
}

/// [`verify_github_attestation_sources`] for an artifact known only by its
/// SHA-512 digest (`sha512`, the 64 raw bytes), such as the `integrity` an npm
/// lockfile records for a tarball. A verified attestation must name exactly
/// that digest as its subject.
pub async fn verify_github_attestation_sources_for_sha512(
    sha512: &[u8],
    attestations: &[Attestation],
    signer_workflow: Option<&str>,
) -> Result<Vec<String>> {
    verify_github_attestation_sources_for_sha512_with_trust_roots(
        sha512,
        attestations,
        signer_workflow,
        &mut TrustRoots::default(),
    )
    .await
}

pub(crate) async fn verify_github_attestation_sources_for_sha512_with_trust_roots(
    sha512: &[u8],
    attestations: &[Attestation],
    signer_workflow: Option<&str>,
    trust_roots: &mut TrustRoots,
) -> Result<Vec<String>> {
    if attestations.is_empty() {
        return Err(AttestationError::NoAttestations);
    }

    let digest = ArtifactDigest::new(HashAlgorithm::Sha2512, sha512)
        .map_err(|e| AttestationError::Verification(model::error_chain(&e)))?;
    verify_github_attestation_sources_with_trust_roots(
        Artifact::from_digest(digest),
        attestations,
        &[],
        signer_workflow,
        trust_roots,
    )
    .await
}

/// [`verify_github_attestation_sources_for_sha512`] for attestations from
/// GitHub Actions or gitlab.com CI, such as the SLSA provenance npm publishes.
/// Each verified attestation yields its repository qualified by forge
/// (`github.com/owner/repo`, `gitlab.com/group/project`); one from any other
/// issuer names no repository and does not count.
pub async fn verify_forge_attestation_sources_for_sha512(
    sha512: &[u8],
    attestations: &[Attestation],
) -> Result<Vec<String>> {
    if attestations.is_empty() {
        return Err(AttestationError::NoAttestations);
    }

    let digest = ArtifactDigest::new(HashAlgorithm::Sha2512, sha512)
        .map_err(|e| AttestationError::Verification(model::error_chain(&e)))?;
    verify_sources(
        Artifact::from_digest(digest),
        attestations,
        &[],
        None,
        &mut TrustRoots::default(),
        bundle_forge_source_repository,
    )
    .await
}

pub(crate) async fn verify_github_attestation_sources_for_artifact(
    artifact: Artifact<'_>,
    attestations: &[Attestation],
    tags: &[String],
    signer_workflow: Option<&str>,
) -> Result<Vec<String>> {
    verify_github_attestation_sources_with_trust_roots(
        artifact,
        attestations,
        tags,
        signer_workflow,
        &mut TrustRoots::default(),
    )
    .await
}

async fn verify_github_attestation_sources_with_trust_roots(
    artifact: Artifact<'_>,
    attestations: &[Attestation],
    tags: &[String],
    signer_workflow: Option<&str>,
    trust_roots: &mut TrustRoots,
) -> Result<Vec<String>> {
    verify_sources(
        artifact,
        attestations,
        tags,
        signer_workflow,
        trust_roots,
        bundle_source_repository,
    )
    .await
}

/// How many held attestations are checked: the `per_page` an answer from
/// GitHub's attestations API is held to. Whoever holds the list (a mirror, a
/// registry) picks its length, and every entry checked costs a pass over the
/// whole artifact, plus a trust root refresh when the trust root fails to load.
pub(crate) const MAX_HELD_ATTESTATIONS: usize = 30;

async fn verify_sources(
    artifact: Artifact<'_>,
    attestations: &[Attestation],
    tags: &[String],
    signer_workflow: Option<&str>,
    trust_roots: &mut TrustRoots,
    source_of: fn(&Bundle) -> Option<String>,
) -> Result<Vec<String>> {
    let mut sources = Vec::new();
    let mut errors = Vec::new();
    let mut trust_root_failures = 0;
    if attestations.len() > MAX_HELD_ATTESTATIONS {
        log::debug!(
            "checking only the first {MAX_HELD_ATTESTATIONS} of {} cached GitHub attestations",
            attestations.len()
        );
    }
    for attestation in attestations.iter().take(MAX_HELD_ATTESTATIONS) {
        let Some(bundle_value) = &attestation.bundle else {
            continue;
        };
        let bundle = match serde_json::from_value::<Bundle>(bundle_value.clone()) {
            Ok(bundle) => bundle,
            Err(e) => {
                let error_message = e.to_string();
                let error = AttestationError::Json(e);
                log_attestation_method_failure(&error);
                errors.push(error_message);
                continue;
            }
        };
        let verified =
            verify_bundle_with_trust_roots(artifact.clone(), &bundle, signer_workflow, trust_roots)
                .await;
        if verified.is_ok()
            && let Some(error) = bundle_tag_mismatch(&bundle, tags)
        {
            log::debug!(
                "GitHub attestation verification method failed; continuing with other attestations: {error}"
            );
            errors.push(error);
            continue;
        }
        match verified {
            Ok(()) => match source_of(&bundle) {
                Some(repository) => sources.push(repository),
                None => {
                    const ERROR: &str = "verified attestation names no source repository";
                    log::debug!(
                        "GitHub attestation verification method failed; continuing with other attestations: {ERROR}"
                    );
                    errors.push(ERROR.to_string());
                }
            },
            Err(error) => {
                log_attestation_method_failure(&error);
                if matches!(error, AttestationError::TrustRoot(_)) {
                    trust_root_failures += 1;
                }
                errors.push(error.to_string());
            }
        }
    }

    if sources.is_empty() {
        log::debug!(
            "cached GitHub attestation verification failed overall: no attestation verified"
        );
        return Err(no_attestation_verified(errors, trust_root_failures));
    }
    if !errors.is_empty() {
        log::debug!(
            "cached GitHub attestation verification succeeded overall despite {} failed attestation method(s)",
            errors.len()
        );
    }
    warn_if_trust_root_unreachable(trust_root_failures);
    Ok(sources)
}

/// Why none of the attestations checked verified, from each one's `errors`.
/// When every failure was a trust root that could not be loaded
/// ([`AttestationError::TrustRoot`]), no signature was checked, let alone
/// rejected, so the error says that rather than that verification failed:
/// a caller that keeps a rejection must not keep this one.
pub(crate) fn no_attestation_verified(
    errors: Vec<String>,
    trust_root_failures: usize,
) -> AttestationError {
    let nothing_checked = trust_root_failures > 0 && trust_root_failures == errors.len();
    let message = join_error_strings(errors, || "No valid attestations found".to_string());
    if nothing_checked {
        AttestationError::TrustRoot(message)
    } else {
        AttestationError::Verification(message)
    }
}

/// Verification passes when any one attestation verifies, so attestations that
/// were skipped because their trust root could not be loaded would otherwise
/// go unnoticed. Warn once rather than per attestation.
pub(crate) fn warn_if_trust_root_unreachable(skipped: usize) {
    if skipped > 0 {
        log::warn!(
            "{skipped} GitHub attestation(s) were not checked because a TUF trust root could not be loaded; verification passed on the remaining attestations. This usually means the Sigstore or GitHub TUF repository (tuf-repo-cdn.sigstore.dev and tuf-repo.github.com by default) is unreachable, or a configured mirror served invalid metadata; run with -v for details"
        );
    }
}

pub(crate) fn log_attestation_method_failure(error: &AttestationError) {
    log::debug!(
        "GitHub attestation verification method failed; continuing with other attestations: {}",
        error.diagnostic_summary()
    );
}

pub(crate) async fn verify_github_attestation_inner(
    request: GithubAttestationRequest<'_>,
) -> Result<bool> {
    let mut builder = AttestationClient::builder().retry_config(request.retry_config);
    if let Some(token) = request.token {
        builder = builder.github_token(token);
    }
    if let Some(base_url) = request.base_url {
        builder = builder.base_url(base_url);
    }
    let client = builder.build()?;
    let digest = match request.digest {
        Some(digest) => digest.to_string(),
        None => calculate_file_digest(request.artifact_path).await?,
    };
    let attestations = client
        .fetch_attestations(FetchParams {
            owner: request.owner.to_string(),
            repo: Some(format!("{}/{}", request.owner, request.repo)),
            digest: format!("sha256:{digest}"),
            limit: 30,
            predicate_type: None,
        })
        .await?;

    if attestations.is_empty() {
        return Err(AttestationError::NoAttestations);
    }

    let artifact = tokio::fs::read(request.artifact_path).await?;
    let mut trust_roots = TrustRoots::default();
    verify_attestation_bundles(
        &attestations,
        &artifact,
        &format!("{}/{}", request.owner, request.repo),
        request.tags,
        request.signer_workflow,
        &mut trust_roots,
    )
    .await
}
